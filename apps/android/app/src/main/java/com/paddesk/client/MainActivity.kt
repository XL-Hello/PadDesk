package com.paddesk.client

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ArrowDropDown
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import com.paddesk.client.ffi.FfiDiscoveredHost
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    private val connections by viewModels<ConnectionModel>()
    private val scanner = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            connections.pairingLink(result.data?.getStringExtra(QrScannerActivity.PAIRING_URI).orEmpty(), connect = true)
        }
    }
    private val cameraPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) openScanner()
        else connections.showError("未授予相机权限。可在系统设置中允许 PadDesk 使用相机，或手动输入主机地址。")
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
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

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handlePairingIntent(intent)
    }

    private fun handlePairingIntent(intent: Intent) {
        if (intent.action == Intent.ACTION_VIEW) connections.pairingLink(intent.dataString.orEmpty(), connect = true)
    }

    private fun scan() {
        when {
            !packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY) ->
                connections.showError("此设备没有可用相机，请粘贴配对链接或输入主机地址。")
            ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED ->
                openScanner()
            else -> cameraPermission.launch(Manifest.permission.CAMERA)
        }
    }

    private fun openScanner() = scanner.launch(Intent(this, QrScannerActivity::class.java))
}

@Composable
internal fun PadDeskTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = darkColorScheme(
            primary = Color(0xFF9ACCFB),
            surface = Color(0xFF101318),
            background = Color(0xFF101318),
        ),
        content = content,
    )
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
    val cancelingLan = state.work == ConnectionWork.CANCELING_LAN
    val connections: @Composable () -> Unit = {
        if (active != null) {
            Panel("当前连接") {
                Text(active.hostName, style = MaterialTheme.typography.titleMedium)
                Text(listOf(if (active.isUsb) "USB" else "LAN", active.address).filter { it.isNotBlank() }.joinToString(" · "))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(onResumeStream, enabled = idle) { Text("继续投屏") }
                    OutlinedButton(model::disconnect, enabled = idle) { Text("断开") }
                }
            }
        }
        Panel("USB 直连") {
            when (state.work) {
                ConnectionWork.USB, ConnectionWork.CANCELING_USB -> {
                    Text("正在监听 USB 通道 localabstract:paddesk_usb，请插线并保持电脑端 PadDesk-Host 运行")
                    OutlinedButton(model::cancelUsb, enabled = state.work == ConnectionWork.USB) {
                        Text(if (state.work == ConnectionWork.USB) "取消等待" else "正在取消…")
                    }
                }
                else -> Button(model::listenUsb, enabled = idle && active?.isUsb != true) {
                    Text(if (active != null && !active.isUsb) "切换到 USB" else "等待 USB 连接")
                }
            }
        }
        Panel("局域网") {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(onScan, enabled = idle) { Text("扫码连接") }
                OutlinedButton(model::discover, enabled = idle) {
                    Text(if (state.work == ConnectionWork.DISCOVERY) "正在发现…" else "发现 PadDesk 主机")
                }
            }
            if (state.discovered && state.hosts.isEmpty()) Text("未发现主机，可输入 IP 地址连接。")
            state.hosts.forEach { host ->
                val action = resolveHostRowAction(host.hostIdHex, host.address, active, state.connecting)
                HostRow(host, action, active, idle || action == HostRowAction.Cancel && !cancelingLan, cancelingLan) {
                    when (action) {
                        HostRowAction.Connect, HostRowAction.Switch -> model.connectLan(host.address, host.hostIdHex, host.hostName)
                        HostRowAction.Cancel -> model.cancelLan()
                        HostRowAction.Disconnect -> model.disconnect()
                    }
                }
            }
            OutlinedTextField(
                value = state.pairingUri,
                onValueChange = { model.pairingLink(it) },
                enabled = idle,
                label = { Text("粘贴配对链接 / URI") },
                isError = state.pairingUri.isNotBlank() && state.linkedHostId == null,
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = state.address,
                onValueChange = model::address,
                enabled = idle,
                label = { Text("主机 IP 或 IP:端口") },
                placeholder = { Text("192.168.1.20:47890") },
                supportingText = state.linkedHostName?.let { name -> { Text(name) } },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            if (state.work == ConnectionWork.LAN || cancelingLan) {
                Text(if (cancelingLan) "正在取消连接…" else "正在连接 ${state.connecting?.address.orEmpty()}…")
                OutlinedButton(model::cancelLan, enabled = !cancelingLan) { Text("取消连接") }
            } else {
                Button(
                    onClick = { model.connectLan(state.address.trim(), state.linkedHostId, state.linkedHostName) },
                    enabled = idle && state.address.isNotBlank() &&
                        (state.pairingUri.isBlank() || state.linkedHostId != null),
                ) { Text("连接") }
            }
        }
    }

    Scaffold { insets ->
        Column(
            Modifier.fillMaxSize().padding(insets).padding(horizontal = 24.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("PadDesk", Modifier.padding(top = 16.dp), style = MaterialTheme.typography.headlineMedium)
            state.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            BoxWithConstraints(Modifier.weight(1f).fillMaxWidth()) {
                if (maxWidth >= 720.dp) {
                    Row(Modifier.fillMaxSize(), horizontalArrangement = Arrangement.spacedBy(16.dp)) {
                        Column(
                            Modifier.weight(1.25f).verticalScroll(rememberScrollState()).padding(bottom = 16.dp),
                            verticalArrangement = Arrangement.spacedBy(12.dp),
                        ) { connections() }
                        Column(
                            Modifier.weight(1f).verticalScroll(rememberScrollState()).padding(bottom = 16.dp),
                        ) { Presets(state.preset, idle, model::preset) }
                    }
                } else {
                    Column(
                        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = 16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        connections()
                        Presets(state.preset, idle, model::preset)
                    }
                }
            }
        }
    }

    state.pairingHost?.let { host ->
        var pin by remember(host) { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = model::cancelLan,
            title = { Text("与 $host 配对") },
            text = {
                OutlinedTextField(
                    pin,
                    { pin = it.filter { digit -> digit in '0'..'9' }.take(6) },
                    label = { Text("配对 PIN") },
                    supportingText = { Text("输入宿主机显示的 6 位 PIN。") },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
                    singleLine = true,
                )
            },
            confirmButton = {
                TextButton(
                    onClick = { model.answerPin(pin) },
                    enabled = pin.length == 6,
                ) { Text("配对") }
            },
            dismissButton = { TextButton(onClick = model::cancelLan) { Text("取消") } },
        )
    }
}

@Composable
private fun HostRow(
    host: FfiDiscoveredHost,
    action: HostRowAction,
    active: ActiveSessionMeta?,
    enabled: Boolean,
    canceling: Boolean,
    onAction: () -> Unit,
) {
    val status = when {
        action == HostRowAction.Cancel -> if (canceling) "正在取消…" else "连接中…"
        active?.hostIdHex?.equals(host.hostIdHex, ignoreCase = true) == true ->
            if (active.isUsb) "已连接 · USB" else "已连接 · LAN"
        else -> null
    }
    Surface(shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surface) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(host.hostName, style = MaterialTheme.typography.titleMedium)
                Text(host.address, style = MaterialTheme.typography.bodySmall)
                status?.let { Text(it, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.labelMedium) }
            }
            OutlinedButton(onAction, enabled = enabled) { Text(action.label) }
        }
    }
}

@Composable
private fun Panel(title: String, content: @Composable ColumnScope.() -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(18.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Text(title, style = MaterialTheme.typography.titleLarge)
            content()
        }
    }
}

@Composable
private fun Presets(preset: DisplayPreset, enabled: Boolean, onPreset: (DisplayPreset) -> Unit) {
    Panel("显示与画质") {
        PresetMenu("分辨率", preset.resolution, Resolution.entries, enabled, Resolution::label) {
            onPreset(preset.copy(resolution = it))
        }
        PresetMenu("刷新率", preset.hertz, listOf(60, 90, 120), enabled, { "$it Hz" }) {
            onPreset(preset.copy(hertz = it))
        }
        PresetMenu("编码", preset.hevc, listOf(true, false), enabled, { if (it) "HEVC · 推荐" else "H.264" }) {
            onPreset(preset.copy(hevc = it))
        }
        PresetMenu("码率", preset.bitrate, listOf(15, 30, 50, 80), enabled, { "$it Mbps" }) {
            onPreset(preset.copy(bitrate = it))
        }
    }
}

@Composable
private fun <T> PresetMenu(
    label: String,
    current: T,
    options: List<T>,
    enabled: Boolean,
    describe: (T) -> String,
    onSelected: (T) -> Unit,
) {
    var expanded by remember { mutableStateOf(false) }
    Column {
        Text(label, style = MaterialTheme.typography.labelMedium)
        OutlinedButton(
            onClick = { expanded = true },
            modifier = Modifier.fillMaxWidth(),
            enabled = enabled,
        ) {
            Text(describe(current), Modifier.weight(1f))
            Icon(Icons.Default.ArrowDropDown, contentDescription = null)
        }
        DropdownMenu(expanded, { expanded = false }) {
            options.forEach { option ->
                DropdownMenuItem(
                    text = { Text(describe(option)) },
                    onClick = {
                        expanded = false
                        onSelected(option)
                    },
                )
            }
        }
    }
}
