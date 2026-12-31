package com.paddesk.client

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.view.Choreographer
import android.view.View
import com.paddesk.client.ffi.PadDeskSession

internal class CursorOverlayView(
    context: Context,
    private val session: PadDeskSession,
    private val videoWidth: Int,
    private val videoHeight: Int,
) : View(context), Choreographer.FrameCallback {
    var viewport = VideoViewport.EMPTY
    private val paint = Paint(Paint.FILTER_BITMAP_FLAG)
    private val destination = RectF()
    private var bitmap: Bitmap? = null
    private var shapeId = 0uL
    private var visible = false
    private var xNorm = 0
    private var yNorm = 0
    private var hotspotX = 0
    private var hotspotY = 0
    private var running = false

    fun start() {
        if (running) return
        running = true
        Choreographer.getInstance().postFrameCallback(this)
    }

    fun stop() {
        running = false
        Choreographer.getInstance().removeFrameCallback(this)
    }

    override fun doFrame(frameTimeNanos: Long) {
        if (!running) return
        val cursor = session.cursorSnapshot(shapeId)
        val pixels = cursor.rgbaPixels
        val width = cursor.width.toInt()
        val height = cursor.height.toInt()
        var changed = false
        if (pixels != null && width > 0 && height > 0 && pixels.size.toLong() == width.toLong() * height * 4) {
            val argb = IntArray(pixels.size / 4) { index ->
                val offset = index * 4
                ((pixels[offset + 3].toInt() and 0xff) shl 24) or
                    ((pixels[offset].toInt() and 0xff) shl 16) or
                    ((pixels[offset + 1].toInt() and 0xff) shl 8) or
                    (pixels[offset + 2].toInt() and 0xff)
            }
            bitmap = Bitmap.createBitmap(argb, width, height, Bitmap.Config.ARGB_8888)
            shapeId = cursor.shapeId
            hotspotX = cursor.hotspotX.toInt()
            hotspotY = cursor.hotspotY.toInt()
            changed = true
        }
        val nextVisible = cursor.visible && bitmap != null && cursor.shapeId == shapeId
        val x = cursor.xNorm.toInt()
        val y = cursor.yNorm.toInt()
        if (changed || visible != nextVisible || (nextVisible && (x != xNorm || y != yNorm))) {
            visible = nextVisible
            xNorm = x
            yNorm = y
            invalidate()
        }
        Choreographer.getInstance().postFrameCallback(this)
    }

    override fun onDraw(canvas: Canvas) {
        val image = bitmap ?: return
        if (!visible || viewport.width == 0 || viewport.height == 0) return
        val scaleX = viewport.width.toFloat() / videoWidth
        val scaleY = viewport.height.toFloat() / videoHeight
        val left = viewport.left + xNorm / 65535f * (viewport.width - 1) - hotspotX * scaleX
        val top = viewport.top + yNorm / 65535f * (viewport.height - 1) - hotspotY * scaleY
        destination.set(left, top, left + image.width * scaleX, top + image.height * scaleY)
        val save = canvas.save()
        canvas.clipRect(viewport.left, viewport.top, viewport.left + viewport.width, viewport.top + viewport.height)
        canvas.drawBitmap(image, null, destination, paint)
        canvas.restoreToCount(save)
    }

    override fun onDetachedFromWindow() {
        stop()
        super.onDetachedFromWindow()
    }
}
