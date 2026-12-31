package com.paddesk.client

import java.io.ByteArrayOutputStream

internal data class DecoderStart(val configuration: ByteArray, val frame: ByteArray)

/** Split a complete random-access unit into codec configuration and picture data. */
internal fun splitDecoderStart(bytes: ByteArray, hevc: Boolean): DecoderStart? {
    val parameterTypes = if (hevc) 32..34 else 7..8
    val startCode = byteArrayOf(0, 0, 0, 1)
    val parameterSets = mutableMapOf<Int, ByteArrayOutputStream>()
    val picture = ByteArrayOutputStream(bytes.size)
    val starts = mutableListOf<Pair<Int, Int>>()
    var offset = 0
    while (offset + 2 < bytes.size) {
        val prefix = when {
            bytes[offset] != 0.toByte() || bytes[offset + 1] != 0.toByte() -> 0
            bytes[offset + 2] == 1.toByte() -> 3
            offset + 3 < bytes.size && bytes[offset + 2] == 0.toByte() &&
                bytes[offset + 3] == 1.toByte() -> 4
            else -> 0
        }
        if (prefix != 0) starts += offset to offset + prefix
        offset += maxOf(1, prefix)
    }

    var hasRandomAccessPicture = false
    val randomAccessTypes = if (hevc) 16..21 else 5..5
    for ((index, start) in starts.withIndex()) {
        val (prefix, nal) = start
        val end = starts.getOrNull(index + 1)?.first ?: bytes.size
        if (end - nal <= (if (hevc) 2 else 1)) return null
        val type = if (hevc) (bytes[nal].toInt() ushr 1) and 0x3f else bytes[nal].toInt() and 0x1f
        if (type in parameterTypes) {
            parameterSets.getOrPut(type) { ByteArrayOutputStream() }.apply {
                write(startCode)
                write(bytes, nal, end - nal)
            }
        } else {
            hasRandomAccessPicture = hasRandomAccessPicture || type in randomAccessTypes
            picture.write(bytes, prefix, end - prefix)
        }
    }
    if (!hasRandomAccessPicture || parameterSets.size != parameterTypes.count()) return null
    val configuration = ByteArrayOutputStream()
    for (type in parameterTypes) parameterSets.getValue(type).writeTo(configuration)
    return DecoderStart(configuration.toByteArray(), picture.toByteArray())
}
