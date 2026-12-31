use std::{env, path::PathBuf};

use paddesk_display::{VddBackend, VirtualDisplayBackend};
use paddesk_host::{
    Backend, CodecId, ConnectedClient, DisplayPreset, HostConfig, HostController, LinkType,
    PairingRequest, UsbAndroidDevice,
};
use paddesk_transport::{adb::UsbSpeed, identity::TrustStore};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::driver::Diagnostics;

pub type AppState = Mutex<Service>;

#[derive(Default)]
pub struct PanelLifecycle {
    pub window_closing: bool,
    pub pending_reopen: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayBackend {
    Vdd,
    Mirror,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub backend: DisplayBackend,
    pub enable_lan: bool,
    pub enable_usb: bool,
    #[serde(flatten)]
    pub preset: Preset,
}

impl Default for Settings {
    fn default() -> Self {
        let config = HostConfig::default();
        Self {
            backend: DisplayBackend::Vdd,
            enable_lan: config.enable_lan,
            enable_usb: config.enable_usb,
            preset: DisplayPreset {
                width: config.width,
                height: config.height,
                hz: config.hz,
                codec: config.codec,
            }
            .into(),
        }
    }
}

impl From<Settings> for HostConfig {
    fn from(settings: Settings) -> Self {
        let Preset {
            width,
            height,
            hz,
            codec,
        } = settings.preset;
        Self {
            backend: match settings.backend {
                DisplayBackend::Vdd => Backend::Vdd,
                DisplayBackend::Mirror => Backend::Mirror,
            },
            enable_lan: settings.enable_lan,
            enable_usb: settings.enable_usb,
            width,
            height,
            hz,
            codec: codec.into(),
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

impl From<Codec> for CodecId {
    fn from(codec: Codec) -> Self {
        match codec {
            Codec::Hevc => Self::Hevc,
            Codec::H264 => Self::H264,
        }
    }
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
pub struct Preset {
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub codec: Codec,
}

impl Preset {
    pub fn validate(self) -> Result<(), String> {
        if matches!(
            (self.width, self.height),
            (2880, 1800) | (2160, 1350) | (1920, 1200) | (1920, 1080)
        ) && matches!(self.hz, 60 | 90 | 120)
        {
            Ok(())
        } else {
            Err("请选择受支持的分辨率和刷新率".into())
        }
    }
}

impl From<DisplayPreset> for Preset {
    fn from(preset: DisplayPreset) -> Self {
        Self {
            width: preset.width,
            height: preset.height,
            hz: preset.hz,
            codec: preset.codec.into(),
        }
    }
}

#[derive(Default)]
pub struct Service {
    pub host: Option<HostController>,
    pub settings: Settings,
    pub diagnostics: Diagnostics,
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

pub fn trust_store() -> TrustStore {
    TrustStore::new(host_data_dir().join("trusted_devices.toml"))
}

impl Service {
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
            addresses: live.map_or_else(Vec::new, |host| {
                host.local_ipv4_addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            }),
            port: live.and_then(|host| host.listen_port),
            usb_devices: live.map_or_else(Vec::new, |host| {
                host.usb_devices.iter().map(UsbDevice::from).collect()
            }),
            client: live
                .and_then(|host| host.connected_client.as_ref())
                .map(Client::from),
            pairing: live
                .and_then(|host| host.pairing_request.as_ref())
                .map(Pairing::from),
            trusted_devices: trusted.into_iter().map(hex::encode).collect(),
            settings,
            vdd: self.diagnostics.clone(),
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
    host_id: Option<String>,
    host_name: String,
    addresses: Vec<String>,
    port: Option<u16>,
    usb_devices: Vec<UsbDevice>,
    client: Option<Client>,
    pairing: Option<Pairing>,
    trusted_devices: Vec<String>,
    settings: Settings,
    vdd: Diagnostics,
    error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UsbDevice {
    serial: String,
    model: Option<String>,
    speed: &'static str,
    adb_state: Option<String>,
}

impl From<&UsbAndroidDevice> for UsbDevice {
    fn from(device: &UsbAndroidDevice) -> Self {
        Self {
            serial: device.serial.clone(),
            model: device
                .product
                .clone()
                .or_else(|| device.manufacturer.clone()),
            speed: match device.speed {
                UsbSpeed::Usb3 => "USB 3.x",
                UsbSpeed::Usb2 => "USB 2.0",
                UsbSpeed::Unknown => "速率未知",
            },
            adb_state: device.adb_state.clone(),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Client {
    name: String,
    link: &'static str,
    preset: Preset,
    fps: f32,
    rtt_ms: f32,
    bitrate_kbps: u32,
}

impl From<&ConnectedClient> for Client {
    fn from(client: &ConnectedClient) -> Self {
        Self {
            name: client.device_name.clone(),
            link: match client.link {
                LinkType::Usb3 => "USB 3.x",
                LinkType::Usb2 => "USB 2.0",
                LinkType::Lan => "LAN",
            },
            preset: Preset {
                width: client.width,
                height: client.height,
                hz: client.hz,
                codec: client.codec.into(),
            },
            fps: f32::from(client.rx_fps_x10) / 10.0,
            rtt_ms: client.rtt_us as f32 / 1_000.0,
            bitrate_kbps: client.bitrate_kbps,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pairing {
    id: String,
    name: String,
    pin: String,
}

impl From<&PairingRequest> for Pairing {
    fn from(request: &PairingRequest) -> Self {
        Self {
            id: request.request_id.to_string(),
            name: request.device_name.clone(),
            pin: request.pin.clone(),
        }
    }
}
