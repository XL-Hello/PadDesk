package com.paddesk.client

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsFocusedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.sizeIn
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    private val connections by viewModels<ConnectionModel>()
    private val scanner = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            connections.pairingLink(result.data?.getStringExtra(QrScannerActivity.PAIRING_URI).orEmpty())
        }
    }
    private val cameraPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) openScanner()
        else connections.showError("未授予相机权限。请在系统设置中允许相机权限，或手动输入电脑地址。")
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableMintSystemBars()
        window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        if (savedInstanceState == null) handlePairingIntent(intent)
        setContent {
            PadDeskTheme {
                val state by connections.state.collectAsStateWithLifecycle()
                val active by connections.activeSession.collectAsStateWithLifecycle()
                ConnectionScreen(state, active, connections, ::scan, { StreamActivity.open(this) })
            }
        }
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.RESUMED) {
                launch {
                    connections.state.collect { state ->
                        if (state.ready) {
                            connections.consumeStreamRequest()
                            StreamActivity.open(this@MainActivity)
                        }
                    }
                }
                while (true) {
                    delay(1_000)
                    ActiveSessionStore.checkConnection()
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        connections.foreground(true)
    }

    override fun onStop() {
        connections.foreground(false)
        super.onStop()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handlePairingIntent(intent)
    }

    private fun handlePairingIntent(intent: Intent) {
        if (intent.action == Intent.ACTION_VIEW) connections.pairingLink(intent.dataString.orEmpty())
    }

    private fun scan() {
        when {
            !packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY) ->
                connections.showError("此设备没有可用相机，请粘贴配对链接或输入电脑地址。")
            ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED ->
                openScanner()
            else -> cameraPermission.launch(Manifest.permission.CAMERA)
        }
    }

    private fun openScanner() = scanner.launch(Intent(this, QrScannerActivity::class.java))
}

internal fun ComponentActivity.enableMintSystemBars() {
    val bar = SystemBarStyle.dark(MintTokens.bgCanvas.toArgb())
    enableEdgeToEdge(statusBarStyle = bar, navigationBarStyle = bar)
}

@Composable
private fun ConnectionScreen(
    state: ConnectionState,
    active: ActiveSessionMeta?,
    model: ConnectionModel,
    onScan: () -> Unit,
    onResumeStream: () -> Unit,
) {
    val idle = state.work == ConnectionWork.IDLE && !state.ready
    Scaffold(containerColor = MintTokens.bgCanvas, modifier = Modifier.imePadding()) { insets ->
        BoxWithConstraints(Modifier.fillMaxSize().padding(insets)) {
            val wide = maxWidth >= 960.dp
            val margin = when {
                wide -> 32.dp
                maxWidth >= 600.dp -> 24.dp
                else -> 16.dp
            }
            Column(
                Modifier.align(Alignment.TopCenter).widthIn(max = if (wide) 1280.dp else 760.dp)
                    .fillMaxWidth().verticalScroll(rememberScrollState()).padding(margin),
                verticalArrangement = Arrangement.spacedBy(32.dp),
            ) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    MintEmblem()
                    Text("PadDesk 副屏", style = MintTokens.pageTitle)
                }
                val standby: @Composable () -> Unit = {
                    Column(verticalArrangement = Arrangement.spacedBy(24.dp)) {
                        StandbyPanel(state, active, idle, model, onResumeStream)
                        TrustedHosts(state, idle, model::revokeTrust)
                    }
                }
                val fallback: @Composable () -> Unit = {
                    FallbackPanel(state, active, idle, model, onScan)
                }
                if (wide) {
                    Row(horizontalArrangement = Arrangement.spacedBy(32.dp)) {
                        Column(Modifier.weight(1f)) { standby() }
                        Column(Modifier.weight(1f)) { fallback() }
                    }
                } else {
                    standby()
                    fallback()
                }
            }
        }
    }

    state.approval?.let { approval ->
        key(approval) {
            MintDialog("允许电脑连接？", { model.answerApproval(false) }) {
                MintBadge("! 需要授权", MintTokens.stateWarning)
                Text(approval.hostName, style = MintTokens.body)
                Text("请核对电脑端显示的 6 位验证码。信任后，此电脑可以直接连接此副屏。", style = MintTokens.caption,
                    color = MintTokens.textSecondary)
                Text(approval.code, style = MintTokens.pageTitle.copy(fontFamily = FontFamily.Monospace))
                val safeAction = androidx.compose.runtime.remember { FocusRequester() }
                MintButton("拒绝", { model.answerApproval(false) }, Modifier.fillMaxWidth().focusRequester(safeAction))
                MintButton("允许并信任此电脑", { model.answerApproval(true) }, Modifier.fillMaxWidth(), primary = true)
                androidx.compose.runtime.LaunchedEffect(safeAction) { safeAction.requestFocus() }
            }
        }
    }

    state.pairingHost?.let { host ->
        var pin by rememberSaveable(host) { mutableStateOf("") }
        MintDialog("与 $host 配对", model::cancelLan) {
            Text("输入电脑端显示的 6 位验证码。", style = MintTokens.body)
            MintField(
                "配对验证码", pin, { pin = it.filter { digit -> digit in '0'..'9' }.take(6) }, "6 位数字",
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
            )
            MintButton("取消", model::cancelLan, Modifier.fillMaxWidth())
            MintButton("配对", { model.answerPin(pin) }, Modifier.fillMaxWidth(), enabled = pin.length == 6, primary = true)
        }
    }
}

@Composable
private fun StandbyPanel(
    state: ConnectionState,
    active: ActiveSessionMeta?,
    idle: Boolean,
    model: ConnectionModel,
    onResumeStream: () -> Unit,
) {
    MintPanel {
        Row(
            Modifier.fillMaxWidth().heightIn(min = 56.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("副屏待命", Modifier.weight(1f), style = MintTokens.sectionTitle)
            val interaction = remember { MutableInteractionSource() }
            val focused by interaction.collectIsFocusedAsState()
            Switch(
                checked = state.standbyEnabled, onCheckedChange = model::setStandby,
                enabled = idle,
                interactionSource = interaction,
                modifier = Modifier.sizeIn(minWidth = 48.dp, minHeight = 48.dp).mintFocusRing(focused && idle).semantics {
                    contentDescription = "副屏待命"
                },
                colors = SwitchDefaults.colors(
                    checkedThumbColor = MintTokens.accentInk, checkedTrackColor = MintTokens.accentFill,
                    uncheckedThumbColor = MintTokens.textSecondary, uncheckedTrackColor = MintTokens.bgSurface,
                    uncheckedBorderColor = MintTokens.borderControl,
                ),
            )
        }
        when {
            active != null -> {
                MintBadge("✓ 已连接", MintTokens.stateSuccess)
                Text("${active.hostName} · ${if (active.isUsb) "USB" else "LAN"}", style = MintTokens.body)
                MintButton("继续投屏", onResumeStream, Modifier.fillMaxWidth(), enabled = idle, primary = true)
                MintButton("断开", model::disconnect, Modifier.fillMaxWidth(), enabled = idle)
            }
            state.approval != null -> MintBadge("! 需要授权", MintTokens.stateWarning)
            state.standbyError != null -> {
                MintBadge("! 无法待命", MintTokens.stateError)
                Text(state.standbyError, color = MintTokens.stateError, style = MintTokens.caption)
                if (state.capabilities?.codecs?.isEmpty() != true) {
                    MintButton("重试待命", { model.setStandby(true) }, enabled = idle)
                }
            }
            state.listening -> MintBadge("✓ 已就绪，等待电脑端连接", MintTokens.stateSuccess)
            !state.standbyEnabled -> MintBadge("Ⅱ 待命已暂停", MintTokens.textSecondary)
            state.capabilities == null -> MintBadge("… 正在检测显示能力", MintTokens.textSecondary)
            else -> MintBadge("… 正在处理连接", MintTokens.textSecondary)
        }

        state.capabilities?.let { caps ->
            InfoRow("本机设备名", caps.name)
            InfoRow("局域网 IPv4", state.lanIp ?: "未连接局域网")
            InfoRow(
                "硬件能力上限",
                "${caps.width} × ${caps.height} · ${caps.refreshHz} Hz · " +
                    caps.codecs.joinToString(" / ") { it.label }.ifEmpty { "无硬件解码器" },
            )
        }
        Text("画质与分辨率由电脑端统一设置。", color = MintTokens.textSecondary, style = MintTokens.caption)
    }
}

@Composable
private fun InfoRow(label: String, value: String) {
    Column(Modifier.fillMaxWidth().heightIn(min = 72.dp), verticalArrangement = Arrangement.spacedBy(4.dp, Alignment.CenterVertically)) {
        Text(label, color = MintTokens.textSecondary, style = MintTokens.caption)
        Text(value, style = MintTokens.body)
    }
}

@Composable
private fun TrustedHosts(state: ConnectionState, idle: Boolean, revoke: (TrustedHost) -> Unit) {
    MintPanel {
        Text("已信任的电脑", style = MintTokens.sectionTitle)
        if (state.trustedHosts.isEmpty()) {
            Text("首次通过局域网连接时，核对验证码并授权即可添加。", color = MintTokens.textSecondary, style = MintTokens.caption)
        }
        state.trustedHosts.forEach { host ->
            HorizontalDivider(color = MintTokens.borderSubtle)
            HostListRow(host.name ?: "电脑 ${host.id.take(8)}", host.id.take(8) + "…" + host.id.takeLast(4)) {
                MintButton("撤销信任", { revoke(host) }, enabled = idle, danger = true)
            }
        }
    }
}

@Composable
private fun FallbackPanel(
    state: ConnectionState,
    active: ActiveSessionMeta?,
    idle: Boolean,
    model: ConnectionModel,
    onScan: () -> Unit,
) {
    val canConnect = idle && state.capabilities?.codecs?.isNotEmpty() == true
    val lanConnecting = state.work == ConnectionWork.LAN || state.work == ConnectionWork.CANCELING_LAN
    MintPanel {
        Text("手动报到", style = MintTokens.sectionTitle)
        Text("电脑端找不到此副屏时，可扫码、查找电脑或输入地址。", color = MintTokens.textSecondary, style = MintTokens.caption)
        MintButton("扫码报到", onScan, Modifier.fillMaxWidth(), enabled = canConnect, primary = true)
        MintField(
            "电脑地址或配对链接", state.address, model::address, "192.168.1.10 或 paddesk://…",
            enabled = idle, error = state.addressError, keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
        )
        val canceling = state.work == ConnectionWork.CANCELING_LAN
        MintButton(
            if (lanConnecting) "取消连接" else "连接",
            if (lanConnecting) model::cancelLan else model::submitAddress,
            Modifier.fillMaxWidth(),
            enabled = canConnect || state.work == ConnectionWork.LAN,
            busyLabel = "正在取消连接".takeIf { canceling },
        )
        if (lanConnecting) {
            Text(if (canceling) "… 正在取消连接" else "… 正在连接电脑", color = MintTokens.textSecondary, style = MintTokens.caption)
        }
        state.error?.let { Text("! $it", color = MintTokens.stateError, style = MintTokens.caption) }
        HorizontalDivider(color = MintTokens.borderSubtle)
        Text("发现的电脑", style = MintTokens.sectionTitle)
        MintButton(
            "查找电脑", model::discover, enabled = idle,
            busyLabel = "正在查找电脑".takeIf { state.work == ConnectionWork.DISCOVERY },
        )
        if (state.work == ConnectionWork.DISCOVERY) {
            Text("… 正在查找电脑", color = MintTokens.textSecondary, style = MintTokens.caption)
        } else if (state.hosts.isEmpty()) {
            Text(
                if (state.discovered) "未找到电脑，请确认电脑端 PadDesk Host 已启动，或使用二维码及手动地址。"
                else "查找同一局域网内正在运行 PadDesk Host 的电脑。",
                color = MintTokens.textSecondary, style = MintTokens.caption,
            )
        }
        state.hosts.forEach { host ->
            HorizontalDivider(color = MintTokens.borderSubtle)
            val action = resolveHostRowAction(host.hostIdHex, host.address, active, state.connecting)
            val selected = action == HostRowAction.Disconnect
            val detail = when {
                selected -> "${host.address} · ✓ 已连接"
                action == HostRowAction.Cancel -> "${host.address} · … 正在连接"
                else -> host.address
            }
            HostListRow(host.hostName, detail) {
                MintButton(
                    action.label,
                    onClick = {
                        when (action) {
                            HostRowAction.Cancel -> model.cancelLan()
                            HostRowAction.Disconnect -> model.disconnect()
                            else -> model.connectLan(host.address, host.hostIdHex, host.hostName)
                        }
                    },
                    enabled = when (action) {
                        HostRowAction.Cancel -> !canceling
                        HostRowAction.Disconnect -> idle
                        else -> canConnect
                    },
                    busyLabel = "正在取消连接".takeIf { action == HostRowAction.Cancel && canceling },
                    selected = selected,
                )
            }
        }
    }
}

@Composable
private fun HostListRow(title: String, detail: String, action: @Composable () -> Unit) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = 72.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(title, style = MintTokens.body)
            Text(detail, color = MintTokens.textSecondary, style = MintTokens.caption)
        }
        action()
    }
}
