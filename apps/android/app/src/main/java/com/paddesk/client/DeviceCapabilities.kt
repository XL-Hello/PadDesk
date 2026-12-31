package com.paddesk.client

import android.content.Context
import android.hardware.display.DisplayManager
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.provider.Settings
import android.view.Display
import com.paddesk.client.ffi.FfiClientCapabilities
import com.paddesk.client.ffi.FfiDisplayReq
import kotlin.math.roundToInt

internal enum class VideoCodec(val mime: String, val wireName: String, val label: String) {
    HEVC(MediaFormat.MIMETYPE_VIDEO_HEVC, "hevc", "HEVC"),
    AVC(MediaFormat.MIMETYPE_VIDEO_AVC, "h264", "H.264"),
}

internal data class PhysicalDisplayMode(val width: Int, val height: Int, val refreshHz: Float)

internal data class DeviceCapabilities(
    val name: String,
    val width: Int,
    val height: Int,
    val refreshHz: Int,
    val codecs: List<VideoCodec>,
) {
    fun toFfi() = FfiClientCapabilities(
        name, width.toUShort(), height.toUShort(), refreshHz.toUShort(), codecs.map { it.wireName },
    )

    // M1's check-in API still requires a legacy mode offer. The Host selects
    // the applied settings using the separate measured capability record.
    fun fallbackOffer() = FfiDisplayReq(
        width.toUShort(), height.toUShort(), refreshHz.toUShort(), VideoCodec.HEVC in codecs, 30_000u, name,
    )

    companion object {
        fun detect(context: Context): DeviceCapabilities {
            val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
            val modes = checkNotNull(display) { "无法读取内置屏幕参数" }.supportedModes.ifEmpty { arrayOf(display.mode) }
            val decoders = hardwareDecoders()
            val name = Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
            return normalize(
                name.orEmpty().ifBlank { Build.MODEL },
                modes.map { PhysicalDisplayMode(it.physicalWidth, it.physicalHeight, it.refreshRate) },
                VideoCodec.entries.filter { codec -> decoders.any { it.supports(codec.mime) } },
            )
        }

        fun normalize(name: String, modes: List<PhysicalDisplayMode>, codecs: Collection<VideoCodec>): DeviceCapabilities {
            val valid = modes.filter { it.width in 16..65535 && it.height in 16..65535 }
            val largest = checkNotNull(valid.maxByOrNull { it.width.toLong() * it.height }) { "屏幕分辨率无效" }
            val refresh = valid.map { it.refreshHz }.filter { it.isFinite() && it > 0f }.maxOrNull()
            val safeName = name.filterNot { it.isISOControl() }.trim().codePoints().limit(32).toArray()
            return DeviceCapabilities(
                String(safeName, 0, safeName.size).ifBlank { "PadDesk Android" },
                maxOf(largest.width, largest.height),
                minOf(largest.width, largest.height),
                checkNotNull(refresh) { "无法读取屏幕刷新率" }.roundToInt().coerceIn(1, 65535),
                VideoCodec.entries.filter { it in codecs },
            )
        }
    }
}

internal fun hardwareDecoders(): List<MediaCodecInfo> = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter {
    !it.isEncoder && it.isHardwareAccelerated && !it.isSoftwareOnly && !it.isAlias
}

internal fun MediaCodecInfo.supports(mime: String): Boolean = supportedTypes.any { it.equals(mime, ignoreCase = true) }
