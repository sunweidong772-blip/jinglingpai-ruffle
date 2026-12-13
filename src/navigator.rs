//! Jinglingpai navigator backend (v6; used-resources list in v7;
//! paced cache delivery in v8; network-direct in v10).
//!
//! Replaces the upstream `ExternalNavigatorBackend`, which had no HTTP
//! disk cache, no request timeouts, no retries and no fetch logging.
//! On the game's slow, occasionally truncating HTTP resource chain
//! (jl.61.com) that meant: one stalled file hung the whole load chain
//! forever, and every process restart re-downloaded ~8 MB of startup
//! resources from zero (v5 stuck at the game's 9/11 loading screen).
//!
//! This backend keeps the upstream behaviour for navigation, URL
//! resolution, file:// content and sockets, and adds for HTTP(S) GET:
//!   * a persistent disk cache under
//!     `Android/data/<pkg>/files/ruffle/http-cache/` (survives process
//!     death and, with the fixed signing key, overlay upgrades),
//!   * connect/read-idle/total timeouts and bounded retries with
//!     backoff for transient failures (connect error, read stall,
//!     truncated body, 429, 5xx),
//!   * one line per fetch in `ruffle/fetch.log` next to trace.log,
//!     with sign/sid/token query values redacted,
//!   * a persistent used-resources list (`ruffle/used-resources.txt`,
//!     v7): every cacheable GET that succeeds is recorded by
//!     scheme://host/path, so the shell's background downloader can
//!     prioritise re-filling what the game actually uses (e.g.
//!     after a cache clear) instead of guessing,
//!   * paced cache-hit delivery (v8): a cache hit used to resolve
//!     and deliver instantly, and the game's Flash-era loader --
//!     written assuming network latency -- lost completion events
//!     and hung at the post-login 100% 1/1 screen on every login
//!     once the cache was warm (network delivery entered the city
//!     fine). Cache hits now mimic network timing: a short delay
//!     before the response, then progress chunks at a paced rhythm,
//!     and every waiter gets its own progress+complete sequence
//!     (the per-key lock merges only the download, never delivery),
//!   * network-direct delivery (v10): even paced, cache-hit
//!     delivery still hung the load chain on the poster screen
//!     (v9), while plain network delivery entered the city (v6).
//!     Cacheable GETs therefore skip the cache lookup entirely
//!     and always download from the official site, exactly like a
//!     v6 first run. Responses are still written to the cache
//!     (empty/bad-magic bodies excepted) and the on-device cache
//!     is kept, so re-enabling cache reads later is a small diff;
//!     fetch.log marks these `cache=network-direct`.
//!
//! Game resources are downloaded from the official site at runtime
//! into the on-device cache only; nothing game-related ships in the
//! APK or the repository.

use crate::sha256::sha256_hex;
use async_channel::{Receiver, Sender, TryRecvError};
use reqwest::header;
use ruffle_core::backend::navigator::{
    async_return, create_fetch_error, get_encoding, ErrorResponse, NavigationMethod,
    NavigatorBackend, OwnedFuture, Request, SocketMode, SuccessResponse,
};
use ruffle_core::indexmap::IndexMap;
use ruffle_core::loader::Error;
use ruffle_core::socket::{ConnectionState, SocketAction, SocketHandle};
use ruffle_core::swf::Encoding;
use ruffle_frontend_utils::backends::navigator::{FutureSpawner, NavigatorInterface};
use ruffle_frontend_utils::content::PlayingContent;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, LineWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::{ParseError, Url};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// No new body bytes for this long => the connection is considered
/// stalled (the v5 hang) and the attempt fails so it can retry.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// Whole attempt (connect + headers + body) budget.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
/// 1 initial attempt + up to 3 retries.
const MAX_ATTEMPTS: u32 = 4;
/// Bodies up to this size are fully buffered and verified before
/// delivery, which is what makes transparent retry on a truncated
/// body possible. Larger responses stream (no retry past headers).
const BUFFER_LIMIT: u64 = 16 * 1024 * 1024;
/// Hard cap for bodies of unknown length while buffering.
const HARD_CAP: usize = 64 * 1024 * 1024;
const CACHE_CAP_BYTES: u64 = 512 * 1024 * 1024;
/// Manifest files that decide what else to load: revalidate often.
const MANIFEST_TTL_SECS: u64 = 600;
/// Versioned SWF/DLL/bin resources: effectively immutable.
const STATIC_TTL_SECS: u64 = 30 * 24 * 3600;
const FETCH_LOG_ROTATE_BYTES: u64 = 2 * 1024 * 1024;
/// v8: delay before a cache hit resolves, mimicking the network
/// latency the game's loader was written against (see module docs).
const CACHE_HIT_DELAY: Duration = Duration::from_millis(30);
/// v8: cache-hit delivery chunk size / inter-chunk delay, so
/// progress events arrive at a network-like rhythm instead of all
/// in the same frame as the load request.
const CACHE_CHUNK: usize = 64 * 1024;
const CACHE_CHUNK_DELAY: Duration = Duration::from_millis(12);
/// v12: network-direct SWFs larger than this are delivered at
/// the v8 paced rhythm. v11 battle entry hung right after the
/// 1.2 MB fight.swf was delivered in 5 unpaced 256 KB chunks
/// with no further request and no battle-socket connect -- a
/// lost Loader complete callback is one of the suspects, and
/// pacing large SWFs (only) excludes it with a small regression
/// surface. Small files keep instant delivery.
const LARGE_SWF_PACE_BYTES: usize = 512 * 1024;
/// v12: socket heartbeat log interval (rx/tx deltas), so a
/// hung battle entry shows whether the battle request was sent
/// and whether any server push arrived.
const SOCKET_HEARTBEAT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct AndroidNavigatorInterface;

// TODO: Prompt the user for these things!
impl NavigatorInterface for AndroidNavigatorInterface {
    fn navigate_to_website(&self, url: Url) {
        // TODO: Implement `ask` behavior!
        let _ = webbrowser::open(url.as_ref());
    }

    async fn open_file(&self, path: &Path) -> std::io::Result<File> {
        File::open(path)
    }

    async fn confirm_socket(&self, _host: &str, _port: u16) -> bool {
        true
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Append-only fetch log (`ruffle/fetch.log` next to trace.log).
/// One line per fetch attempt / cache decision, URL query secrets
/// redacted, so a stalled load can be pinpointed from the phone
/// without root.
struct FetchLog {
    path: PathBuf,
    writer: Mutex<Option<LineWriter<File>>>,
}

impl FetchLog {
    fn new(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Rotate once at startup if the previous log grew large.
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > FETCH_LOG_ROTATE_BYTES {
                let _ = std::fs::rename(&path, path.with_extension("log.old"));
            }
        }
        let writer = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()
            .map(LineWriter::new);
        Self {
            path,
            writer: Mutex::new(writer),
        }
    }

    fn log(&self, line: String) {
        log::info!("fetch: {line}");
        if let Ok(mut guard) = self.writer.lock() {
            if guard.is_none() {
                *guard = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .ok()
                    .map(LineWriter::new);
            }
            if let Some(writer) = guard.as_mut() {
                let _ = writeln!(writer, "[{}] {}", now_secs(), line);
            }
        }
    }
}

/// Persistent list of resources the game has successfully fetched
/// (`ruffle/used-resources.txt`, one scheme://host/path per line, no
/// query string so no sign/sid ever lands in it). The background
/// downloader reads it to prioritise what to re-fill first.
struct UsedResources {
    path: PathBuf,
    seen: Mutex<HashSet<String>>,
}

const USED_RESOURCES_CAP: usize = 20000;

impl UsedResources {
    fn new(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut seen = HashSet::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let line = line.trim();
                if !line.is_empty() {
                    seen.insert(line.to_string());
                }
            }
        }
        Self {
            path,
            seen: Mutex::new(seen),
        }
    }

    fn record(&self, url: &Url) {
        let host = url.host_str().unwrap_or("");
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        let entry = format!("{}://{}{}{}", url.scheme(), host, port, url.path());
        let mut seen = match self.seen.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        if seen.len() >= USED_RESOURCES_CAP || seen.contains(&entry) {
            return;
        }
        seen.insert(entry.clone());
        drop(seen);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(file, "{entry}");
        }
    }
}

/// Strip secret query values (sign/sid/token/...) for logging.
fn redact(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let sensitive = [
                "sign", "sid", "token", "code", "password", "passwd", "auth", "session", "secret",
                "key",
            ]
            .iter()
            .any(|s| lower.contains(s));
            (
                k.into_owned(),
                if sensitive {
                    "***".to_string()
                } else {
                    v.into_owned()
                },
            )
        })
        .collect();
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(pairs.iter());
    }
    url.to_string()
}

#[derive(Clone, Default)]
struct CacheMeta {
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    size: u64,
    sha256: String,
    fetched_at: u64,
    accessed_at: u64,
}

impl CacheMeta {
    fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("url={}\n", self.url));
        if let Some(v) = &self.etag {
            out.push_str(&format!("etag={v}\n"));
        }
        if let Some(v) = &self.last_modified {
            out.push_str(&format!("last_modified={v}\n"));
        }
        if let Some(v) = &self.content_type {
            out.push_str(&format!("content_type={v}\n"));
        }
        out.push_str(&format!("size={}\n", self.size));
        out.push_str(&format!("sha256={}\n", self.sha256));
        out.push_str(&format!("fetched_at={}\n", self.fetched_at));
        out.push_str(&format!("accessed_at={}\n", self.accessed_at));
        out
    }

    fn from_text(text: &str) -> Option<Self> {
        let mut meta = CacheMeta::default();
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key {
                "url" => meta.url = value.to_string(),
                "etag" => meta.etag = Some(value.to_string()),
                "last_modified" => meta.last_modified = Some(value.to_string()),
                "content_type" => meta.content_type = Some(value.to_string()),
                "size" => meta.size = value.parse().ok()?,
                "sha256" => meta.sha256 = value.to_string(),
                "fetched_at" => meta.fetched_at = value.parse().ok()?,
                "accessed_at" => meta.accessed_at = value.parse().ok()?,
                _ => {}
            }
        }
        if meta.sha256.is_empty() {
            return None;
        }
        Some(meta)
    }
}

struct HttpCache {
    dir: PathBuf,
    /// Per-key locks so concurrent requests for the same resource
    /// (host pre-download racing the game's own load) download once.
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl HttpCache {
    fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Cache key: scheme + host + path only. The query string is
    /// dropped entirely, which strips both random cache-busters the
    /// game appends and the sign/sid pair on Client.swf.
    fn key_for(url: &Url) -> String {
        let host = url.host_str().unwrap_or("");
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        sha256_hex(format!("{}://{}{}{}", url.scheme(), host, port, url.path()).as_bytes())
    }

    fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.inflight.lock().unwrap();
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn bin_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.bin"))
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// Read and verify a cache entry. Any inconsistency (missing
    /// files, size or SHA-256 mismatch) is a miss, never an error.
    /// v8: empty entries and `.swf` entries without SWF magic are
    /// invalidated on sight -- before v8 a 0-byte 200 from the
    /// official site (ChatModule.swf) was cached as a success and
    /// would otherwise occupy the slot forever.
    #[allow(dead_code)] // v10: cache reads disabled, kept for re-enable
    fn lookup(&self, key: &str, url: &Url) -> Option<(CacheMeta, Vec<u8>)> {
        let meta_text = std::fs::read_to_string(self.meta_path(key)).ok()?;
        let meta = CacheMeta::from_text(&meta_text)?;
        let bytes = std::fs::read(self.bin_path(key)).ok()?;
        if bytes.len() as u64 != meta.size {
            return None;
        }
        if sha256_hex(&bytes) != meta.sha256 {
            return None;
        }
        if bytes.is_empty()
            || (is_swf_path(url) && !is_version_manifest(url) && !has_swf_magic(&bytes))
        {
            let _ = std::fs::remove_file(self.bin_path(key));
            let _ = std::fs::remove_file(self.meta_path(key));
            return None;
        }
        Some((meta, bytes))
    }

    fn store(&self, key: &str, meta: &CacheMeta, bytes: &[u8]) {
        let _ = std::fs::create_dir_all(&self.dir);
        // Write to a temp file, then atomically rename into place so
        // a killed process never leaves a half-written entry that
        // could pass the size check.
        let tmp = self
            .dir
            .join(format!("{key}.part-{}-{}", std::process::id(), now_secs()));
        if std::fs::write(&tmp, bytes).is_err() {
            return;
        }
        if std::fs::rename(&tmp, self.bin_path(key)).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let _ = std::fs::write(self.meta_path(key), meta.to_text());
        self.enforce_cap();
    }

    #[allow(dead_code)] // v10: cache reads disabled, kept for re-enable
    fn touch(&self, key: &str, meta: &mut CacheMeta) {
        let now = now_secs();
        meta.fetched_at = now;
        meta.accessed_at = now;
        let _ = std::fs::write(self.meta_path(key), meta.to_text());
    }

    #[allow(dead_code)] // v10: cache reads disabled, kept for re-enable
    fn note_access(&self, key: &str, meta: &CacheMeta) {
        // Throttle accessed_at rewrites to once an hour per entry.
        if now_secs().saturating_sub(meta.accessed_at) > 3600 {
            let mut meta = meta.clone();
            meta.accessed_at = now_secs();
            let _ = std::fs::write(self.meta_path(key), meta.to_text());
        }
    }

    fn enforce_cap(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut metas: Vec<(u64, u64, String)> = Vec::new(); // (accessed, size, key)
        let mut total: u64 = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(key) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(meta) = CacheMeta::from_text(&text) {
                    total += meta.size;
                    metas.push((meta.accessed_at, meta.size, key.to_string()));
                }
            }
        }
        if total <= CACHE_CAP_BYTES {
            return;
        }
        metas.sort_by_key(|(accessed, _, _)| *accessed);
        for (_, size, key) in metas {
            if total <= CACHE_CAP_BYTES {
                break;
            }
            let _ = std::fs::remove_file(self.bin_path(&key));
            let _ = std::fs::remove_file(self.meta_path(&key));
            total = total.saturating_sub(size);
        }
    }
}

fn is_swf_path(url: &Url) -> bool {
    url.path().to_ascii_lowercase().ends_with(".swf")
}

/// SWF signature: FWS (uncompressed), CWS (zlib), ZWS (LZMA).
fn has_swf_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && matches!(&bytes[..3], b"FWS" | b"CWS" | b"ZWS")
}

/// The game's version manifest (`version<digits>.swf`) is not a
/// real SWF: an 8-byte header plus a zlib stream. Exempt it from
/// the magic check so it can be cached (v9).
fn is_version_manifest(url: &Url) -> bool {
    let name = url
        .path()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match name
        .strip_prefix("version")
        .and_then(|rest| rest.strip_suffix(".swf"))
    {
        Some(digits) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Whether a GET response may be cached. Dynamic endpoints (play
/// page, login IP dispatch, server scripts) never are; static game
/// resources are, keyed by path only. v8: analytics beacons are
/// never cached either -- newmisc.taomee.com misc.js pings carry
/// per-event query strings, and with the query stripped from the
/// cache key every beacon after the first was a cache hit that
/// never reached the server (188 pings in one evening's log).
fn is_cacheable(url: &Url) -> bool {
    if url.scheme() != "http" && url.scheme() != "https" {
        return false;
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "newmisc.taomee.com" {
        return false;
    }
    let path = url.path().to_ascii_lowercase();
    if host != "jl.61.com" && (path.ends_with(".js") || path.ends_with(".txt")) {
        return false;
    }
    let basename = path.rsplit('/').next().unwrap_or("");
    if basename == "ip.txt" || basename == "play.shtml" {
        return false;
    }
    ![".shtml", ".php", ".asp", ".aspx", ".jsp", ".cgi"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

#[allow(dead_code)] // v10: cache reads disabled, kept for re-enable
fn ttl_for(url: &Url) -> u64 {
    let basename = url
        .path()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match basename.as_str() {
        "blitz.xml" | "zzz_config.txt" | "server.xml" => MANIFEST_TTL_SECS,
        _ => STATIC_TTL_SECS,
    }
}

struct Downloaded {
    final_url: String,
    status: u16,
    redirected: bool,
    encoding: Option<&'static Encoding>,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    body: DownloadedBody,
}

enum DownloadedBody {
    Buffered(Vec<u8>),
    Streaming(reqwest::Response),
}

enum FetchFailure {
    /// Worth another attempt (connect/read stall/truncation/429/5xx).
    Retryable(String),
    /// Deterministic failure; surface immediately.
    Fatal(FetchErr),
    /// Conditional revalidation got 304: keep serving the cache.
    NotModified,
}

/// `Send` mirror of `ErrorResponse` (whose `Error` holds a
/// non-`Send` bitmap handle) for crossing the tokio task boundary;
/// converted back by the caller.
enum FetchErr {
    Message { url: String, msg: String },
    HttpNotOk {
        url: String,
        msg: String,
        status: u16,
        redirected: bool,
        content_length: u64,
    },
}

impl FetchErr {
    fn into_error_response(self) -> ErrorResponse {
        match self {
            FetchErr::Message { url, msg } => ErrorResponse {
                url,
                error: Error::FetchError(msg),
            },
            FetchErr::HttpNotOk {
                url,
                msg,
                status,
                redirected,
                content_length,
            } => ErrorResponse {
                url,
                error: Error::HttpNotOk(msg, status, redirected, content_length),
            },
        }
    }
}

struct FetchContext {
    client: Arc<reqwest::Client>,
    cache: Arc<HttpCache>,
    log: Arc<FetchLog>,
    used: Arc<UsedResources>,
}

impl FetchContext {
    /// One network attempt. `conditional` carries (etag,
    /// last_modified) for cache revalidation.
    async fn attempt(
        &self,
        url: &Url,
        method: NavigationMethod,
        headers: &IndexMap<String, String>,
        body: &Option<(Vec<u8>, String)>,
        conditional: Option<&CacheMeta>,
        attempt_no: u32,
    ) -> Result<Downloaded, FetchFailure> {
        let started = Instant::now();
        let redacted = redact(url);
        let method_name = match method {
            NavigationMethod::Get => "GET",
            NavigationMethod::Post => "POST",
        };

        let mut builder = match method {
            NavigationMethod::Get => self.client.get(url.clone()),
            NavigationMethod::Post => self.client.post(url.clone()),
        };
        for (name, value) in headers.iter() {
            builder = builder.header(name, value);
        }
        if let Some((data, mime)) = body {
            builder = builder
                .header(header::CONTENT_TYPE, mime)
                .body(data.clone());
        }
        if let Some(meta) = conditional {
            if let Some(etag) = &meta.etag {
                builder = builder.header(header::IF_NONE_MATCH, etag);
            }
            if let Some(lm) = &meta.last_modified {
                builder = builder.header(header::IF_MODIFIED_SINCE, lm);
            }
        }

        let send = tokio::time::timeout(TOTAL_TIMEOUT, builder.send());
        let mut response = match send.await {
            Err(_) => {
                self.log.log(format!(
                    "{method_name} {redacted} attempt={attempt_no} result=error kind=total-timeout ms={}",
                    started.elapsed().as_millis()
                ));
                return Err(FetchFailure::Retryable("total timeout".into()));
            }
            Ok(Err(e)) => {
                let kind = if e.is_connect() {
                    "connect"
                } else if e.is_timeout() {
                    "timeout"
                } else {
                    "request"
                };
                self.log.log(format!(
                    "{method_name} {redacted} attempt={attempt_no} result=error kind={kind} ms={} msg={e}",
                    started.elapsed().as_millis()
                ));
                return Err(FetchFailure::Retryable(e.to_string()));
            }
            Ok(Ok(response)) => response,
        };

        let status = response.status().as_u16();
        let final_url = response.url().to_string();
        let redirected = response.url() != url;
        let content_length = response.content_length();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let encoding = content_type.as_deref().and_then(get_encoding);
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let last_modified = response
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        if status == 304 && conditional.is_some() {
            self.log.log(format!(
                "{method_name} {redacted} attempt={attempt_no} status=304 cache=revalidated ms={} result=ok",
                started.elapsed().as_millis()
            ));
            return Err(FetchFailure::NotModified);
        }
        if status == 429 || (500..600).contains(&status) {
            self.log.log(format!(
                "{method_name} {redacted} attempt={attempt_no} status={status} ms={} result=error kind=http-retryable",
                started.elapsed().as_millis()
            ));
            return Err(FetchFailure::Retryable(format!("HTTP {status}")));
        }
        if !response.status().is_success() {
            self.log.log(format!(
                "{method_name} {redacted} attempt={attempt_no} status={status} ms={} result=error kind=http",
                started.elapsed().as_millis()
            ));
            return Err(FetchFailure::Fatal(FetchErr::HttpNotOk {
                url: final_url,
                msg: format!("Got {}", response.status()),
                status,
                redirected,
                content_length: content_length.unwrap_or_default(),
            }));
        }

        // Large known-length bodies stream; everything else is
        // buffered and verified so truncation can retry transparently.
        if let Some(cl) = content_length {
            if cl > BUFFER_LIMIT {
                self.log.log(format!(
                    "{method_name} {redacted} attempt={attempt_no} status={status} cl={cl} cache=stream ms={} result=ok",
                    started.elapsed().as_millis()
                ));
                return Ok(Downloaded {
                    final_url,
                    status,
                    redirected,
                    encoding,
                    etag,
                    last_modified,
                    content_type,
                    body: DownloadedBody::Streaming(response),
                });
            }
        }

        let mut bytes: Vec<u8> = Vec::with_capacity(content_length.unwrap_or(0) as usize);
        loop {
            if started.elapsed() > TOTAL_TIMEOUT {
                self.log.log(format!(
                    "{method_name} {redacted} attempt={attempt_no} status={status} bytes={} ms={} result=error kind=total-timeout",
                    bytes.len(),
                    started.elapsed().as_millis()
                ));
                return Err(FetchFailure::Retryable("total timeout".into()));
            }
            match tokio::time::timeout(READ_IDLE_TIMEOUT, response.chunk()).await {
                Err(_) => {
                    self.log.log(format!(
                        "{method_name} {redacted} attempt={attempt_no} status={status} cl={} bytes={} ms={} result=error kind=read-idle-timeout",
                        content_length.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
                        bytes.len(),
                        started.elapsed().as_millis()
                    ));
                    return Err(FetchFailure::Retryable("read idle timeout".into()));
                }
                Ok(Err(e)) => {
                    self.log.log(format!(
                        "{method_name} {redacted} attempt={attempt_no} status={status} bytes={} ms={} result=error kind=body msg={e}",
                        bytes.len(),
                        started.elapsed().as_millis()
                    ));
                    return Err(FetchFailure::Retryable(e.to_string()));
                }
                Ok(Ok(Some(chunk))) => {
                    bytes.extend_from_slice(&chunk);
                    if bytes.len() > HARD_CAP {
                        return Err(FetchFailure::Fatal(FetchErr::Message {
                            url: final_url,
                            msg: format!("response body exceeds {} bytes", HARD_CAP),
                        }));
                    }
                }
                Ok(Ok(None)) => break,
            }
        }

        if let Some(cl) = content_length {
            if bytes.len() as u64 != cl {
                self.log.log(format!(
                    "{method_name} {redacted} attempt={attempt_no} status={status} cl={cl} bytes={} ms={} result=error kind=truncated",
                    bytes.len(),
                    started.elapsed().as_millis()
                ));
                return Err(FetchFailure::Retryable(format!(
                    "truncated body: {} of {} bytes",
                    bytes.len(),
                    cl
                )));
            }
        }

        // v9 (reverts v8): a 0-byte 200 on a GET is a broken
        // official-site file (ChatModule.swf), but the game
        // tolerates an empty success and hangs the whole load
        // chain on a loader error. Deliver it as success exactly
        // like v7; store_and_respond keeps it out of the cache.
        if method == NavigationMethod::Get && bytes.is_empty() {
            self.log.log(format!(
                "{method_name} {redacted} attempt={attempt_no} status={status} bytes=0 ms={} result=ok note=empty-body",
                started.elapsed().as_millis()
            ));
            return Ok(Downloaded {
                final_url,
                status,
                redirected,
                encoding,
                etag,
                last_modified,
                content_type,
                body: DownloadedBody::Buffered(bytes),
            });
        }

        self.log.log(format!(
            "{method_name} {redacted} attempt={attempt_no} status={status} cl={} bytes={} ms={} result=ok",
            content_length
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into()),
            bytes.len(),
            started.elapsed().as_millis()
        ));
        Ok(Downloaded {
            final_url,
            status,
            redirected,
            encoding,
            etag,
            last_modified,
            content_type,
            body: DownloadedBody::Buffered(bytes),
        })
    }

    /// Download with bounded retries (GET only; POST is single-shot).
    async fn download(
        &self,
        url: &Url,
        method: NavigationMethod,
        headers: &IndexMap<String, String>,
        body: &Option<(Vec<u8>, String)>,
        conditional: Option<&CacheMeta>,
    ) -> Result<Downloaded, FetchFailure> {
        let max_attempts = match method {
            NavigationMethod::Get => MAX_ATTEMPTS,
            NavigationMethod::Post => 1,
        };
        let mut last_err = String::new();
        for attempt_no in 1..=max_attempts {
            match self
                .attempt(url, method, headers, body, conditional, attempt_no)
                .await
            {
                Ok(downloaded) => return Ok(downloaded),
                Err(FetchFailure::Retryable(msg)) => {
                    last_err = msg;
                    if attempt_no < max_attempts {
                        let jitter_ms = (now_secs() % 400) as u64;
                        let backoff =
                            Duration::from_millis(800 * (1u64 << (attempt_no - 1)) + jitter_ms);
                        tokio::time::sleep(backoff).await;
                    }
                }
                Err(other) => return Err(other),
            }
        }
        Err(FetchFailure::Fatal(FetchErr::Message {
            url: url.to_string(),
            msg: format!("fetch failed after {max_attempts} attempts: {last_err}"),
        }))
    }

    async fn fetch_http(
        &self,
        url: Url,
        method: NavigationMethod,
        headers: IndexMap<String, String>,
        body: Option<(Vec<u8>, String)>,
    ) -> Result<FetchOutcome, FetchErr> {
        let cacheable = method == NavigationMethod::Get && is_cacheable(&url);
        if !cacheable {
            let downloaded = self
                .download(&url, method, &headers, &body, None)
                .await
                .map_err(|f| match f {
                    FetchFailure::Fatal(e) => e,
                    FetchFailure::Retryable(msg) => FetchErr::Message {
                        url: url.to_string(),
                        msg,
                    },
                    FetchFailure::NotModified => FetchErr::Message {
                        url: url.to_string(),
                        msg: "unexpected 304".into(),
                    },
                })?;
            return Ok(self.into_response(downloaded));
        }

        // v10 network-direct: never serve from the disk cache.
        // Paced cache-hit delivery (v8/v9) still hung the load
        // chain on the poster screen, while network delivery
        // entered the city (v6 first run), so cacheable GETs go
        // straight to the official site like a cold cache. The
        // response is still stored (see store_and_respond) and
        // the existing on-device cache is left untouched. The
        // per-key lock stays: it serialises concurrent requests
        // for the same URL (each then downloads its own copy and
        // gets its own progress+complete sequence) and keeps
        // same-key cache writes from racing.
        let key = HttpCache::key_for(&url);
        let lock = self.cache.lock_for(&key);
        let _guard = lock.lock().await;

        self.log
            .log(format!("GET {} cache=network-direct", redact(&url)));
        let downloaded = self
            .download(&url, method, &headers, &body, None)
            .await
            .map_err(|f| match f {
                FetchFailure::Fatal(e) => e,
                FetchFailure::Retryable(msg) => FetchErr::Message {
                    url: url.to_string(),
                    msg,
                },
                FetchFailure::NotModified => FetchErr::Message {
                    url: url.to_string(),
                    msg: "unexpected 304".into(),
                },
            })?;
        Ok(self.store_and_respond(&key, &url, downloaded))
    }

    /// v8: serve a cache hit with network-like timing. The short
    /// delay before resolving (plus paced chunk delivery in
    /// `BufferedResponse`) replicates the latency the game's
    /// loader was written against; instant delivery lost
    /// completion events and hung the post-login load chain.
    /// The per-key lock is still held here, so a duplicate
    /// concurrent request waits and then gets its own hit and its
    /// own progress+complete sequence -- downloads merge,
    /// delivery never does.
    #[allow(dead_code)] // v10: cache reads disabled, kept for re-enable
    async fn serve_cached(&self, url: &Url, meta: &CacheMeta, bytes: Vec<u8>) -> FetchOutcome {
        tokio::time::sleep(CACHE_HIT_DELAY).await;
        FetchOutcome::Buffered(BufferedResponse::new(
            url.to_string(),
            bytes,
            meta.content_type.as_deref().and_then(get_encoding),
            200,
            false,
            true,
        ))
    }

    fn store_and_respond(
        &self,
        key: &str,
        request_url: &Url,
        downloaded: Downloaded,
    ) -> FetchOutcome {
        self.used.record(request_url);
        if let DownloadedBody::Buffered(bytes) = &downloaded.body {
            // v9: an empty body is delivered as success (the game
            // tolerates it; an error hangs the load chain) but
            // never cached, so it cannot occupy the slot.
            if bytes.is_empty() {
                self.log.log(format!(
                    "GET {} cache=not-stored reason=empty-body bytes=0",
                    redact(request_url)
                ));
                return self.into_response(downloaded);
            }
            // v8: never cache a `.swf` body without SWF magic
            // (broken/placeholder files on the official site);
            // it is still delivered to the game as-is. v9: the
            // version manifest is exempt (not a real SWF).
            if is_swf_path(request_url)
                && !is_version_manifest(request_url)
                && !has_swf_magic(bytes)
            {
                self.log.log(format!(
                    "GET {} cache=not-stored reason=bad-swf-magic bytes={}",
                    redact(request_url),
                    bytes.len()
                ));
                return self.into_response(downloaded);
            }
            let now = now_secs();
            let meta = CacheMeta {
                url: redact(request_url),
                etag: downloaded.etag.clone(),
                last_modified: downloaded.last_modified.clone(),
                content_type: downloaded.content_type.clone(),
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
                fetched_at: now,
                accessed_at: now,
            };
            self.cache.store(key, &meta, bytes);
            self.log.log(format!(
                "GET {} cache=stored bytes={}",
                redact(request_url),
                bytes.len()
            ));
        }
        self.into_response(downloaded)
    }

    fn into_response(&self, downloaded: Downloaded) -> FetchOutcome {
        match downloaded.body {
            DownloadedBody::Buffered(bytes) => {
                // v9: pace an empty body like a cache hit so its
                // resolve+complete keeps network-like timing.
                // v12: also pace large network-direct SWFs (see
                // LARGE_SWF_PACE_BYTES; fight.swf battle hang).
                let paced = bytes.is_empty()
                    || (bytes.len() > LARGE_SWF_PACE_BYTES
                        && downloaded
                            .final_url
                            .split(['?', '#'])
                            .next()
                            .is_some_and(|p| p.to_ascii_lowercase().ends_with(".swf")));
                if paced && !bytes.is_empty() {
                    self.log.log(format!(
                        "DELIVER paced-large-swf bytes={}",
                        bytes.len()
                    ));
                }
                FetchOutcome::Buffered(BufferedResponse::new(
                    downloaded.final_url,
                    bytes,
                    downloaded.encoding,
                    downloaded.status,
                    downloaded.redirected,
                    paced,
                ))
            }
            DownloadedBody::Streaming(response) => FetchOutcome::Streaming(StreamingResponse {
                url: downloaded.final_url,
                response: Arc::new(Mutex::new(Some(response))),
                encoding: downloaded.encoding,
                status: downloaded.status,
                redirected: downloaded.redirected,
                log: self.log.clone(),
            }),
        }
    }
}

/// Concrete response carried across the tokio task boundary
/// (`Box<dyn SuccessResponse>` is not `Send`); boxed by the caller.
enum FetchOutcome {
    Buffered(BufferedResponse),
    Streaming(StreamingResponse),
}

impl FetchOutcome {
    fn into_boxed(self) -> Box<dyn SuccessResponse> {
        match self {
            FetchOutcome::Buffered(r) => Box::new(r),
            FetchOutcome::Streaming(r) => Box::new(r),
        }
    }
}

struct BufferedResponse {
    url: String,
    bytes: Vec<u8>,
    pos: usize,
    encoding: Option<&'static Encoding>,
    status: u16,
    redirected: bool,
    /// v8: cache hits deliver at a paced, network-like rhythm
    /// (see module docs); network/file delivery is unpaced.
    paced: bool,
}

impl BufferedResponse {
    fn new(
        url: String,
        bytes: Vec<u8>,
        encoding: Option<&'static Encoding>,
        status: u16,
        redirected: bool,
        paced: bool,
    ) -> Self {
        Self {
            url,
            bytes,
            pos: 0,
            encoding,
            status,
            redirected,
            paced,
        }
    }
}

impl SuccessResponse for BufferedResponse {
    fn url(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.url)
    }

    fn set_url(&mut self, url: String) {
        self.url = url;
    }

    fn body(mut self: Box<Self>) -> OwnedFuture<Vec<u8>, Error> {
        let bytes = self.bytes.split_off(self.pos);
        let paced = self.paced;
        Box::pin(async move {
            if paced {
                tokio::time::sleep(CACHE_CHUNK_DELAY).await;
            }
            Ok(bytes)
        })
    }

    fn text_encoding(&self) -> Option<&'static Encoding> {
        self.encoding
    }

    fn status(&self) -> u16 {
        self.status
    }

    fn redirected(&self) -> bool {
        self.redirected
    }

    fn next_chunk(&mut self) -> OwnedFuture<Option<Vec<u8>>, Error> {
        const CHUNK: usize = 256 * 1024;
        if self.pos >= self.bytes.len() {
            return Box::pin(async move { Ok(None) });
        }
        let chunk_size = if self.paced { CACHE_CHUNK } else { CHUNK };
        let end = (self.pos + chunk_size).min(self.bytes.len());
        let chunk = self.bytes[self.pos..end].to_vec();
        self.pos = end;
        let paced = self.paced;
        Box::pin(async move {
            if paced {
                // Progress events at a network-like rhythm; the
                // final chunk is followed by the loader's own
                // complete handling a frame or more later, as on
                // a real connection.
                tokio::time::sleep(CACHE_CHUNK_DELAY).await;
            }
            Ok(Some(chunk))
        })
    }

    fn expected_length(&self) -> Result<Option<u64>, Error> {
        Ok(Some(self.bytes.len() as u64))
    }
}

struct StreamingResponse {
    url: String,
    response: Arc<Mutex<Option<reqwest::Response>>>,
    encoding: Option<&'static Encoding>,
    status: u16,
    redirected: bool,
    log: Arc<FetchLog>,
}

impl SuccessResponse for StreamingResponse {
    fn url(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.url)
    }

    fn set_url(&mut self, url: String) {
        self.url = url;
    }

    fn body(self: Box<Self>) -> OwnedFuture<Vec<u8>, Error> {
        let response = self.response.clone();
        Box::pin(async move {
            let mut response = {
                let mut guard = response.lock().unwrap();
                guard
                    .take()
                    .ok_or_else(|| Error::FetchError("body already consumed".into()))?
            };
            let mut bytes = Vec::new();
            loop {
                match tokio::time::timeout(READ_IDLE_TIMEOUT, response.chunk()).await {
                    Ok(Ok(Some(chunk))) => bytes.extend_from_slice(&chunk),
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => return Err(Error::FetchError(e.to_string())),
                    Err(_) => return Err(Error::FetchError("read idle timeout".into())),
                }
            }
            Ok(bytes)
        })
    }

    fn text_encoding(&self) -> Option<&'static Encoding> {
        self.encoding
    }

    fn status(&self) -> u16 {
        self.status
    }

    fn redirected(&self) -> bool {
        self.redirected
    }

    fn next_chunk(&mut self) -> OwnedFuture<Option<Vec<u8>>, Error> {
        let response = self.response.clone();
        let log = self.log.clone();
        let url = self.url.clone();
        Box::pin(async move {
            // Take the response out of the mutex so the lock is never
            // held across an await; put it back if more may follow.
            let mut resp = {
                let mut guard = response.lock().unwrap();
                guard.take()
            };
            let Some(r) = resp.as_mut() else {
                return Ok(None);
            };
            match tokio::time::timeout(READ_IDLE_TIMEOUT, r.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    let bytes = chunk.to_vec();
                    *response.lock().unwrap() = resp;
                    Ok(Some(bytes))
                }
                Ok(Ok(None)) => Ok(None),
                Ok(Err(e)) => {
                    log.log(format!(
                        "GET {url} cache=stream result=error kind=body msg={e}"
                    ));
                    Err(Error::FetchError(e.to_string()))
                }
                Err(_) => {
                    log.log(format!(
                        "GET {url} cache=stream result=error kind=read-idle-timeout"
                    ));
                    Err(Error::FetchError("read idle timeout".into()))
                }
            }
        })
    }

    fn expected_length(&self) -> Result<Option<u64>, Error> {
        let guard = self.response.lock().unwrap();
        Ok(guard.as_ref().and_then(|r| r.content_length()))
    }
}

/// Navigator backend with persistent HTTP cache, timeouts, retries
/// and fetch logging. See the module documentation.
pub struct CachingNavigatorBackend<F: FutureSpawner<Error>, I: NavigatorInterface> {
    future_spawner: F,
    base_url: Url,
    fetch: Option<Arc<FetchContext>>,
    socket_mode: SocketMode,
    content: Rc<PlayingContent>,
    interface: I,
}

impl<F: FutureSpawner<Error>, I: NavigatorInterface> CachingNavigatorBackend<F, I> {
    pub fn new(
        mut base_url: Url,
        referer: Option<Url>,
        future_spawner: F,
        socket_mode: SocketMode,
        content: Rc<PlayingContent>,
        interface: I,
        cache_dir: PathBuf,
        fetch_log_path: PathBuf,
        used_resources_path: PathBuf,
    ) -> Self {
        let log = Arc::new(FetchLog::new(fetch_log_path));
        let mut builder = reqwest::ClientBuilder::new()
            .cookie_store(true)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_IDLE_TIMEOUT)
            .user_agent(concat!(
                "Ruffle/",
                env!("CARGO_PKG_VERSION"),
                " (https://ruffle.rs)"
            ));
        if let Some(referer) = referer {
            let mut headers = header::HeaderMap::new();
            if let Ok(value) = referer.to_string().parse() {
                headers.insert(header::REFERER, value);
                builder = builder.default_headers(headers);
            }
        }
        let fetch = match builder.build() {
            Ok(client) => Some(Arc::new(FetchContext {
                client: Arc::new(client),
                cache: Arc::new(HttpCache::new(cache_dir)),
                log: log.clone(),
                used: Arc::new(UsedResources::new(used_resources_path)),
            })),
            Err(e) => {
                log.log(format!("http client build failed: {e}"));
                None
            }
        };

        // Force replace the last segment with empty (upstream parity).
        if let Ok(mut segments) = base_url.path_segments_mut() {
            segments.pop().pop_if_empty().push("");
        }

        Self {
            future_spawner,
            base_url,
            fetch,
            socket_mode,
            content,
            interface,
        }
    }
}

impl<F: FutureSpawner<Error> + 'static, I: NavigatorInterface> NavigatorBackend
    for CachingNavigatorBackend<F, I>
{
    fn navigate_to_url(
        &self,
        url: &str,
        _target: &str,
        vars_method: Option<(NavigationMethod, IndexMap<String, String>)>,
    ) {
        let mut parsed_url = match self.resolve_url(url) {
            Ok(parsed_url) => parsed_url,
            Err(e) => {
                log::error!("Could not parse URL because of {e}, the corrupt URL was: {url}");
                return;
            }
        };
        let modified_url = match vars_method {
            Some((_, query_pairs)) if !query_pairs.is_empty() => {
                {
                    let mut modifier = parsed_url.query_pairs_mut();
                    for (k, v) in query_pairs.iter() {
                        modifier.append_pair(k, v);
                    }
                }
                parsed_url
            }
            _ => parsed_url,
        };
        if modified_url.scheme() == "javascript" {
            log::warn!("SWF tried to run a script, but javascript calls are not allowed");
            return;
        }
        self.interface.navigate_to_website(modified_url);
    }

    fn fetch(&self, request: Request) -> OwnedFuture<Box<dyn SuccessResponse>, ErrorResponse> {
        let mut processed_url = match self.resolve_url(request.url()) {
            Ok(url) => url,
            Err(e) => {
                return async_return(Err(create_fetch_error(request.url(), e)));
            }
        };

        match processed_url.scheme() {
            "file" => {
                let content = self.content.clone();
                let interface = self.interface.clone();
                Box::pin(async move {
                    let response_url = processed_url.clone();
                    processed_url.set_query(None);
                    let contents = content.get_local_file(&processed_url, interface).await;
                    let response: Box<dyn SuccessResponse> = match contents {
                        Ok(bytes) => Box::new(BufferedResponse::new(
                            response_url.to_string(),
                            bytes,
                            None,
                            0,
                            false,
                            false,
                        )),
                        Err(e) => {
                            return Err(ErrorResponse {
                                url: response_url.to_string(),
                                error: Error::FetchError(e.to_string()),
                            });
                        }
                    };
                    Ok(response)
                })
            }
            "http" | "https" => {
                let fetch = self.fetch.clone();
                let method = request.method();
                let headers = request.headers().clone();
                let body = request.body().clone();
                Box::pin(async move {
                    let Some(fetch) = fetch else {
                        return Err(ErrorResponse {
                            url: processed_url.to_string(),
                            error: Error::FetchError("Network unavailable".to_string()),
                        });
                    };
                    // reqwest and the cache file IO run on the tokio
                    // runtime; the fetch future itself is polled on
                    // the player event loop (upstream spawn_tokio
                    // pattern).
                    let (sender, receiver) = tokio::sync::oneshot::channel();
                    tokio::spawn(async move {
                        let result = fetch.fetch_http(processed_url, method, headers, body).await;
                        let _ = sender.send(result);
                    });
                    match receiver.await {
                        Ok(result) => result
                            .map(|outcome| outcome.into_boxed())
                            .map_err(|e| e.into_error_response()),
                        Err(_) => Err(ErrorResponse {
                            url: String::new(),
                            error: Error::FetchError("fetch task dropped".into()),
                        }),
                    }
                })
            }
            _ => async_return(Err(ErrorResponse {
                url: processed_url.to_string(),
                error: Error::FetchError(format!(
                    "unsupported URL scheme: {}",
                    processed_url.scheme()
                )),
            })),
        }
    }

    fn resolve_url(&self, url: &str) -> Result<Url, ParseError> {
        match self.base_url.join(url) {
            Ok(url) => Ok(self.pre_process_url(url)),
            Err(error) => Err(error),
        }
    }

    fn spawn_future(&mut self, future: OwnedFuture<(), Error>) {
        self.future_spawner.spawn(future);
    }

    fn pre_process_url(&self, url: Url) -> Url {
        // Jinglingpai: never upgrade http to https. jl.61.com is an
        // http-only game host; the upstream upgrade rewrote every
        // resource fetch to https://jl.61.com/... and the whole load
        // chain failed silently (v1 white screen / v2 black screen).
        url
    }

    fn connect_socket(
        &mut self,
        host: String,
        port: u16,
        timeout: Duration,
        handle: SocketHandle,
        receiver: Receiver<Vec<u8>>,
        sender: Sender<SocketAction>,
    ) {
        async fn send_action(sender: &Sender<SocketAction>, action: SocketAction) -> bool {
            sender.send(action).await.is_ok()
        }

        let socket_mode = self.socket_mode;
        let interface = self.interface.clone();
        // Jinglingpai v11: socket lifecycle goes to fetch.log so a
        // battle-server connect failure is visible on the phone
        // (main server :12000 works, battle :30000 reportedly hangs).
        let sock_log = self.fetch.as_ref().map(|f| f.log.clone());
        // v12: shared so read/write/heartbeat tasks can all log.
        let slog: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            if let Some(log) = &sock_log {
                log.log(line);
            }
        });
        slog(format!("SOCKET connect {host}:{port} timeout={timeout:?}"));

        let future = Box::pin(async move {
            match socket_mode {
                SocketMode::Allow => {}
                SocketMode::Deny => {
                    let action = SocketAction::Connect(handle, ConnectionState::Failed);
                    let _ = send_action(&sender, action).await;
                    log::warn!("SWF tried to open a socket, but sockets are not allowed");
                    return;
                }
                SocketMode::Ask => {
                    if !interface.confirm_socket(&host, port).await {
                        let action = SocketAction::Connect(handle, ConnectionState::Failed);
                        let _ = send_action(&sender, action).await;
                        return;
                    }
                }
            }

            let mut stream = match tokio::time::timeout(
                timeout,
                TcpStream::connect((host.as_str(), port)),
            )
            .await
            {
                Err(_) => {
                    slog(format!("SOCKET timeout {host}:{port}"));
                    log::warn!("Connection to {host}:{port} timed out");
                    let action = SocketAction::Connect(handle, ConnectionState::TimedOut);
                    let _ = send_action(&sender, action).await;
                    return;
                }
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    slog(format!(
                        "SOCKET connected {host}:{port} local={:?}",
                        stream.local_addr().ok()
                    ));
                    let action = SocketAction::Connect(handle, ConnectionState::Connected);
                    if !send_action(&sender, action).await {
                        return;
                    }
                    stream
                }
                Ok(Err(err)) => {
                    slog(format!("SOCKET failed {host}:{port} error={err}"));
                    log::warn!("Failed to connect to {host}:{port}, error: {err}");
                    let action = SocketAction::Connect(handle, ConnectionState::Failed);
                    let _ = send_action(&sender, action).await;
                    return;
                }
            };

            let sender2 = sender.clone();
            let (mut read, mut write) = stream.split();
            let rx_total = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let tx_total = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let rx_count = rx_total.clone();
            let tx_count = tx_total.clone();
            // v12: per-recv/send lines + 5s heartbeat (byte counts
            // only, never payload), to tell whether a battle
            // request was sent / a server push arrived.
            let addr = format!("{host}:{port}");
            let slog_rx = slog.clone();
            let addr_rx = addr.clone();
            let slog_tx = slog.clone();
            let addr_tx = addr.clone();
            let slog_hb = slog.clone();
            let rx_hb = rx_total.clone();
            let tx_hb = tx_total.clone();

            let read = async move {
                loop {
                    let mut buffer = [0; 4096];
                    match read.read(&mut buffer).await {
                        Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                        Err(_) | Ok(0) => {
                            let _ = send_action(&sender, SocketAction::Close(handle)).await;
                            break;
                        }
                        Ok(read) => {
                            let total = rx_count
                                .fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed)
                                + read as u64;
                            slog_rx(format!(
                                "SOCKET rx {addr_rx} bytes={read} total={total}"
                            ));
                            let buffer = buffer[..read].to_vec();
                            if !send_action(&sender, SocketAction::Data(handle, buffer)).await {
                                return;
                            }
                        }
                    }
                }
            };

            let write = async move {
                let mut pending_write = vec![];
                loop {
                    let close_connection = loop {
                        match receiver.try_recv() {
                            Ok(val) => pending_write.extend(val),
                            Err(TryRecvError::Empty) => break false,
                            Err(TryRecvError::Closed) => break true,
                        }
                    };
                    if !pending_write.is_empty() {
                        match write.write(&pending_write).await {
                            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                            Err(_) => {
                                let _ = send_action(&sender2, SocketAction::Close(handle)).await;
                                return;
                            }
                            Ok(written) => {
                                let total = tx_count
                                    .fetch_add(written as u64, std::sync::atomic::Ordering::Relaxed)
                                    + written as u64;
                                slog_tx(format!(
                                    "SOCKET tx {addr_tx} bytes={written} total={total}"
                                ));
                                let _ = pending_write.drain(..written);
                            }
                        }
                    } else if close_connection {
                        return;
                    } else {
                        match receiver.recv().await {
                            Ok(val) => pending_write.extend(val),
                            Err(_) => {}
                        }
                    }
                }
            };

            // v12 heartbeat: one line every 5s with rx/tx deltas,
            // including all-zero lines -- silence is the evidence.
            let heartbeat = async move {
                let mut last_rx = 0u64;
                let mut last_tx = 0u64;
                loop {
                    tokio::time::sleep(SOCKET_HEARTBEAT).await;
                    let rx = rx_hb.load(std::sync::atomic::Ordering::Relaxed);
                    let tx = tx_hb.load(std::sync::atomic::Ordering::Relaxed);
                    slog_hb(format!(
                        "SOCKET heartbeat {addr} rx_delta={} tx_delta={} rx={rx} tx={tx}",
                        rx - last_rx,
                        tx - last_tx
                    ));
                    last_rx = rx;
                    last_tx = tx;
                }
            };

            tokio::select! {
                _ = read => {},
                _ = write => {},
                _ = heartbeat => {},
            }
            slog(format!(
                "SOCKET closed {host}:{port} rx={} tx={}",
                rx_total.load(std::sync::atomic::Ordering::Relaxed),
                tx_total.load(std::sync::atomic::Ordering::Relaxed)
            ));

            if let Err(e) = stream.shutdown().await {
                log::warn!("Failed to shutdown write half of TcpStream: {e}");
            }
        });

        tokio::spawn(future);
    }
}
