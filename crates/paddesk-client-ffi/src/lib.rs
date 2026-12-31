#![forbid(unsafe_code)]

mod cancellable_operation;
mod discovery;
mod records;

#[cfg(test)]
mod tests;

use std::{
    fmt::Display,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use paddesk_client_core::{Client, ClientConfig};
use paddesk_protocol::{
    KeyEvent, LinkType, MouseEvent, Platform, TouchFrame, TouchPoint, MAX_TOUCH_CONTACTS,
};
use paddesk_transport::{discovery::QUIC_PORT, identity::DiscoveryId, quic::QuicAddress};
use tokio::{runtime::Runtime, sync::oneshot, time};

use cancellable_operation::CancellableOperation;

pub use records::{
    FfiCursorSnapshot, FfiDiscoveredHost, FfiDisplayAck, FfiDisplayReq, FfiHudStats,
    FfiSessionInfo, FfiTouchPoint, FfiVideoFrame,
};

uniffi::setup_scaffolding!();

#[uniffi::export(callback_interface)]
pub trait PairingPinProvider: Send + Sync {
    /// Return None when dismissing the PIN prompt. The caller should dismiss the prompt
    /// when the connection attempt ends, including on cancellation or timeout.
    fn request_pin(&self, host_name: String) -> Option<String>;
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("invalid argument: {reason}")]
    InvalidArgument { reason: String },
    #[error("USB abstract socket listening is unsupported on this platform")]
    Unsupported,
    #[error("a USB listener is already active")]
    UsbListenInProgress,
    #[error("USB listen canceled")]
    UsbListenCanceled,
    #[error("session closed")]
    SessionClosed,
    #[error("another video frame read is in progress")]
    VideoReadInProgress,
    #[error("{reason}")]
    Operation { reason: String },
    #[error("a LAN connection attempt is already active")]
    LanConnectInProgress,
    #[error("LAN connection cancelled")]
    Cancelled,
}

impl FfiError {
    fn invalid(reason: impl Display) -> Self {
        Self::InvalidArgument {
            reason: reason.to_string(),
        }
    }

    fn operation(reason: impl Display) -> Self {
        Self::Operation {
            reason: reason.to_string(),
        }
    }
}

/// Owns the async I/O runtime shared by sessions created by this client.
#[derive(uniffi::Object)]
pub struct PadDeskClient {
    state_dir: PathBuf,
    runtime: Arc<Runtime>,
    lan: CancellableOperation,
    #[cfg(any(target_os = "android", target_os = "linux", test))]
    usb: CancellableOperation,
}

#[uniffi::export]
impl PadDeskClient {
    #[uniffi::constructor]
    pub fn new(state_dir: String) -> Result<Arc<Self>, FfiError> {
        if state_dir.is_empty() {
            return Err(FfiError::invalid("state_dir must not be empty"));
        }
        let state_dir = PathBuf::from(state_dir);
        std::fs::create_dir_all(&state_dir).map_err(|error| {
            FfiError::operation(format_args!("create state directory: {error}"))
        })?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("paddesk-client-io")
            .enable_all()
            .build()
            .map_err(|error| FfiError::operation(format_args!("start client runtime: {error}")))?;
        Ok(Arc::new(Self {
            state_dir,
            runtime: Arc::new(runtime),
            lan: CancellableOperation::default(),
            #[cfg(any(target_os = "android", target_os = "linux", test))]
            usb: CancellableOperation::default(),
        }))
    }

    /// Collects distinct hosts during the specified discovery window.
    pub fn discover_hosts(&self, timeout_ms: u32) -> Result<Vec<FfiDiscoveredHost>, FfiError> {
        if timeout_ms == 0 {
            return Ok(Vec::new());
        }
        self.runtime
            .block_on(discovery::discover_hosts(Duration::from_millis(
                timeout_ms.into(),
            )))
    }

    /// Accepts a numeric IP or IP:port. An omitted port uses the PadDesk default.
    pub fn connect_lan(
        &self,
        address: String,
        expected_host_id_hex: Option<String>,
        pin: Option<String>,
        pin_provider: Option<Box<dyn PairingPinProvider>>,
        req: FfiDisplayReq,
    ) -> Result<Arc<PadDeskSession>, FfiError> {
        let config = ClientConfig {
            address: QuicAddress {
                addr: parse_address(&address)?,
                expected_id: expected_host_id_hex
                    .as_deref()
                    .map(parse_host_id)
                    .transpose()?,
            },
            platform: Platform::Android,
            mode: req.mode(),
            device_name: req.device_name,
            pin,
            trust_loopback: false,
        };
        let client = self.runtime.block_on(self.lan.wait(
            FfiError::LanConnectInProgress,
            FfiError::Cancelled,
            async {
                Client::connect_with_pin_provider(
                    &self.state_dir,
                    config,
                    move |host_name| async move {
                        let missing_pin = || std::io::Error::other("pairing PIN was not provided");
                        let provider = pin_provider.ok_or_else(missing_pin)?;
                        let (reply, pin) = oneshot::channel();
                        // The foreign callback can block. Keep it outside the runtime so neither
                        // cancelling the attempt nor dropping the runtime waits for the UI.
                        thread::Builder::new()
                            .name("paddesk-pairing-pin".into())
                            .spawn(move || {
                                let _ = reply.send(provider.request_pin(host_name));
                            })?;
                        Ok(pin.await?.ok_or_else(missing_pin)?)
                    },
                )
                .await
                .map_err(|error| {
                    FfiError::operation(format_args!("LAN connection failed: {error:#}"))
                })
            },
        ))?;
        Ok(self.session(client))
    }

    /// Cancels the active LAN attempt from another thread. Safe to call while idle.
    pub fn cancel_lan_connect(&self) {
        self.lan.cancel();
    }

    /// Blocks for an Android/Linux abstract socket connection and negotiation.
    pub fn listen_usb_abstract(
        &self,
        socket_name: String,
        req: FfiDisplayReq,
    ) -> Result<Arc<PadDeskSession>, FfiError> {
        #[cfg(any(target_os = "android", target_os = "linux"))]
        {
            if socket_name.is_empty() || socket_name.as_bytes().contains(&0) {
                return Err(FfiError::invalid(
                    "expected a nonempty abstract socket name without NUL bytes",
                ));
            }
            let config = paddesk_client_core::UsbClientConfig {
                state_dir: self.state_dir.clone(),
                platform: Platform::Android,
                mode: req.mode(),
                device_name: req.device_name,
            };
            let client = self.runtime.block_on(self.usb.wait(
                FfiError::UsbListenInProgress,
                FfiError::UsbListenCanceled,
                async {
                    paddesk_client_core::listen_android_usb_abstract(&socket_name, config)
                        .await
                        .map_err(|error| {
                            FfiError::operation(format_args!("USB connection failed: {error:#}"))
                        })
                },
            ))?;
            Ok(self.session(client))
        }
        #[cfg(not(any(target_os = "android", target_os = "linux")))]
        {
            let _ = (socket_name, req);
            Err(FfiError::Unsupported)
        }
    }

    /// Wakes a pending USB listen from another thread. Safe to call while idle.
    pub fn cancel_usb_listen(&self) {
        #[cfg(any(target_os = "android", target_os = "linux", test))]
        self.usb.cancel();
    }
}

impl PadDeskClient {
    fn session(&self, client: Client) -> Arc<PadDeskSession> {
        Arc::new(PadDeskSession {
            client,
            runtime: Arc::clone(&self.runtime),
            video_read: Mutex::new(()),
        })
    }
}

fn parse_address(address: &str) -> Result<SocketAddr, FfiError> {
    let address = address.trim();
    address
        .parse::<SocketAddr>()
        .or_else(|_| {
            address
                .parse::<IpAddr>()
                .map(|ip| SocketAddr::new(ip, QUIC_PORT))
        })
        .map_err(|_| FfiError::invalid("address must be a numeric IP or IP:port"))
}

fn parse_host_id(host_id: &str) -> Result<DiscoveryId, FfiError> {
    let mut id = DiscoveryId::default();
    hex::decode_to_slice(host_id, &mut id)
        .map_err(|_| FfiError::invalid("host ID must have 16 hexadecimal digits"))?;
    Ok(id)
}

#[derive(uniffi::Object)]
pub struct PadDeskSession {
    client: Client,
    runtime: Arc<Runtime>,
    video_read: Mutex<()>,
}

#[uniffi::export]
impl PadDeskSession {
    pub fn session_info(&self) -> FfiSessionInfo {
        FfiSessionInfo {
            host_id_hex: hex::encode(self.client.host_id),
            host_name: self.client.host_name.clone(),
            address: self.client.peer_address.clone().unwrap_or_default(),
            is_usb: self.client.link_type != LinkType::Lan,
        }
    }

    pub fn negotiated_display(&self) -> FfiDisplayAck {
        (&self.client.display).into()
    }

    /// Reads a complete Annex-B frame on a single decoder feeder thread.
    /// Returns None on timeout, including from a zero-timeout poll of an empty inbox.
    pub fn next_video_frame(&self, timeout_ms: u32) -> Result<Option<FfiVideoFrame>, FfiError> {
        let _reader = self
            .video_read
            .try_lock()
            .map_err(|_| FfiError::VideoReadInProgress)?;
        let (pending, closed) = self.client.try_next_frame();
        if closed {
            return Err(FfiError::SessionClosed);
        }
        let frame = if pending.is_none() && timeout_ms != 0 {
            match self.runtime.block_on(async {
                time::timeout(
                    Duration::from_millis(timeout_ms.into()),
                    self.client.next_frame(),
                )
                .await
            }) {
                Ok(Some(frame)) => Some(frame),
                Ok(None) => return Err(FfiError::SessionClosed),
                Err(_) => None,
            }
        } else {
            pending
        };
        Ok(frame.map(|frame| FfiVideoFrame::from_core(frame, self.client.display.applied_codec)))
    }

    /// Pass the last cursor shape applied locally, or 0 before receiving a shape.
    pub fn cursor_snapshot(&self, last_shape_id: u64) -> FfiCursorSnapshot {
        FfiCursorSnapshot::from_core(self.client.cursor_snapshot(), last_shape_id)
    }

    pub fn hud_stats(&self) -> FfiHudStats {
        self.client.hud_stats().into()
    }

    pub fn report_decode_metrics(&self, decode_us: u32, present_us: u32) {
        let present = (present_us != 0).then(|| Duration::from_micros(present_us.into()));
        self.client
            .report_render(Duration::from_micros(decode_us.into()), present);
    }

    pub fn send_touch_frame(
        &self,
        seq: u16,
        client_ts_us: u32,
        points: Vec<FfiTouchPoint>,
    ) -> Result<(), FfiError> {
        let mut contacts = [TouchPoint::default(); MAX_TOUCH_CONTACTS];
        let contacts = contacts.get_mut(..points.len()).ok_or_else(|| {
            FfiError::invalid(format_args!(
                "at most {MAX_TOUCH_CONTACTS} touch contacts are allowed"
            ))
        })?;
        for (contact, point) in contacts.iter_mut().zip(points) {
            *contact = point.into();
        }
        let frame = TouchFrame::new(seq, client_ts_us, contacts).map_err(FfiError::invalid)?;
        self.client
            .send_touch_frame(frame)
            .map_err(FfiError::operation)
    }

    #[allow(clippy::too_many_arguments)] // Keep the flat Kotlin mouse event API.
    pub fn send_mouse_event(
        &self,
        seq: u16,
        relative: bool,
        buttons: u8,
        x: i16,
        y: i16,
        wheel_v: i16,
        wheel_h: i16,
        client_ts_us: u32,
    ) -> Result<(), FfiError> {
        self.client
            .send_mouse_event(MouseEvent {
                seq,
                mode: if relative {
                    MouseEvent::REL
                } else {
                    MouseEvent::ABS
                },
                buttons,
                x,
                y,
                wheel_v,
                wheel_h,
                client_ts_us,
            })
            .map_err(FfiError::operation)
    }

    pub fn send_key_event(
        &self,
        seq: u16,
        scancode: u16,
        down: bool,
        extended: bool,
        modifiers: u16,
    ) -> Result<(), FfiError> {
        let flags = (if down { KeyEvent::DOWN } else { 0 })
            | (if extended { KeyEvent::EXTENDED } else { 0 });
        self.client
            .send_key_event(KeyEvent {
                seq,
                scancode,
                flags,
                reserved: 0,
                modifiers,
            })
            .map_err(FfiError::operation)
    }

    pub fn request_idr(&self) -> Result<(), FfiError> {
        self.client.request_idr().map_err(FfiError::operation)
    }

    pub fn disconnect(&self, reclaim_now: bool) -> Result<(), FfiError> {
        self.runtime
            .block_on(self.client.disconnect(reclaim_now))
            .map_err(|error| FfiError::operation(format_args!("disconnect failed: {error:#}")))
    }
}
