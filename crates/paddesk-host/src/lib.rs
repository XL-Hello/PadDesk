#![cfg(windows)]

//! Async Windows host controller shared by the CLI and GUI.

mod devices;
mod diag_log;
mod engine;
mod video;

pub use diag_log::{
    active_log_path, configure_file_logging, default_log_path, is_file_logging_enabled, log_event,
};

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{atomic::AtomicU64, Arc, Mutex},
};

use anyhow::{ensure, Context, Result};
pub use paddesk_codec::{
    probe_system_codec_capabilities, AccelerationPriority, AdapterEncoderInfo, CodecPolicy,
    CodecPreference, CodecTier, SystemCodecCapabilities,
};
pub use paddesk_display::BackendProbeInfo;
use paddesk_display::{DisplayLayout, RectI32, RelativePlacement};
use paddesk_protocol::ReclaimPolicy;
pub use paddesk_protocol::{CodecId, LinkType};
use paddesk_transport::identity::TrustStore;
pub use paddesk_transport::{adb::UsbAndroidDevice, identity::DeviceId};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Backend {
    Vdd,
    Mirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Source {
    Desktop,
    Synthetic,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayPlacementPreference {
    #[default]
    Auto,
    Right,
    Left,
    Above,
    Below,
}

impl DisplayPlacementPreference {
    fn resolve(self, remembered: Option<SavedDisplayLayout>) -> DisplayLayout {
        use RelativePlacement::*;
        let edge = match self {
            Self::Auto => remembered.map_or(RightOfPrimary, |layout| layout.edge),
            Self::Right => RightOfPrimary,
            Self::Left => LeftOfPrimary,
            Self::Above => AbovePrimary,
            Self::Below => BelowPrimary,
        };
        DisplayLayout {
            edge,
            offset: remembered
                .filter(|layout| layout.edge == edge)
                .map_or(0, |layout| layout.offset),
            secondary_anchor: if self == Self::Auto {
                remembered.and_then(|layout| layout.secondary_anchor)
            } else {
                None
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDisplayLayout {
    pub edge: RelativePlacement,
    pub offset: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_anchor: Option<RectI32>,
}

impl From<DisplayLayout> for SavedDisplayLayout {
    fn from(layout: DisplayLayout) -> Self {
        Self {
            edge: layout.edge,
            offset: layout.offset,
            secondary_anchor: layout.secondary_anchor,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub enable_lan: bool,
    pub enable_usb: bool,
    pub backend: Backend,
    pub display_placement: DisplayPlacementPreference,
    pub source: Source,
    pub codec: CodecId,
    pub codec_policy: CodecPolicy,
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub grace_secs: u64,
    /// Allow opted-in LAN loopback clients to pair without a PIN.
    pub auto_trust: bool,
    pub dry_run_input: bool,
    pub state_dir: Option<PathBuf>,
    /// Require controller approval in addition to the client's correct PIN.
    pub require_pairing_approval: bool,
    /// Optional notification sink. The event stream also exposes pending PINs.
    pub pairing_requests: Option<mpsc::Sender<PairingRequest>>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            bind: ([0, 0, 0, 0], 47890).into(),
            enable_lan: true,
            enable_usb: true,
            backend: Backend::Vdd,
            display_placement: DisplayPlacementPreference::Auto,
            source: Source::Desktop,
            codec: default_codec(),
            codec_policy: CodecPolicy::default(),
            width: 1920,
            height: 1200,
            hz: 60,
            grace_secs: 8,
            auto_trust: false,
            dry_run_input: false,
            state_dir: None,
            require_pairing_approval: true,
            pairing_requests: None,
        }
    }
}

impl HostConfig {
    pub fn state_directory(&self) -> PathBuf {
        self.state_dir.clone().unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
                .join("PadDesk/host")
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayPreset {
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    #[serde(default = "default_codec")]
    pub codec: CodecId,
    pub target_bitrate_kbps: u32,
}

fn default_codec() -> CodecId {
    CodecId::H264
}

pub const DEFAULT_TARGET_BITRATE_KBPS: u32 = 12_000;
/// Leaves headroom on a USB 2.0 link measured at about 245 Mbps over ADB.
pub const USB2_MAX_BITRATE_KBPS: u32 = 100_000;
pub const MAX_TARGET_BITRATE_KBPS: u32 = (u32::MAX / 3 * 2) / 1000;

impl From<&HostConfig> for DisplayPreset {
    fn from(config: &HostConfig) -> Self {
        Self {
            width: config.width,
            height: config.height,
            hz: config.hz,
            codec: config.codec,
            target_bitrate_kbps: DEFAULT_TARGET_BITRATE_KBPS,
        }
    }
}

impl DisplayPreset {
    fn validate(self) -> Result<()> {
        ensure!(
            (16..=3840).contains(&self.width)
                && self.width.is_multiple_of(2)
                && (16..=2160).contains(&self.height)
                && self.height.is_multiple_of(2)
                && self.width >= self.height
                && (1..=240).contains(&self.hz),
            "display mode must be landscape, even-sized and within 3840x2160 at 1–240 Hz"
        );
        validate_bitrate(self.target_bitrate_kbps)?;
        Ok(())
    }
}

fn validate_bitrate(kbps: u32) -> Result<()> {
    // Match paddesk-codec's WMF bitrate ceiling (including 1.5x StaticSharp headroom).
    ensure!(
        (1..=MAX_TARGET_BITRATE_KBPS).contains(&kbps),
        "invalid encoder bitrate"
    );
    Ok(())
}

#[derive(Debug, Clone)]
pub struct PairingRequest {
    pub request_id: u64,
    pub device_id: DeviceId,
    pub device_name: String,
    pub pin: String,
    /// The tablet approves a host-initiated pairing on its own screen.
    pub outbound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveEncoderInfo {
    pub name: String,
    pub codec: CodecId,
    pub tier: CodecTier,
    pub adapter_name: Option<String>,
    pub zero_copy: bool,
    pub rate_control: String,
    pub tuning_warnings: Vec<String>,
    pub fallback_notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ConnectedClient {
    pub device_id: DeviceId,
    pub device_name: String,
    pub link: LinkType,
    pub usb_serial: Option<String>,
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub codec: CodecId,
    pub encoder: Option<ActiveEncoderInfo>,
    pub rx_fps_x10: u16,
    pub tx_fps_x10: u16,
    pub rtt_us: u32,
    pub bitrate_kbps: u32,
    pub target_bitrate_kbps: u32,
    pub abr_bitrate_kbps: u32,
    pub tx_bitrate_kbps: u32,
    pub encode_p50_us: u32,
    pub decode_avg_us: u32,
    pub loss_permille: u16,
    pub queue_depth: u8,
    capabilities: paddesk_client_core::ClientCapabilities,
    address: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub device_id: String,
    pub device_name: String,
    pub link: LinkType,
    pub address: Option<String>,
    pub max_width: u16,
    pub max_height: u16,
    pub max_refresh_hz: u16,
    pub supported_codecs: Vec<CodecId>,
    pub trusted: bool,
    pub connected: bool,
    pub status_note: Option<String>,
    discovered: bool,
}

#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub running: bool,
    pub display_placement: DisplayPlacementPreference,
    pub host_id: DeviceId,
    pub host_name: String,
    pub local_ipv4_addresses: Vec<Ipv4Addr>,
    pub listen_port: Option<u16>,
    pub vdd_probe_info: Option<BackendProbeInfo>,
    pub vdd_probe_error: Option<String>,
    pub connected_client: Option<ConnectedClient>,
    pub usb_devices: Vec<UsbAndroidDevice>,
    pub discovered_devices: Vec<DiscoveredDevice>,
    pub codec_policy: CodecPolicy,
    pub codec_capabilities: SystemCodecCapabilities,
    pub available_encoders: Vec<CodecId>,
    pub device_presets: BTreeMap<String, DisplayPreset>,
    pub pairing_request: Option<PairingRequest>,
    pub trusted_devices: Vec<DeviceId>,
    pub display_preset: DisplayPreset,
    pub error: Option<String>,
    pub reclaim_error: Option<String>,
}

/// Latest-value host event stream. Read the initial value with borrow and
/// await changed to observe pairing, connection, telemetry, and shutdown.
pub type HostEventRx = watch::Receiver<HostSnapshot>;

#[derive(Clone)]
pub struct HostController {
    state: Arc<Shared>,
    commands: mpsc::Sender<Command>,
    placements: mpsc::Sender<PlacementCommand>,
    events: HostEventRx,
}

struct Shared {
    snapshot: watch::Sender<HostSnapshot>,
    approval: Mutex<Option<(u64, oneshot::Sender<bool>)>>,
    next_request: AtomicU64,
    trust: TrustStore,
    devices: Mutex<devices::Catalog>,
    preset_path: PathBuf,
    live: Mutex<Option<mpsc::Sender<LiveCommand>>>,
}

type CommandReply = oneshot::Sender<std::result::Result<(), String>>;

struct Command {
    action: Action,
    reply: CommandReply,
}

enum Action {
    Shutdown,
    Disconnect(ReclaimPolicy),
    Connect(devices::Target, DisplayPreset),
}

struct LiveCommand {
    preset: DisplayPreset,
    reply: CommandReply,
}

struct PlacementCommand {
    preference: DisplayPlacementPreference,
    reply: CommandReply,
}

pub use devices::{
    load_app_settings, load_codec_policy, load_file_logging_enabled, save_codec_policy,
    save_display_placement, save_file_logging_enabled, AppSettings,
};
pub use engine::probe_available_codecs;

pub async fn start_host(config: HostConfig) -> Result<(HostController, HostEventRx)> {
    engine::start(config).await
}

impl HostController {
    pub fn snapshot(&self) -> HostSnapshot {
        self.events.borrow().clone()
    }

    pub async fn set_display_placement(
        &self,
        preference: DisplayPlacementPreference,
    ) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.placements
            .send(PlacementCommand { preference, reply })
            .await
            .context("host stopped")?;
        result
            .await
            .context("host stopped before applying display placement")?
            .map_err(anyhow::Error::msg)
    }

    pub fn approve_pairing(&self, request_id: u64, accept: bool) -> Result<()> {
        let mut approval = self.state.approval.lock().unwrap();
        ensure!(
            approval.as_ref().is_some_and(|(id, _)| *id == request_id),
            "pairing request is no longer pending"
        );
        approval
            .take()
            .unwrap()
            .1
            .send(accept)
            .map_err(|_| anyhow::anyhow!("pairing request expired"))
    }

    pub fn revoke_trusted_device(&self, device_id: DeviceId) -> Result<bool> {
        let revoked = self.state.trust.revoke(device_id)?;
        self.state.refresh_trust()?;
        Ok(revoked)
    }

    pub async fn disconnect_client(&self, reclaim_now: bool) -> Result<()> {
        self.command(Action::Disconnect(if reclaim_now {
            ReclaimPolicy::ReclaimNow
        } else {
            ReclaimPolicy::GracePeriod
        }))
        .await
    }

    pub async fn reclaim_display_now(&self) -> Result<()> {
        self.disconnect_client(true).await
    }

    pub async fn connect_device(&self, device_key: String, preset: DisplayPreset) -> Result<()> {
        preset.validate()?;
        let target = self.state.devices.lock().unwrap().target(&device_key)?;
        {
            let snapshot = self.events.borrow();
            if let Some(device) = snapshot
                .discovered_devices
                .iter()
                .find(|device| device.device_id == device_key && device.max_width != 0)
            {
                engine::common_codec(&snapshot.available_encoders, &device.supported_codecs)?;
            }
        }
        self.command(Action::Connect(target, preset)).await
    }

    pub async fn apply_live_settings(&self, preset: DisplayPreset) -> Result<()> {
        preset.validate()?;
        let send = self.state.live.lock().unwrap().clone().with_context(|| {
            if self.events.borrow().connected_client.is_some() {
                "active client does not support live display reconfiguration"
            } else {
                "no active display session"
            }
        })?;
        let (reply, result) = oneshot::channel();
        send.send(LiveCommand { preset, reply })
            .await
            .context("display session ended")?;
        result
            .await
            .context("display session ended during reconfiguration")?
            .map_err(anyhow::Error::msg)
    }

    /// Update the default for the next host-selected mode.
    pub fn update_display_preset(
        &self,
        width: u16,
        height: u16,
        hz: u16,
        codec: CodecId,
    ) -> Result<()> {
        let preset = DisplayPreset {
            width,
            height,
            hz,
            codec,
            target_bitrate_kbps: self.events.borrow().display_preset.target_bitrate_kbps,
        };
        preset.validate()?;
        self.state
            .snapshot
            .send_modify(|state| state.display_preset = preset);
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        // Watch the terminal snapshot so concurrent callers observe the same
        // cleanup result and an already stopped host is safe to shut down.
        let mut events = self.events.clone();
        if events.borrow().running {
            let (reply, _) = oneshot::channel();
            let _ = self
                .commands
                .send(Command {
                    action: Action::Shutdown,
                    reply,
                })
                .await;
            events
                .wait_for(|state| !state.running)
                .await
                .context("host stopped without a final snapshot")?;
        }
        let snapshot = events.borrow();
        match (&snapshot.error, &snapshot.reclaim_error) {
            (Some(error), Some(reclaim)) => anyhow::bail!("{error}; display reclaim: {reclaim}"),
            (Some(error), None) => anyhow::bail!("{error}"),
            (None, Some(reclaim)) => anyhow::bail!("display reclaim: {reclaim}"),
            (None, None) => Ok(()),
        }
    }

    async fn command(&self, action: Action) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command { action, reply })
            .await
            .context("host stopped")?;
        result
            .await
            .context("host stopped before handling command")?
            .map_err(anyhow::Error::msg)
    }
}

impl Shared {
    fn refresh_trust(&self) -> Result<()> {
        // Read and publish under the watch lock so overlapping updates cannot
        // publish older trust contents over a more recent write.
        let mut result = Ok(());
        self.snapshot
            .send_modify(|state| match self.trust.device_ids() {
                Ok(ids) => {
                    state.trusted_devices = ids;
                    state.refresh_device_status();
                }
                Err(error) => result = Err(error.into()),
            });
        result
    }
}
