package com.paddesk.client

import android.os.SystemClock
import android.view.KeyEvent
import android.view.MotionEvent
import com.paddesk.client.ffi.FfiTouchPoint
import com.paddesk.client.ffi.PadDeskSession
import kotlin.math.abs
import kotlin.math.roundToInt

internal class InputMapper(
    private val session: PadDeskSession,
    private var videoWidth: Int,
    private var videoHeight: Int,
    private val touchSlop: Int,
    private val toggleHud: () -> Unit,
    private val onError: (Exception) -> Unit,
) {
    private var direct = DirectTouch(videoWidth, videoHeight)
    private val hardwareKeys = mutableMapOf<Pair<Int, Int>, ScanCode>()
    private val shortcutKeys = mutableSetOf<ScanCode>()
    private val tapOrigins = mutableMapOf<Int, Pair<Float, Float>>()
    private val tapEligibility = TapEligibility()
    private var sequence = 0
    private var maxPointers = 0
    private var moved = false
    private var previousX = 0f
    private var previousY = 0f
    private var motionX = 0f
    private var motionY = 0f
    private var wheelX = 0f
    private var wheelY = 0f
    private var failed = false

    var touchpad = false
        set(value) {
            if (field == value) return
            sendContacts(direct.cancel(), nowUs())
            maxPointers = 0
            tapOrigins.clear()
            field = value
        }

    fun updateVideoSize(width: Int, height: Int) {
        if (width == videoWidth && height == videoHeight) return
        sendContacts(direct.cancel(), nowUs())
        maxPointers = 0
        tapOrigins.clear()
        videoWidth = width
        videoHeight = height
        direct = DirectTouch(width, height)
    }

    fun touch(event: MotionEvent, viewport: VideoViewport): Boolean {
        val action = event.actionMasked
        if (action == MotionEvent.ACTION_DOWN) {
            maxPointers = 0
            moved = false
            tapEligibility.reset()
            tapOrigins.clear()
            motionX = 0f
            motionY = 0f
            wheelX = 0f
            wheelY = 0f
        }
        if (maxPointers == 0 && action != MotionEvent.ACTION_DOWN) return true
        maxPointers = maxOf(maxPointers, event.pointerCount)

        val samples = List(event.pointerCount) { index ->
            TouchSample(
                event.getPointerId(index),
                event.getX(index),
                event.getY(index),
                event.getTouchMajor(index),
                event.getTouchMinor(index),
            )
        }
        for (sample in samples) {
            val origin = tapOrigins.getOrPut(sample.id) { sample.x to sample.y }
            if (abs(origin.first - sample.x) > touchSlop || abs(origin.second - sample.y) > touchSlop) {
                moved = true
            }
        }
        val touchAction = when (action) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> DirectTouch.DOWN
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP ->
                tapEligibility.releaseAction(event.flags and MotionEvent.FLAG_CANCELED != 0)
            MotionEvent.ACTION_CANCEL -> DirectTouch.CANCEL
            else -> DirectTouch.UPDATE
        }
        val tap = action == MotionEvent.ACTION_UP &&
            tapEligibility.allowsTap(moved, event.eventTime - event.downTime)
        val timestamp = (event.eventTime * 1000).toUInt()
        if (touchpad) {
            touchpadMotion(event, samples, viewport, timestamp)
            if (tap && maxPointers in 1..2) {
                mouse(timestamp, buttons = if (maxPointers == 1) 1 else 2)
                mouse(timestamp)
            }
        } else {
            val changedId = if (action == MotionEvent.ACTION_CANCEL) null else samples.getOrNull(event.actionIndex)?.id
            sendContacts(
                direct.frame(viewport, samples, changedId, touchAction),
                timestamp,
            )
        }
        if (tap && maxPointers == 3) toggleHud()
        if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
            maxPointers = 0
            tapOrigins.clear()
        }
        if (action == MotionEvent.ACTION_POINTER_UP) tapOrigins.remove(samples[event.actionIndex].id)
        return true
    }

    private fun touchpadMotion(
        event: MotionEvent,
        samples: List<TouchSample>,
        viewport: VideoViewport,
        timestamp: UInt,
    ) {
        val action = event.actionMasked
        val continuing = if (action == MotionEvent.ACTION_POINTER_UP) {
            samples.filterIndexed { index, _ -> index != event.actionIndex }
        } else {
            samples
        }
        if (continuing.isEmpty()) return
        val x = continuing.sumOf { it.x.toDouble() }.toFloat() / continuing.size
        val y = continuing.sumOf { it.y.toDouble() }.toFloat() / continuing.size
        if (action == MotionEvent.ACTION_MOVE && moved && maxPointers <= 2) {
            val dx = x - previousX
            val dy = y - previousY
            if (continuing.size == 1 && maxPointers == 1) {
                motionX += dx * videoWidth / viewport.width.coerceAtLeast(1)
                motionY += dy * videoHeight / viewport.height.coerceAtLeast(1)
                val stepX = toStep(motionX)
                val stepY = toStep(motionY)
                motionX -= stepX.toInt()
                motionY -= stepY.toInt()
                if (stepX != 0.toShort() || stepY != 0.toShort()) mouse(timestamp, x = stepX, y = stepY)
            } else if (continuing.size == 2) {
                // Windows wheel units are 120 per notch. Use pixel motion to emit smooth partial steps.
                wheelX += dx * 120 / (touchSlop * 4).coerceAtLeast(1)
                wheelY -= dy * 120 / (touchSlop * 4).coerceAtLeast(1)
                val stepX = toStep(wheelX)
                val stepY = toStep(wheelY)
                wheelX -= stepX.toInt()
                wheelY -= stepY.toInt()
                if (stepX != 0.toShort() || stepY != 0.toShort()) mouse(timestamp, v = stepY, h = stepX)
            }
        }
        previousX = x
        previousY = y
    }

    fun hardwareKey(event: KeyEvent): Boolean {
        val scan = AtSet1.fromAndroid(event.keyCode) ?: return false
        val source = event.deviceId to event.keyCode
        return when (event.action) {
            KeyEvent.ACTION_DOWN -> {
                val forwarding = scan !in shortcutKeys
                val alreadyHeld = scan in hardwareKeys.values
                val repeat = hardwareKeys.put(source, scan) != null
                if (forwarding && (!alreadyHeld || repeat)) sendKey(scan, true)
                true
            }
            KeyEvent.ACTION_UP -> {
                if (hardwareKeys.remove(source) != null && scan !in hardwareKeys.values && scan !in shortcutKeys) {
                    sendKey(scan, false)
                }
                true
            }
            else -> false
        }
    }

    fun shortcut(keyCode: Int, hold: Boolean) {
        val scan = AtSet1.fromAndroid(keyCode) ?: return
        if (hold) {
            val down = if (shortcutKeys.remove(scan)) false else shortcutKeys.add(scan)
            if (scan !in hardwareKeys.values) sendKey(scan, down)
        } else if (scan !in hardwareKeys.values) {
            sendKey(scan, true)
            sendKey(scan, false)
        }
    }

    fun releaseAll() {
        sendContacts(direct.cancel(), nowUs())
        val held = hardwareKeys.values.toSet() + shortcutKeys
        hardwareKeys.clear()
        shortcutKeys.clear()
        held.forEach { sendKey(it, false) }
        maxPointers = 0
        tapOrigins.clear()
    }

    private fun sendKey(scan: ScanCode, down: Boolean) = send {
        val held = hardwareKeys.values + shortcutKeys
        val modifiers = (if (held.any { it.code == 0x2A || it.code == 0x36 }) 1 else 0) or
            (if (held.any { it.code == 0x1D }) 2 else 0) or
            (if (held.any { it.code == 0x38 }) 4 else 0) or
            (if (held.any { it.extended && it.code in 0x5B..0x5C }) 8 else 0)
        session.sendKeyEvent(nextSeq(), scan.code.toUShort(), down, scan.extended, modifiers.toUShort())
    }

    private fun sendContacts(points: List<FfiTouchPoint>, timestamp: UInt) {
        if (points.isNotEmpty()) send { session.sendTouchFrame(nextSeq(), timestamp, points) }
    }

    private fun mouse(timestamp: UInt, buttons: Int = 0, x: Short = 0, y: Short = 0, v: Short = 0, h: Short = 0) =
        send { session.sendMouseEvent(nextSeq(), true, buttons.toUByte(), x, y, v, h, timestamp) }

    private inline fun send(block: () -> Unit) {
        if (failed) return
        try {
            block()
        } catch (error: Exception) {
            failed = true
            onError(error)
        }
    }

    private fun nextSeq() = (sequence++).toUShort()
    private fun nowUs() = (SystemClock.uptimeMillis() * 1000).toUInt()
    private fun toStep(value: Float) = value.roundToInt().coerceIn(-32768, 32767).toShort()
}
