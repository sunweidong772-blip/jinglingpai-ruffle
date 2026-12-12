package rs.ruffle

import android.annotation.SuppressLint
import android.app.AlarmManager
import android.app.AlertDialog
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.net.Uri
import android.os.Build
import android.os.Build.VERSION_CODES
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.Menu
import android.view.MenuItem
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.widget.Button
import android.widget.PopupMenu
import android.widget.TextView
import androidx.constraintlayout.widget.ConstraintLayout
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import com.google.androidgamesdk.GameActivity
import java.io.DataInputStream
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import kotlin.system.exitProcess

class PlayerActivity : GameActivity() {
    // Cache for the HTTP(S) SWF fetch below: the Rust side may ask for the
    // bytes more than once, and re-downloading the root movie is wasteful.
    private var httpSwfCache: ByteArray? = null
    private var httpSwfCacheKey: String? = null
    private var hostSwfCache: ByteArray? = null

    @Suppress("unused")
    // Used by Rust
    private val swfBytes: ByteArray?
        get() {
            if (intent.getBooleanExtra("jinglingpaiHost", false)) {
                // Route A: the root movie is the bundled host.swf,
                // served as local bytes so the first frame never
                // depends on the network. The intent data URI is the
                // play-page identity (with sign/sid in its query),
                // not something to fetch.
                return hostSwfBytes()
            }
            val uri = intent.data
            if (uri?.scheme == "content") {
                try {
                    contentResolver.openInputStream(uri).use { inputStream ->
                        if (inputStream == null) {
                            return null
                        }
                        val bytes = ByteArray(inputStream.available())
                        val dataInputStream = DataInputStream(inputStream)
                        dataInputStream.readFully(bytes)
                        return bytes
                    }
                } catch (ignored: IOException) {
                }
            }
            if (uri?.scheme == "http" || uri?.scheme == "https") {
                // Jinglingpai fix: fetch the root movie ourselves instead of
                // letting the Rust-side fetcher fail silently (its completion
                // callback used to swallow every error, producing an endless
                // white screen). On failure we return null, which falls back
                // to the original Rust fetch path.
                return fetchHttpSwf(uri)
            }
            return null
        }

    private fun hostSwfBytes(): ByteArray? {
        hostSwfCache?.let { return it }
        return try {
            val bytes = assets.open("host.swf").use { it.readBytes() }
            Log.i(TAG, "Host SWF from assets: ${bytes.size} bytes")
            ShellLog.append(this, "Host SWF from assets: ${bytes.size} bytes")
            hostSwfCache = bytes
            bytes
        } catch (e: Exception) {
            Log.e(TAG, "Failed to read host.swf from assets", e)
            ShellLog.append(this, "Host SWF read failed: ${e.javaClass.simpleName}: ${e.message}")
            null
        }
    }

    private fun fetchHttpSwf(uri: Uri): ByteArray? {
        val key = uri.toString()
        httpSwfCache?.let { cached ->
            if (httpSwfCacheKey == key) {
                return cached
            }
        }
        return try {
            val connection = (URL(key).openConnection() as HttpURLConnection).apply {
                connectTimeout = 15_000
                readTimeout = 30_000
                instanceFollowRedirects = true
                setRequestProperty("User-Agent", BROWSER_USER_AGENT)
                setRequestProperty("Referer", "http://jl.61.com/play.shtml")
            }
            val status = connection.responseCode
            val bytes = if (status in 200..299) {
                connection.inputStream?.use { it.readBytes() }
            } else {
                null
            }
            Log.i(
                TAG,
                "Root SWF fetch $key -> HTTP $status, ${bytes?.size ?: 0} bytes"
            )
            if (bytes != null) {
                httpSwfCache = bytes
                httpSwfCacheKey = key
                bytes
            } else {
                Log.e(TAG, "Root SWF fetch failed for $key: HTTP $status")
                null
            }
        } catch (e: Exception) {
            Log.e(TAG, "Root SWF fetch failed for $uri", e)
            null
        }
    }

    @Suppress("unused")
    // Used by Rust
    private val swfUri: String?
        get() {
            return intent.dataString
        }

    @Suppress("unused")
    // Used by Rust
    private val traceOutput: String?
        get() {
            return intent.getStringExtra("traceOutput")
        }

    @Suppress("unused")
    // Used by Rust
    private fun navigateToUrl(url: String?) {
        startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
    }

    private var loc = IntArray(2)

    @Suppress("unused")
    // Handle of an EventLoopProxy over in rust-land
    private val eventLoopHandle: Long = 0

    @Suppress("unused")
    // Used by Rust
    private val locInWindow: IntArray
        get() {
            mSurfaceView.getLocationInWindow(loc)
            return loc
        }

    @Suppress("unused")
    // Used by Rust
    private val surfaceWidth: Int
        get() = mSurfaceView.width

    @Suppress("unused")
    // Used by Rust
    private val surfaceHeight: Int
        get() = mSurfaceView.height

    private external fun keydown(keyTag: String)
    private external fun keyup(keyTag: String)
    private external fun requestContextMenu()
    private external fun runContextMenuCallback(index: Int)
    private external fun clearContextMenu()

    @Suppress("unused")
    // Used by Rust
    private fun showContextMenu(items: Array<String>) {
        runOnUiThread {
            val popup = PopupMenu(this, findViewById(R.id.button_cm))
            val menu = popup.menu
            if (Build.VERSION.SDK_INT >= VERSION_CODES.P) {
                menu.setGroupDividerEnabled(true)
            }
            var group = 1
            for (i in items.indices) {
                val elements = items[i].split(" ".toRegex(), limit = 4).toTypedArray()
                val enabled = elements[0].toBoolean()
                val separatorBefore = elements[1].toBoolean()
                val checked = elements[2].toBoolean()
                val caption = elements[3]
                if (separatorBefore) group += 1
                val item = menu.add(group, i, Menu.NONE, caption)
                item.setEnabled(enabled)
                if (checked) {
                    item.setCheckable(true)
                    item.setChecked(true)
                }
            }
            val exitItemId: Int = items.size
            menu.add(group, exitItemId, Menu.NONE, "Exit")
            popup.setOnMenuItemClickListener { item: MenuItem ->
                if (item.itemId == exitItemId) {
                    finish()
                } else {
                    runContextMenuCallback(item.itemId)
                }
                true
            }
            popup.setOnDismissListener { clearContextMenu() }
            popup.show()
        }
    }

    @Suppress("unused")
    // Used by Rust
    private fun getAndroidDataStorageDir(): String {
        // TODO It can also be placed in an external storage path in the future to share archived content
        val storageDirPath = "${filesDir.absolutePath}/ruffle/shared_objects"
        val storageDir = File(storageDirPath)
        if (!storageDir.exists()) {
            storageDir.mkdirs()
        }
        return storageDirPath
    }

    override fun onCreateSurfaceView() {
        val inflater = layoutInflater

        @SuppressLint("InflateParams")
        val layout = inflater.inflate(R.layout.keyboard, null) as ConstraintLayout

        contentViewId = View.generateViewId()
        layout.id = contentViewId
        setContentView(layout)
        mSurfaceView = InputEnabledSurfaceView(this)

        mSurfaceView.contentDescription = "Ruffle Player"

        val placeholder = findViewById<View>(R.id.placeholder)
        val pars = placeholder.layoutParams as ConstraintLayout.LayoutParams
        val parent = placeholder.parent as ViewGroup
        val index = parent.indexOfChild(placeholder)
        parent.removeView(placeholder)
        parent.addView(mSurfaceView, index)
        mSurfaceView.setLayoutParams(pars)
        val keys = gatherAllDescendantsOfType<Button>(
            layout.getViewById(R.id.keyboard),
            Button::class.java
        )
        for (b in keys) {
            b.setOnTouchListener { view: View, motionEvent: MotionEvent ->
                val tag = view.tag as String
                if (motionEvent.action == MotionEvent.ACTION_DOWN) keydown(tag)
                if (motionEvent.action == MotionEvent.ACTION_UP) keyup(tag)
                view.performClick()
                false
            }
        }
        layout.findViewById<View>(R.id.button_kb).setOnClickListener {
            val keyboard = layout.getViewById(R.id.keyboard)
            if (keyboard.visibility == View.VISIBLE) {
                keyboard.visibility = View.GONE
            } else {
                keyboard.visibility = View.VISIBLE
            }
        }
        // v7: the menu button opens the shell menu (native Android
        // popup, so touch always works -- the in-game long-press
        // diagnostic overlay is swallowed by the game). The game's
        // own context menu stays one tap away inside it.
        layout.findViewById<View>(R.id.button_cm)
            .setOnClickListener { showShellMenu(it) }
        layout.requestLayout()
        layout.requestFocus()
        mSurfaceView.holder.addCallback(this)
        ViewCompat.setOnApplyWindowInsetsListener(mSurfaceView, this)
    }

    override fun onDestroy() {
        ShellLog.append(this, "PlayerActivity destroyed (finishing=$isFinishing)")
        super.onDestroy()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        val keyboard = findViewById<View>(R.id.keyboard)
        val isLandscape = newConfig.orientation == Configuration.ORIENTATION_LANDSCAPE
        keyboard.visibility = if (isLandscape) View.GONE else View.VISIBLE
    }

    private fun hideSystemUI() {
        // This will put the game behind any cutouts and waterfalls on devices which have
        // them, so the corresponding insets will be non-zero.
        if (Build.VERSION.SDK_INT >= VERSION_CODES.R) {
            window.attributes.layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
        }
        // From API 30 onwards, this is the recommended way to hide the system UI, rather than
        // using View.setSystemUiVisibility.
        val decorView = window.decorView
        val controller = WindowInsetsControllerCompat(
            window,
            decorView
        )
        controller.hide(WindowInsetsCompat.Type.systemBars())
        controller.hide(WindowInsetsCompat.Type.displayCutout())
        controller.systemBarsBehavior =
            WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        nativeInit { message ->
            Log.e("ruffle", "Handling panic: $message")
            startActivity(
                Intent(this, PanicActivity::class.java).apply {
                    putExtra("message", message)
                }
            )
        }
        // When true, the app will fit inside any system UI windows.
        // When false, we render behind any system UI windows.
        WindowCompat.setDecorFitsSystemWindows(window, false)
        hideSystemUI()
        // You can set IME fields here or in native code using GameActivity_setImeEditorInfoFields.
        // We set the fields in native_engine.cpp.
        // super.setImeEditorInfoFields(InputType.TYPE_CLASS_TEXT,
        //     IME_ACTION_NONE, IME_FLAG_NO_FULLSCREEN );
        requestNoStatusBarFeature()
        supportActionBar?.hide()
        super.onCreate(savedInstanceState)
        // v8: lifecycle markers in shell.log, so a process restart
        // (new MainActivity/PlayerActivity lines) can be told apart
        // from the game dropping back to its login screen inside
        // the same process (no new lines, only fetch bursts).
        ShellLog.append(
            this,
            "PlayerActivity created (host=" +
                "${intent.getBooleanExtra("jinglingpaiHost", false)})"
        )
        // v7: fill the resource cache in the background (used
        // resources first, then all 676 modules from data.bin).
        if (intent.getBooleanExtra("jinglingpaiHost", false)) {
            BackgroundDownloader.start(this)
        }
    }

    private fun showShellMenu(anchor: View) {
        val popup = PopupMenu(this, anchor)
        popup.menu.add(0, MENU_RESOURCES, 0, "资源下载")
        popup.menu.add(0, MENU_RESTART, 1, "重连/重启播放器")
        popup.menu.add(0, MENU_GAME, 2, "游戏菜单")
        popup.menu.add(0, MENU_EXIT, 3, "退出")
        popup.setOnMenuItemClickListener { item ->
            when (item.itemId) {
                MENU_RESOURCES -> showResourceDialog()
                MENU_RESTART -> confirmRestart()
                MENU_GAME -> requestContextMenu()
                MENU_EXIT -> finish()
            }
            true
        }
        popup.show()
    }

    /**
     * Resource cache status: cached file count/size, background
     * fill-in progress, pause/resume. Refreshes once a second
     * while open.
     */
    private fun showResourceDialog() {
        val textView = TextView(this).apply {
            setPadding(48, 32, 48, 16)
            textSize = 15f
        }
        val handler = Handler(Looper.getMainLooper())
        lateinit var refresh: Runnable
        refresh = Runnable {
            textView.text = resourceStatusText()
            handler.postDelayed(refresh, 1000)
        }
        val dialog = AlertDialog.Builder(this)
            .setTitle("资源下载")
            .setView(textView)
            .setPositiveButton(
                if (BackgroundDownloader.paused) "继续下载" else "暂停下载"
            ) { _, _ ->
                BackgroundDownloader.paused = !BackgroundDownloader.paused
                ShellLog.append(
                    this,
                    "bg-download ${if (BackgroundDownloader.paused) "paused" else "resumed"} by user"
                )
            }
            .setNegativeButton("关闭", null)
            .create()
        dialog.setOnDismissListener { handler.removeCallbacks(refresh) }
        dialog.show()
        handler.post(refresh)
    }

    private fun resourceStatusText(): String {
        val (count, bytes) = BackgroundDownloader.cacheStats(this)
        val sb = StringBuilder()
        sb.append("已缓存：$count 个文件，")
        sb.append(String.format("%.1f MB", bytes / 1048576.0))
        sb.append("\n状态：${BackgroundDownloader.phase}")
        if (BackgroundDownloader.paused && !BackgroundDownloader.finished) {
            sb.append("（已暂停）")
        }
        val total = BackgroundDownloader.total.get()
        if (total > 0) {
            sb.append(
                "\n后台补齐：${BackgroundDownloader.done.get()}/$total" +
                    "（失败 ${BackgroundDownloader.failed.get()}，" +
                    "服务器已删除跳过 ${BackgroundDownloader.skippedDead.get()}）"
            )
            val current = BackgroundDownloader.currentFile
            if (current.isNotEmpty() && !BackgroundDownloader.finished) {
                sb.append("\n正在下载：$current")
            }
        }
        sb.append("\n\n首次进入会预下载启动包+主城常用包；其余功能模块在后台自动补齐，缓存保留在手机本地，覆盖更新不清。")
        return sb.toString()
    }

    private fun confirmRestart() {
        AlertDialog.Builder(this)
            .setTitle("重连/重启播放器")
            .setMessage(
                "游戏卡住不动（比如加载条长时间 0%）时用这个：重启播放器重新连接，资源缓存和存档都保留，不用重新下载。"
            )
            .setPositiveButton("重启") { _, _ -> restartPlayer() }
            .setNegativeButton("取消", null)
            .show()
    }

    /**
     * Full process restart back into MainActivity (which relaunches
     * the player with a fresh sign/sid). The cache and SharedObjects
     * live on disk, so nothing is lost; this is the cure for
     * socket-level stalls the fetcher cannot see.
     */
    private fun restartPlayer() {
        ShellLog.append(this, "Restarting player by user request (shell menu)")
        val intent = Intent(this, MainActivity::class.java).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TASK)
        }
        val pending = PendingIntent.getActivity(
            this,
            0,
            intent,
            PendingIntent.FLAG_CANCEL_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        val alarm = getSystemService(Context.ALARM_SERVICE) as AlarmManager
        alarm.set(
            AlarmManager.ELAPSED_REALTIME,
            SystemClock.elapsedRealtime() + 150,
            pending
        )
        finishAffinity()
        exitProcess(0)
    }

    // Used by Rust
    @Suppress("unused")
    val isGooglePlayGames: Boolean
        get() {
            val pm = packageManager
            return pm.hasSystemFeature("com.google.android.play.feature.HPE_EXPERIENCE")
        }

    private fun requestNoStatusBarFeature() {
        // Hiding the status bar this way makes it see through when pulled down
        requestWindowFeature(Window.FEATURE_NO_TITLE)
        WindowInsetsControllerCompat(
            window,
            mSurfaceView
        ).hide(WindowInsetsCompat.Type.statusBars())
    }

    companion object {
        private const val MENU_RESOURCES = 1
        private const val MENU_RESTART = 2
        private const val MENU_GAME = 3
        private const val MENU_EXIT = 4
        private const val TAG = "JinglingpaiShell"
        private const val BROWSER_USER_AGENT =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 " +
                "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"

        init {
            // load the native activity
            System.loadLibrary("ruffle_android")
        }

        @JvmStatic
        private external fun nativeInit(crashCallback: CrashCallback)

        private fun <T> gatherAllDescendantsOfType(v: View, t: Class<*>): List<T> {
            val result: MutableList<T> = ArrayList()
            @Suppress("UNCHECKED_CAST")
            if (t.isInstance(v)) result.add(v as T)
            if (v is ViewGroup) {
                for (i in 0 until v.childCount) {
                    result.addAll(gatherAllDescendantsOfType(v.getChildAt(i), t))
                }
            }
            return result
        }
    }

    fun interface CrashCallback {
        fun onCrash(message: String)
    }
}
