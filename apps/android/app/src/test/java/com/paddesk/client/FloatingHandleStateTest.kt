package com.paddesk.client

import org.junit.Assert.assertEquals
import org.junit.Test

class FloatingHandleStateTest {
    private val bounds = HandleBounds(left = 0f, top = 12f, right = 800f, bottom = 588f, targetSize = 48f)

    @Test
    fun defaultsToRightEdgeAndVerticalCenter() {
        val state = FloatingHandleState()
        assertEquals(HandleEdge.RIGHT, state.edge)
        assertEquals(0.5f, state.yFraction, 0f)
        assertEquals(HandlePosition(752f, 276f), bounds.position(state))
    }

    @Test
    fun snapsToTheNearestEdgeAndKeepsTheCurrentEdgeOnATie() {
        val state = FloatingHandleState()
        assertEquals(HandleEdge.LEFT, bounds.snap(HandlePosition(375f, 276f), state).edge)
        assertEquals(HandleEdge.RIGHT, bounds.snap(HandlePosition(377f, 276f), state).edge)
        assertEquals(HandleEdge.RIGHT, bounds.snap(HandlePosition(376f, 276f), state).edge)
        val left = state.copy(edge = HandleEdge.LEFT)
        assertEquals(HandleEdge.LEFT, bounds.snap(HandlePosition(376f, 276f), left).edge)
    }

    @Test
    fun clampsDragAndDockToSafeInsets() {
        val safe = HandleBounds(left = 20f, top = 40f, right = 790f, bottom = 550f, targetSize = 48f)
        val state = FloatingHandleState()
        val start = safe.position(state)
        assertEquals(HandlePosition(642f, 271f), safe.drag(start, -100f, 0f))
        val upperLeft = safe.drag(start, -900f, -600f)
        val lowerRight = safe.drag(start, 900f, 600f)
        assertEquals(HandlePosition(20f, 40f), upperLeft)
        assertEquals(HandlePosition(742f, 502f), lowerRight)
        assertEquals(FloatingHandleState(HandleEdge.LEFT, 0f), safe.snap(upperLeft, state))
        assertEquals(FloatingHandleState(HandleEdge.RIGHT, 1f), safe.snap(lowerRight, state))
    }

    @Test
    fun restoresTheSameFractionInPortraitAndLandscape() {
        val portrait = HandleBounds(left = 0f, top = 40f, right = 500f, bottom = 928f, targetSize = 48f)
        val landscape = HandleBounds(left = 24f, top = 12f, right = 960f, bottom = 460f, targetSize = 48f)
        val saved = portrait.snap(HandlePosition(50f, 670f), FloatingHandleState())
        assertEquals(FloatingHandleState(HandleEdge.LEFT, 0.75f), saved)
        val rotated = landscape.position(saved)
        assertEquals(HandlePosition(24f, 312f), rotated)
        assertEquals(saved, landscape.snap(rotated, saved))
        assertEquals(HandlePosition(0f, 670f), portrait.position(saved))
    }

    @Test
    fun restoresSerializedEdgeAndFractionAndNormalizesInvalidPreferences() {
        for (edge in HandleEdge.entries) {
            val saved = FloatingHandleState(edge, 0.25f)
            assertEquals(saved, FloatingHandleState.restore(saved.edge.name, saved.yFraction))
        }
        assertEquals(FloatingHandleState(), FloatingHandleState.restore(null, 0.5f))
        assertEquals(FloatingHandleState(), FloatingHandleState.restore("unknown", Float.NaN))
        assertEquals(0.5f, FloatingHandleState.restore("RIGHT", Float.POSITIVE_INFINITY).yFraction, 0f)
        assertEquals(0f, FloatingHandleState.restore("LEFT", -1f).yFraction, 0f)
        assertEquals(1f, FloatingHandleState.restore("RIGHT", 2f).yFraction, 0f)
    }

    @Test
    fun preservesTheSavedFractionWhenTheViewportHasNoVerticalTravel() {
        val short = HandleBounds(left = 0f, top = 12f, right = 800f, bottom = 40f, targetSize = 48f)
        val state = FloatingHandleState(HandleEdge.RIGHT, 0.75f)
        val start = short.position(state)
        assertEquals(HandlePosition(752f, 12f), start)
        val position = short.drag(start, -800f, 100f)
        assertEquals(FloatingHandleState(HandleEdge.LEFT, 0.75f), short.snap(position, state))
    }
}
