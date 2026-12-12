package rs.ruffle

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import rs.ruffle.ui.theme.RuffleTheme

/**
 * Append-only shell diagnostics log in the app-specific external files
 * dir (Android/data/com.xiaofangkuai.jinglingpai/files/ruffle/shell.log),
 * reachable from a file manager or USB without root — unlike the
 * internal filesDir the v2 trace log used.
 */
object ShellLog {
    fun dir(context: Context): File {
        val base = context.getExternalFilesDir(null) ?: context.filesDir
        return File(base, "ruffle").apply { mkdirs() }
    }

    @Synchronized
    fun append(context: Context, message: String) {
        try {
            val stamp = SimpleDateFormat("yyyy-MM-dd HH:mm:ss", Locale.US).format(Date())
            File(dir(context), "shell.log").appendText("[$stamp] $message\n")
        } catch (ignored: Exception) {
            // Diagnostics must never break startup.
        }
    }
}

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        // v8: see PlayerActivity -- process-restart marker.
        ShellLog.append(
            this,
            "MainActivity created (fresh=${savedInstanceState == null})"
        )
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)

        // Jinglingpai shell (route A): the root movie is the bundled
        // host.swf (local bytes, first frame needs no network), given
        // the identity of the game's play page. The host then loads
        // the real game the way the web page does. The selection UI
        // below remains available as a fallback when returning from
        // the player.
        if (savedInstanceState == null) {
            // The game's play page injects sign/sid flashvars that the
            // official loader needs; fetch and parse them first (on a
            // background thread so startup is never blocked for long),
            // then launch the host with them in its identity URL query,
            // where they surface as the host's loaderInfo.parameters.
            Thread {
                val pageUrl = fetchPlayPageUrl()
                runOnUiThread { openSwf(Uri.parse(pageUrl), host = true) }
            }.start()
        }

        setContent {
            RuffleTheme {
                RuffleNavHost(openSwf = { openSwf(it, host = false) })
            }
        }
    }

    /**
     * Fetches the play page and extracts the sign/sid pair the official
     * loader expects as flashvars. Returns the play page URL with the
     * pair appended as query parameters — this URL becomes the host
     * movie's identity, so relative game resources resolve against
     * jl.61.com exactly as on the web. Returns the bare play page URL
     * when the page cannot be fetched or no pair can be found; the
     * failure is visible in the log either way, and the host overlay
     * shows the missing parameters on screen.
     */
    private fun fetchPlayPageUrl(): String {
        return try {
            val connection = (URL(PLAY_PAGE_URL).openConnection() as HttpURLConnection).apply {
                connectTimeout = 5_000
                readTimeout = 5_000
                instanceFollowRedirects = true
                setRequestProperty("User-Agent", BROWSER_USER_AGENT)
            }
            val status = connection.responseCode
            val html = if (status in 200..299) {
                connection.inputStream?.bufferedReader()?.use { it.readText() }
            } else {
                null
            }
            Log.i(TAG, "Play page fetch -> HTTP $status, ${html?.length ?: 0} chars")
            ShellLog.append(
                this,
                "Play page fetch -> HTTP $status, ${html?.length ?: 0} chars"
            )
            val params = html?.let { parseSignSid(it) }
            if (params != null) {
                val sign = URLEncoder.encode(params.first, "UTF-8")
                val sid = URLEncoder.encode(params.second, "UTF-8")
                ShellLog.append(
                    this,
                    "sign/sid parsed (sign len ${params.first.length}, " +
                        "sid len ${params.second.length})"
                )
                "$PLAY_PAGE_URL?sign=$sign&sid=$sid"
            } else {
                Log.w(TAG, "No sign/sid found in play page; launching host without them")
                ShellLog.append(this, "No sign/sid found in play page")
                PLAY_PAGE_URL
            }
        } catch (e: Exception) {
            Log.w(TAG, "Failed to fetch play page for sign/sid; launching host without them", e)
            ShellLog.append(this, "Play page fetch failed: ${e.javaClass.simpleName}: ${e.message}")
            PLAY_PAGE_URL
        }
    }

    /**
     * Defensive extraction of the sign/sid pair from the play page HTML.
     * Covers the shapes the page has historically used: swfobject
     * addVariable calls, flashvars object literals, `sign=...&sid=...`
     * attribute strings, and a query string on the SWF URL itself.
     */
    private fun parseSignSid(html: String): Pair<String, String>? {
        val sign = extractParam(html, "sign") ?: return null
        val sid = extractParam(html, "sid") ?: return null
        return sign to sid
    }

    private fun extractParam(html: String, name: String): String? {
        val patterns = listOf(
            // swfobject: addVariable("sign", "value")
            Regex("""addVariable\(\s*['"]$name['"]\s*,\s*['"]([^'"]+)['"]"""),
            // object literal: "sign": "value" / sign: 'value'
            Regex("""['"]?$name['"]?\s*:\s*['"]([^'"]+)['"]"""),
            // attribute / query string: sign=value&... (word-boundary guarded
            // so e.g. "design=" does not match)
            Regex("""(?<![A-Za-z0-9_])$name=([^&\s"'<>]+)""")
        )
        for (pattern in patterns) {
            val value = pattern.find(html)?.groupValues?.get(1)?.trim()
            if (!value.isNullOrEmpty()) {
                return value
            }
        }
        return null
    }

    private fun openSwf(uri: Uri, host: Boolean) {
        // Trace log (AS3 trace() output, including the host overlay
        // lines) in the app-specific external dir so it can be pulled
        // off the phone without root.
        val traceFile = File(ShellLog.dir(this), "trace.log")
        ShellLog.append(this, "Launching player (host=$host), identity url: $uri")
        val intent = Intent(
            this@MainActivity,
            PlayerActivity::class.java
        ).apply {
            data = uri
            putExtra("traceOutput", traceFile.absolutePath)
            // Route A: PlayerActivity serves the bundled host.swf bytes
            // as the root movie instead of fetching the identity URL.
            putExtra("jinglingpaiHost", host)
        }
        startActivity(intent)
    }

    companion object {
        private const val TAG = "JinglingpaiShell"
        private const val BROWSER_USER_AGENT =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 " +
                "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
        private const val PLAY_PAGE_URL = "http://jl.61.com/play.shtml"
    }
}
