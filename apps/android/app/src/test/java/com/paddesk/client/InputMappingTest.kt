package com.paddesk.client

import android.view.KeyEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class InputMappingTest {
    @Test
    fun centersVideoAndMapsEdgesWithLetterboxClamping() {
        val viewport = VideoViewport.fit(2880, 1800, 1920, 1080)
        assertEquals(VideoViewport(0, 90, 2880, 1620), viewport)
        assertFalse(viewport.contains(400f, 89f))
        assertTrue(viewport.contains(400f, 90f))
        assertEquals(0, viewport.yNorm(0f).toInt())
        assertEquals(65535, viewport.yNorm(1710f).toInt())
        assertEquals(65535, viewport.xNorm(2879f).toInt())
        assertEquals(32768, viewport.xNorm(1439.5f).toInt())
    }

    @Test
    fun centersPillarboxedVideoAndHandlesEmptyViewport() {
        val viewport = VideoViewport.fit(2880, 1800, 1920, 1440)
        assertEquals(VideoViewport(240, 0, 2400, 1800), viewport)
        assertEquals(0, viewport.xNorm(240f).toInt())
        assertEquals(65535, viewport.xNorm(2639f).toInt())
        assertEquals(VideoViewport.EMPTY, VideoViewport.fit(0, 1, 1920, 1440))
    }

    @Test
    fun tracksPointerIdsAcrossIndexChangesAndCancelsRemainingContacts() {
        val viewport = VideoViewport(0, 90, 2880, 1620)
        val touch = DirectTouch(1920, 1080)
        val first = TouchSample(4, 600f, 700f, 12f, 9f)
        val second = TouchSample(8, 900f, 900f, 15f, 12f)
        val outside = TouchSample(9, 600f, 10f, 12f, 9f)

        assertTrue(touch.frame(viewport, listOf(outside), 9, DirectTouch.DOWN).isEmpty())
        val initial = touch.frame(viewport, listOf(first), 4, DirectTouch.DOWN).single()
        assertEquals(4, initial.pointerId.toInt())
        assertEquals(DirectTouch.DOWN, initial.action.toInt())
        assertEquals(8, initial.contactW.toInt())
        assertEquals(6, initial.contactH.toInt())

        val down = touch.frame(viewport, listOf(second, first), 8, DirectTouch.DOWN)
        assertEquals(listOf(DirectTouch.UPDATE, DirectTouch.DOWN), down.map { it.action.toInt() })
        val up = touch.frame(viewport, listOf(second, first.copy(y = 10f)), 4, DirectTouch.UP)
        assertEquals(listOf(DirectTouch.UP, DirectTouch.UPDATE), up.map { it.action.toInt() })
        assertEquals(0, up.first().yNorm.toInt())
        val cancel = touch.cancel().single()
        assertEquals(8, cancel.pointerId.toInt())
        assertEquals(DirectTouch.CANCEL, cancel.action.toInt())
        assertTrue(touch.cancel().isEmpty())
    }

    @Test
    fun capsDirectTouchesAtTen() {
        val viewport = VideoViewport(0, 0, 1920, 1200)
        val touch = DirectTouch(1920, 1200)
        val samples = List(11) { TouchSample(it, 500f, 500f, 20f, 15f) }
        val frames = samples.indices.map { touch.frame(viewport, samples.take(it + 1), it, DirectTouch.DOWN) }
        assertEquals(10, frames.last().size)
        assertEquals((0..9).toList(), frames.last().map { it.pointerId.toInt() })
        assertTrue(frames.last().all { it.action.toInt() == DirectTouch.UPDATE })
    }

    @Test
    fun palmCancelRemovesOnlyThatPointerAndPreventsTap() {
        val viewport = VideoViewport(0, 0, 1920, 1200)
        val touch = DirectTouch(1920, 1200)
        val tap = TapEligibility()
        val finger = TouchSample(4, 600f, 700f, 12f, 9f)
        val palm = TouchSample(8, 900f, 900f, 50f, 40f)
        touch.frame(viewport, listOf(finger), 4, DirectTouch.DOWN)
        touch.frame(viewport, listOf(finger, palm), 8, DirectTouch.DOWN)
        val canceled = touch.frame(viewport, listOf(finger, palm), 8, tap.releaseAction(true))
        assertEquals(listOf(DirectTouch.UPDATE, DirectTouch.CANCEL), canceled.map { it.action.toInt() })
        val lifted = touch.frame(viewport, listOf(finger), 4, tap.releaseAction(false)).single()
        assertEquals(DirectTouch.UP, lifted.action.toInt())
        assertFalse(tap.allowsTap(moved = false, durationMs = 100))
        tap.reset()
        assertTrue(tap.allowsTap(moved = false, durationMs = 100))
    }

    @Test
    fun mapsAtSet1LettersDigitsModifiersNavigationAndNumpad() {
        assertEquals(ScanCode(0x1E), AtSet1.fromAndroid(KeyEvent.KEYCODE_A))
        assertEquals(ScanCode(0x0B), AtSet1.fromAndroid(KeyEvent.KEYCODE_0))
        assertEquals(ScanCode(0x1D), AtSet1.fromAndroid(KeyEvent.KEYCODE_CTRL_LEFT))
        assertEquals(ScanCode(0x1D, true), AtSet1.fromAndroid(KeyEvent.KEYCODE_CTRL_RIGHT))
        assertEquals(ScanCode(0x5B, true), AtSet1.fromAndroid(KeyEvent.KEYCODE_META_LEFT))
        assertEquals(ScanCode(0x53, true), AtSet1.fromAndroid(KeyEvent.KEYCODE_FORWARD_DEL))
        assertEquals(ScanCode(0x53), AtSet1.fromAndroid(KeyEvent.KEYCODE_NUMPAD_DOT))
        assertEquals(ScanCode(0x58), AtSet1.fromAndroid(KeyEvent.KEYCODE_F12))
        assertNull(AtSet1.fromAndroid(KeyEvent.KEYCODE_VOLUME_UP))
    }
}
