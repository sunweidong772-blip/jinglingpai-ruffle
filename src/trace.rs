//! Jinglingpai trace.log backend (v12 diagnostics).
//!
//! Before v12 this only wrote raw AVM trace/warning text, and
//! `ruffle_core` warn/error went to logcat only -- so when the
//! game hung entering battle (v11) trace.log held just the host
//! startup lines and no internal error was captured anywhere the
//! user could send us. Now:
//!   * AVM trace/warning lines are prefixed (`avm_trace:` /
//!     `avm_warning:`) so they are distinguishable from host lines,
//!   * a tee logger forwards every `log` record to logcat as
//!     before and additionally appends warn/error records (any
//!     target, incl. `ruffle_core`) to trace.log.

use log::Log as _;
use ruffle_core::backend::log::LogBackend;
use std::fs::File;
use std::io::{LineWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

type SharedWriter = Arc<Mutex<Option<LineWriter<File>>>>;

fn shared_writer() -> &'static SharedWriter {
    static WRITER: OnceLock<SharedWriter> = OnceLock::new();
    WRITER.get_or_init(|| Arc::new(Mutex::new(None)))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Append one line to trace.log if it has been installed yet.
/// Safe to call from any thread; silently drops before install.
pub fn write_trace_line(line: &str) {
    if let Ok(mut guard) = shared_writer().lock() {
        if let Some(writer) = guard.as_mut() {
            let _ = writeln!(writer, "[{}] {}", now_secs(), line);
        }
    }
}

pub struct FileLogBackend {
    installed: bool,
}

impl FileLogBackend {
    pub fn new(path: Option<&Path>) -> Self {
        // Truncate-on-start like before (one session per file),
        // but keep the handle in the shared writer so the tee
        // logger appends to the same file.
        let installed = match path {
            Some(path) => match File::create(path) {
                Ok(file) => {
                    if let Ok(mut guard) = shared_writer().lock() {
                        *guard = Some(LineWriter::new(file));
                    }
                    true
                }
                Err(_) => false,
            },
            None => false,
        };
        Self { installed }
    }
}

impl LogBackend for FileLogBackend {
    fn avm_trace(&self, message: &str) {
        log::info!("avm_trace: {message}");
        if self.installed {
            write_trace_line(&format!("avm_trace: {message}"));
        }
    }

    fn avm_warning(&self, message: &str) {
        log::info!("avm_warning: {message}");
        if self.installed {
            write_trace_line(&format!("avm_warning: {message}"));
        }
    }
}

/// `log` backend: everything goes to logcat via android_logger
/// exactly as before; warn/error records are additionally teed
/// into trace.log (v12) so AVM/core failures are captured in a
/// file the user can send, not just logcat.
pub struct TeeLogger {
    android: android_logger::AndroidLogger,
}

impl TeeLogger {
    pub fn new(config: android_logger::Config) -> Self {
        Self {
            android: android_logger::AndroidLogger::new(config),
        }
    }
}

impl log::Log for TeeLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn || self.android.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        self.android.log(record);
        if record.level() <= log::Level::Warn {
            write_trace_line(&format!(
                "[{}] {}: {}",
                record.level(),
                record.target(),
                record.args()
            ));
        }
    }

    fn flush(&self) {}
}

/// Install the tee logger once (replacing `android_logger::init_once`).
/// Repeated calls (activity restarts) are ignored, matching
/// `init_once` semantics.
pub fn init_tee_logger(config: android_logger::Config) {
    let logger: &'static TeeLogger = Box::leak(Box::new(TeeLogger::new(config)));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}
