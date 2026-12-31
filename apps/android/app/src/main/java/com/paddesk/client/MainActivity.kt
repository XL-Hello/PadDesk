package com.paddesk.client

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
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
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    private val connections by viewModels<ConnectionModel>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            PadDeskTheme {
                val state by connections.state.collectAsStateWithLifecycle()
                ConnectionScreen(state, connections)
            }
        }
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.RESUMED) {
                connections.state.collect { state ->
                    if (state.ready) connections.takeSession()?.let { StreamActivity.open(this@MainActivity, it) }
                }
            }
        }
    }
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

private data class LanTarget(val address: String, val hostId: String?)

@Composable
private fun ConnectionScreen(state: ConnectionState, model: ConnectionModel) {
    var target by remember { mutableStateOf<LanTarget?>(null) }
    val idle = state.work == ConnectionWork.IDLE && !state.ready
    val connections: @Composable () -> Unit = {
        Panel("USB 直连") {
            when (state.work) {
                ConnectionWork.USB, ConnectionWork.CANCELING_USB -> {
                    Text("正在监听 USB 通道 localabstract:paddesk_usb，请插线并保持电脑端 PadDesk-Host 运行")
                    OutlinedButton(model::cancelUsb, enabled = state.work == ConnectionWork.USB) {
                        Text(if (state.work == ConnectionWork.USB) "取消等待" else "正在取消…")
                    }
                }
                else -> Button(model::listenUsb, enabled = idle) { Text("等待 USB 连接") }
            }
        }
        Panel("局域网") {
            OutlinedButton(model::discover, enabled = idle) {
                Text(if (state.work == ConnectionWork.DISCOVERY) "正在发现…" else "发现 PadDesk 主机")
            }
            if (state.discovered && state.hosts.isEmpty()) Text("未发现主机，可输入 IP 地址连接。")
            state.hosts.forEach { host ->
                OutlinedButton(
                    onClick = { target = LanTarget(host.address, host.hostIdHex) },
                    enabled = idle,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text("${host.hostName}  ·  ${host.address}")
                }
            }
            OutlinedTextField(
                value = state.address,
                onValueChange = model::address,
                enabled = idle,
                label = { Text("主机 IP 或 IP:端口") },
                placeholder = { Text("192.168.1.20:47890") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            Button(
                onClick = { target = LanTarget(state.address.trim(), null) },
                enabled = idle && state.address.isNotBlank(),
            ) {
                Text(if (state.work == ConnectionWork.LAN) "正在连接…" else "连接")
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

    target?.let { selected ->
        var pin by remember(selected) { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { target = null },
            title = { Text("连接 ${selected.address}") },
            text = {
                OutlinedTextField(
                    pin,
                    { pin = it.filter { digit -> digit in '0'..'9' }.take(6) },
                    label = { Text("配对 PIN，可留空") },
                    supportingText = { Text("首次连接时，可输入宿主机显示的 6 位 PIN。") },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
                    singleLine = true,
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        target = null
                        model.connectLan(selected.address, selected.hostId, pin.ifEmpty { null })
                    },
                    enabled = pin.isEmpty() || pin.length == 6,
                ) { Text("连接") }
            },
            dismissButton = { TextButton(onClick = { target = null }) { Text("取消") } },
        )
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
