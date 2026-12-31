package com.paddesk.client

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.util.Log
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.TextureView
import android.graphics.SurfaceTexture
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.compose.setContent
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.lifecycleScope
import com.paddesk.client.ffi.FfiDisplayAck
import com.paddesk.client.ffi.FfiException
import com.paddesk.client.ffi.FfiHudStats
import com.paddesk.client.ffi.PadDeskSession
import java.util.Locale
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

class StreamActivity : ComponentActivity() {
    private var active: ActiveSession? = null
    private var video: StreamView? = null
    private lateinit var mapper: InputMapper
    private lateinit var display: FfiDisplayAck
    private var hud by mutableStateOf(false)
    private var touchpad by mutableStateOf(false)
    private var heldShortcuts by mutableStateOf(emptySet<Int>())
    private var closed by mutableStateOf(false)
    private var serviceRequested = false
    private var resumed by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val entry = ActiveSessionStore.current
        if (entry == null) {
            finish()
            return
        }
        active = entry
        val connection = entry.session
        display = connection.negotiatedDisplay()
        if (display.width.toInt() == 0 || display.height.toInt() == 0) {
            end(true, "主机返回的显示分辨率无效")
            return
        }
        mapper = InputMapper(
            connection,
            display.width.toInt(),
            display.height.toInt(),
            ViewConfiguration.get(this).scaledTouchSlop,
            { hud = !hud },
            { error -> window.decorView.post { streamFailed(error) } },
        )

        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        immersive()
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = returnHome()
        })
        lifecycleScope.launch {
            ActiveSessionStore.state.collect {
                if (!closed && ActiveSessionStore.current !== entry) {
                    stopRendering()
                    finish()
                }
            }
        }
        setContent {
            PadDeskTheme {
                Box(Modifier.fillMaxSize()) {
                    AndroidView(
                        factory = {
                            StreamView(it, connection, display, mapper, ::streamFailed).also { view ->
                                video = view
                                if (resumed) view.resumeVideo()
                            }
                        },
                        modifier = Modifier.fillMaxSize(),
                        onRelease = { it.shutdown() },
                    )
                    if (!closed) {
                        Column(
                            Modifier.align(Alignment.TopEnd)
                                .windowInsetsPadding(WindowInsets.displayCutout)
                                .padding(8.dp),
                            horizontalAlignment = Alignment.End,
                            verticalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            Toolbar()
                            if (hud && resumed) Diagnostics(connection) { ActiveSessionStore.current === entry && !closed }
                        }
                    }
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        if (closed || active == null || active !== ActiveSessionStore.current) return
        immersive()
        resumed = true
        video?.resumeVideo()
        if (serviceRequested) return
        try {
            startForegroundService(Intent(this, PadDeskStreamService::class.java))
            serviceRequested = true
        } catch (error: RuntimeException) {
            Log.w("PadDesk", "Foreground service launch failed", error)
            end(true, "无法启动串流前台服务")
        }
    }

    override fun onPause() {
        if (!closed && ::mapper.isInitialized) mapper.releaseAll()
        heldShortcuts = emptySet()
        resumed = false
        video?.pauseVideo()
        super.onPause()
    }

    override fun onDestroy() {
        stopRendering()
        super.onDestroy()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus && active != null && !closed) immersive()
        if (!hasFocus && ::mapper.isInitialized && !closed) {
            mapper.releaseAll()
            heldShortcuts = emptySet()
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean =
        (!closed && ::mapper.isInitialized && mapper.hardwareKey(event)) || super.dispatchKeyEvent(event)

    private fun immersive() {
        WindowCompat.getInsetsController(window, window.decorView).apply {
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            hide(WindowInsetsCompat.Type.systemBars())
        }
    }

    private fun streamFailed(error: Exception) {
        val message = if (error is FfiException.SessionClosed) "主机连接已断开"
        else error.message?.removePrefix("reason=") ?: "串流已中断"
        end(true, message)
    }

    private fun end(reclaimNow: Boolean, message: String? = null) {
        if (closed) return
        val entry = active ?: return
        stopRendering()
        message?.let { Toast.makeText(this, it, Toast.LENGTH_LONG).show() }
        lifecycleScope.launch {
            try {
                ActiveSessionStore.disconnect(entry, reclaimNow)
            } finally {
                openHome()
            }
        }
    }

    private fun returnHome() {
        stopRendering()
        openHome()
    }

    private fun openHome() {
        if (isDestroyed || isFinishing) return
        startActivity(Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP))
        finish()
    }

    private fun stopRendering() {
        if (closed) return
        closed = true
        resumed = false
        if (::mapper.isInitialized) mapper.releaseAll()
        video?.shutdown()
    }

    @Composable
    private fun Toolbar() {
        var expanded by remember { mutableStateOf(false) }
        androidx.compose.material3.Surface(
            color = MaterialTheme.colorScheme.surface.copy(alpha = 0.9f),
            shape = MaterialTheme.shapes.medium,
        ) {
            Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 4.dp)) {
                TextButton(onClick = ::returnHome) { Text("返回主页") }
                TextButton(onClick = { end(true) }) { Text("断开") }
                TextButton(onClick = { expanded = !expanded }) {
                    Text(if (expanded) "收起" else "工具栏")
                }
                if (expanded) {
                    Shortcut("Esc", KeyEvent.KEYCODE_ESCAPE)
                    Shortcut("Ctrl", KeyEvent.KEYCODE_CTRL_LEFT, hold = true)
                    Shortcut("Alt", KeyEvent.KEYCODE_ALT_LEFT, hold = true)
                    Shortcut("Win", KeyEvent.KEYCODE_META_LEFT, hold = true)
                    Shortcut("Tab", KeyEvent.KEYCODE_TAB)
                    TextButton(onClick = {
                        touchpad = !touchpad
                        mapper.touchpad = touchpad
                    }) { Text(if (touchpad) "触控板" else "触控") }
                    TextButton(onClick = { hud = !hud }) { Text(if (hud) "隐藏 HUD" else "HUD") }
                    TextButton(onClick = { end(false) }) { Text("断开（保留 8 秒）") }
                }
            }
        }
    }

    @Composable
    private fun Shortcut(label: String, key: Int, hold: Boolean = false) {
        val activate: () -> Unit = {
            mapper.shortcut(key, hold)
            if (hold) heldShortcuts = if (key in heldShortcuts) heldShortcuts - key else heldShortcuts + key
        }
        if (key in heldShortcuts) FilledTonalButton(onClick = activate) { Text(label) }
        else TextButton(onClick = activate) { Text(label) }
    }

    companion object {
        internal fun open(activity: Activity) {
            if (ActiveSessionStore.current == null) return
            try {
                activity.startActivity(streamIntent(activity))
            } catch (error: RuntimeException) {
                Log.w("PadDesk", "Stream Activity launch failed", error)
                Toast.makeText(activity, "无法打开串流画面", Toast.LENGTH_LONG).show()
            }
        }

        internal fun streamIntent(context: Context) = Intent(context, StreamActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)
    }
}

@Composable
private fun Diagnostics(session: PadDeskSession, streaming: () -> Boolean) {
    var stats by remember { mutableStateOf<FfiHudStats?>(null) }
    LaunchedEffect(session) {
        while (streaming()) {
            stats = session.hudStats()
            delay(500)
        }
    }
    stats?.let {
        val summary = String.format(
            Locale.ROOT,
            "%.1f FPS   RTT %.1f ms   解码 %.1f ms   %d kbps   丢包 %.1f%%   %s / %s",
            it.rxFpsX10.toInt() / 10.0,
            it.rttUs.toLong() / 1000.0,
            it.decodeAvgUs.toLong() / 1000.0,
            it.bitrateKbps.toLong(),
            it.lossPermille.toInt() / 10.0,
            it.codecLabel,
            it.linkLabel,
        )
        androidx.compose.material3.Surface(
            color = MaterialTheme.colorScheme.surface.copy(alpha = 0.9f),
            shape = MaterialTheme.shapes.medium,
        ) {
            Text(summary, Modifier.padding(10.dp), style = MaterialTheme.typography.bodySmall)
        }
    }
}

private class StreamView(
    context: Context,
    private val session: PadDeskSession,
    private val display: FfiDisplayAck,
    private val input: InputMapper,
    private val onError: (Exception) -> Unit,
) : ViewGroup(context), TextureView.SurfaceTextureListener {
    private val videoWidth = display.width.toInt()
    private val videoHeight = display.height.toInt()
    private val surfaceView = TextureView(context)
    private val cursor = CursorOverlayView(context, session, videoWidth, videoHeight)
    private var decoder: VideoDecoder? = null
    private var viewport = VideoViewport.EMPTY
    private var closed = false
    private var decoding = false

    init {
        setBackgroundColor(Color.BLACK)
        addView(surfaceView)
        addView(cursor)
        surfaceView.surfaceTextureListener = this
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = MeasureSpec.getSize(widthMeasureSpec)
        val height = MeasureSpec.getSize(heightMeasureSpec)
        setMeasuredDimension(width, height)
        viewport = VideoViewport.fit(width, height, videoWidth, videoHeight)
        surfaceView.measure(exact(viewport.width), exact(viewport.height))
        cursor.measure(exact(width), exact(height))
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val rect = viewport
        surfaceView.layout(rect.left, rect.top, rect.left + rect.width, rect.top + rect.height)
        cursor.layout(0, 0, width, height)
        cursor.viewport = rect
        cursor.invalidate()
    }

    override fun onTouchEvent(event: MotionEvent): Boolean = !closed && input.touch(event, viewport)

    override fun onSurfaceTextureAvailable(texture: SurfaceTexture, width: Int, height: Int) {
        if (decoding) startDecoder(texture)
    }

    private fun startDecoder(texture: SurfaceTexture) {
        texture.setDefaultBufferSize(videoWidth, videoHeight)
        val surface = Surface(texture)
        runCatching {
            surface.setFrameRate(display.refreshHz.toFloat(), Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)
        }.onFailure { Log.w("PadDesk", "Surface frame-rate vote failed", it) }
        // A fresh decoder requests an IDR when it starts feeding. The shared worker
        // lets the previous Activity finish its last read before this decoder starts.
        decoder = VideoDecoder(session, display, surface, ActiveSessionStore.videoDispatcher.executor, onError)
        cursor.start()
    }

    override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, width: Int, height: Int) = Unit

    override fun onSurfaceTextureUpdated(texture: SurfaceTexture) = Unit

    override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
        cursor.stop()
        val previous = decoder ?: return true
        decoder = null
        previous.stop()
        // Retain the texture until the codec and its Surface are released off the UI thread.
        previous.afterSurfaceReleased { texture.release() }
        return false
    }

    fun resumeVideo() {
        if (closed || decoding) return
        decoding = true
        if (surfaceView.isAvailable) surfaceView.surfaceTexture?.let(::startDecoder)
    }

    fun pauseVideo() {
        decoding = false
        cursor.stop()
        decoder?.stop()
    }

    fun shutdown() {
        if (closed) return
        closed = true
        pauseVideo()
    }

    private fun exact(size: Int) = View.MeasureSpec.makeMeasureSpec(size, View.MeasureSpec.EXACTLY)
}
