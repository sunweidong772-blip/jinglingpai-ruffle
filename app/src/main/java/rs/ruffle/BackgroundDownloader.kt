package rs.ruffle

import android.content.Context
import android.util.Log
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicInteger
import java.util.zip.ZipInputStream

/**
 * v7 background resource fill-in.
 *
 * The full game resource set (~25,759 files, ~2 GB) cannot be
 * enumerated -- the version manifest carries only path hashes --
 * and most of it is expired event content. What CAN be enumerated
 * is the 676 loadable modules listed in cache_modules.xml inside
 * resource/data.bin. After the player starts (and the host's
 * pre-download has warmed the cache), this downloader quietly
 * fills the persistent HTTP cache with:
 *   1. anything in used-resources.txt that is not cached yet
 *      (what the game actually fetched in earlier sessions), then
 *   2. every module from cache_modules.xml not cached yet.
 * Three workers, Range-resume via .dlpart files, bounded retries
 * with backoff, pausable from the shell menu. Entries are written
 * in exactly the Rust navigator's cache format (key =
 * sha256(scheme://host/path), <key>.bin + <key>.json metadata), so
 * the game reads them as ordinary cache hits. The module list is
 * parsed at runtime from the cached data.bin; no game resource or
 * list ships in the APK.
 */
object BackgroundDownloader {
    private const val TAG = "JinglingpaiShell"
    private const val ORIGIN = "http://jl.61.com"
    private const val DATA_BIN_URL = "$ORIGIN/resource/data.bin"
    private const val WORKERS = 3
    private const val MAX_ATTEMPTS = 3
    private const val START_DELAY_MS = 15_000L
    private const val DATA_BIN_WAIT_MS = 10 * 60_000L

    @Volatile
    var started = false
        private set

    @Volatile
    var finished = false
        private set

    @Volatile
    var paused = false

    @Volatile
    var phase = "等待开始"
        private set

    @Volatile
    var currentFile = ""
        private set

    val total = AtomicInteger(0)
    val done = AtomicInteger(0)
    val failed = AtomicInteger(0)
    /** v8: files the server no longer has (404 etc.) -- skipped,
     *  not failures. Six module names in cache_modules.xml point
     *  at files deleted from the official site years ago. */
    val skippedDead = AtomicInteger(0)
    val skippedCached = AtomicInteger(0)

    private var appContext: Context? = null

    fun shellDir(context: Context): File = ShellLog.dir(context)

    fun cacheDir(context: Context): File =
        File(shellDir(context), "http-cache").apply { mkdirs() }

    /** (file count, total bytes) currently in the HTTP cache. */
    fun cacheStats(context: Context): Pair<Int, Long> {
        val files = cacheDir(context).listFiles() ?: return 0 to 0L
        var count = 0
        var bytes = 0L
        for (file in files) {
            if (file.name.endsWith(".bin")) {
                count++
                bytes += file.length()
            }
        }
        return count to bytes
    }

    @Synchronized
    fun start(context: Context) {
        if (started) return
        started = true
        appContext = context.applicationContext
        Thread({ run() }, "jlp-bg-download").apply {
            isDaemon = true
            priority = Thread.MIN_PRIORITY + 1
            start()
        }
    }

    private fun log(message: String) {
        Log.i(TAG, "bg-download: $message")
        appContext?.let { ShellLog.append(it, "bg-download: $message") }
    }

    private fun run() {
        try {
            // Let the host pre-download and the game's own startup
            // chain have the bandwidth first.
            phase = "等待游戏启动"
            Thread.sleep(START_DELAY_MS)
            val context = appContext ?: return
            val cache = cacheDir(context)

            phase = "读取模块清单"
            val moduleNames = waitForModuleNames(cache)
            log("module list: ${moduleNames.size} names from data.bin")

            val queue = buildQueue(context, cache, moduleNames)
            total.set(queue.size)
            if (queue.isEmpty()) {
                phase = "已全部缓存"
                finished = true
                log("nothing to fill in")
                return
            }
            phase = "后台下载中"
            log("filling ${queue.size} resources (${skippedCached.get()} already cached)")

            val pool = Executors.newFixedThreadPool(WORKERS)
            for (url in queue) {
                pool.execute {
                    if (isCached(cache, url)) {
                        skippedCached.incrementAndGet()
                        done.incrementAndGet()
                        return@execute
                    }
                    currentFile = url.substringAfterLast('/')
                    when (val outcome = downloadWithRetries(cache, url)) {
                        is Outcome.Ok -> done.incrementAndGet()
                        is Outcome.Skipped -> {
                            skippedDead.incrementAndGet()
                            log("skip ${url.substringAfterLast('/')}: ${outcome.reason}")
                        }
                        is Outcome.Failed -> {
                            failed.incrementAndGet()
                            log(
                                "failed ${url.substringAfterLast('/')}: " +
                                    "${outcome.reason} after $MAX_ATTEMPTS attempts"
                            )
                        }
                    }
                }
            }
            pool.shutdown()
            while (!pool.isTerminated) {
                Thread.sleep(1000)
            }
            finished = true
            phase = when {
                failed.get() > 0 -> "完成（${failed.get()} 个失败）"
                skippedDead.get() > 0 -> "已全部缓存（${skippedDead.get()} 个服务器已删除）"
                else -> "已全部缓存"
            }
            log(
                "done: ${done.get()}/${total.get()} ok, " +
                    "${skippedDead.get()} skipped (server-deleted), ${failed.get()} failed"
            )
        } catch (e: Exception) {
            phase = "后台下载出错"
            finished = true
            log("error: ${e.javaClass.simpleName}: ${e.message}")
        }
    }

    /**
     * Used resources first (what the game really fetched before),
     * then every module; already-cached entries are dropped here
     * and re-checked again right before each download.
     */
    private fun buildQueue(
        context: Context,
        cache: File,
        moduleNames: List<String>
    ): List<String> {
        val seen = LinkedHashSet<String>()
        val usedFile = File(shellDir(context), "used-resources.txt")
        if (usedFile.exists()) {
            try {
                usedFile.forEachLine { line ->
                    val url = line.trim()
                    if (url.startsWith("$ORIGIN/")) seen.add(url)
                }
            } catch (ignored: Exception) {
            }
        }
        for (name in moduleNames) {
            seen.add("$ORIGIN/dll/module/$name.swf")
        }
        val queue = ArrayList<String>()
        for (url in seen) {
            if (isCached(cache, url)) {
                skippedCached.incrementAndGet()
            } else {
                queue.add(url)
            }
        }
        return queue
    }

    /**
     * The host pre-download fetches data.bin into the cache; wait
     * for it, then parse cache_modules.xml out of the ZIP. If it
     * never lands (offline first run), fetch it ourselves through
     * the same cache writer.
     */
    private fun waitForModuleNames(cache: File): List<String> {
        val deadline = System.currentTimeMillis() + DATA_BIN_WAIT_MS
        while (System.currentTimeMillis() < deadline) {
            readModuleNames(cache)?.let { return it }
            Thread.sleep(5000)
        }
        if (downloadWithRetries(cache, DATA_BIN_URL) is Outcome.Ok) {
            readModuleNames(cache)?.let { return it }
        }
        return emptyList()
    }

    private fun readModuleNames(cache: File): List<String>? {
        val bin = File(cache, "${keyFor(DATA_BIN_URL)}.bin")
        if (!bin.exists() || bin.length() == 0L) return null
        return try {
            ZipInputStream(FileInputStream(bin)).use { zip ->
                var entry = zip.nextEntry
                while (entry != null) {
                    if (entry.name == "cache_modules.xml") {
                        val xml = zip.readBytes().toString(Charsets.UTF_8)
                        val names = Regex("""<cache\s+name="([^"]+)"""")
                            .findAll(xml)
                            .map { it.groupValues[1] }
                            .distinct()
                            .toList()
                        return names.ifEmpty { null }
                    }
                    entry = zip.nextEntry
                }
                null
            }
        } catch (e: Exception) {
            null
        }
    }

    /** Cache key, byte-identical to the Rust navigator's. */
    private fun keyFor(url: String): String {
        // url is scheme://host/path with no query (callers guarantee).
        return sha256Hex(url.toByteArray(Charsets.UTF_8))
    }

    private fun isCached(cache: File, url: String): Boolean {
        val key = keyFor(url)
        val bin = File(cache, "$key.bin")
        val meta = File(cache, "$key.json")
        if (!bin.exists() || !meta.exists()) return false
        if (bin.length() == 0L) return false
        return try {
            val sizeLine = meta.readLines().firstOrNull { it.startsWith("size=") }
            sizeLine != null && sizeLine.removePrefix("size=").toLong() == bin.length()
        } catch (e: Exception) {
            false
        }
    }

    private sealed class Outcome {
        object Ok : Outcome()
        /** Server no longer has the file; do not count as failure. */
        class Skipped(val reason: String) : Outcome()
        class Failed(val reason: String) : Outcome()
    }

    private fun downloadWithRetries(cache: File, url: String): Outcome {
        var backoffMs = 2_000L
        var lastReason = "unknown"
        for (attempt in 1..MAX_ATTEMPTS) {
            waitWhilePaused()
            when (val result = downloadOnce(cache, url)) {
                is Attempt.Ok -> return Outcome.Ok
                is Attempt.Permanent -> return Outcome.Skipped(result.reason)
                is Attempt.Retry -> {
                    lastReason = result.reason
                    if (attempt < MAX_ATTEMPTS) {
                        Thread.sleep(backoffMs)
                        backoffMs *= 3
                    }
                }
            }
        }
        return Outcome.Failed(lastReason)
    }

    private sealed class Attempt {
        object Ok : Attempt()
        class Retry(val reason: String) : Attempt()
        class Permanent(val reason: String) : Attempt()
    }

    /**
     * One attempt with Range resume: partial bytes live in
     * <key>.dlpart across attempts (and across process restarts),
     * so a dropped connection continues instead of restarting.
     */
    private fun downloadOnce(cache: File, url: String): Attempt {
        val key = keyFor(url)
        val part = File(cache, "$key.dlpart")
        val existing = if (part.exists()) part.length() else 0L
        var connection: HttpURLConnection? = null
        return try {
            connection = (URL(url).openConnection() as HttpURLConnection).apply {
                connectTimeout = 10_000
                readTimeout = 20_000
                instanceFollowRedirects = true
                setRequestProperty(
                    "User-Agent",
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 " +
                        "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
                )
                setRequestProperty("Referer", "$ORIGIN/play.shtml")
                if (existing > 0) setRequestProperty("Range", "bytes=$existing-")
            }
            val status = connection.responseCode
            if (status == 416) {
                // Partial file is already at/past EOF (stale resume
                // point): drop it and retry from scratch.
                part.delete()
                return Attempt.Retry("HTTP 416 stale resume point")
            }
            if (status in 400..499 && status != 408 && status != 429) {
                part.delete()
                return Attempt.Permanent("HTTP $status 服务器已删除")
            }
            if (status != 200 && status != 206) {
                return Attempt.Retry("HTTP $status")
            }

            val append = status == 206 && existing > 0
            val totalLength = when {
                status == 206 -> {
                    val range = connection.getHeaderField("Content-Range")
                    range?.substringAfter('/')?.toLongOrNull()
                        ?: (existing + connection.contentLengthLong)
                }
                connection.contentLengthLong > 0 -> connection.contentLengthLong
                else -> -1L
            }
            if (!append && part.exists()) part.delete()

            connection.inputStream.use { input ->
                FileOutputStream(part, append).use { output ->
                    val buffer = ByteArray(64 * 1024)
                    while (true) {
                        waitWhilePaused()
                        val read = input.read(buffer)
                        if (read < 0) break
                        output.write(buffer, 0, read)
                    }
                }
            }

            if (totalLength > 0 && part.length() != totalLength) {
                // Truncated: keep the partial file, next attempt resumes.
                return Attempt.Retry("truncated ${part.length()}/$totalLength bytes")
            }
            if (part.length() == 0L) {
                // 0-byte 200: broken file on the official site
                // (ChatModule.swf); retrying will not fix it.
                part.delete()
                return Attempt.Permanent("empty body 服务器文件为空")
            }
            if (url.endsWith(".swf") && !hasSwfMagic(part)) {
                part.delete()
                return Attempt.Permanent("bad SWF magic 服务器文件损坏")
            }

            val bin = File(cache, "$key.bin")
            val digest = sha256Hex(part)
            if (!part.renameTo(bin)) {
                // Same-key entry may have been stored by the game
                // meanwhile; leave its metadata untouched.
                part.delete()
                return if (bin.exists()) {
                    Attempt.Ok
                } else {
                    Attempt.Retry("rename into cache failed")
                }
            }
            writeMeta(cache, key, url, connection, bin.length(), digest)
            Attempt.Ok
        } catch (e: Exception) {
            Attempt.Retry("${e.javaClass.simpleName}: ${e.message}")
        } finally {
            connection?.disconnect()
        }
    }

    private fun writeMeta(
        cache: File,
        key: String,
        url: String,
        connection: HttpURLConnection,
        size: Long,
        sha256: String
    ) {
        val now = System.currentTimeMillis() / 1000
        val text = buildString {
            append("url=$url\n")
            connection.getHeaderField("ETag")?.let { append("etag=$it\n") }
            connection.getHeaderField("Last-Modified")?.let {
                append("last_modified=$it\n")
            }
            connection.contentType?.let { append("content_type=$it\n") }
            append("size=$size\n")
            append("sha256=$sha256\n")
            append("fetched_at=$now\n")
            append("accessed_at=$now\n")
        }
        try {
            File(cache, "$key.json").writeText(text)
        } catch (ignored: Exception) {
        }
    }

    /** SWF signature check, mirroring the Rust navigator (v8). */
    private fun hasSwfMagic(file: File): Boolean {
        return try {
            val head = ByteArray(3)
            val read = FileInputStream(file).use { it.read(head) }
            read == 3 && (head.contentEquals("FWS".toByteArray()) ||
                head.contentEquals("CWS".toByteArray()) ||
                head.contentEquals("ZWS".toByteArray()))
        } catch (e: Exception) {
            false
        }
    }

    private fun waitWhilePaused() {
        while (paused) {
            Thread.sleep(500)
        }
    }

    private fun sha256Hex(bytes: ByteArray): String =
        MessageDigest.getInstance("SHA-256").digest(bytes)
            .joinToString("") { "%02x".format(it) }

    private fun sha256Hex(file: File): String {
        val digest = MessageDigest.getInstance("SHA-256")
        FileInputStream(file).use { input ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
                val read = input.read(buffer)
                if (read < 0) break
                digest.update(buffer, 0, read)
            }
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }
}
