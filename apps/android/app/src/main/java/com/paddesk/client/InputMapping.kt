package com.paddesk.client

import android.view.KeyEvent
import com.paddesk.client.ffi.FfiTouchPoint
import kotlin.math.min
import kotlin.math.roundToInt

internal data class VideoViewport(val left: Int, val top: Int, val width: Int, val height: Int) {
    fun contains(x: Float, y: Float) =
        x >= left && x < left + width && y >= top && y < top + height

    fun xNorm(x: Float) = normalize(x - left, width)
    fun yNorm(y: Float) = normalize(y - top, height)

    private fun normalize(offset: Float, extent: Int): UShort =
        (offset / (extent - 1).coerceAtLeast(1)).coerceIn(0f, 1f)
            .times(65535).roundToInt().toUShort()

    companion object {
        val EMPTY = VideoViewport(0, 0, 0, 0)

        fun fit(viewWidth: Int, viewHeight: Int, videoWidth: Int, videoHeight: Int): VideoViewport {
            if (minOf(viewWidth, viewHeight, videoWidth, videoHeight) <= 0) return EMPTY
            val scale = min(viewWidth.toDouble() / videoWidth, viewHeight.toDouble() / videoHeight)
            val width = (videoWidth * scale).roundToInt()
            val height = (videoHeight * scale).roundToInt()
            return VideoViewport((viewWidth - width) / 2, (viewHeight - height) / 2, width, height)
        }
    }
}

internal data class TouchSample(val id: Int, val x: Float, val y: Float, val major: Float, val minor: Float)

internal class DirectTouch(private val videoWidth: Int, private val videoHeight: Int) {
    private val active = linkedMapOf<Int, FfiTouchPoint>()

    fun frame(
        viewport: VideoViewport,
        samples: List<TouchSample>,
        changedId: Int?,
        action: Int,
    ): List<FfiTouchPoint> {
        if (action == CANCEL && changedId == null) return cancel()
        val entering = samples.firstOrNull { it.id == changedId }
        if (action == DOWN && entering != null && active.size < 10 &&
            entering.id !in active && viewport.contains(entering.x, entering.y)
        ) {
            active[entering.id] = point(viewport, entering, DOWN)
        }

        for (sample in samples) {
            val previous = active[sample.id] ?: continue
            val nextAction = when {
                sample.id == changedId && (action == UP || action == CANCEL) -> action
                sample.id == changedId && action == DOWN && previous.action == DOWN.toUByte() -> DOWN
                else -> UPDATE
            }
            active[sample.id] = point(viewport, sample, nextAction)
        }

        val result = active.values.toList()
        if (action == UP || action == CANCEL) active.remove(changedId)
        active.replaceAll { _, contact -> contact.copy(action = UPDATE.toUByte()) }
        return result
    }

    fun cancel(): List<FfiTouchPoint> {
        val result = active.values.map { it.copy(action = CANCEL.toUByte()) }
        active.clear()
        return result
    }

    private fun point(viewport: VideoViewport, sample: TouchSample, action: Int) = FfiTouchPoint(
        sample.id.toUByte(),
        action.toUByte(),
        viewport.xNorm(sample.x),
        viewport.yNorm(sample.y),
        (sample.major * videoWidth / viewport.width.coerceAtLeast(1)).roundToInt().coerceIn(0, 65535).toUShort(),
        (sample.minor * videoHeight / viewport.height.coerceAtLeast(1)).roundToInt().coerceIn(0, 65535).toUShort(),
    )

    companion object {
        const val DOWN = 0
        const val UPDATE = 1
        const val UP = 2
        const val CANCEL = 3
    }
}

internal class TapEligibility {
    private var canceled = false

    fun reset() { canceled = false }

    fun releaseAction(pointerCanceled: Boolean): Int {
        canceled = canceled || pointerCanceled
        return if (pointerCanceled) DirectTouch.CANCEL else DirectTouch.UP
    }

    fun allowsTap(moved: Boolean, durationMs: Long) = !canceled && !moved && durationMs <= 300
}

internal data class ScanCode(val code: Int, val extended: Boolean = false)

internal object AtSet1 {
    private fun contiguous(startKey: Int, vararg codes: Int) =
        codes.mapIndexed { index, code -> startKey + index to ScanCode(code) }.toMap()

    private val keys = contiguous(
        KeyEvent.KEYCODE_A,
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ) + contiguous(
        KeyEvent.KEYCODE_0, 0x0B, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A,
    ) + contiguous(
        KeyEvent.KEYCODE_F1, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58,
    ) + contiguous(
        KeyEvent.KEYCODE_NUMPAD_0, 0x52, 0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49,
    ) + mapOf(
        KeyEvent.KEYCODE_ESCAPE to ScanCode(0x01),
        KeyEvent.KEYCODE_DEL to ScanCode(0x0E),
        KeyEvent.KEYCODE_TAB to ScanCode(0x0F),
        KeyEvent.KEYCODE_ENTER to ScanCode(0x1C),
        KeyEvent.KEYCODE_SPACE to ScanCode(0x39),
        KeyEvent.KEYCODE_SHIFT_LEFT to ScanCode(0x2A),
        KeyEvent.KEYCODE_SHIFT_RIGHT to ScanCode(0x36),
        KeyEvent.KEYCODE_CTRL_LEFT to ScanCode(0x1D),
        KeyEvent.KEYCODE_CTRL_RIGHT to ScanCode(0x1D, true),
        KeyEvent.KEYCODE_ALT_LEFT to ScanCode(0x38),
        KeyEvent.KEYCODE_ALT_RIGHT to ScanCode(0x38, true),
        KeyEvent.KEYCODE_META_LEFT to ScanCode(0x5B, true),
        KeyEvent.KEYCODE_META_RIGHT to ScanCode(0x5C, true),
        KeyEvent.KEYCODE_CAPS_LOCK to ScanCode(0x3A),
        KeyEvent.KEYCODE_SCROLL_LOCK to ScanCode(0x46),
        KeyEvent.KEYCODE_NUM_LOCK to ScanCode(0x45),
        KeyEvent.KEYCODE_MINUS to ScanCode(0x0C),
        KeyEvent.KEYCODE_EQUALS to ScanCode(0x0D),
        KeyEvent.KEYCODE_LEFT_BRACKET to ScanCode(0x1A),
        KeyEvent.KEYCODE_RIGHT_BRACKET to ScanCode(0x1B),
        KeyEvent.KEYCODE_BACKSLASH to ScanCode(0x2B),
        KeyEvent.KEYCODE_SEMICOLON to ScanCode(0x27),
        KeyEvent.KEYCODE_APOSTROPHE to ScanCode(0x28),
        KeyEvent.KEYCODE_GRAVE to ScanCode(0x29),
        KeyEvent.KEYCODE_COMMA to ScanCode(0x33),
        KeyEvent.KEYCODE_PERIOD to ScanCode(0x34),
        KeyEvent.KEYCODE_SLASH to ScanCode(0x35),
        KeyEvent.KEYCODE_MOVE_HOME to ScanCode(0x47, true),
        KeyEvent.KEYCODE_MOVE_END to ScanCode(0x4F, true),
        KeyEvent.KEYCODE_PAGE_UP to ScanCode(0x49, true),
        KeyEvent.KEYCODE_PAGE_DOWN to ScanCode(0x51, true),
        KeyEvent.KEYCODE_DPAD_UP to ScanCode(0x48, true),
        KeyEvent.KEYCODE_DPAD_LEFT to ScanCode(0x4B, true),
        KeyEvent.KEYCODE_DPAD_RIGHT to ScanCode(0x4D, true),
        KeyEvent.KEYCODE_DPAD_DOWN to ScanCode(0x50, true),
        KeyEvent.KEYCODE_INSERT to ScanCode(0x52, true),
        KeyEvent.KEYCODE_FORWARD_DEL to ScanCode(0x53, true),
        KeyEvent.KEYCODE_SYSRQ to ScanCode(0x37, true),
        KeyEvent.KEYCODE_MENU to ScanCode(0x5D, true),
        KeyEvent.KEYCODE_NUMPAD_DIVIDE to ScanCode(0x35, true),
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY to ScanCode(0x37),
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT to ScanCode(0x4A),
        KeyEvent.KEYCODE_NUMPAD_ADD to ScanCode(0x4E),
        KeyEvent.KEYCODE_NUMPAD_DOT to ScanCode(0x53),
        KeyEvent.KEYCODE_NUMPAD_ENTER to ScanCode(0x1C, true),
    )

    fun fromAndroid(keyCode: Int) = keys[keyCode]
}
