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

internal enum class ConnectionWork { IDLE, USB, CANCELING_USB, DISCOVERY, LAN, CANCELING_LAN, DISCONNECT }
internal data class ConnectionState(
    val work: ConnectionWork = ConnectionWork.IDLE,
    val preset: DisplayPreset = DisplayPreset(),
    val address: String = "",
    val linkedHostId: String? = null,
    val linkedHostName: String? = null,
    val pairingUri: String = "",
    val hosts: List<FfiDiscoveredHost> = emptyList(),
    val discovered: Boolean = false,
    val error: String? = null,
    val ready: Boolean = false,
    val pairingHost: String? = null,
    val connecting: LanTarget? = null,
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
    val activeSession = ActiveSessionStore.state
    private var pinAnswer: CompletableDeferred<String?>? = null
    private var disposed = false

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
        mutable.update { it.copy(address = value, linkedHostId = null, linkedHostName = null, pairingUri = "") }
    }

    fun pairingLink(uri: String, connect: Boolean = false) {
        val target = parsePairingLink(uri)
        if (state.value.work != ConnectionWork.IDLE) {
            showError("请先完成或取消当前连接操作。")
            return
        }
        if (target == null) {
            mutable.update { it.copy(pairingUri = uri, linkedHostId = null, linkedHostName = null) }
            if (connect) showError("配对链接无效，请从 PadDesk Host 重新获取。")
            return
        }
        mutable.update {
            it.copy(
                address = target.address, linkedHostId = target.hostId, linkedHostName = target.name,
                pairingUri = uri, error = null,
            )
        }
        if (connect) connectLan(target.address, target.hostId, target.name)
    }

    fun showError(message: String) {
        mutable.update { it.copy(error = message) }
    }

    fun answerPin(pin: String?) {
        pinAnswer?.complete(pin)
    }

    fun discover() = runOperation(ConnectionWork.DISCOVERY) {
        val hosts = withContext(Dispatchers.IO) {
            val wifi = getApplication<Application>().getSystemService(WifiManager::class.java)
            val multicast = wifi?.createMulticastLock("paddesk-discovery")
            multicast?.acquire()
            try {
                nativeClient.value.discoverHosts(1500u)
            } finally {
                multicast?.release()
            }
        }
        mutable.update { it.copy(hosts = hosts, discovered = true) }
        null
    }

    fun listenUsb() = runOperation(ConnectionWork.USB) {
        ActiveSessionStore.disconnect()
        if (!disposed && state.value.work == ConnectionWork.USB) {
            withContext(Dispatchers.IO) {
                nativeClient.value.listenUsbAbstract("paddesk_usb", state.value.preset.request())
            }
        } else null
    }

    fun connectLan(address: String, hostId: String?, name: String? = null) {
        if (disposed || state.value.work != ConnectionWork.IDLE || state.value.ready) return
        val expectedHostId = hostId ?: prefs.getString("host_id", null).takeIf {
            address == prefs.getString("address", null)
        }
        val target = LanTarget(address, expectedHostId, name)
        val active = activeSession.value
        if (active != null && !active.isUsb && target.matches(active.hostIdHex, active.address)) {
            mutable.update { it.copy(ready = true, error = null) }
            return
        }
        runOperation(ConnectionWork.LAN, target) {
            ActiveSessionStore.disconnect()
            if (disposed || state.value.work != ConnectionWork.LAN) return@runOperation null
            val provider = object : PairingPinProvider {
                override fun requestPin(hostName: String): String? = runBlocking(Dispatchers.Main) {
                    val operation = state.value
                    if (disposed || operation.work != ConnectionWork.LAN || operation.connecting !== target) {
                        return@runBlocking null
                    }
                    val answer = CompletableDeferred<String?>()
                    pinAnswer = answer
                    mutable.update { it.copy(pairingHost = hostName) }
                    try {
                        withTimeoutOrNull(45_000) { answer.await() }
                    } finally {
                        if (pinAnswer === answer) {
                            pinAnswer = null
                            mutable.update { it.copy(pairingHost = null) }
                        }
                    }
                }
            }
            withContext(Dispatchers.IO) {
                nativeClient.value.connectLan(address, expectedHostId, null, provider, state.value.preset.request())
            }
        }
    }

    fun cancelUsb() = cancel(ConnectionWork.USB, ConnectionWork.CANCELING_USB, PadDeskClient::cancelUsbListen)

    fun cancelLan() = cancel(ConnectionWork.LAN, ConnectionWork.CANCELING_LAN, PadDeskClient::cancelLanConnect)

    private fun cancel(work: ConnectionWork, canceling: ConnectionWork, signal: (PadDeskClient) -> Unit) {
        if (state.value.work != work) return
        mutable.update { it.copy(work = canceling) }
        if (nativeClient.isInitialized()) signal(nativeClient.value)
        answerPin(null)
        scope.launch {
            // The call may have reached Kotlin before the native operation registered its cancellation.
            while (state.value.work == canceling) {
                delay(50)
                if (state.value.work == canceling && nativeClient.isInitialized()) signal(nativeClient.value)
            }
        }
    }

    fun consumeStreamRequest() {
        mutable.update { it.copy(ready = false) }
    }

    fun disconnect() = runOperation(ConnectionWork.DISCONNECT) {
        ActiveSessionStore.disconnect()
        null
    }

    private fun runOperation(
        work: ConnectionWork,
        target: LanTarget? = null,
        operation: suspend () -> PadDeskSession?,
    ) {
        if (disposed || state.value.ready || state.value.work != ConnectionWork.IDLE) return
        mutable.update { it.copy(work = work, error = null, connecting = target) }
        scope.launch {
            var ready = false
            try {
                val session = operation()
                if (session != null) {
                    try {
                        val active = ActiveSession(session, session.sessionInfo())
                        if (!disposed && state.value.work == work) ready = ActiveSessionStore.publish(active)
                        if (ready && target != null) {
                            prefs.edit().putString("address", target.address)
                                .putString("host_id", active.meta.hostIdHex).apply()
                            mutable.update { current ->
                                val sameLink = current.address == target.address && current.linkedHostId == target.hostId
                                current.copy(
                                    address = target.address, linkedHostId = target.hostId, linkedHostName = target.name,
                                    pairingUri = current.pairingUri.takeIf { sameLink }.orEmpty(),
                                )
                            }
                        }
                    } finally {
                        if (!ready) withContext(Dispatchers.IO) { session.closeDisplay(true) }
                    }
                }
            } catch (error: Exception) {
                if (!disposed && state.value.work == work &&
                    error !is FfiException.UsbListenCanceled && error !is FfiException.Cancelled) {
                    val message = error.message?.takeIf { it.isNotBlank() } ?: error.javaClass.simpleName
                    showError(when {
                        work != ConnectionWork.LAN -> message.removePrefix("reason=")
                        "QUIC connection" in message && "timed out" in message ->
                            "连接 ${target?.address} 超时（8 秒）。请确认两台设备在同一局域网，Windows 防火墙允许入站 UDP 47890。"
                        "pairing PIN was not provided" in message -> "配对已取消或等待 PIN 超时。"
                        "negotiation or pairing" in message && "timed out" in message -> "主机协商或配对超时，请重试。"
                        else -> "局域网连接失败：${message.removePrefix("reason=").removePrefix("LAN connection failed: ")}"
                    })
                }
            } catch (error: LinkageError) {
                Log.e("PadDesk", "Native client initialization failed", error)
                mutable.update { it.copy(error = "无法加载 PadDesk 原生库") }
            } finally {
                mutable.update { it.copy(work = ConnectionWork.IDLE, ready = ready, connecting = null, pairingHost = null) }
                if (disposed) closeClient()
            }
        }
    }

    override fun onCleared() {
        disposed = true
        answerPin(null)
        cancelUsb()
        cancelLan()
        if (state.value.work == ConnectionWork.IDLE) closeClient()
        super.onCleared()
    }

    private fun closeClient() {
        scope.launch(Dispatchers.IO) {
            try {
                if (nativeClient.isInitialized()) nativeClient.value.close()
            } finally {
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
