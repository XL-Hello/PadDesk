package com.paddesk.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class DeviceCapabilitiesTest {
    @Test fun takesPhysicalLandscapeSizeAndFastestRefresh() {
        val caps = DeviceCapabilities.normalize(
            "Tablet",
            listOf(
                PhysicalDisplayMode(1800, 2880, 60f),
                PhysicalDisplayMode(2880, 1800, 144.00002f),
                PhysicalDisplayMode(1280, 720, 120f),
            ),
            listOf(VideoCodec.AVC, VideoCodec.HEVC, VideoCodec.AVC),
        )
        assertEquals(2880, caps.width)
        assertEquals(1800, caps.height)
        assertEquals(144, caps.refreshHz)
        assertEquals(listOf("hevc", "h264"), caps.toFfi().supportedCodecs)
    }

    @Test fun ignoresInvalidModesAndKeepsEmptyDecoderList() {
        val caps = DeviceCapabilities.normalize(
            "\n\t",
            listOf(
                PhysicalDisplayMode(70000, 50000, 240f),
                PhysicalDisplayMode(1800, 2880, Float.NaN),
                PhysicalDisplayMode(1800, 2880, 59.94f),
            ),
            emptyList(),
        )
        assertEquals("PadDesk Android", caps.name)
        assertEquals(2880, caps.width)
        assertEquals(60, caps.refreshHz)
        assertTrue(caps.codecs.isEmpty())
    }

    @Test fun boundsDeviceNameByUnicodeCodePoint() {
        val name = "📱".repeat(40)
        val caps = DeviceCapabilities.normalize(name, listOf(PhysicalDisplayMode(1024, 768, 60f)), listOf(VideoCodec.AVC))
        assertEquals("📱".repeat(32), caps.name)
        assertEquals(128, caps.name.toByteArray().size)
        assertEquals(false, caps.fallbackOffer().preferHevc)
    }
}
