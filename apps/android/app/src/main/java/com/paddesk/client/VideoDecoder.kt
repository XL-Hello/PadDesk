package com.paddesk.client

import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Surface
import com.paddesk.client.ffi.FfiDisplayAck
import com.paddesk.client.ffi.FfiException
import com.paddesk.client.ffi.PadDeskSession
import java.util.concurrent.CompletableFuture
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicBoolean

private const val MAX_IN_FLIGHT = 2
private const val OUTPUT_STALL_US = 500_000L
private class OutputStalled : IllegalStateException("硬件解码器输出超时")

internal class VideoDecoder(
    private val session: PadDeskSession,
    private val display: FfiDisplayAck,
    private val surface: Surface,
    executor: Executor,
    private val onError: (Exception) -> Unit,
) {
    private val active = AtomicBoolean(true)
    private val main = Handler(Looper.getMainLooper())
    private val width = display.width.toInt()
    private val height = display.height.toInt()
    private val mime = if (display.isHevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
    private val released = CompletableFuture<Unit>()

    init {
        executor.execute {
            try {
                if (active.get()) decode()
            } finally {
                surface.release()
                released.complete(Unit)
            }
        }
    }

    fun stop() {
        active.set(false)
    }

    fun afterSurfaceReleased(release: () -> Unit) {
        released.thenRunAsync(release)
    }

    private fun decode() {
        try {
            var failuresWithoutOutput = 0
            while (active.get()) {
                val codec = openHardwareDecoder() ?: return
                try {
                    feed(codec) { failuresWithoutOutput = 0 }
                } catch (error: Exception) {
                    if (!active.get()) return
                    if (error !is MediaCodec.CodecException && error !is OutputStalled) throw error
                    Log.w("PadDesk", "Resetting decoder", error)
                    if (++failuresWithoutOutput >= 3) throw error
                } finally {
                    runCatching { codec.release() }.onFailure { Log.w("PadDesk", "Codec release failed", it) }
                }
                // The new codec starts empty. feed() requests an IDR before using it.
            }
        } catch (error: Exception) {
            if (error !is FfiException.SessionClosed) Log.w("PadDesk", "Video stream ended", error)
            main.post { if (active.get()) onError(error) }
        }
    }

    private fun openHardwareDecoder(): MediaCodec? {
        val candidates = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { info ->
            !info.isEncoder && info.isHardwareAccelerated && !info.isAlias &&
                info.supportedTypes.any { it.equals(mime, ignoreCase = true) } &&
                info.getCapabilitiesForType(mime).videoCapabilities?.isSizeSupported(width, height) == true
        }
        var lastError: Exception? = null
        for (candidate in candidates) {
            val qualcomm = candidate.name.startsWith("c2.qti.") || candidate.name.startsWith("OMX.qcom.")
            for (tuning in (if (qualcomm) 3 else 2) downTo 0) {
                if (!active.get()) return null
                var codec: MediaCodec? = null
                try {
                    val format = MediaFormat.createVideoFormat(mime, width, height).apply {
                        setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 4 * 1024 * 1024)
                        setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                        setInteger(
                            MediaFormat.KEY_COLOR_RANGE,
                            if (display.fullRangeColor) MediaFormat.COLOR_RANGE_FULL else MediaFormat.COLOR_RANGE_LIMITED,
                        )
                        setInteger(MediaFormat.KEY_PRIORITY, 0)
                        if (tuning >= 1) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                        if (tuning >= 2) setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
                        if (tuning >= 3) setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                    }
                    codec = MediaCodec.createByCodecName(candidate.name)
                    if (!active.get()) {
                        codec.release()
                        return null
                    }
                    codec.configure(format, surface, null, 0)
                    if (!active.get()) {
                        codec.release()
                        return null
                    }
                    codec.start()
                    return codec
                } catch (error: Exception) {
                    lastError = error
                    runCatching { codec?.release() }
                    Log.w("PadDesk", "Decoder ${candidate.name} rejected configuration level $tuning", error)
                }
            }
        }
        throw IllegalStateException("无法启动 ${if (display.isHevc) "HEVC" else "H.264"} 硬件解码（${width}×$height）", lastError)
    }

    private fun feed(codec: MediaCodec, onOutput: () -> Unit) {
        val info = MediaCodec.BufferInfo()
        val queued = linkedSetOf<Long>()
        val rendered = linkedMapOf<Long, Long>()
        var inputIndex = -1
        var previousId: UInt? = null
        var lastIdrRequestNs = 0L
        var previousPts = 0L
        var configured = false
        var initialFrame: Pair<UInt, ByteArray>? = null

        codec.setOnFrameRenderedListener({ _, pts, renderNs ->
            val outputNs = synchronized(rendered) { rendered.remove(pts) }
            if (outputNs != null && active.get()) {
                session.reportDecodeMetrics(
                    elapsedUs(pts * 1000, outputNs),
                    elapsedUs(outputNs, renderNs),
                )
            }
        }, main)

        fun drain(waitUs: Long) {
            var output = codec.dequeueOutputBuffer(info, waitUs)
            while (output != MediaCodec.INFO_TRY_AGAIN_LATER && active.get()) {
                if (output >= 0) {
                    val pts = info.presentationTimeUs
                    val render = info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0
                    if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) queued.remove(pts)
                    if (render) {
                        val now = System.nanoTime()
                        val expired = synchronized(rendered) {
                            rendered[pts] = now
                            if (rendered.size > 32) {
                                rendered.entries.first().let { it.key to rendered.remove(it.key)!! }
                            } else {
                                null
                            }
                        }
                        expired?.let { (oldPts, oldOutput) ->
                            session.reportDecodeMetrics(elapsedUs(oldPts * 1000, oldOutput), 0u)
                        }
                        onOutput()
                    }
                    codec.releaseOutputBuffer(output, render)
                }
                output = codec.dequeueOutputBuffer(info, 0)
            }
        }

        fun submit(bytes: ByteArray, pts: Long, flags: Int) {
            val input = checkNotNull(codec.getInputBuffer(inputIndex))
            input.clear()
            check(bytes.size <= input.remaining()) { "Annex-B access unit exceeds codec input capacity" }
            input.put(bytes)
            if (!active.get()) return
            codec.queueInputBuffer(inputIndex, 0, bytes.size, pts, flags)
            inputIndex = -1
        }

        while (active.get()) {
            drain(0)
            if (!active.get()) return
            val now = System.nanoTime()
            if (queued.firstOrNull()?.let { now / 1000 - it >= OUTPUT_STALL_US } == true) {
                throw OutputStalled()
            }
            if (queued.size >= MAX_IN_FLIGHT) {
                drain(1000)
                continue
            }
            if (inputIndex < 0) inputIndex = codec.dequeueInputBuffer(0)
            if (inputIndex < 0) {
                drain(1000)
                continue
            }

            val first = initialFrame
            val (frameId, bytes) = if (first != null) {
                initialFrame = null
                first
            } else {
                if (previousId == null && (lastIdrRequestNs == 0L || now - lastIdrRequestNs >= 500_000_000)) {
                    session.requestIdr()
                    lastIdrRequestNs = now
                }
                val frame = session.nextVideoFrame(if (queued.isEmpty()) 10u else 0u)
                if (!active.get()) return
                if (frame == null) {
                    if (queued.isNotEmpty()) drain(1000)
                    continue
                }
                if (!frame.isKeyframe && frame.frameId != previousId?.plus(1u)) {
                    previousId = null
                    continue
                }
                if (!configured) {
                    val start = splitDecoderStart(frame.annexB, display.isHevc) ?: continue
                    submit(start.configuration, 0L, MediaCodec.BUFFER_FLAG_CODEC_CONFIG)
                    configured = true
                    initialFrame = frame.frameId to start.frame
                    continue
                }
                frame.frameId to frame.annexB
            }
            val pts = maxOf(previousPts + 1, System.nanoTime() / 1000)
            submit(bytes, pts, 0)
            queued.add(pts)
            previousPts = pts
            previousId = frameId
        }
    }

    private fun elapsedUs(startNs: Long, endNs: Long) =
        ((endNs - startNs) / 1000).coerceIn(0, UInt.MAX_VALUE.toLong()).toUInt()
}
