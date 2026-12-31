package com.paddesk.client

import android.app.Application
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log
import androidx.lifecycle.AndroidViewModel
import com.paddesk.client.ffi.FfiDiscoveredHost
import com.paddesk.client.ffi.FfiDisplayReq
import com.paddesk.client.ffi.FfiException
import com.paddesk.client.ffi.PairingPinProvider
import com.paddesk.client.ffi.PadDeskClient
import com.paddesk.client.ffi.PadDeskSession
import java.io.File
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

internal enum class Resolution(val width: Int, val height: Int, val label: String) {
    NATIVE(2880, 1800, "2880×1800 · 原生 2.8K"),
    MEDIUM(2160, 1350, "2160×1350"),
    OFFICE(1920, 1200, "1920×1200 · 推荐办公"),
    HD(1920, 1080, "1920×1080"),
}

internal data class DisplayPreset(
    val resolution: Resolution = Resolution.OFFICE,
    val hertz: Int = 60,
    val hevc: Boolean = true,
    val bitrate: Int = 30,
) {
    fun request() = FfiDisplayReq(
        resolution.width.toUShort(),
        resolution.height.toUShort(),
        hertz.toUShort(),
        hevc,
        (bitrate * 1000).toUInt(),
        Build.MODEL,
    )
}

internal enum class ConnectionWork { IDLE, USB, CANCELING_USB, DISCOVERY, LAN }
internal data class ConnectionState(
    val work: ConnectionWork = ConnectionWork.IDLE,
    val preset: DisplayPreset = DisplayPreset(),
    val address: String = "",
    val linkedHostId: String? = null,
    val hosts: List<FfiDiscoveredHost> = emptyList(),
    val discovered: Boolean = false,
    val error: String? = null,
    val ready: Boolean = false,
    val pairingHost: String? = null,
)

internal class ConnectionModel(app: Application) : AndroidViewModel(app) {
    private val prefs = app.getSharedPreferences("connection", Application.MODE_PRIVATE)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private val nativeClient = lazy {
        PadDeskClient(File(app.filesDir, "client-state").absolutePath)
    }
    private val mutable = MutableStateFlow(
        ConnectionState(
            address = prefs.getString("address", "") ?: "",
            preset = DisplayPreset(
                resolution = Resolution.entries.firstOrNull {
                    it.name == prefs.getString("resolution", null)
                } ?: Resolution.OFFICE,
                hertz = prefs.getInt("hertz", 60),
                hevc = prefs.getBoolean("hevc", true),
                bitrate = prefs.getInt("bitrate", 30),
            ),
        ),
    )
    val state = mutable.asStateFlow()
    private var pending: PadDeskSession? = null
    private var pinAnswer: CompletableDeferred<String?>? = null
    private var disposed = false
    private var canceling = false

    fun preset(preset: DisplayPreset) {
        mutable.update { it.copy(preset = preset) }
        prefs.edit()
            .putString("resolution", preset.resolution.name)
            .putInt("hertz", preset.hertz)
            .putBoolean("hevc", preset.hevc)
            .putInt("bitrate", preset.bitrate)
            .apply()
    }

    fun address(value: String) {
        mutable.update { it.copy(address = value, linkedHostId = null) }
    }

    fun pairingLink(address: String, hostId: String) {
        mutable.update { it.copy(address = address, linkedHostId = hostId, error = null) }
    }

    fun invalidPairingLink() {
        mutable.update { it.copy(error = "配对链接无效，请从 PadDesk Host 重新获取。") }
    }

    fun answerPin(pin: String?) {
        pinAnswer?.complete(pin)
    }

    fun discover() = runOperation(ConnectionWork.DISCOVERY) { client ->
        val wifi = getApplication<Application>().getSystemService(WifiManager::class.java)
        val multicast = wifi?.createMulticastLock("paddesk-discovery")
        multicast?.acquire()
        try {
            val hosts = client.discoverHosts(1500u)
            mutable.update { it.copy(hosts = hosts, discovered = true) }
        } finally {
            multicast?.release()
        }
        null
    }

    fun listenUsb() = runOperation(ConnectionWork.USB) { client ->
        client.listenUsbAbstract("paddesk_usb", state.value.preset.request())
    }

    fun connectLan(address: String, hostId: String?, pin: String? = null) {
        val expectedHostId = hostId ?: prefs.getString("host_id", null).takeIf {
            address == prefs.getString("address", null)
        }
        runOperation(ConnectionWork.LAN) { client ->
            val provider = object : PairingPinProvider {
                override fun requestPin(hostName: String): String? = runBlocking(Dispatchers.Main) {
                    if (disposed) return@runBlocking null
                    val answer = CompletableDeferred<String?>()
                    pinAnswer = answer
                    mutable.update { it.copy(pairingHost = hostName) }
                    try {
                        withTimeoutOrNull(45_000) { answer.await() }
                    } finally {
                        pinAnswer = null
                        mutable.update { it.copy(pairingHost = null) }
                    }
                }
            }
            val session = client.connectLan(address, expectedHostId, pin, provider, state.value.preset.request())
            prefs.edit().putString("address", address).putString("host_id", expectedHostId).apply()
            mutable.update { it.copy(address = address) }
            session
        }
    }

    fun cancelUsb() {
        if (state.value.work != ConnectionWork.USB) return
        canceling = true
        mutable.update { it.copy(work = ConnectionWork.CANCELING_USB) }
        scope.launch {
            // FFI only cancels an already registered listener. Retry across thread startup.
            while (state.value.work == ConnectionWork.CANCELING_USB) {
                if (nativeClient.isInitialized()) nativeClient.value.cancelUsbListen()
                delay(50)
            }
        }
    }

    fun takeSession(): PadDeskSession? {
        val session = pending
        pending = null
        mutable.update { it.copy(ready = false) }
        return session
    }

    private fun runOperation(
        work: ConnectionWork,
        operation: (PadDeskClient) -> PadDeskSession?,
    ) {
        if (disposed || pending != null || state.value.work != ConnectionWork.IDLE) return
        mutable.update { it.copy(work = work, error = null) }
        scope.launch {
            try {
                val session = withContext(Dispatchers.IO) { operation(nativeClient.value) }
                if (session != null) {
                    if (disposed || canceling) {
                        withContext(Dispatchers.IO) { session.closeDisplay(true) }
                    } else {
                        pending = session
                        scope.launch {
                            delay(5_000)
                            if (pending === session) {
                                takeSession()
                                withContext(Dispatchers.IO) { session.closeDisplay(true) }
                            }
                        }
                    }
                }
            } catch (error: Exception) {
                if (!disposed && !canceling && error !is FfiException.UsbListenCanceled) {
                    val message = error.message?.takeIf { it.isNotBlank() } ?: error.javaClass.simpleName
                    mutable.update { it.copy(error = message.removePrefix("reason=")) }
                }
            } catch (error: LinkageError) {
                Log.e("PadDesk", "Native client initialization failed", error)
                mutable.update { it.copy(error = "无法加载 PadDesk 原生库") }
            } finally {
                canceling = false
                mutable.update { it.copy(work = ConnectionWork.IDLE, ready = pending != null) }
                if (disposed) closeClient()
            }
        }
    }

    override fun onCleared() {
        disposed = true
        answerPin(null)
        cancelUsb()
        if (state.value.work == ConnectionWork.IDLE) closeClient()
        super.onCleared()
    }

    private fun closeClient() {
        val session = takeSession()
        scope.launch(Dispatchers.IO) {
            try {
                session?.closeDisplay(true)
            } finally {
                if (nativeClient.isInitialized()) nativeClient.value.close()
                scope.cancel()
            }
        }
    }
}

internal fun PadDeskSession.closeDisplay(reclaimNow: Boolean) {
    try {
        disconnect(reclaimNow)
    } catch (error: Exception) {
        Log.w("PadDesk", "Disconnect could not be sent", error)
    } finally {
        close()
    }
}
