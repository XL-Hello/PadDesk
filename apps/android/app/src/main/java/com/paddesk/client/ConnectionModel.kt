package com.paddesk.client

import android.app.Application
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.util.Log
import androidx.lifecycle.AndroidViewModel
import com.paddesk.client.ffi.FfiDiscoveredHost
import com.paddesk.client.ffi.FfiException
import com.paddesk.client.ffi.HostApprovalProvider
import com.paddesk.client.ffi.PadDeskClient
import com.paddesk.client.ffi.PadDeskSession
import com.paddesk.client.ffi.PairingPinProvider
import java.io.File
import java.net.Inet4Address
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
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

internal enum class ConnectionWork { IDLE, DISCOVERY, LAN, CANCELING_LAN, DISCONNECT, TRUST }
internal data class Approval(val hostName: String, val code: String)
internal data class TrustedHost(val id: String, val name: String?)
internal data class ConnectionState(
    val work: ConnectionWork = ConnectionWork.IDLE,
    val capabilities: DeviceCapabilities? = null,
    val lanIp: String? = null,
    val standbyEnabled: Boolean = true,
    val listening: Boolean = false,
    val standbyError: String? = null,
    val approval: Approval? = null,
    val trustedHosts: List<TrustedHost> = emptyList(),
    val address: String = "",
    val hosts: List<FfiDiscoveredHost> = emptyList(),
    val discovered: Boolean = false,
    val error: String? = null,
    val addressError: String? = null,
    val ready: Boolean = false,
    val pairingHost: String? = null,
    val connecting: LanTarget? = null,
)

internal class ConnectionModel(app: Application) : AndroidViewModel(app) {
    private val prefs = app.getSharedPreferences("connection", Application.MODE_PRIVATE)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private val stateDir = File(app.filesDir, "client-state").absolutePath
    private val nativeClient = lazy { PadDeskClient(stateDir) }
    private val mutable = MutableStateFlow(ConnectionState(address = prefs.getString("address", "").orEmpty()))
    val state = mutable.asStateFlow()
    val activeSession = ActiveSessionStore.state

    private var foreground = false
    private var disposed = false
    private var standby: Job? = null
    @Volatile private var standbyClient: PadDeskClient? = null
    private var standbyToken: Any? = null
    private var lanIpMonitor: Job? = null
    private var pinAnswer: CompletableDeferred<String?>? = null
    private var approvalAnswer: CompletableDeferred<Boolean>? = null

    init {
        scope.launch {
            try {
                detectCapabilities()
                refreshTrust()
            } catch (error: Exception) {
                if (state.value.capabilities == null) mutable.update { it.copy(standbyError = error.description()) }
                else showError(error.description())
            } catch (error: LinkageError) {
                reportNativeFailure(error)
            }
        }
        scope.launch {
            activeSession.collect { reconcileStandby() }
        }
    }

    private suspend fun detectCapabilities(): DeviceCapabilities {
        state.value.capabilities?.let { return it }
        val caps = withContext(Dispatchers.IO) { DeviceCapabilities.detect(getApplication()) }
        mutable.update {
            it.copy(capabilities = caps, standbyError = if (caps.codecs.isEmpty()) "此设备没有可用的 HEVC 或 H.264 硬件解码器。" else null)
        }
        reconcileStandby()
        return caps
    }

    fun foreground(value: Boolean) {
        foreground = value
        if (value && lanIpMonitor == null) {
            lanIpMonitor = scope.launch {
                while (true) {
                    val ip = withContext(Dispatchers.IO) { localIpv4() }
                    mutable.update { it.copy(lanIp = ip) }
                    delay(2_000)
                }
            }
        } else if (!value) {
            lanIpMonitor?.cancel()
            lanIpMonitor = null
        }
        reconcileStandby()
    }

    fun setStandby(enabled: Boolean) {
        mutable.update { it.copy(standbyEnabled = enabled, standbyError = null) }
        if (enabled && state.value.capabilities == null) {
            scope.launch {
                try {
                    detectCapabilities()
                } catch (error: Exception) {
                    mutable.update { it.copy(standbyError = error.description()) }
                }
            }
        } else {
            reconcileStandby()
        }
    }

    private fun wantsStandby() = foreground && !disposed && state.value.run {
        standbyEnabled && standbyError == null && capabilities?.codecs?.isNotEmpty() == true &&
            work == ConnectionWork.IDLE && !ready && activeSession.value == null
    }

    private fun reconcileStandby() {
        if (wantsStandby()) {
            if (standby == null) startStandby(checkNotNull(state.value.capabilities))
        } else {
            stopStandby()
        }
    }

    private fun startStandby(caps: DeviceCapabilities) {
        val token = Any()
        standbyToken = token
        mutable.update { it.copy(listening = true) }
        standby = scope.launch {
            try {
                val session = withContext(Dispatchers.IO) {
                    // A LAN session retains the listener's QUIC endpoint. Give
                    // standby its own runtime so releasing that session also
                    // releases its port before the next listener binds.
                    PadDeskClient(stateDir).use { listener ->
                        standbyClient = listener
                        try {
                            withMulticast("paddesk-standby") {
                                listener.startStandby(47892u, caps.toFfi(), approvalProvider(token))
                            }
                        } finally {
                            standbyClient = null
                        }
                    }
                }
                adoptSession(session, accept = standbyToken === token && wantsStandby())
            } catch (_: FfiException.StandbyCancelled) {
                // Leaving the page, pausing or a fallback action stopped the listener.
            } catch (error: Exception) {
                if (standbyToken === token) mutable.update { it.copy(standbyError = error.description()) }
            } catch (error: LinkageError) {
                reportNativeFailure(error)
                mutable.update { it.copy(standbyError = "无法加载 PadDesk 原生库") }
            } finally {
                answerApproval(false)
                standbyToken = null
                standby = null
                mutable.update { it.copy(listening = false, approval = null) }
                if (disposed && state.value.work == ConnectionWork.IDLE) closeClient()
                else reconcileStandby()
            }
        }
    }

    private fun stopStandby() {
        val running = standby ?: return
        if (standbyToken == null) return
        standbyToken = null
        answerApproval(false)
        mutable.update { it.copy(listening = false, approval = null) }
        scope.launch {
            // Cancel can arrive before the blocking FFI call has registered its token.
            while (running.isActive) {
                try {
                    standbyClient?.cancelStandby()
                } catch (_: IllegalStateException) {
                    // The blocking call returned and closed this client.
                }
                delay(50)
            }
        }
    }

    private fun approvalProvider(token: Any) = object : HostApprovalProvider {
        override fun approveHost(hostName: String, verificationCode: String): Boolean = runBlocking(Dispatchers.Main) {
            if (standbyToken !== token || !wantsStandby()) return@runBlocking false
            val answer = CompletableDeferred<Boolean>()
            approvalAnswer = answer
            mutable.update { it.copy(approval = Approval(hostName, verificationCode)) }
            try {
                withTimeoutOrNull(45_000) { answer.await() } == true
            } finally {
                if (approvalAnswer === answer) {
                    approvalAnswer = null
                    mutable.update { it.copy(approval = null) }
                }
            }
        }
    }

    fun answerApproval(allowed: Boolean) {
        approvalAnswer?.complete(allowed)
    }

    fun address(value: String) {
        mutable.update { it.copy(address = value, addressError = null) }
    }

    fun submitAddress() {
        val value = state.value.address.trim()
        when {
            value.isEmpty() -> mutable.update { it.copy(addressError = "请输入电脑的 IP 地址或配对链接。") }
            value.startsWith("paddesk:", ignoreCase = true) -> pairingLink(value)
            else -> connectLan(value, null)
        }
    }

    fun pairingLink(uri: String) {
        address(uri)
        val target = parsePairingLink(uri)
        if (target == null) {
            mutable.update { it.copy(addressError = "配对链接无效，请从 PadDesk Host 重新获取。") }
        } else {
            connectLan(target.address, target.hostId, target.name)
        }
    }

    fun showError(message: String) {
        mutable.update { it.copy(error = message) }
    }

    fun answerPin(pin: String?) {
        pinAnswer?.complete(pin)
    }

    fun discover() = runOperation(ConnectionWork.DISCOVERY) {
        val hosts = withContext(Dispatchers.IO) {
            withMulticast("paddesk-discovery") { nativeClient.value.discoverHosts(1500u) }
        }
        mutable.update { it.copy(hosts = hosts, discovered = true) }
    }

    fun connectLan(address: String, hostId: String?, name: String? = null) {
        val expectedHostId = hostId ?: prefs.getString("host_id", null).takeIf {
            address == prefs.getString("address", null)
        }
        val target = LanTarget(address, expectedHostId, name)
        if (disposed || state.value.work != ConnectionWork.IDLE || state.value.ready) return
        val active = activeSession.value
        if (active != null && !active.isUsb && target.matches(active.hostIdHex, active.address)) {
            mutable.update { it.copy(ready = true, error = null) }
            return
        }
        runOperation(ConnectionWork.LAN, target) {
            val caps = detectCapabilities()
            check(caps.codecs.isNotEmpty()) { "此设备没有可用的硬件视频解码器。" }
            if (state.value.work != ConnectionWork.LAN) return@runOperation
            ActiveSessionStore.disconnect()
            if (state.value.work != ConnectionWork.LAN) return@runOperation
            val provider = object : PairingPinProvider {
                override fun requestPin(hostName: String): String? = runBlocking(Dispatchers.Main) {
                    if (disposed || state.value.work != ConnectionWork.LAN || state.value.connecting !== target) {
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
            val session = withContext(Dispatchers.IO) {
                nativeClient.value.connectLanWithCapabilities(
                    address, expectedHostId, null, provider, caps.fallbackOffer(), caps.toFfi(),
                )
            }
            adoptSession(session, !disposed && state.value.work == ConnectionWork.LAN, target)
        }
    }

    private suspend fun adoptSession(session: PadDeskSession, accept: Boolean, target: LanTarget? = null) {
        var published = false
        try {
            if (!accept) return
            val entry = ActiveSession(session, session.sessionInfo())
            published = ActiveSessionStore.publish(entry)
            if (!published) return
            if (!entry.meta.isUsb) {
                val editor = prefs.edit().putString("name_${entry.meta.hostIdHex}", entry.meta.hostName)
                if (target != null) {
                    editor.putString("address", target.address).putString("host_id", entry.meta.hostIdHex)
                }
                editor.apply()
            }
            mutable.update { it.copy(ready = true) }
            refreshTrust()
        } finally {
            if (!published) withContext(Dispatchers.IO) { session.closeDisplay(true) }
        }
    }

    fun cancelLan() {
        if (state.value.work != ConnectionWork.LAN) return
        mutable.update { it.copy(work = ConnectionWork.CANCELING_LAN) }
        answerPin(null)
        scope.launch {
            while (state.value.work == ConnectionWork.CANCELING_LAN) {
                if (nativeClient.isInitialized()) nativeClient.value.cancelLanConnect()
                delay(50)
            }
        }
    }

    fun consumeStreamRequest() {
        mutable.update { it.copy(ready = false) }
    }

    fun disconnect() = runOperation(ConnectionWork.DISCONNECT) { ActiveSessionStore.disconnect() }

    fun revokeTrust(host: TrustedHost) = runOperation(ConnectionWork.TRUST) {
        withContext(Dispatchers.IO) { nativeClient.value.revokeTrustedHost(host.id) }
        prefs.edit().remove("name_${host.id.take(16)}").apply()
        refreshTrust()
    }

    private suspend fun refreshTrust() {
        val hosts = withContext(Dispatchers.IO) { nativeClient.value.listTrustedHosts() }
        mutable.update { it.copy(trustedHosts = hosts.map { host ->
            TrustedHost(host.hostIdHex, prefs.getString("name_${host.hostIdHex.take(16)}", null))
        }) }
    }

    private fun runOperation(work: ConnectionWork, target: LanTarget? = null, operation: suspend () -> Unit) {
        if (disposed || state.value.ready || state.value.work != ConnectionWork.IDLE) return
        mutable.update { it.copy(work = work, error = null, addressError = null, connecting = target) }
        stopStandby()
        scope.launch {
            try {
                standby?.join()
                if (!disposed && state.value.work == work) operation()
            } catch (error: Exception) {
                if (!disposed && state.value.work == work && error !is FfiException.Cancelled) {
                    val message = error.description()
                    if (work == ConnectionWork.LAN && error is FfiException.InvalidArgument && message.startsWith("address")) {
                        mutable.update { it.copy(addressError = "请输入有效的电脑 IP 地址，可附带端口。") }
                    } else {
                        showError(when {
                            work != ConnectionWork.LAN -> message
                            "QUIC connection" in message && "timed out" in message ->
                                "连接 ${target?.address} 超时。请确认两台设备在同一局域网，且电脑允许入站 UDP 47890。"
                            "pairing PIN was not provided" in message -> "配对已取消或等待验证码超时。"
                            else -> "局域网连接失败（$message），请检查地址和电脑端后重试。"
                        })
                    }
                }
            } catch (error: LinkageError) {
                reportNativeFailure(error)
            } finally {
                mutable.update { it.copy(work = ConnectionWork.IDLE, connecting = null, pairingHost = null) }
                if (disposed) closeClient() else reconcileStandby()
            }
        }
    }

    private fun <T> withMulticast(tag: String, action: () -> T): T {
        val wifi = getApplication<Application>().getSystemService(WifiManager::class.java)
        val lock = wifi?.createMulticastLock(tag)
        lock?.acquire()
        return try { action() } finally { lock?.release() }
    }

    @Suppress("DEPRECATION") // Include Wi-Fi/Ethernet even when cellular or a VPN is the default route.
    private fun localIpv4(): String? {
        val manager = getApplication<Application>().getSystemService(ConnectivityManager::class.java)
        return manager.allNetworks.asSequence().filter { network ->
            manager.getNetworkCapabilities(network)?.let {
                it.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) || it.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
            } == true
        }.flatMap { manager.getLinkProperties(it)?.linkAddresses.orEmpty().asSequence() }
            .map { it.address }.filterIsInstance<Inet4Address>()
            .firstOrNull { !it.isLoopbackAddress && !it.isLinkLocalAddress }?.hostAddress
    }

    private fun reportNativeFailure(error: LinkageError) {
        Log.e("PadDesk", "Native client initialization failed", error)
        showError("无法加载 PadDesk 原生库")
    }

    override fun onCleared() {
        disposed = true
        foreground(false)
        answerPin(null)
        cancelLan()
        if (standby == null && state.value.work == ConnectionWork.IDLE) closeClient()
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

private fun Exception.description() = message?.takeIf { it.isNotBlank() }?.removePrefix("reason=") ?: javaClass.simpleName

internal fun PadDeskSession.closeDisplay(reclaimNow: Boolean) {
    try {
        disconnect(reclaimNow)
    } catch (error: Exception) {
        Log.w("PadDesk", "Disconnect could not be sent", error)
    } finally {
        close()
    }
}
