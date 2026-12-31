package com.paddesk.client

internal enum class HandleEdge { LEFT, RIGHT }

internal data class FloatingHandleState(
    val edge: HandleEdge = HandleEdge.RIGHT,
    val yFraction: Float = 0.5f,
) {
    companion object {
        fun restore(edge: String?, yFraction: Float) = FloatingHandleState(
            HandleEdge.entries.firstOrNull { it.name == edge } ?: HandleEdge.RIGHT,
            if (yFraction.isFinite()) yFraction.coerceIn(0f, 1f) else 0.5f,
        )
    }
}

internal data class HandlePosition(val x: Float, val y: Float)

// Coordinates are for the top-left of the touch target, in viewport pixels.
internal class HandleBounds(
    val left: Float,
    val top: Float,
    right: Float,
    bottom: Float,
    targetSize: Float,
) {
    val maxX = (right - targetSize).coerceAtLeast(left)
    private val maxY = (bottom - targetSize).coerceAtLeast(top)

    fun position(state: FloatingHandleState) = HandlePosition(
        if (state.edge == HandleEdge.LEFT) left else maxX,
        top + (maxY - top) * state.yFraction,
    )

    fun drag(start: HandlePosition, dx: Float, dy: Float) = HandlePosition(
        (start.x + dx).coerceIn(left, maxX),
        (start.y + dy).coerceIn(top, maxY),
    )

    fun snap(position: HandlePosition, previous: FloatingHandleState): FloatingHandleState {
        val centerX = left + (maxX - left) / 2
        val edge = when {
            position.x < centerX -> HandleEdge.LEFT
            position.x > centerX -> HandleEdge.RIGHT
            else -> previous.edge
        }
        val fraction = if (maxY > top) {
            ((position.y - top) / (maxY - top)).coerceIn(0f, 1f)
        } else {
            previous.yFraction
        }
        return FloatingHandleState(edge, fraction)
    }
}
