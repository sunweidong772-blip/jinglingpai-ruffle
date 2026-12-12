package rs.ruffle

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
import rs.ruffle.ui.theme.RuffleTheme

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)

        // Jinglingpai shell: open the game directly on a fresh launch.
        // The selection UI below remains available as a fallback when
        // returning from the player.
        if (savedInstanceState == null) {
            // The game's play page injects sign/sid flashvars that the
            // official loader needs; fetch and parse them first (on a
            // background thread so startup is never blocked for long),
            // then launch with them appended to the movie URL.
            Thread {
                val gameUrl = fetchGameUrl()
                runOnUiThread { openSwf(Uri.parse(gameUrl)) }
            }.start()
        }

        setContent {
            RuffleTheme {
                RuffleNavHost(openSwf = { openSwf(it) })
            }
        }
    }

    /**
     * Fetches the play page and extracts the sign/sid pair the official
     * loader expects as flashvars. Returns the bare movie URL when the
     * page cannot be fetched or no pair can be found — the game may still
     * load, and the failure is visible in the log either way.
     */
    private fun fetchGameUrl(): String {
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
            val params = html?.let { parseSignSid(it) }
            if (params != null) {
                val sign = URLEncoder.encode(params.first, "UTF-8")
                val sid = URLEncoder.encode(params.second, "UTF-8")
                "$GAME_BASE_URL?sign=$sign&sid=$sid"
            } else {
                Log.w(TAG, "No sign/sid found in play page; launching bare movie URL")
                GAME_BASE_URL
            }
        } catch (e: Exception) {
            Log.w(TAG, "Failed to fetch play page for sign/sid; launching bare movie URL", e)
            GAME_BASE_URL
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

    private fun openSwf(uri: Uri) {
        // Always point the player at a trace log in the app-private dir so
        // a failure on-device leaves evidence instead of a silent white
        // screen (previously no traceOutput extra was ever set, and the
        // Rust side therefore had no log file at all).
        val traceFile = File(filesDir, "ruffle/trace.log")
        traceFile.parentFile?.mkdirs()
        val intent = Intent(
            this@MainActivity,
            PlayerActivity::class.java
        ).apply {
            data = uri
            putExtra("traceOutput", traceFile.absolutePath)
        }
        startActivity(intent)
    }

    companion object {
        private const val TAG = "JinglingpaiShell"
        private const val BROWSER_USER_AGENT =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 " +
                "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
        private const val PLAY_PAGE_URL = "http://jl.61.com/play.shtml"
        private const val GAME_BASE_URL = "http://jl.61.com/Client.swf"
    }
}
