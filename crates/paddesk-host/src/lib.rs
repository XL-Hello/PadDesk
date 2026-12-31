#![cfg(windows)]

//! Async Windows host controller shared by the CLI and GUI.

mod engine;
mod video;

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{atomic::AtomicU64, Arc, Mutex},
};

use anyhow::{ensure, Context, Result};
pub use paddesk_display::BackendProbeInfo;
use paddesk_protocol::ReclaimPolicy;
pub use paddesk_protocol::{CodecId, LinkType};
use paddesk_transport::identity::TrustStore;
pub use paddesk_transport::{adb::UsbAndroidDevice, identity::DeviceId};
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

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub enable_lan: bool,
    pub enable_usb: bool,
    pub backend: Backend,
    pub source: Source,
    pub codec: CodecId,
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
            source: Source::Desktop,
            codec: CodecId::H264,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayPreset {
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub codec: CodecId,
}

impl DisplayPreset {
    fn validate(self) -> Result<()> {
        ensure!(
            self.width >= 16
                && self.width.is_multiple_of(2)
                && self.height >= 16
                && self.height.is_multiple_of(2)
                && self.hz != 0,
            "display dimensions must be even and at least 16 pixels, with a positive refresh rate"
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct PairingRequest {
    pub request_id: u64,
    pub device_id: DeviceId,
    pub device_name: String,
    pub pin: String,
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
    pub rx_fps_x10: u16,
    pub rtt_us: u32,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub running: bool,
    pub host_id: DeviceId,
    pub host_name: String,
    pub local_ipv4_addresses: Vec<Ipv4Addr>,
    pub listen_port: Option<u16>,
    pub vdd_probe_info: Option<BackendProbeInfo>,
    pub vdd_probe_error: Option<String>,
    pub connected_client: Option<ConnectedClient>,
    pub usb_devices: Vec<UsbAndroidDevice>,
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
    events: HostEventRx,
}

struct Shared {
    snapshot: watch::Sender<HostSnapshot>,
    approval: Mutex<Option<(u64, oneshot::Sender<bool>)>>,
    next_request: AtomicU64,
    trust: TrustStore,
}

struct Command {
    // None is shutdown; Some requests a client disconnect and display policy.
    policy: Option<ReclaimPolicy>,
    reply: oneshot::Sender<std::result::Result<(), String>>,
}

pub async fn start_host(config: HostConfig) -> Result<(HostController, HostEventRx)> {
    engine::start(config).await
}

impl HostController {
    pub fn snapshot(&self) -> HostSnapshot {
        self.events.borrow().clone()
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
        self.command(Some(if reclaim_now {
            ReclaimPolicy::ReclaimNow
        } else {
            ReclaimPolicy::GracePeriod
        }))
        .await
    }

    pub async fn reclaim_display_now(&self) -> Result<()> {
        self.disconnect_client(true).await
    }

    /// Update the limits and codec advertised in the next negotiation.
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
                    policy: None,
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

    async fn command(&self, policy: Option<ReclaimPolicy>) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command { policy, reply })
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
                Ok(ids) => state.trusted_devices = ids,
                Err(error) => result = Err(error.into()),
            });
        result
    }
}
