use std::{collections::BTreeMap, env, path::PathBuf};

use paddesk_display::{VddBackend, VirtualDisplayBackend};
use paddesk_host::{
    Backend, CodecId, CodecPolicy, CodecTier, ConnectedClient, DiscoveredDevice,
    DisplayPlacementPreference, DisplayPreset, HostConfig, HostController, LinkType,
    PairingRequest, SystemCodecCapabilities,
};
use paddesk_transport::identity::TrustStore;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::driver::{Diagnostics, InstallResult};

pub type AppState = Mutex<Service>;

#[derive(Default)]
pub struct PanelLifecycle {
    pub window_closing: bool,
    pub pending_reopen: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayBackend {
    Vdd,
    Mirror,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportSettings {
    pub backend: DisplayBackend,
    pub enable_lan: bool,
    pub enable_usb: bool,
}

#[derive(Clone, Copy, Serialize)]
pub struct Settings {
    #[serde(flatten)]
    pub transport: TransportSettings,
    #[serde(flatten)]
    pub preset: Preset,
}

impl Default for Settings {
    fn default() -> Self {
        let config = HostConfig::default();
        Self {
            transport: TransportSettings {
                backend: DisplayBackend::Vdd,
                enable_lan: config.enable_lan,
                enable_usb: config.enable_usb,
            },
            preset: DisplayPreset::from(&config).into(),
        }
    }
}

impl From<TransportSettings> for HostConfig {
    fn from(settings: TransportSettings) -> Self {
        Self {
            backend: match settings.backend {
                DisplayBackend::Vdd => Backend::Vdd,
                DisplayBackend::Mirror => Backend::Mirror,
            },
            enable_lan: settings.enable_lan,
            enable_usb: settings.enable_usb,
            state_dir: Some(host_data_dir()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Hevc,
    H264,
}

impl From<CodecId> for Codec {
    fn from(codec: CodecId) -> Self {
        match codec {
            CodecId::Hevc => Self::Hevc,
            CodecId::H264 => Self::H264,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preset {
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub target_bitrate_kbps: u32,
}

impl From<Preset> for DisplayPreset {
    fn from(preset: Preset) -> Self {
        Self {
            width: preset.width,
            height: preset.height,
            hz: preset.hz,
            codec: CodecId::H264,
            target_bitrate_kbps: preset.target_bitrate_kbps,
        }
    }
}

impl From<DisplayPreset> for Preset {
    fn from(preset: DisplayPreset) -> Self {
        Self {
            width: preset.width,
            height: preset.height,
            hz: preset.hz,
            target_bitrate_kbps: preset.target_bitrate_kbps,
        }
    }
}

#[derive(Default)]
pub struct Service {
    pub host: Option<HostController>,
    pub settings: Settings,
    pub codec_policy: CodecPolicy,
    pub codec_capabilities: SystemCodecCapabilities,
    pub file_logging_enabled: bool,
    pub display_placement: DisplayPlacementPreference,
    pub log_file_path: Option<String>,
    pub diagnostics: Diagnostics,
    pub vdd_install_result: Option<InstallResult>,
    pub vdd_probe_revision: u64,
    pub installing: bool,
    pub exiting: bool,
    pub notice: Option<String>,
    sequence: u64,
}

fn host_data_dir() -> PathBuf {
    PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
        .join("PadDesk")
        .join("host")
}

pub fn codec_policy_path() -> PathBuf {
    host_data_dir().join("codec_policy.toml")
}

pub fn app_settings_path() -> PathBuf {
    host_data_dir().join("app_settings.toml")
}

pub fn trust_store() -> TrustStore {
    TrustStore::new(host_data_dir().join("trusted_devices.toml"))
}

impl Service {
    pub fn load() -> Self {
        let codec_policy = paddesk_host::load_codec_policy(&codec_policy_path());
        let saved = paddesk_host::load_app_settings(&app_settings_path());
        let (file_logging_enabled, log_file_path, notice) = if saved.file_logging_enabled {
            match paddesk_host::configure_file_logging(true, None) {
                Ok(Some(path)) => (true, Some(path.display().to_string()), None),
                Ok(None) => (false, None, None),
                Err(error) => (
                    false,
                    None,
                    Some(format!("无法开启同级目录日志记录：{error:#}")),
                ),
            }
        } else {
            (
                false,
                paddesk_host::default_log_path()
                    .ok()
                    .map(|path| path.display().to_string()),
                None,
            )
        };
        if file_logging_enabled {
            paddesk_host::log_event(
                "INFO",
                "host-ui",
                &format!("PadDesk Host started; codec_policy={codec_policy:?}"),
            );
        }
        Self {
            codec_policy,
            file_logging_enabled,
            display_placement: saved.display_placement,
            log_file_path,
            notice,
            ..Self::default()
        }
    }

    pub fn running_host(&self) -> Option<&HostController> {
        self.host.as_ref().filter(|host| host.snapshot().running)
    }

    pub async fn cleanup_displays(&mut self, stop_host: bool) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(host) = &self.host {
            if !stop_host && host.snapshot().running {
                if let Err(error) = host.reclaim_display_now().await {
                    errors.push(format!("回收虚拟屏失败：{error:#}"));
                    // A failed reclaim ends the engine. Observe its terminal cleanup before
                    // recovering a marker that still belongs to this process.
                    if let Err(error) = host.shutdown().await {
                        errors.push(format!("服务清理失败：{error:#}"));
                    }
                }
            } else if let Err(error) = host.shutdown().await {
                errors.push(format!("服务清理失败：{error:#}"));
            }
        }
        let stopped = self.running_host().is_none();
        if stopped {
            self.host = None;
        }
        let result = tauri::async_runtime::spawn_blocking(move || {
            let mut backend = VddBackend::default();
            if stopped {
                backend.cleanup_orphans_after_shutdown()
            } else {
                backend.cleanup_orphans()
            }
        })
        .await;
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => errors.push(format!("回收遗留虚拟屏失败：{error:#}")),
            Err(error) => errors.push(format!("回收任务失败：{error}")),
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    pub fn view(&mut self) -> Snapshot {
        self.sequence += 1;
        let host = self.host.as_ref().map(HostController::snapshot);
        let live = host.as_ref().filter(|snapshot| snapshot.running);
        let mut settings = self.settings;
        if let Some(snapshot) = live {
            settings.preset = snapshot.display_preset.into();
        }
        let (trusted, trust_error) = match &host {
            Some(host) => (host.trusted_devices.clone(), None),
            None => match trust_store().device_ids() {
                Ok(ids) => (ids, None),
                Err(error) => (Vec::new(), Some(error.to_string())),
            },
        };
        Snapshot {
            sequence: self.sequence,
            running: live.is_some(),
            installing: self.installing,
            host_id: live.map(|host| hex::encode(host.host_id)),
            host_name: live.map_or_else(
                || env::var("COMPUTERNAME").unwrap_or_else(|_| "PadDesk Host".into()),
                |host| host.host_name.clone(),
            ),
            local_ipv4_addresses: live.map_or_else(Vec::new, |host| {
                host.local_ipv4_addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            }),
            listen_port: live.and_then(|host| host.listen_port),
            discovered_devices: live.map_or_else(Vec::new, |host| {
                host.discovered_devices.iter().map(Device::from).collect()
            }),
            available_encoders: live
                .map_or_else(
                    || self.codec_capabilities.available_codecs(self.codec_policy),
                    |host| host.available_encoders.clone(),
                )
                .into_iter()
                .map(Codec::from)
                .collect(),
            codec_policy: live.map_or(self.codec_policy, |host| host.codec_policy),
            codec_capabilities: CodecCapabilities::from(&self.codec_capabilities),
            device_presets: live.map_or_else(BTreeMap::new, |host| {
                host.device_presets
                    .iter()
                    .map(|(key, preset)| (key.clone(), (*preset).into()))
                    .collect()
            }),
            connected_client: live
                .and_then(|host| host.connected_client.as_ref())
                .map(Client::from),
            pairing_request: live
                .and_then(|host| host.pairing_request.as_ref())
                .map(Pairing::from),
            trusted_devices: trusted.into_iter().map(hex::encode).collect(),
            settings,
            file_logging_enabled: self.file_logging_enabled,
            display_placement: live.map_or(self.display_placement, |host| host.display_placement),
            exiting: self.exiting,
            log_file_path: self.log_file_path.clone(),
            vdd: self.diagnostics.clone(),
            vdd_install_result: self.vdd_install_result.clone(),
            error: self
                .notice
                .clone()
                .or_else(|| {
                    let host = host?;
                    match (host.error, host.reclaim_error) {
                        (Some(error), Some(reclaim)) => {
                            Some(format!("{error}\n回收虚拟屏失败：{reclaim}"))
                        }
                        (None, Some(reclaim)) => Some(format!("回收虚拟屏失败：{reclaim}")),
                        (error, None) => error,
                    }
                })
                .or(trust_error),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    sequence: u64,
    running: bool,
    installing: bool,
    exiting: bool,
    host_id: Option<String>,
    host_name: String,
    local_ipv4_addresses: Vec<String>,
    listen_port: Option<u16>,
    discovered_devices: Vec<Device>,
    available_encoders: Vec<Codec>,
    codec_policy: CodecPolicy,
    codec_capabilities: CodecCapabilities,
    device_presets: BTreeMap<String, Preset>,
    connected_client: Option<Client>,
    pairing_request: Option<Pairing>,
    trusted_devices: Vec<String>,
    settings: Settings,
    file_logging_enabled: bool,
    display_placement: DisplayPlacementPreference,
    log_file_path: Option<String>,
    vdd: Diagnostics,
    vdd_install_result: Option<InstallResult>,
    error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodecCapabilities {
    adapters: Vec<CodecAdapter>,
    software_codecs: Vec<Codec>,
}

#[derive(Clone, Serialize)]
struct CodecAdapter {
    name: String,
    tier: CodecTier,
    codecs: Vec<Codec>,
}

impl From<&SystemCodecCapabilities> for CodecCapabilities {
    fn from(capabilities: &SystemCodecCapabilities) -> Self {
        Self {
            adapters: capabilities
                .adapters
                .iter()
                .map(|adapter| CodecAdapter {
                    name: adapter.name.clone(),
                    tier: adapter.tier,
                    codecs: adapter.codecs.iter().copied().map(Codec::from).collect(),
                })
                .collect(),
            software_codecs: capabilities
                .software_codecs
                .iter()
                .copied()
                .map(Codec::from)
                .collect(),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    device_key: String,
    name: String,
    link: &'static str,
    address: Option<String>,
    max_width: u16,
    max_height: u16,
    max_refresh_hz: u16,
    supported_codecs: Vec<Codec>,
    trusted: bool,
    connected: bool,
    status_note: Option<String>,
}

impl From<&DiscoveredDevice> for Device {
    fn from(device: &DiscoveredDevice) -> Self {
        Self {
            device_key: device.device_id.clone(),
            name: device.device_name.clone(),
            link: link_name(device.link),
            address: device.address.clone(),
            max_width: device.max_width,
            max_height: device.max_height,
            max_refresh_hz: device.max_refresh_hz,
            supported_codecs: device
                .supported_codecs
                .iter()
                .copied()
                .map(Codec::from)
                .collect(),
            trusted: device.trusted,
            connected: device.connected,
            status_note: device.status_note.clone(),
        }
    }
}

fn link_name(link: LinkType) -> &'static str {
    match link {
        LinkType::Usb3 => "USB 3",
        LinkType::Usb2 => "USB 2",
        LinkType::Lan => "LAN",
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Client {
    name: String,
    link: &'static str,
    width: u16,
    height: u16,
    hz: u16,
    codec: Codec,
    encoder_tier: Option<CodecTier>,
    encoder_tier_label: Option<&'static str>,
    encoder_name: Option<String>,
    encoder_adapter: Option<String>,
    encoder_rate_control: Option<String>,
    zero_copy: Option<bool>,
    fallback_notes: Vec<String>,
    fps: f32,
    tx_fps: f32,
    rtt_ms: f32,
    bitrate_kbps: u32,
    target_bitrate_kbps: u32,
    abr_bitrate_kbps: u32,
    tx_bitrate_kbps: u32,
    encode_p50_ms: f32,
    decode_avg_ms: f32,
    loss_permille: u16,
    queue_depth: u8,
}

impl From<&ConnectedClient> for Client {
    fn from(client: &ConnectedClient) -> Self {
        let encoder = client.encoder.as_ref();
        Self {
            name: client.device_name.clone(),
            link: link_name(client.link),
            width: client.width,
            height: client.height,
            hz: client.hz,
            codec: client.codec.into(),
            encoder_tier: encoder.map(|info| info.tier),
            encoder_tier_label: encoder.map(|info| info.tier.label()),
            encoder_name: encoder.map(|info| info.name.clone()),
            encoder_adapter: encoder.and_then(|info| info.adapter_name.clone()),
            encoder_rate_control: encoder.map(|info| info.rate_control.clone()),
            zero_copy: encoder.map(|info| info.zero_copy),
            fallback_notes: encoder.map_or_else(Vec::new, |info| info.fallback_notes.clone()),
            fps: f32::from(client.rx_fps_x10) / 10.0,
            tx_fps: f32::from(client.tx_fps_x10) / 10.0,
            rtt_ms: client.rtt_us as f32 / 1_000.0,
            bitrate_kbps: client.bitrate_kbps,
            target_bitrate_kbps: client.target_bitrate_kbps,
            abr_bitrate_kbps: client.abr_bitrate_kbps,
            tx_bitrate_kbps: client.tx_bitrate_kbps,
            encode_p50_ms: client.encode_p50_us as f32 / 1_000.0,
            decode_avg_ms: client.decode_avg_us as f32 / 1_000.0,
            loss_permille: client.loss_permille,
            queue_depth: client.queue_depth,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pairing {
    id: String,
    name: String,
    pin: String,
    outbound: bool,
}

impl From<&PairingRequest> for Pairing {
    fn from(request: &PairingRequest) -> Self {
        Self {
            id: request.request_id.to_string(),
            name: request.device_name.clone(),
            pin: request.pin.clone(),
            outbound: request.outbound,
        }
    }
}
