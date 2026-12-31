#![forbid(unsafe_code)]

mod cursor;
mod standby;
mod stats;

use std::{
    collections::HashSet,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use paddesk_protocol::*;
use paddesk_transport::{
    discovery::{BroadcastBrowser, DiscoveredHost, MdnsBrowser, MdnsEvent, QUIC_PORT},
    fec::{validate_shard, ReassembledFrame, VideoEvent, VideoReassembler},
    identity::{discovery_id, DiscoveryId, Identity, TrustStore},
    quic::{QuicAddress, QuicTransport},
    usb_session::{UsbRole, UsbSession},
    Datagram, PadDeskSession, ReceivedMessage, Transport, TransportError,
};
use tokio::{
    sync::{mpsc, watch, Notify},
    time,
};

pub use cursor::{CursorCache, CursorShape, CursorSnapshot};
pub use standby::{start_standby, ClientStandby, ClientStandbyConfig};
pub use stats::HudStats;
use stats::Stats;

const QUIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(60);

pub enum Input {
    Touch(TouchFrame),
    Mouse(MouseEvent),
    Key(KeyEvent),
    RequestIdr(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub max_width: u16,
    pub max_height: u16,
    pub max_refresh_hz: u16,
    pub supported_codecs: Vec<CodecId>,
}

impl ClientCapabilities {
    pub fn from_hello(hello: &ClientHello) -> Self {
        Self {
            max_width: hello.screen_w,
            max_height: hello.screen_h,
            max_refresh_hz: hello.max_refresh_hz,
            supported_codecs: [CodecId::Hevc, CodecId::H264]
                .into_iter()
                .filter(|codec| hello.decoders.contains(&decoder_cap(*codec)))
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_width >= 16
                && self.max_height >= 16
                && self.max_refresh_hz > 0
                && !self.supported_codecs.is_empty(),
            "invalid client display capabilities"
        );
        Ok(())
    }
}

fn decoder_cap(codec: CodecId) -> CodecCap {
    match codec {
        CodecId::Hevc => CodecCap::Hevc8Bit,
        CodecId::H264 => CodecCap::H264,
    }
}

pub struct ClientConfig {
    pub address: QuicAddress,
    pub device_name: String,
    pub platform: Platform,
    pub mode: DisplayConfigReq,
    pub pin: Option<String>,
    pub trust_loopback: bool,
}

pub struct UsbClientConfig {
    pub state_dir: std::path::PathBuf,
    pub device_name: String,
    pub platform: Platform,
    pub mode: DisplayConfigReq,
}

pub async fn connect_lan(path: &Path, config: ClientConfig) -> Result<Client> {
    Client::connect(path, config).await
}

/// Accept one connection on the supplied, authorized USB byte stream.
pub async fn serve_usb_tunnel(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    config: UsbClientConfig,
) -> Result<Client> {
    let epoch = Instant::now();
    std::fs::create_dir_all(&config.state_dir)?;
    let identity = Identity::load_or_create(config.state_dir.join("identity.toml"))?;
    let session = PadDeskSession::Usb(UsbSession::new(stream, UsbRole::Client, LinkType::Usb2));
    let hello = ClientOffer {
        device_name: config.device_name,
        platform: config.platform,
        mode: Some(config.mode),
        capabilities: None,
        pin: None,
        auto: false,
        approval: None,
    };
    time::timeout(
        NEGOTIATION_TIMEOUT,
        Client::start_session(
            session,
            None,
            &identity,
            hello,
            |_| async {
                bail!("the physical USB link does not use a LAN pairing PIN");
            },
            epoch,
        ),
    )
    .await
    .context("USB negotiation timed out")?
}

#[cfg(any(target_os = "android", target_os = "linux"))]
pub async fn listen_android_usb_abstract(name: &str, config: UsbClientConfig) -> Result<Client> {
    let listener = paddesk_transport::usb_session::bind_usb_abstract(name)?;
    let (stream, _) = listener.accept().await?;
    serve_usb_tunnel(stream, config).await
}

pub async fn discover() -> Result<QuicAddress> {
    DiscoveryBrowser::start().await?.next().await
}

/// A merged discovery stream. Each advertised device ID is emitted once.
pub struct DiscoveryBrowser {
    mdns: Option<MdnsBrowser>,
    broadcast: Option<BroadcastBrowser>,
    seen: HashSet<DiscoveryId>,
}

impl DiscoveryBrowser {
    pub async fn start() -> Result<Self> {
        let mdns = MdnsBrowser::start();
        let broadcast = BroadcastBrowser::start().await;
        if let (Err(mdns), Err(broadcast)) = (&mdns, &broadcast) {
            bail!("mDNS discovery failed: {mdns}; broadcast discovery failed: {broadcast}");
        }
        Ok(Self {
            mdns: mdns.ok(),
            broadcast: broadcast.ok(),
            seen: HashSet::new(),
        })
    }

    pub async fn next(&mut self) -> Result<QuicAddress> {
        loop {
            let host = tokio::select! {
                result = async { self.mdns.as_ref().unwrap().next().await }, if self.mdns.is_some() => {
                    match result {
                        Ok(MdnsEvent::Resolved { host, .. }) => host,
                        Ok(_) => continue,
                        Err(error) => {
                            self.mdns = None;
                            if self.broadcast.is_none() { return Err(error.into()); }
                            continue;
                        }
                    }
                }
                result = async { self.broadcast.as_ref().unwrap().next().await }, if self.broadcast.is_some() => {
                    match result {
                        Ok(host) => host,
                        Err(error) => {
                            self.broadcast = None;
                            if self.mdns.is_none() { return Err(error.into()); }
                            continue;
                        }
                    }
                }
                else => bail!("no active discovery sources"),
            };
            if let Some(address) = unique_address(&mut self.seen, &host) {
                return Ok(address);
            }
        }
    }
}

fn unique_address(seen: &mut HashSet<DiscoveryId>, host: &DiscoveredHost) -> Option<QuicAddress> {
    host.quic_addresses()
        .next()
        .filter(|_| seen.insert(host.advertisement.id))
}

pub struct Client {
    /// Initial negotiation result, retained for existing callers.
    pub display: DisplayConfigAck,
    pub display_watch: watch::Receiver<DisplayState>,
    pub host_id: DiscoveryId,
    pub host_name: String,
    pub peer_address: Option<String>,
    pub link_type: LinkType,
    pub dry_run_input: bool,
    pub cursor: watch::Receiver<CursorSnapshot>,
    pub hud: watch::Receiver<HudStats>,
    frames: Arc<FrameSlot>,
    input: mpsc::Sender<Input>,
    stats: Arc<Mutex<Stats>>,
    stop: watch::Sender<bool>,
    session: Arc<PadDeskSession>,
}

/// Disconnect with a boolean reclaim flag or an explicit protocol policy.
pub struct DisconnectPolicy(ReclaimPolicy);

impl From<bool> for DisconnectPolicy {
    fn from(reclaim_now: bool) -> Self {
        Self(if reclaim_now {
            ReclaimPolicy::ReclaimNow
        } else {
            ReclaimPolicy::GracePeriod
        })
    }
}

impl From<ReclaimPolicy> for DisconnectPolicy {
    fn from(policy: ReclaimPolicy) -> Self {
        Self(policy)
    }
}

#[derive(Debug, Clone)]
pub struct DisplayState {
    pub config: DisplayConfigAck,
    pub generation: u64,
    boundary: Option<(u32, Instant)>,
}

pub struct DecodedInputFrame {
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub codec: CodecId,
    pub is_keyframe: bool,
    pub is_static_sharp: bool,
    pub annex_b: bytes::Bytes,
}

struct ClientOffer {
    device_name: String,
    platform: Platform,
    mode: Option<DisplayConfigReq>,
    capabilities: Option<ClientCapabilities>,
    pin: Option<String>,
    auto: bool,
    approval: Option<standby::Approval>,
}

pub struct VideoFrame {
    pub frame: ReassembledFrame,
    pub recv_ts_us: u64,
    pub display: DisplayState,
    pub capture_to_recv_us: Option<u64>,
}

#[derive(Default)]
struct FrameSlot {
    pending: Mutex<(Option<VideoFrame>, bool)>,
    changed: Notify,
}

impl FrameSlot {
    fn push(&self, frame: VideoFrame) {
        let mut state = self.pending.lock().unwrap();
        if state
            .0
            .as_ref()
            .is_none_or(|old| !old.frame.vflags.contains(VideoFlags::IS_KEYFRAME))
            || frame.frame.vflags.contains(VideoFlags::IS_KEYFRAME)
        {
            state.0 = Some(frame);
            self.changed.notify_one();
        }
    }

    fn close(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .1 = true;
        self.changed.notify_one();
    }
}

struct ReceiverGuard {
    frames: Arc<FrameSlot>,
    session: Arc<PadDeskSession>,
}

impl Drop for ReceiverGuard {
    fn drop(&mut self) {
        self.frames.close();
        self.session.close();
    }
}

impl Client {
    pub async fn connect(path: &Path, config: ClientConfig) -> Result<Self> {
        Self::connect_with_pin(path, config, || {
            anyhow::bail!("host requires a pairing PIN")
        })
        .await
    }

    pub async fn connect_with_pin(
        path: &Path,
        config: ClientConfig,
        request_pin: impl FnOnce() -> Result<String>,
    ) -> Result<Self> {
        Self::connect_with_async_pin(path, config, || std::future::ready(request_pin())).await
    }

    pub async fn connect_with_async_pin<F: Future<Output = Result<String>>>(
        path: &Path,
        config: ClientConfig,
        request_pin: impl FnOnce() -> F,
    ) -> Result<Self> {
        Self::connect_with_pin_provider(path, config, |_| request_pin()).await
    }

    pub async fn connect_with_pin_provider<F: Future<Output = Result<String>>>(
        path: &Path,
        config: ClientConfig,
        request_pin: impl FnOnce(String) -> F,
    ) -> Result<Self> {
        Self::connect_with_capabilities_and_pin_provider(path, config, None, request_pin).await
    }

    /// Pass measured decoder and display capabilities when they are available.
    pub async fn connect_with_capabilities_and_pin_provider<F: Future<Output = Result<String>>>(
        path: &Path,
        config: ClientConfig,
        capabilities: Option<ClientCapabilities>,
        request_pin: impl FnOnce(String) -> F,
    ) -> Result<Self> {
        if let Some(caps) = &capabilities {
            caps.validate()?;
        }
        let epoch = Instant::now();
        std::fs::create_dir_all(path)?;
        let identity = Arc::new(Identity::load_or_create(path.join("identity.toml"))?);
        let trust = TrustStore::new(path.join("trusted_devices.toml"));
        let ip = if config.address.addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let transport = QuicTransport::client(SocketAddr::new(ip, 0), identity.clone(), trust)?;
        let target = config.address.addr;
        let firewall_hint = || {
            format!("QUIC connection to {target} timed out. Verify both devices are on the same LAN subnet and Windows Firewall allows inbound UDP on the target port (PadDesk default UDP {QUIC_PORT})")
        };
        let session = time::timeout(QUIC_CONNECT_TIMEOUT, transport.connect(config.address))
            .await
            .with_context(firewall_hint)?
            .map_err(|error| {
                let message = if error.is_quic_timeout() {
                    firewall_hint()
                } else {
                    format!("QUIC connection to {target} failed")
                };
                anyhow::Error::new(error).context(message)
            })?;
        let offer = ClientOffer {
            device_name: config.device_name,
            platform: config.platform,
            mode: Some(config.mode),
            capabilities,
            pin: config.pin,
            auto: config.trust_loopback && config.address.addr.ip().is_loopback(),
            approval: None,
        };
        time::timeout(
            NEGOTIATION_TIMEOUT,
            Self::start_session(
                session.into(),
                Some(Arc::new(transport)),
                &identity,
                offer,
                request_pin,
                epoch,
            ),
        )
        .await
        .with_context(|| format!("LAN session negotiation or pairing with {target} timed out"))?
    }

    async fn start_session<F: Future<Output = Result<String>>>(
        session: PadDeskSession,
        transport: Option<Arc<QuicTransport>>,
        identity: &Identity,
        config: ClientOffer,
        request_pin: impl FnOnce(String) -> F,
        epoch: Instant,
    ) -> Result<Self> {
        let sender = session.sender();
        let lan = session.lan();
        let auto = config.auto;
        let flags = if lan.is_some_and(|session| session.is_trusted()) {
            HELLO_PEER_PINNED
        } else {
            0
        } | if auto { HELLO_TRUST_LOOPBACK } else { 0 }
            | HELLO_LIVE_DISPLAY
            | if config.mode.is_none() {
                HELLO_STANDBY
            } else {
                0
            };
        let caps = config.capabilities.unwrap_or_else(|| {
            let mode = config.mode.as_ref().expect("legacy display request");
            ClientCapabilities {
                max_width: mode.width,
                max_height: mode.height,
                max_refresh_hz: mode.refresh_hz,
                supported_codecs: vec![CodecId::Hevc, CodecId::H264],
            }
        });
        let hello = ClientHello {
            proto_ver: PROTOCOL_VERSION,
            device_id: identity.device_id(),
            device_name: config.device_name,
            platform: config.platform,
            screen_w: caps.max_width,
            screen_h: caps.max_height,
            max_refresh_hz: caps.max_refresh_hz,
            dpi: 96,
            decoders: caps
                .supported_codecs
                .iter()
                .copied()
                .map(decoder_cap)
                .collect(),
            link_hint: session.link(),
        };
        sender
            .send_control(&ControlMessage::ClientHello(hello), flags)
            .await?;
        let server = next_control(&session).await?;
        let host_selects = server.header.flags & SERVER_SELECTS_DISPLAY != 0;
        let dry_run_input = server.header.flags & SERVER_DRY_RUN_INPUT != 0;
        let server_usb3 = server.header.flags & paddesk_transport::usb_session::SERVER_USB3 != 0;
        let ControlMessage::ServerHello(server) = server.decode()? else {
            bail!("expected ServerHello")
        };
        ensure!(
            server.proto_ver == PROTOCOL_VERSION,
            "incompatible host protocol"
        );
        if let Some(lan) = lan {
            ensure!(
                server.host_id == lan.peer_id(),
                "ServerHello identity does not match the LAN peer certificate"
            );
            match server.auth_state {
                AuthState::Trusted if lan.is_trusted() => {}
                AuthState::Trusted if auto => lan.trust_loopback_peer()?,
                AuthState::Trusted => bail!("host certificate requires pairing"),
                AuthState::PairRequired => {
                    let challenge = next_control(&session).await?;
                    let ControlMessage::PairChallenge(challenge) = challenge.decode()? else {
                        bail!("expected PairChallenge")
                    };
                    if let Some(approval) = config.approval {
                        let code = lan.host_approval_code(&challenge)?;
                        let accepted =
                            lan.is_trusted() || approval(server.host_name.clone(), code).await?;
                        let proof = if accepted {
                            lan.approve_host(&challenge)?
                        } else {
                            PairConfirm {
                                accepted: false,
                                pin_hmac: [0; 32],
                            }
                        };
                        sender
                            .send_control(&ControlMessage::PairConfirm(proof), 0)
                            .await?;
                        ensure!(accepted, "host was rejected by the client operator");
                        let reply = next_control(&session).await?;
                        let ControlMessage::PairConfirm(proof) = reply.decode()? else {
                            bail!("expected PairConfirm")
                        };
                        lan.finish_host_approval(&challenge, &proof)?;
                    } else {
                        let pin = match config.pin {
                            Some(pin) => pin,
                            None => request_pin(server.host_name.clone()).await?,
                        };
                        let proof = lan.answer_pairing(&challenge, pin.trim())?;
                        sender
                            .send_control(&ControlMessage::PairConfirm(proof), 0)
                            .await?;
                        let reply = next_control(&session).await?;
                        let ControlMessage::PairConfirm(proof) = reply.decode()? else {
                            bail!("expected PairConfirm")
                        };
                        lan.finish_pairing(&challenge, pin.trim(), &proof)?;
                    }
                }
            }
        } else {
            ensure!(
                server.auth_state == AuthState::Trusted,
                "USB host rejected the physical session"
            );
        }
        if !host_selects {
            let mode = config
                .mode
                .context("standby requires a host-selected display mode")?;
            sender
                .send_control(&ControlMessage::DisplayConfigReq(mode), 0)
                .await?;
        }
        let ack = next_control(&session).await?;
        let ControlMessage::DisplayConfigAck(display) = ack.decode()? else {
            bail!("expected DisplayConfigAck")
        };
        ensure!(
            display.ok,
            "display rejected: {}",
            display.error_msg.as_deref().unwrap_or("unknown reason")
        );
        let (display_send, display_watch) = watch::channel(DisplayState {
            config: display.clone(),
            generation: 0,
            boundary: None,
        });
        let (input, outgoing) = mpsc::channel(128);
        let (cursor_send, cursor) = watch::channel(CursorSnapshot::default());
        let link = if lan.is_none() && server_usb3 {
            LinkType::Usb3
        } else {
            session.link()
        };
        let peer_address = lan.map(|lan| lan.peer_address().to_string());
        let (hud_send, hud) = watch::channel(HudStats::new(display.applied_codec, link));
        let (stop, mut shutdown) = watch::channel(false);
        let frames = Arc::new(FrameSlot::default());
        let stats = Arc::new(Mutex::new(Stats::default()));
        let realtime = Realtime {
            frames: frames.clone(),
            stats: stats.clone(),
            cursor: Mutex::new(CursorCache::default()),
            cursor_send,
            hud: hud_send,
            display: display_send,
            epoch,
        };
        let session = Arc::new(session);
        let guard = ReceiverGuard {
            frames: frames.clone(),
            session: session.clone(),
        };
        tokio::spawn(async move {
            let session = &guard.session;
            let result = tokio::select! {
                result = realtime.control(session) => result,
                result = realtime.cursor(session) => result,
                result = realtime.video(session) => result,
                result = send_input(session, outgoing) => result,
                _ = shutdown.changed() => Ok(()),
            };
            if let Err(error) = result {
                eprintln!("PadDesk session: {error:#}");
            }
            drop(guard);
            drop(transport);
        });
        Ok(Self {
            display,
            display_watch,
            host_id: discovery_id(server.host_id),
            host_name: server.host_name,
            peer_address,
            link_type: link,
            dry_run_input,
            cursor,
            hud,
            frames,
            input,
            stats,
            stop,
            session,
        })
    }

    /// Poll the single-consumer inbox. The second field signals disconnect.
    pub fn try_next_frame(&self) -> (Option<VideoFrame>, bool) {
        let mut state = self.frames.pending.lock().unwrap();
        (state.0.take(), state.1)
    }

    /// There is a single video consumer. The next pending non-IDR can be
    /// replaced while the hardware decoder is processing its current sample.
    pub async fn next_frame(&self) -> Option<VideoFrame> {
        loop {
            let notified = self.frames.changed.notified();
            {
                let mut state = self.frames.pending.lock().unwrap();
                if state.0.is_some() {
                    return state.0.take();
                }
                if state.1 {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub fn display_config(&self) -> DisplayState {
        self.display_watch.borrow().clone()
    }

    pub async fn next_video_frame(&self) -> Option<DecodedInputFrame> {
        let VideoFrame { frame, display, .. } = self.next_frame().await?;
        Some(DecodedInputFrame {
            frame_id: frame.frame_id,
            capture_ts_us: frame.capture_ts_us,
            codec: display.config.applied_codec,
            is_keyframe: frame.vflags.contains(VideoFlags::IS_KEYFRAME),
            is_static_sharp: frame.vflags.contains(VideoFlags::IS_STATIC_SHARP),
            annex_b: frame.annex_b,
        })
    }

    pub fn cursor_snapshot(&self) -> CursorSnapshot {
        self.cursor.borrow().clone()
    }
    pub fn hud_stats(&self) -> HudStats {
        *self.hud.borrow()
    }

    pub fn send_touch_frame(&self, frame: TouchFrame) -> Result<()> {
        self.try_send_input(Input::Touch(frame))
    }

    pub fn send_mouse_event(&self, event: MouseEvent) -> Result<()> {
        self.try_send_input(Input::Mouse(event))
    }

    pub fn send_key_event(&self, event: KeyEvent) -> Result<()> {
        self.try_send_input(Input::Key(event))
    }

    pub fn request_idr(&self) -> Result<()> {
        self.try_send_input(Input::RequestIdr(u32::MAX))
    }

    pub fn try_send_input(&self, input: Input) -> Result<()> {
        if let Err(error) = self.input.try_send(input) {
            self.close();
            bail!("input queue closed or full: {error}");
        }
        Ok(())
    }

    pub fn report_render(&self, decode: Duration, present: Option<Duration>) {
        self.stats.lock().unwrap().render(decode, present);
    }

    pub async fn disconnect(&self, policy: impl Into<DisconnectPolicy>) -> Result<()> {
        let policy = policy.into().0;
        let result = time::timeout(Duration::from_secs(1), async {
            self.session
                .sender()
                .send_control(
                    &ControlMessage::SessionControl(SessionControl {
                        action: SessionAction::Disconnect(policy),
                    }),
                    0,
                )
                .await?;
            // A local QUIC close can discard STREAM frames queued for transmission.
            // Wait for the host to consume Disconnect and close its end first.
            self.session.closed().await;
            Ok::<_, TransportError>(())
        })
        .await;
        self.close();
        result.context("host did not close after Disconnect")??;
        Ok(())
    }

    pub fn close(&self) {
        self.stop.send_replace(true);
        self.session.close();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

async fn next_control(session: &PadDeskSession) -> Result<ReceivedMessage> {
    session
        .receiver()
        .recv_control()
        .await?
        .context("control stream closed")
}

async fn send_input(session: &PadDeskSession, mut input: mpsc::Receiver<Input>) -> Result<()> {
    let sender = session.sender();
    let mut last_pli: Option<Instant> = None;
    while let Some(event) = input.recv().await {
        let message = match event {
            Input::Touch(frame) => ControlMessage::TouchFrame(frame),
            Input::Mouse(event) => ControlMessage::MouseEvent(event),
            Input::Key(event) => ControlMessage::KeyEvent(event),
            Input::RequestIdr(last_good_frame_id) => {
                let now = Instant::now();
                if last_pli.is_some_and(|previous| {
                    now.duration_since(previous) < Duration::from_millis(180)
                }) {
                    continue;
                }
                last_pli = Some(now);
                ControlMessage::ForceIdrReq(ForceIdrReq { last_good_frame_id })
            }
        };
        sender.send_input(&message, 0).await?;
    }
    Ok(())
}

struct Realtime {
    frames: Arc<FrameSlot>,
    stats: Arc<Mutex<Stats>>,
    cursor: Mutex<CursorCache>,
    cursor_send: watch::Sender<CursorSnapshot>,
    hud: watch::Sender<HudStats>,
    display: watch::Sender<DisplayState>,
    epoch: Instant,
}

impl Realtime {
    fn timestamp(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    async fn control(&self, session: &PadDeskSession) -> Result<()> {
        let sender = session.sender();
        let mut tick = time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut seq = 0u32;
        let mut pending = None;
        let mut interval_start = Instant::now();
        let mut boundary = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let ping = Ping { seq, client_tx_us: self.timestamp() };
                    pending.replace(ping);
                    sender.send_control(&ControlMessage::Ping(ping), 0).await?;
                    let now = Instant::now();
                    let queued = usize::from(self.frames.pending.lock().unwrap().0.is_some());
                    let hud = *self.hud.borrow();
                    let (snapshot, telemetry) = self.stats.lock().unwrap().interval(hud, now - interval_start, queued);
                    interval_start = now;
                    self.hud.send_replace(snapshot);
                    sender.send_control(&ControlMessage::TelemetryReport(telemetry), 0).await?;
                    seq = seq.wrapping_add(1);
                }
                msg = next_control(session) => {
                    match msg?.decode()? {
                        ControlMessage::Pong(pong) if pending.is_some_and(|ping| {
                            ping.seq == pong.seq && ping.client_tx_us == pong.client_tx_us
                        }) => {
                            pending = None;
                            self.stats.lock().unwrap().pong(pong, self.timestamp());
                        }
                        ControlMessage::DisplayVideoBoundary(timestamp) => boundary = Some(timestamp),
                        ControlMessage::DisplayConfigAck(config) if config.ok => {
                            self.frames.pending.lock().unwrap().0 = None;
                            self.hud.send_modify(|stats| stats.codec = config.applied_codec);
                            let applied_boundary = boundary.take();
                            self.display.send_modify(|display| {
                                display.config = config;
                                display.generation += 1;
                                display.boundary = applied_boundary.map(|first| (first, Instant::now()));
                            });
                            if let Some(first) = applied_boundary {
                                sender.send_control(&ControlMessage::DisplayVideoBoundary(first), 0).await?;
                            }
                            sender.send_input(&ControlMessage::ForceIdrReq(ForceIdrReq {
                                last_good_frame_id: u32::MAX,
                            }), 0).await?;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn cursor(&self, session: &PadDeskSession) -> Result<()> {
        loop {
            let msg = session
                .receiver()
                .recv_cursor()
                .await?
                .context("cursor stream closed")?;
            if let ControlMessage::CursorShapeUpdate(shape) = msg.decode()? {
                let mut cache = self.cursor.lock().unwrap();
                cache.insert(shape)?;
                self.cursor_send.send_replace(cache.snapshot());
            }
        }
    }

    async fn video(&self, session: &PadDeskSession) -> Result<()> {
        let mut reassembler = VideoReassembler::default();
        let receiver = session.receiver();
        let sender = session.sender();
        let mut display_watch = self.display.subscribe();
        let mut display = display_watch.borrow_and_update().clone();
        let mut await_idr = false;
        loop {
            let event = if let Some(event) = reassembler.poll(Instant::now()) {
                Some(event)
            } else {
                let deadline = reassembler.next_deadline();
                tokio::select! {
                    biased;
                    _ = display_watch.changed() => {
                        display = display_watch.borrow_and_update().clone();
                        reassembler = VideoReassembler::default();
                        await_idr = true;
                        continue;
                    }
                    incoming = receiver.recv_datagram() => match incoming {
                        Ok(Datagram::CursorMove(movement)) => {
                            let mut cursor = self.cursor.lock().unwrap();
                            if cursor.move_to(movement) { self.cursor_send.send_replace(cursor.snapshot()); }
                            None
                        }
                        Ok(Datagram::UsbVideo(frame)) if after_boundary(&display, frame.frame_id) => {
                            Some(VideoEvent::Frame(frame))
                        }
                        Ok(Datagram::VideoShard(shard)) => {
                            if display.boundary.is_some_and(|(_, received)| received.elapsed() <= QUIC_CONNECT_TIMEOUT)
                                && validate_shard(&shard).is_ok_and(|header| !after_boundary(&display, header.frame_id))
                            {
                                continue;
                            }
                            let now = Instant::now();
                            match reassembler.push(shard.clone(), now) {
                                Ok(event) => event,
                                Err(_) => {
                                    self.stats.lock().unwrap().drop_datagram();
                                    reassembler.drop_datagram(Some(&shard), now)
                                }
                            }
                        }
                        Ok(_) => None,
                        Err(TransportError::InvalidDatagram) => {
                            self.stats.lock().unwrap().drop_datagram();
                            reassembler.drop_datagram(None, Instant::now())
                        }
                        Err(error) => return Err(error.into()),
                    },
                    _ = async { time::sleep_until(deadline.expect("enabled deadline").into()).await }, if deadline.is_some() => None,
                }
            };
            match event {
                Some(VideoEvent::Frame(frame)) => {
                    if display_watch.has_changed().unwrap_or(false)
                        || (await_idr && !frame.vflags.contains(VideoFlags::IS_KEYFRAME))
                    {
                        continue;
                    }
                    await_idr = false;
                    let recv_ts_us = self.timestamp();
                    let capture_to_recv_us = self.stats.lock().unwrap().receive(&frame, recv_ts_us);
                    self.frames.push(VideoFrame {
                        frame,
                        recv_ts_us,
                        display: display.clone(),
                        capture_to_recv_us,
                    });
                }
                Some(VideoEvent::PliRequired { last_good_frame_id }) => {
                    sender
                        .send_input(
                            &ControlMessage::ForceIdrReq(ForceIdrReq {
                                last_good_frame_id: last_good_frame_id.unwrap_or(u32::MAX),
                            }),
                            0,
                        )
                        .await?;
                }
                None => {}
            }
        }
    }
}

fn after_boundary(display: &DisplayState, frame_id: u32) -> bool {
    // The 32-bit frame counter wraps. Old datagrams can only overlap a live
    // switch within the lifetime of the previous transport queues.
    display.boundary.is_none_or(|(first, received)| {
        received.elapsed() > QUIC_CONNECT_TIMEOUT || frame_id.wrapping_sub(first) < (1 << 31)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paddesk_transport::{discovery::Advertisement, fec::VideoPacketizer};

    #[test]
    fn discovery_deduplicates_mdns_and_broadcast_addresses_by_device_id() {
        let id = [7; 8];
        let advertisement = Advertisement::new(id, "PadDesk");
        let mut host = DiscoveredHost {
            advertisement,
            addresses: vec!["192.168.1.10:47890".parse().unwrap()],
        };
        let mut seen = HashSet::new();
        assert_eq!(
            unique_address(&mut seen, &host).unwrap().expected_id,
            Some(id)
        );
        host.addresses[0] = "192.168.2.10:47890".parse().unwrap();
        assert!(unique_address(&mut seen, &host).is_none());
    }

    #[tokio::test]
    async fn unresponsive_quic_peer_times_out_with_lan_and_firewall_diagnostics() {
        let scratch = tempfile::tempdir().unwrap();
        // Keep the socket bound and silent so the client gets no QUIC handshake or ICMP rejection.
        let silent_peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = silent_peer.local_addr().unwrap();
        let config = ClientConfig {
            address: QuicAddress {
                addr: target,
                expected_id: None,
            },
            device_name: "test client".into(),
            platform: Platform::Windows,
            mode: DisplayConfigReq {
                width: 640,
                height: 480,
                refresh_hz: 60,
                orientation: 0,
                codec: CodecId::H264,
                quality_preset: QualityPreset::SharpOffice,
                target_bitrate_kbps: 4000,
            },
            pin: None,
            trust_loopback: false,
        };
        let result = time::timeout(
            Duration::from_secs(12),
            Client::connect(scratch.path(), config),
        )
        .await
        .expect("QUIC connect exceeded the 8-second deadline");
        let error = result
            .err()
            .expect("silent UDP peer accepted a connection")
            .to_string();
        for text in [
            target.to_string().as_str(),
            "timed out",
            "same LAN subnet",
            "Windows Firewall",
            "UDP 47890",
        ] {
            assert!(error.contains(text), "missing {text:?} in {error:?}");
        }
    }

    #[tokio::test]
    async fn corrupted_video_requests_idr_and_leaves_input_and_control_alive() {
        let scratch = tempfile::tempdir().unwrap();
        let host_path = scratch.path().join("host");
        std::fs::create_dir(&host_path).unwrap();
        let identity = Arc::new(Identity::load_or_create(host_path.join("identity.toml")).unwrap());
        let transport = QuicTransport::listen(
            "127.0.0.1:0".parse().unwrap(),
            identity.clone(),
            TrustStore::new(host_path.join("trusted.toml")),
        )
        .unwrap();
        let config = ClientConfig {
            address: QuicAddress {
                addr: transport.local_addr().unwrap(),
                expected_id: Some(identity.discovery_id()),
            },
            device_name: "test client".into(),
            platform: Platform::Windows,
            mode: DisplayConfigReq {
                width: 640,
                height: 400,
                refresh_hz: 60,
                orientation: 0,
                codec: CodecId::H264,
                quality_preset: QualityPreset::SharpOffice,
                target_bitrate_kbps: 4000,
            },
            pin: None,
            trust_loopback: true,
        };
        let host = async {
            let session: PadDeskSession = transport.accept().await.unwrap().into();
            assert!(matches!(
                next_control(&session).await.unwrap().decode().unwrap(),
                ControlMessage::ClientHello(_)
            ));
            session.lan().unwrap().trust_loopback_peer().unwrap();
            let sender = session.sender();
            sender
                .send_control(
                    &ControlMessage::ServerHello(ServerHello {
                        proto_ver: PROTOCOL_VERSION,
                        host_id: identity.device_id(),
                        host_name: "Test Host".into(),
                        auth_state: AuthState::Trusted,
                        encoders: vec![CodecCap::H264],
                        vdd_available: false,
                    }),
                    0,
                )
                .await
                .unwrap();
            assert!(matches!(
                next_control(&session).await.unwrap().decode().unwrap(),
                ControlMessage::DisplayConfigReq(_)
            ));
            sender
                .send_control(
                    &ControlMessage::DisplayConfigAck(DisplayConfigAck {
                        ok: true,
                        applied_w: 640,
                        applied_h: 400,
                        applied_hz: 60,
                        applied_codec: CodecId::H264,
                        color_range: ColorRange::Limited,
                        error_msg: None,
                    }),
                    0,
                )
                .await
                .unwrap();
            let mut packetizer = VideoPacketizer::default();
            let mut damaged = packetizer
                .packetize(0, 0, VideoFlags::IS_KEYFRAME, &[0, 0, 1, 0x65], 0.0)
                .unwrap()[0]
                .to_vec();
            damaged[17..21].fill(0xff);
            sender
                .send_lan_video(vec![damaged.into()])
                .unwrap()
                .wait()
                .await
                .unwrap();
            let pli = session.receiver().recv_input().await.unwrap().unwrap();
            assert!(matches!(
                pli.decode().unwrap(),
                ControlMessage::ForceIdrReq(_)
            ));
            let idr = packetizer
                .packetize(1, 1, VideoFlags::IS_KEYFRAME, &[0, 0, 1, 0x65], 0.0)
                .unwrap();
            sender.send_lan_video(idr).unwrap().wait().await.unwrap();
            loop {
                let frame = session.receiver().recv_input().await.unwrap().unwrap();
                if matches!(frame.decode().unwrap(), ControlMessage::KeyEvent(_)) {
                    break;
                }
            }
            loop {
                let frame = next_control(&session).await.unwrap();
                if let ControlMessage::SessionControl(SessionControl { action }) =
                    frame.decode().unwrap()
                {
                    assert_eq!(action, SessionAction::Disconnect(ReclaimPolicy::ReclaimNow));
                    break;
                }
            }
            session.close();
        };
        let client_path = scratch.path().join("client");
        let client = async {
            let address = config.address.addr.to_string();
            let client = Client::connect(&client_path, config).await.unwrap();
            assert_eq!(client.host_id, identity.discovery_id());
            assert_eq!(client.host_name, "Test Host");
            assert_eq!(client.peer_address.as_deref(), Some(address.as_str()));
            assert_eq!(client.link_type, LinkType::Lan);
            assert_eq!(client.next_frame().await.unwrap().frame.frame_id, 1);
            client
                .try_send_input(Input::Key(KeyEvent {
                    seq: 1,
                    scancode: 0x1e,
                    flags: KeyEvent::DOWN,
                    reserved: 0,
                    modifiers: 0,
                }))
                .unwrap();
            client.disconnect(ReclaimPolicy::ReclaimNow).await.unwrap();
            assert!(client.next_frame().await.is_none());
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(host, client);
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn usb_tunnel_reuses_handshake_video_cursor_input_and_control() {
        let scratch = tempfile::tempdir().unwrap();
        let (host_stream, client_stream) = tokio::io::duplex(256);
        let session =
            PadDeskSession::Usb(UsbSession::new(host_stream, UsbRole::Host, LinkType::Usb3));
        let movement = CursorMove {
            seq: 12,
            shape_id_low32: 7,
            x_norm: 123,
            y_norm: 456,
            visible: 1,
            flags: 0,
        };
        let host = async {
            assert!(matches!(
                next_control(&session).await.unwrap().decode().unwrap(),
                ControlMessage::ClientHello(hello) if hello.platform == Platform::Android
            ));
            let tx = session.sender();
            tx.send_control(
                &ControlMessage::ServerHello(ServerHello {
                    proto_ver: PROTOCOL_VERSION,
                    host_id: [6; 16],
                    host_name: "USB test host".into(),
                    auth_state: AuthState::Trusted,
                    encoders: vec![CodecCap::H264],
                    vdd_available: false,
                }),
                paddesk_transport::usb_session::SERVER_USB3,
            )
            .await
            .unwrap();
            assert!(matches!(
                next_control(&session).await.unwrap().decode().unwrap(),
                ControlMessage::DisplayConfigReq(mode) if mode.width == 640
            ));
            tx.send_control(
                &ControlMessage::DisplayConfigAck(DisplayConfigAck {
                    ok: true,
                    applied_w: 640,
                    applied_h: 400,
                    applied_hz: 60,
                    applied_codec: CodecId::H264,
                    color_range: ColorRange::Limited,
                    error_msg: None,
                }),
                0,
            )
            .await
            .unwrap();
            let mut annex_b = vec![0x55; 250_000];
            annex_b[..4].copy_from_slice(&[0, 0, 1, 0x65]);
            let submission = tx
                .send_usb_video(
                    UsbVideoHeader {
                        frame_id: 17,
                        capture_ts_us: 123,
                        vflags: VideoFlags::IS_KEYFRAME | VideoFlags::IS_STATIC_SHARP,
                        reserved: 0,
                    },
                    annex_b.into(),
                )
                .unwrap();
            let compressed = lz4_flex::block::compress(&[255; 4]);
            tx.send_cursor(
                &ControlMessage::CursorShapeUpdate(CursorShapeUpdate {
                    shape_id: 7,
                    width: 1,
                    height: 1,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    pixel_fmt: 0,
                    pixel_bytes: &compressed,
                }),
                0,
            )
            .await
            .unwrap();
            tx.send_cursor_move(movement).unwrap();
            let input = session.receiver().recv_input().await.unwrap().unwrap();
            assert!(
                matches!(input.decode().unwrap(), ControlMessage::KeyEvent(event) if event.scancode == 30)
            );
            submission.wait().await.unwrap();
            let (mut ping_seen, mut telemetry_seen) = (false, false);
            loop {
                match next_control(&session).await.unwrap().decode().unwrap() {
                    ControlMessage::Ping(ping) => {
                        ping_seen = true;
                        tx.send_control(
                            &ControlMessage::Pong(Pong {
                                seq: ping.seq,
                                client_tx_us: ping.client_tx_us,
                                host_rx_us: ping.client_tx_us + 15,
                                host_tx_us: ping.client_tx_us + 16,
                            }),
                            0,
                        )
                        .await
                        .unwrap();
                    }
                    ControlMessage::TelemetryReport(report) => {
                        telemetry_seen = true;
                        assert_eq!(report.fec_recovered, 0);
                    }
                    ControlMessage::SessionControl(SessionControl { action }) => {
                        assert_eq!(action, SessionAction::Disconnect(ReclaimPolicy::ReclaimNow));
                        break;
                    }
                    _ => {}
                }
            }
            assert!(ping_seen && telemetry_seen);
            session.close();
        };
        let client = async {
            let client = serve_usb_tunnel(
                client_stream,
                UsbClientConfig {
                    state_dir: scratch.path().to_path_buf(),
                    device_name: "Android test client".into(),
                    platform: Platform::Android,
                    mode: DisplayConfigReq {
                        width: 640,
                        height: 400,
                        refresh_hz: 60,
                        orientation: 0,
                        codec: CodecId::H264,
                        quality_preset: QualityPreset::SharpOffice,
                        target_bitrate_kbps: 4000,
                    },
                },
            )
            .await
            .unwrap();
            let mut cursor = client.cursor.clone();
            cursor
                .wait_for(|state| state.shape.is_some() && state.movement == Some(movement))
                .await
                .unwrap();
            client
                .send_key_event(KeyEvent {
                    seq: 1,
                    scancode: 30,
                    flags: KeyEvent::DOWN,
                    reserved: 0,
                    modifiers: 0,
                })
                .unwrap();
            let frame = client.next_video_frame().await.unwrap();
            assert_eq!(
                (frame.frame_id, frame.capture_ts_us, frame.codec),
                (17, 123, CodecId::H264)
            );
            assert!(frame.is_keyframe && frame.is_static_sharp);
            assert_eq!(frame.annex_b.len(), 250_000);
            assert_eq!(&frame.annex_b[..4], &[0, 0, 1, 0x65]);
            assert!(frame.annex_b[4..].iter().all(|&byte| byte == 0x55));
            let mut hud = client.hud.clone();
            hud.wait_for(|stats| stats.clock_offset_us.is_some())
                .await
                .unwrap();
            assert_eq!(client.hud_stats().link, LinkType::Usb3);
            assert_eq!(client.hud_stats().fec_recovered, 0);
            client.disconnect(true).await.unwrap();
        };
        time::timeout(Duration::from_secs(5), async {
            tokio::join!(host, client);
        })
        .await
        .unwrap();
    }
}
