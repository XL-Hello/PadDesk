#![forbid(unsafe_code)]

mod cursor;
mod stats;

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use paddesk_protocol::*;
use paddesk_transport::{
    discovery::{MdnsBrowser, MdnsEvent},
    fec::{ReassembledFrame, VideoEvent, VideoReassembler},
    identity::{Identity, TrustStore},
    quic::{QuicAddress, QuicTransport},
    Datagram, ReceivedMessage, Transport, TransportSession,
};
use tokio::{
    sync::{mpsc, watch, Notify},
    time,
};

pub use cursor::{CursorCache, CursorShape, CursorSnapshot};
pub use stats::HudStats;
use stats::Stats;

pub enum Input {
    Touch(TouchFrame),
    Mouse(MouseEvent),
    Key(KeyEvent),
    RequestIdr(u32),
}

pub struct ClientConfig {
    pub address: QuicAddress,
    pub device_name: String,
    pub platform: Platform,
    pub mode: DisplayConfigReq,
    pub pin: Option<String>,
    pub trust_loopback: bool,
}

pub async fn discover() -> Result<QuicAddress> {
    let browser = MdnsBrowser::start()?;
    loop {
        if let MdnsEvent::Resolved { host, .. } = browser.next().await? {
            if let Some(address) = host.quic_addresses().next() {
                return Ok(address);
            }
        }
    }
}

pub struct Client {
    pub display: DisplayConfigAck,
    pub dry_run_input: bool,
    pub cursor: watch::Receiver<CursorSnapshot>,
    pub hud: watch::Receiver<HudStats>,
    frames: Arc<FrameSlot>,
    input: mpsc::Sender<Input>,
    stats: Arc<Mutex<Stats>>,
    stop: watch::Sender<bool>,
    session: Arc<TransportSession>,
}

pub struct VideoFrame {
    pub frame: ReassembledFrame,
    pub recv_ts_us: u64,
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
        self.pending.lock().unwrap().1 = true;
        self.changed.notify_one();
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
        let session = transport.connect(config.address).await?;
        let sender = session.sender();
        let auto = config.trust_loopback && config.address.addr.ip().is_loopback();
        let flags = if session.is_trusted() {
            HELLO_PEER_PINNED
        } else {
            0
        } | if auto { HELLO_TRUST_LOOPBACK } else { 0 };
        let hello = ClientHello {
            proto_ver: PROTOCOL_VERSION,
            device_id: identity.device_id(),
            device_name: config.device_name,
            platform: config.platform,
            screen_w: config.mode.width,
            screen_h: config.mode.height,
            max_refresh_hz: config.mode.refresh_hz,
            dpi: 96,
            decoders: vec![CodecCap::Hevc8Bit, CodecCap::H264],
            link_hint: LinkType::Lan,
        };
        sender
            .send_control(&ControlMessage::ClientHello(hello), flags)
            .await?;
        let server = next_control(&session).await?;
        let dry_run_input = server.header.flags & SERVER_DRY_RUN_INPUT != 0;
        let ControlMessage::ServerHello(server) = server.decode()? else {
            bail!("expected ServerHello")
        };
        ensure!(
            server.proto_ver == PROTOCOL_VERSION,
            "incompatible host protocol"
        );
        match server.auth_state {
            AuthState::Trusted if session.is_trusted() => {}
            AuthState::Trusted if auto => session.trust_loopback_peer()?,
            AuthState::Trusted => bail!("host certificate requires pairing"),
            AuthState::PairRequired => {
                let challenge = next_control(&session).await?;
                let ControlMessage::PairChallenge(challenge) = challenge.decode()? else {
                    bail!("expected PairChallenge")
                };
                let pin = match config.pin {
                    Some(pin) => pin,
                    None => request_pin()?,
                };
                let proof = session.answer_pairing(&challenge, pin.trim())?;
                sender
                    .send_control(&ControlMessage::PairConfirm(proof), 0)
                    .await?;
                let reply = next_control(&session).await?;
                let ControlMessage::PairConfirm(proof) = reply.decode()? else {
                    bail!("expected PairConfirm")
                };
                session.finish_pairing(&challenge, pin.trim(), &proof)?;
            }
        }
        sender
            .send_control(&ControlMessage::DisplayConfigReq(config.mode), 0)
            .await?;
        let ack = next_control(&session).await?;
        let ControlMessage::DisplayConfigAck(display) = ack.decode()? else {
            bail!("expected DisplayConfigAck")
        };
        ensure!(
            display.ok,
            "display rejected: {}",
            display.error_msg.as_deref().unwrap_or("unknown reason")
        );
        let (input, outgoing) = mpsc::channel(128);
        let (cursor_send, cursor) = watch::channel(CursorSnapshot::default());
        let (hud_send, hud) = watch::channel(HudStats::new(display.applied_codec, LinkType::Lan));
        let (stop, mut shutdown) = watch::channel(false);
        let frames = Arc::new(FrameSlot::default());
        let stats = Arc::new(Mutex::new(Stats::default()));
        let realtime = Realtime {
            frames: frames.clone(),
            stats: stats.clone(),
            cursor: Mutex::new(CursorCache::default()),
            cursor_send,
            hud: hud_send,
            epoch,
        };
        let session = Arc::new(session);
        let running_session = session.clone();
        tokio::spawn(async move {
            let session = &running_session;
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
            session.close();
            realtime.frames.close();
            drop(transport);
        });
        Ok(Self {
            display,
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

async fn next_control(session: &TransportSession) -> Result<ReceivedMessage> {
    session
        .receiver()
        .recv_control()
        .await?
        .context("control stream closed")
}

async fn send_input(session: &TransportSession, mut input: mpsc::Receiver<Input>) -> Result<()> {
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
    epoch: Instant,
}

impl Realtime {
    fn timestamp(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    async fn control(&self, session: &TransportSession) -> Result<()> {
        let sender = session.sender();
        let mut tick = time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut seq = 0u32;
        let mut pending = None;
        let mut interval_start = Instant::now();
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
                    if let ControlMessage::Pong(pong) = msg?.decode()? {
                        if pending.is_some_and(|ping| ping.seq == pong.seq && ping.client_tx_us == pong.client_tx_us) {
                            pending = None;
                            self.stats.lock().unwrap().pong(pong, self.timestamp());
                        }
                    }
                }
            }
        }
    }

    async fn cursor(&self, session: &TransportSession) -> Result<()> {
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

    async fn video(&self, session: &TransportSession) -> Result<()> {
        let mut reassembler = VideoReassembler::default();
        let sender = session.sender();
        loop {
            let event = if let Some(event) = reassembler.poll(Instant::now()) {
                Some(event)
            } else {
                let deadline = reassembler.next_deadline();
                tokio::select! {
                    incoming = session.receiver().recv_datagram() => match incoming? {
                        Datagram::CursorMove(movement) => {
                            let mut cursor = self.cursor.lock().unwrap();
                            if cursor.move_to(movement) { self.cursor_send.send_replace(cursor.snapshot()); }
                            None
                        }
                        Datagram::VideoShard(shard) => reassembler.push(shard, Instant::now())?,
                    },
                    _ = async { time::sleep_until(deadline.expect("enabled deadline").into()).await }, if deadline.is_some() => None,
                }
            };
            match event {
                Some(VideoEvent::Frame(frame)) => {
                    let recv_ts_us = self.timestamp();
                    let capture_to_recv_us = self.stats.lock().unwrap().receive(&frame, recv_ts_us);
                    self.frames.push(VideoFrame {
                        frame,
                        recv_ts_us,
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
