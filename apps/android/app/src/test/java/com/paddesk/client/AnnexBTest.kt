package com.paddesk.client

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertNull
import org.junit.Test

class AnnexBTest {
    private val short = byteArrayOf(0, 0, 1)
    private val long = byteArrayOf(0, 0, 0, 1)

    @Test
    fun extractsHevcVpsSpsAndPpsBeforePicture() {
        val vps = byteArrayOf(64, 1, 10)
        val sps = byteArrayOf(66, 1, 20)
        val pps = byteArrayOf(68, 1, 30)
        val picture = short + byteArrayOf(38, 1, 40)
        val result = requireNotNull(splitDecoderStart(short + vps + long + sps + short + pps + picture, true))
        assertArrayEquals(long + vps + long + sps + long + pps, result.configuration)
        assertArrayEquals(picture, result.frame)
        assertNull(splitDecoderStart(short + vps + long + sps + picture, true))
        assertNull(splitDecoderStart(short + vps + long + sps + short + pps + short + byteArrayOf(2, 1, 40), true))
    }

    @Test
    fun extractsAvcSpsAndPpsAndPreservesOtherNals() {
        val sps = byteArrayOf(0x67, 10)
        val pps = byteArrayOf(0x68, 20)
        val aud = short + byteArrayOf(0x09, 30)
        val picture = long + byteArrayOf(0x65, 40)
        val result = requireNotNull(splitDecoderStart(aud + short + sps + long + pps + picture, false))
        assertArrayEquals(long + sps + long + pps, result.configuration)
        assertArrayEquals(aud + picture, result.frame)
        assertNull(splitDecoderStart(short + sps + long + pps, false))
        assertNull(splitDecoderStart(short + sps + long + pps + short + byteArrayOf(0x41, 40), false))
    }
}
