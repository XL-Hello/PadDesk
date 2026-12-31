package com.paddesk.client

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.camera.core.CameraSelector
import androidx.camera.core.CameraState
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.MultiFormatReader
import com.google.zxing.NotFoundException
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

class QrScannerActivity : ComponentActivity() {
    private val analysisExecutor = Executors.newSingleThreadExecutor()
    private val resultSent = AtomicBoolean(false)
    private var provider: ProcessCameraProvider? = null
    private var preview: Preview? = null
    private var analysis: ImageAnalysis? = null
    private var error by mutableStateOf<String?>(null)
    private var otherCode by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableMintSystemBars()
        setContent {
            PadDeskTheme {
                Scaffold(containerColor = MintTokens.bgCanvas) { insets ->
                    Column(Modifier.fillMaxSize().padding(insets)) {
                        RowHeader()
                        Box(Modifier.weight(1f).fillMaxWidth()) {
                            AndroidView(
                                factory = { context ->
                                    PreviewView(context).apply {
                                        implementationMode = PreviewView.ImplementationMode.COMPATIBLE
                                        startCamera(this)
                                    }
                                },
                                modifier = Modifier.fillMaxSize(),
                            )
                            if (error == null) {
                                Box(
                                    Modifier.align(Alignment.Center).size(184.dp)
                                        .border(2.dp, MintTokens.accentFill, MintTokens.panel),
                                )
                            }
                        }
                        Column(
                            Modifier.fillMaxWidth().background(MintTokens.bgRaised).padding(16.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text(
                                error?.let { "! $it" } ?: if (otherCode) "请扫描电脑端 PadDesk Host 显示的配对码。" else "将配对二维码对准扫描框。",
                                style = MintTokens.caption,
                                color = if (error == null) MintTokens.textSecondary else MintTokens.stateError,
                            )
                            MintButton("取消", { finish() }, Modifier.align(Alignment.End))
                        }
                    }
                }
            }
        }
    }

    @androidx.compose.runtime.Composable
    private fun RowHeader() {
        androidx.compose.foundation.layout.Row(
            Modifier.fillMaxWidth().heightIn(min = 56.dp).padding(horizontal = 16.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            MintEmblem()
            Text("扫码报到", style = MintTokens.pageTitle)
        }
    }

    private fun startCamera(view: PreviewView) {
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            error = "请在系统设置中允许 PadDesk 使用相机。"
            return
        }
        val main = ContextCompat.getMainExecutor(this)
        val camera = ProcessCameraProvider.getInstance(this)
        camera.addListener({
            if (isDestroyed || isFinishing) return@addListener
            try {
                val cameraProvider = camera.get().also { provider = it }
                val reader = MultiFormatReader().apply {
                    setHints(mapOf(DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE)))
                }
                val livePreview = Preview.Builder().build().also {
                    preview = it
                    it.setSurfaceProvider(view.surfaceProvider)
                }
                val imageAnalysis = ImageAnalysis.Builder()
                    .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                    .setOutputImageFormat(ImageAnalysis.OUTPUT_IMAGE_FORMAT_YUV_420_888)
                    .build().also { analysis = it }
                var lastInvalidCode: String? = null
                imageAnalysis.setAnalyzer(analysisExecutor) { image ->
                    try {
                        if (!resultSent.get()) {
                            val code = reader.decodeWithState(BinaryBitmap(HybridBinarizer(image.luminance()))).text
                            val valid = parsePairingLink(code) != null
                            if (valid && resultSent.compareAndSet(false, true)) {
                                main.execute {
                                    if (!isDestroyed && !isFinishing) {
                                        setResult(RESULT_OK, Intent().putExtra(PAIRING_URI, code))
                                        finish()
                                    }
                                }
                            } else if (!valid && lastInvalidCode != code) {
                                lastInvalidCode = code
                                main.execute { otherCode = true }
                            }
                        }
                    } catch (_: NotFoundException) {
                        // Most camera frames have no readable QR code.
                    } finally {
                        reader.reset()
                        image.close()
                    }
                }
                val selector = if (cameraProvider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA)) {
                    CameraSelector.DEFAULT_BACK_CAMERA
                } else CameraSelector.DEFAULT_FRONT_CAMERA
                cameraProvider.bindToLifecycle(this, selector, livePreview, imageAnalysis).cameraInfo.cameraState.observe(this) {
                    if (it.error != null) error = "相机暂不可用，请关闭其他正在使用相机的应用。"
                    else if (it.type == CameraState.Type.OPEN) error = null
                }
            } catch (failure: Exception) {
                Log.w("PadDesk", "Could not open QR camera", failure)
                error = "无法打开相机，请检查相机权限后重试。"
            }
        }, main)
    }

    override fun onDestroy() {
        analysis?.clearAnalyzer()
        provider?.unbind(*listOfNotNull(preview, analysis).toTypedArray())
        analysisExecutor.shutdown()
        super.onDestroy()
    }

    companion object {
        internal const val PAIRING_URI = "com.paddesk.client.PAIRING_URI"
    }
}

private fun ImageProxy.luminance(): PlanarYUVLuminanceSource {
    // CameraX ImageAnalysis defaults to YUV_420_888. Copy only the cropped Y plane,
    // stripping padding between rows and leaving the chroma planes untouched.
    val y = planes[0]
    val buffer = y.buffer.duplicate()
    val start = buffer.position()
    val crop = cropRect
    val width = crop.width()
    val height = crop.height()
    val pixels = ByteArray(width * height)
    for (row in 0 until height) {
        val offset = start + (crop.top + row) * y.rowStride + crop.left * y.pixelStride
        if (y.pixelStride == 1) {
            buffer.position(offset)
            buffer.get(pixels, row * width, width)
        } else {
            for (col in 0 until width) pixels[row * width + col] = buffer.get(offset + col * y.pixelStride)
        }
    }
    return PlanarYUVLuminanceSource(pixels, width, height, 0, 0, width, height, false)
}
