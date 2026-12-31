package com.paddesk.client

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.compose.setContent
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.navigationBarsIgnoringVisibility
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.BasicText
import androidx.compose.foundation.text.TextAutoSize
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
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
    private var expanded by mutableStateOf(false)
    private var hud by mutableStateOf(false)
    private var touchpad by mutableStateOf(false)
    private var heldShortcuts by mutableStateOf(emptySet<Int>())
    private var closed by mutableStateOf(false)
    private var serviceRequested = false
    private var resumed by mutableStateOf(false)

    @OptIn(ExperimentalLayoutApi::class)
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val entry = ActiveSessionStore.current
        if (entry == null) {
            finish()
            return
        }
        active = entry
        val connection = entry.session
        display = connection.currentDisplay()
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
            override fun handleOnBackPressed() {
                if (expanded) expanded = false else returnHome()
            }
        })
        lifecycleScope.launch {
            ActiveSessionStore.state.collect {
                if (!closed && ActiveSessionStore.current !== entry) {
                    stopRendering()
                    finish()
                }
            }
        }
        val preferences = getSharedPreferences("stream_controls", MODE_PRIVATE)
        setContent {
            PadDeskTheme {
                var dock by remember {
                    mutableStateOf(FloatingHandleState.restore(
                        preferences.getString("edge", null),
                        preferences.getFloat("yFraction", 0.5f),
                    ))
                }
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
                        if (hud && resumed) {
                            Diagnostics(
                                connection,
                                Modifier.align(Alignment.BottomCenter)
                                    .windowInsetsPadding(
                                        WindowInsets.navigationBarsIgnoringVisibility.union(WindowInsets.displayCutout),
                                    )
                                    .padding(horizontal = streamHandleTouchSize, vertical = 12.dp),
                            ) { ActiveSessionStore.current === entry && !closed }
                        }
                        StreamControls(
                            dock = dock,
                            expanded = expanded,
                            onDock = { position ->
                                dock = position
                                preferences.edit()
                                    .putString("edge", position.edge.name)
                                    .putFloat("yFraction", position.yFraction)
                                    .apply()
                            },
                            onExpand = { expanded = true },
                            onDismiss = { expanded = false },
                            toolbar = { Toolbar() },
                        )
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
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            ToolbarGroup("连接") {
                MintButton("主页", ::returnHome, quiet = true, compact = true)
                MintButton("断开", { end(true) }, quiet = true, danger = true, compact = true)
                MintButton("保留8s断开", { end(false) }, quiet = true, compact = true)
            }
            ToolbarGroup("模式") {
                ToolbarToggle("触控板", touchpad) { setInputMode(true) }
                ToolbarToggle("直触", !touchpad) { setInputMode(false) }
                ToolbarToggle("HUD", hud) { hud = !hud }
            }
            ToolbarGroup("快捷键") {
                Shortcut("Esc", KeyEvent.KEYCODE_ESCAPE)
                Shortcut("Ctrl", KeyEvent.KEYCODE_CTRL_LEFT, hold = true)
                Shortcut("Alt", KeyEvent.KEYCODE_ALT_LEFT, hold = true)
                Shortcut("Win", KeyEvent.KEYCODE_META_LEFT, hold = true)
                Shortcut("Tab", KeyEvent.KEYCODE_TAB)
            }
        }
    }

    private fun setInputMode(useTouchpad: Boolean) {
        touchpad = useTouchpad
        mapper.touchpad = useTouchpad
    }

    @Composable
    private fun Shortcut(label: String, key: Int, hold: Boolean = false) {
        if (hold) {
            val locked = key in heldShortcuts
            ToolbarToggle(label, locked) {
                mapper.shortcut(key, hold = true)
                heldShortcuts = if (locked) heldShortcuts - key else heldShortcuts + key
            }
        } else {
            MintButton(label, { mapper.shortcut(key, hold = false) }, quiet = true, compact = true)
        }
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
private fun ToolbarGroup(title: String, content: @Composable () -> Unit) {
    Column {
        Text(title, style = MintTokens.caption, color = MintTokens.textSecondary)
        FlowRow(
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) { content() }
    }
}

@Composable
private fun ToolbarToggle(label: String, active: Boolean, onClick: () -> Unit) {
    MintButton(
        if (active) "✓ $label" else label,
        onClick,
        modifier = Modifier.semantics { selected = active },
        quiet = true,
        selected = active,
        compact = true,
    )
}

@Composable
private fun Diagnostics(session: PadDeskSession, modifier: Modifier, streaming: () -> Boolean) {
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
            "%.1f FPS · RTT %.1fms · 解码 %.1fms · %d kbps · 丢包 %.1f%% · %s/%s",
            it.rxFpsX10.toInt() / 10.0,
            it.rttUs.toLong() / 1000.0,
            it.decodeAvgUs.toLong() / 1000.0,
            it.bitrateKbps.toLong(),
            it.lossPermille.toInt() / 10.0,
            it.codecLabel,
            it.linkLabel,
        )
        // Keep the HUD out of Compose pointer hit testing so AndroidView receives the gesture.
        BasicText(
            summary,
            modifier.background(MintTokens.bgRaised.copy(alpha = 0.72f), CircleShape)
                .border(1.dp, MintTokens.borderSubtle, CircleShape)
                .padding(horizontal = 12.dp, vertical = 4.dp),
            style = MintTokens.caption.copy(color = MintTokens.textPrimary, fontFeatureSettings = "tnum"),
            maxLines = 1,
            softWrap = false,
            overflow = TextOverflow.Ellipsis,
            autoSize = TextAutoSize.StepBased(minFontSize = 9.sp, maxFontSize = 13.sp, stepSize = 0.5.sp),
        )
    }
}

private class StreamView(
    context: Context,
    private val session: PadDeskSession,
    display: FfiDisplayAck,
    private val input: InputMapper,
    private val onError: (Exception) -> Unit,
) : ViewGroup(context), SurfaceHolder.Callback {
    private var videoWidth = display.width.toInt()
    private var videoHeight = display.height.toInt()
    private val surfaceView = SurfaceView(context)
    private val cursor = CursorOverlayView(context, session, videoWidth, videoHeight)
    private var decoder: VideoDecoder? = null
    private var viewport = VideoViewport.EMPTY
    private var closed = false
    private var decoding = false

    init {
        setBackgroundColor(MintTokens.bgCanvas.toArgb())
        addView(surfaceView)
        addView(cursor)
        surfaceView.holder.addCallback(this)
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

    override fun surfaceCreated(holder: SurfaceHolder) {
        if (decoding) startDecoder(holder.surface)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        cursor.stop()
        // The holder owns this Surface. Stop buffer access before returning it.
        decoder?.stop()
        decoder?.awaitCodecRelease()
        decoder = null
    }

    private fun startDecoder(surface: Surface) {
        decoder = VideoDecoder(session, surface, ActiveSessionStore.videoDispatcher.executor, ::applyDisplay, onError)
        cursor.start()
    }

    private fun applyDisplay(applied: FfiDisplayAck) {
        val width = applied.width.toInt()
        val height = applied.height.toInt()
        Log.i("PadDesk", "Display generation ${applied.generation}: $width × $height @ ${applied.refreshHz} Hz, " +
            if (applied.isHevc) "HEVC" else "H.264")
        if (width == videoWidth && height == videoHeight) return
        videoWidth = width
        videoHeight = height
        cursor.videoWidth = width
        cursor.videoHeight = height
        input.updateVideoSize(width, height)
        requestLayout()
    }

    fun resumeVideo() {
        if (closed || decoding) return
        decoding = true
        val surface = surfaceView.holder.surface
        if (surface.isValid) startDecoder(surface)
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
