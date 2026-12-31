use std::{
    collections::HashMap,
    io::Write,
    net::IpAddr,
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
    thread,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use crossbeam_channel as channel;
use paddesk_display::*;
use paddesk_input::{MouseKeyboardInjector, TouchInjector};
use paddesk_protocol::*;
use paddesk_transport::{
    abr::{AbrController, AbrLink},
    adb::{connect_usb_android, discover_usb_android_devices},
    discovery::{Advertisement, BroadcastAdvertiser, MdnsAdvertiser},
    identity::{DeviceId, Identity, TrustStore},
    quic::QuicTransport,
    usb_session::{UsbRole, UsbSession},
    PadDeskSession, ReceivedMessage,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{self, Instant},
};
use windows::Win32::{
    System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
    UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
};

use crate::{
    video::{CaptureState, Clock, Video},
    Backend, Command, ConnectedClient, DisplayPreset, HostConfig, HostController, HostEventRx,
    HostSnapshot, PairingRequest, Shared, Source,
};

#[derive(PartialEq, Eq)]
struct Peer {
    id: DeviceId,
    usb_serial: Option<String>,
}

struct Display {
    backend: Box<dyn VirtualDisplayBackend>,
    active: Option<(Peer, VirtualDisplayHandle, DisplayModeSpec)>,
    video: Option<(DisplayConfigReq, Video)>,
}

impl Display {
    fn attach(&mut self, peer: Peer, mode: DisplayModeSpec) -> Result<&VirtualDisplayHandle> {
        match &mut self.active {
            Some((owner, handle, current)) => {
                ensure!(*owner == peer, "display reserved for the previous peer");
                if *current != mode {
                    self.video.take();
                    *handle = self.backend.reconfigure(handle, &mode)?;
                    *current = mode;
                }
                println!("display resumed");
            }
            None => {
                let handle = self
                    .backend
                    .attach_and_configure(&mode, RelativePlacement::RightOfPrimary)?;
                println!("display attached {}", handle.backend_id);
                self.active = Some((peer, handle, mode));
            }
        }
        Ok(&self.active.as_ref().unwrap().1)
    }

    fn reclaim(&mut self) -> Result<()> {
        if let Some((_, handle, _)) = &self.active {
            self.video.take();
            self.backend.detach_and_reclaim(handle)?;
            self.active.take();
            println!("display reclaimed");
            std::io::stdout().flush()?;
        }
        self.backend.reclaim_pending()?;
        Ok(())
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        if let Err(error) = self.reclaim() {
            eprintln!("display cleanup: {error:#}");
        }
    }
}

/// A headless synthetic mirror lease. It has no Windows topology to mutate.
struct SyntheticMirror;

impl VirtualDisplayBackend for SyntheticMirror {
    fn probe(&self) -> std::result::Result<BackendProbeInfo, DisplayError> {
        PhysicalMirrorBackend::default().probe()
    }

    fn attach_and_configure(
        &mut self,
        mode: &DisplayModeSpec,
        _: RelativePlacement,
    ) -> std::result::Result<VirtualDisplayHandle, DisplayError> {
        Ok(VirtualDisplayHandle {
            backend_id: "synthetic-mirror".into(),
            adapter_luid: (0, 0),
            target_id: 0,
            gdi_device_name: String::new(),
            virtual_bounds: RectI32 {
                left: 0,
                top: 0,
                width: mode.width as i32,
                height: mode.height as i32,
            },
        })
    }

    fn reconfigure(
        &mut self,
        _: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
    ) -> std::result::Result<VirtualDisplayHandle, DisplayError> {
        self.attach_and_configure(mode, RelativePlacement::Mirror)
    }

    fn detach_and_reclaim(
        &mut self,
        _: &VirtualDisplayHandle,
    ) -> std::result::Result<(), DisplayError> {
        Ok(())
    }
    fn cleanup_orphans(&mut self) -> std::result::Result<usize, DisplayError> {
        Ok(0)
    }
}

pub async fn start(config: HostConfig) -> Result<(HostController, HostEventRx)> {
    let preset = DisplayPreset {
        width: config.width,
        height: config.height,
        hz: config.hz,
        codec: config.codec,
    };
    preset.validate()?;
    // SAFETY: installs process DPI awareness before creating Win32 input or display resources.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let path = config.state_dir.clone().unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
            .join("PadDesk/host")
    });
    std::fs::create_dir_all(&path)?;
    let identity = Arc::new(Identity::load_or_create(path.join("identity.toml"))?);
    let trust = TrustStore::new(path.join("trusted_devices.toml"));
    let transport = config
        .enable_lan
        .then(|| QuicTransport::listen(config.bind, identity.clone(), trust.clone()))
        .transpose()?;
    let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PadDesk Host".into());
    let listening = transport
        .as_ref()
        .map(QuicTransport::local_addr)
        .transpose()?;
    let mut local_ipv4_addresses: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|address| match address.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
            _ => None,
        })
        .collect();
    local_ipv4_addresses.sort_unstable();
    local_ipv4_addresses.dedup();
    let mut advert = Advertisement::new(identity.discovery_id(), name.clone());
    if let Some(addr) = listening {
        advert.port = addr.port();
        advert.codecs = vec!["h264".into(), "hevc".into()];
    }
    let mdns = listening
        .filter(|addr| !addr.ip().is_loopback())
        .and_then(|_| match MdnsAdvertiser::start(&advert) {
            Ok(advertiser) => Some(advertiser),
            Err(error) => {
                eprintln!("mDNS unavailable: {error}");
                None
            }
        });
    let broadcaster = match listening.map(|addr| addr.ip()) {
        Some(IpAddr::V4(ip)) if !ip.is_loopback() => {
            match BroadcastAdvertiser::bind(ip, &advert).await {
                Ok(advertiser) => Some(advertiser),
                Err(error) => {
                    eprintln!("UDP discovery unavailable: {error}");
                    None
                }
            }
        }
        _ => None,
    };
    let mirror = PhysicalMirrorBackend::default();
    let vdd = VddBackend::default();
    let (vdd_probe_info, vdd_probe_error) = match vdd.probe() {
        Ok(info) => (Some(info), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let backend: Box<dyn VirtualDisplayBackend> = match config.backend {
        Backend::Vdd => Box::new(vdd),
        Backend::Mirror
            if config.source == Source::Synthetic
                && config.dry_run_input
                && !mirror.probe().is_ok_and(|probe| probe.available) =>
        {
            Box::new(SyntheticMirror)
        }
        Backend::Mirror => Box::new(mirror),
    };
    let mut display = Display {
        backend,
        active: None,
        video: None,
    };
    display.backend.cleanup_orphans()?;
    let clock = Clock::new()?;
    let (snapshot, events) = watch::channel(HostSnapshot {
        running: true,
        host_id: identity.device_id(),
        host_name: name,
        local_ipv4_addresses,
        listen_port: listening.map(|addr| addr.port()),
        vdd_probe_info,
        vdd_probe_error,
        connected_client: None,
        usb_devices: Vec::new(),
        pairing_request: None,
        trusted_devices: trust.device_ids()?,
        display_preset: preset,
        error: None,
        reclaim_error: None,
    });
    let state = Arc::new(Shared {
        snapshot,
        approval: Mutex::new(None),
        next_request: 1.into(),
        trust,
    });
    let (commands, mut requests) = mpsc::channel(8);
    let controller = HostController {
        state: state.clone(),
        commands,
        events: events.clone(),
    };
    let host = Engine {
        config,
        path,
        clock,
        state,
        transport,
    };
    tokio::spawn(async move {
        let _mdns = mdns;
        let announce = async {
            if let Some(advertiser) = broadcaster {
                if let Err(error) = advertiser.run().await {
                    eprintln!("UDP discovery stopped: {error}");
                }
            }
            std::future::pending::<()>().await;
        };
        let usb = async {
            if host.config.enable_usb {
                host.discover_usb().await;
            }
            std::future::pending::<()>().await;
        };
        let result = tokio::select! {
            result = host.serve(&mut requests, &mut display) => result,
            _ = announce => unreachable!("discovery lifetime is bound to host"),
            _ = usb => unreachable!("USB discovery lifetime is bound to host"),
        };
        let reclaim = reclaim_with_retry(&mut display).await;
        drop(display);
        host.state.snapshot.send_modify(|state| {
            state.running = false;
            state.connected_client = None;
            state.pairing_request = None;
            state.error = result.err().map(|error| format!("{error:#}"));
            state.reclaim_error = reclaim.err().map(|error| format!("{error:#}"));
        });
    });
    Ok((controller, events))
}

struct Engine {
    config: HostConfig,
    path: PathBuf,
    clock: Clock,
    state: Arc<Shared>,
    transport: Option<QuicTransport>,
}

struct Incoming {
    session: PadDeskSession,
    usb_serial: Option<String>,
}

impl Engine {
    async fn discover_usb(&self) {
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let devices = discover_usb_android_devices().await;
            self.state.snapshot.send_if_modified(|state| {
                if state.usb_devices == devices {
                    return false;
                }
                state.usb_devices = devices;
                true
            });
        }
    }

    async fn accept_usb(&self, reserved: Option<&Peer>) -> Incoming {
        if !self.config.enable_usb || reserved.is_some_and(|peer| peer.usb_serial.is_none()) {
            return std::future::pending().await;
        }
        let serial = reserved.and_then(|peer| peer.usb_serial.as_deref());
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut probes = JoinSet::new();
        let mut active = HashMap::<String, tokio::task::AbortHandle>::new();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let devices = self.state.snapshot.borrow().usb_devices.clone();
                    active.retain(|serial, handle| {
                        let connected = devices.iter().any(|device| device.serial == *serial);
                        if !connected {
                            handle.abort();
                        }
                        connected
                    });
                    for device in devices {
                        if device.serial.is_empty()
                            || serial.is_some_and(|reserved| reserved != device.serial)
                            || active.contains_key(&device.serial)
                            || (!device.via_nusb && device.adb_state.as_deref() != Some("device"))
                        {
                            continue;
                        }
                        let key_dir = self.path.clone();
                        let serial = device.serial.clone();
                        let handle = probes.spawn(async move {
                            let tunnel = connect_usb_android(&device, &key_dir).await.ok()?;
                            Some(Incoming {
                                session: PadDeskSession::Usb(UsbSession::new(
                                    tunnel.into_stream(), UsbRole::Host, device.speed.link_type(),
                                )),
                                usb_serial: Some(device.serial),
                            })
                        });
                        active.insert(serial, handle);
                    }
                }
                probe = probes.join_next_with_id(), if !probes.is_empty() => {
                    match probe {
                        Some(Ok((_, Some(incoming)))) => return incoming,
                        Some(Ok((id, None))) => active.retain(|_, handle| handle.id() != id),
                        Some(Err(error)) => active.retain(|_, handle| handle.id() != error.id()),
                        None => {}
                    }
                }
            }
        }
    }

    async fn accept_lan(&self) -> Result<Incoming> {
        let Some(transport) = &self.transport else {
            return std::future::pending().await;
        };
        loop {
            let incoming = transport.incoming().await?;
            match time::timeout(Duration::from_secs(10), transport.accept_incoming(incoming)).await
            {
                Ok(Ok(session)) => {
                    return Ok(Incoming {
                        session: session.into(),
                        usb_serial: None,
                    })
                }
                Ok(Err(error)) => eprintln!("QUIC handshake: {error}"),
                Err(_) => {}
            }
        }
    }

    async fn serve(
        &self,
        commands: &mut mpsc::Receiver<Command>,
        display: &mut Display,
    ) -> Result<()> {
        let mut grace = None;
        let mut input = None;
        loop {
            let next = {
                let operation = self.serve_next(display, &mut input, grace);
                tokio::select! {
                    biased;
                    command = commands.recv() => Err(command),
                    result = operation => Ok(result),
                }
            };
            // A controller command cancels any in-flight negotiation or media
            // work. Join the injector before acknowledging it or reclaiming.
            if let Some(input) = input.take() {
                input
                    .finish()
                    .release
                    .context("input release exhausted retries")?;
            }
            self.state
                .snapshot
                .send_if_modified(|state| state.connected_client.take().is_some());
            let (policy, command) = match next {
                Ok(result) => (result?, None),
                Err(Some(command)) if command.policy.is_some() => (command.policy, Some(command)),
                Err(_) => break,
            };
            let Some(policy) = policy else { continue };
            if let Some((_, video)) = &display.video {
                video.pause();
            }
            let result = if policy == ReclaimPolicy::ReclaimNow || display.active.is_none() {
                grace = None;
                reclaim_with_retry(display).await
            } else {
                grace = Some(Instant::now() + Duration::from_secs(self.config.grace_secs));
                Ok(())
            };
            if let Some(command) = command {
                let _ = command.reply.send(
                    result
                        .as_ref()
                        .copied()
                        .map_err(|error| format!("{error:#}")),
                );
            }
            result?;
        }
        Ok(())
    }

    async fn serve_next(
        &self,
        display: &mut Display,
        input: &mut Option<InputWorker>,
        grace: Option<Instant>,
    ) -> Result<Option<ReclaimPolicy>> {
        let reserved = display.active.as_ref().map(|(peer, _, _)| peer);
        let accept = async {
            tokio::select! {
                incoming = self.accept_lan() => incoming,
                incoming = self.accept_usb(reserved) => Ok(incoming),
            }
        };
        let incoming = if let Some(deadline) = grace {
            match time::timeout_at(deadline, accept).await {
                Ok(incoming) => incoming?,
                Err(_) => return Ok(Some(ReclaimPolicy::ReclaimNow)),
            }
        } else {
            accept.await?
        };
        let preset = self.state.snapshot.borrow().display_preset;
        let deadline = grace.unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        let (peer, name, offer) =
            match time::timeout_at(deadline, self.negotiate(&incoming, display, preset)).await {
                Ok(Ok(accepted)) => accepted,
                Ok(Err(error)) => {
                    eprintln!("session negotiation: {error:#}");
                    return Ok(None);
                }
                Err(_) => return Ok(None),
            };
        self.stream(
            display,
            input,
            &incoming,
            Negotiated {
                peer,
                name,
                offer,
                preset,
            },
        )
        .await
        .map(Some)
    }
}

async fn reclaim_with_retry(display: &mut Display) -> Result<()> {
    let mut result = display.reclaim();
    for _ in 0..3 {
        if result.is_ok() {
            break;
        }
        time::sleep(Duration::from_millis(50)).await;
        result = display.reclaim();
    }
    result
}

async fn recv(session: &PadDeskSession) -> Result<ReceivedMessage> {
    session
        .receiver()
        .recv_control()
        .await?
        .context("control stream closed")
}

struct PairingStatus<'a>(&'a Shared);

impl Drop for PairingStatus<'_> {
    fn drop(&mut self) {
        self.0.approval.lock().unwrap().take();
        self.0
            .snapshot
            .send_modify(|state| state.pairing_request = None);
    }
}

impl Engine {
    async fn negotiate(
        &self,
        incoming: &Incoming,
        display: &Display,
        preset: DisplayPreset,
    ) -> Result<(Peer, String, DisplayConfigReq)> {
        let session = &incoming.session;
        let frame = recv(session).await?;
        let ControlMessage::ClientHello(hello) = frame.decode()? else {
            bail!("expected ClientHello")
        };
        ensure!(
            hello.proto_ver == PROTOCOL_VERSION,
            "incompatible peer protocol"
        );
        let peer = Peer {
            id: session.peer_id().context("peer identity unavailable")?,
            usb_serial: incoming.usb_serial.clone(),
        };
        ensure!(
            display
                .active
                .as_ref()
                .is_none_or(|(owner, _, _)| *owner == peer),
            "host is within reconnect grace period"
        );
        let sender = session.sender();
        let lan = session.lan();
        let pair = lan.filter(|lan| {
            let auto = self.config.auto_trust
                && frame.header.flags & HELLO_TRUST_LOOPBACK != 0
                && lan.trust_loopback_peer().is_ok();
            !auto && (!lan.is_trusted() || frame.header.flags & HELLO_PEER_PINNED == 0)
        });
        let codec = match preset.codec {
            CodecId::Hevc => CodecCap::Hevc8Bit,
            CodecId::H264 => CodecCap::H264,
        };
        let (host_id, host_name) = {
            let state = self.state.snapshot.borrow();
            (state.host_id, state.host_name.clone())
        };
        let flags = if self.config.dry_run_input {
            SERVER_DRY_RUN_INPUT
        } else {
            0
        } | if session.link() == LinkType::Usb3 {
            paddesk_transport::usb_session::SERVER_USB3
        } else {
            0
        };
        sender
            .send_control(
                &ControlMessage::ServerHello(ServerHello {
                    proto_ver: PROTOCOL_VERSION,
                    host_id,
                    host_name,
                    auth_state: if pair.is_some() {
                        AuthState::PairRequired
                    } else {
                        AuthState::Trusted
                    },
                    encoders: vec![codec],
                    vdd_available: self.config.backend == Backend::Vdd
                        && display.backend.probe().is_ok_and(|probe| probe.available),
                }),
                flags,
            )
            .await?;

        if let Some(lan) = pair {
            let pending = lan.start_pairing()?;
            let request = PairingRequest {
                request_id: self.state.next_request.fetch_add(1, Ordering::Relaxed),
                device_id: peer.id,
                device_name: hello.device_name.clone(),
                pin: pending.pin().into(),
            };
            let (approve, approval) = oneshot::channel();
            if self.config.require_pairing_approval {
                *self.state.approval.lock().unwrap() = Some((request.request_id, approve));
            }
            let _status = PairingStatus(&self.state);
            self.state
                .snapshot
                .send_modify(|state| state.pairing_request = Some(request.clone()));
            if let Some(channel) = &self.config.pairing_requests {
                let _ = channel.try_send(request);
            }
            sender
                .send_control(&ControlMessage::PairChallenge(pending.message()), 0)
                .await?;
            let approval = async {
                if self.config.require_pairing_approval {
                    ensure!(approval.await?, "pairing rejected by host operator");
                }
                Ok::<_, anyhow::Error>(())
            };
            let (reply, ()) = tokio::try_join!(recv(session), approval)?;
            let ControlMessage::PairConfirm(proof) = reply.decode()? else {
                bail!("expected PairConfirm")
            };
            let proof = lan.accept_pairing(pending, &proof)?;
            sender
                .send_control(&ControlMessage::PairConfirm(proof), 0)
                .await?;
        }
        if lan.is_some() {
            self.state.refresh_trust()?;
        }
        let mode = recv(session).await?;
        let ControlMessage::DisplayConfigReq(mode) = mode.decode()? else {
            bail!("expected DisplayConfigReq")
        };
        Ok((peer, hello.device_name, mode))
    }
}

fn validate_mode(preset: DisplayPreset, mode: &DisplayConfigReq) -> Result<DisplayModeSpec> {
    ensure!(mode.codec == preset.codec, "codec disabled on host");
    ensure!(
        (16..=preset.width).contains(&mode.width)
            && mode.width.is_multiple_of(2)
            && (16..=preset.height).contains(&mode.height)
            && mode.height.is_multiple_of(2)
            && (1..=preset.hz).contains(&mode.refresh_hz),
        "requested mode is outside host limits or not even-sized"
    );
    ensure!(
        mode.orientation == 0,
        "Only Landscape is supported until GPU rotation is implemented"
    );
    Ok(DisplayModeSpec {
        width: mode.width.into(),
        height: mode.height.into(),
        refresh_hz: mode.refresh_hz.into(),
        orientation: Orientation::Landscape,
        scale_percent: 100,
    })
}

struct Negotiated {
    peer: Peer,
    name: String,
    offer: DisplayConfigReq,
    preset: DisplayPreset,
}

impl Engine {
    async fn stream(
        &self,
        display: &mut Display,
        input: &mut Option<InputWorker>,
        incoming: &Incoming,
        negotiated: Negotiated,
    ) -> Result<ReclaimPolicy> {
        let Negotiated {
            peer,
            name,
            offer: mode,
            preset,
        } = negotiated;
        let session = &incoming.session;
        let sender = session.sender();
        let link = if session.lan().is_some() {
            AbrLink::Lan
        } else {
            AbrLink::Usb
        };
        let mut abr = AbrController::new(link, mode.target_bitrate_kbps);
        let id = peer.id;
        let prepared = async {
            let handle = display.attach(peer, validate_mode(preset, &mode)?)?.clone();
            let ready = if display
                .video
                .as_ref()
                .is_some_and(|(current, video)| *current == mode && video.is_alive())
            {
                let (_, video) = display.video.as_ref().unwrap();
                video.set_network(abr.settings());
                video.resume();
                None
            } else {
                display.video.take();
                let (video, ready) = Video::start(
                    self.config.source,
                    handle,
                    &mode,
                    self.clock,
                    abr.settings().bitrate_kbps,
                )?;
                display.video = Some((mode.clone(), video));
                Some(ready)
            };
            time::timeout(Duration::from_secs(10), async {
                if let Some(ready) = ready {
                    ready
                        .await
                        .context("video thread stopped during initialization")??;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            let (_, video) = display.video.as_ref().context("video worker unavailable")?;
            let mut capture = video.capture_state.clone();
            let state = *capture.borrow_and_update();
            let injector = if let CaptureState::Ready(bounds) = state {
                let mut input = InputWorker::start(bounds, self.config.dry_run_input, capture)?;
                (&mut input.ready)
                    .await
                    .context("input thread stopped during initialization")?;
                Some(input)
            } else {
                None
            };
            Ok::<_, anyhow::Error>(injector)
        }
        .await;
        if let Err(error) = sender
            .send_control(
                &ControlMessage::DisplayConfigAck(DisplayConfigAck {
                    ok: prepared.is_ok(),
                    applied_w: mode.width,
                    applied_h: mode.height,
                    applied_hz: mode.refresh_hz,
                    applied_codec: mode.codec,
                    color_range: ColorRange::Limited,
                    error_msg: prepared.as_ref().err().map(|error| format!("{error:#}")),
                }),
                0,
            )
            .await
        {
            eprintln!("display configuration ACK: {error}");
            return Ok(ReclaimPolicy::ReclaimNow);
        }
        if prepared.is_err() {
            // Allow the reliable rejection to reach the peer before closing QUIC.
            let _ = time::timeout(Duration::from_secs(1), recv(session)).await;
        }
        *input = match prepared {
            Ok(input) => input,
            Err(error) => {
                eprintln!("session preparation: {error:#}");
                return Ok(ReclaimPolicy::ReclaimNow);
            }
        };
        let (_, video) = display.video.as_ref().context("video worker unavailable")?;
        self.state.snapshot.send_modify(|state| {
            state.connected_client = Some(ConnectedClient {
                device_id: id,
                device_name: name,
                link: session.link(),
                usb_serial: incoming.usb_serial.clone(),
                width: mode.width,
                height: mode.height,
                hz: mode.refresh_hz,
                codec: mode.codec,
                rx_fps_x10: 0,
                rtt_us: 0,
                bitrate_kbps: abr.settings().bitrate_kbps,
            });
        });
        let heartbeat = Mutex::new(Instant::now());
        let mut release_error = None;
        let outcome = tokio::select! {
            biased;
            result = watch_heartbeat(&heartbeat) => result,
            result = self.control(session, &mut abr, video, &heartbeat) => result,
            result = receive_input(session, input, video, &heartbeat, self.config.dry_run_input, &mut release_error) => result,
            result = video.ended() => result,
            result = video.send_frames(&sender) => result.map(|()| ReclaimPolicy::GracePeriod),
            result = video.send_cursor(&sender) => result.map(|()| ReclaimPolicy::GracePeriod),
        };
        if let Some(input) = input.take() {
            if let Err(error) = input.finish().release {
                release_error = Some(error);
            }
        }
        if let Some(error) = release_error {
            return Err(error)
                .context("input release exhausted retries; host stopped accepting new sessions");
        }
        let mut policy = outcome.unwrap_or_else(|error| {
            eprintln!("session ended: {error:#}");
            ReclaimPolicy::GracePeriod
        });
        if !video.is_alive() || matches!(*video.capture_state.borrow(), CaptureState::Recovering) {
            policy = ReclaimPolicy::ReclaimNow;
        }
        Ok(policy)
    }
}

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);

async fn watch_heartbeat(heartbeat: &Mutex<Instant>) -> Result<ReclaimPolicy> {
    loop {
        let deadline = *heartbeat.lock().unwrap() + HEARTBEAT_TIMEOUT;
        time::sleep_until(deadline).await;
        ensure!(
            Instant::now() < *heartbeat.lock().unwrap() + HEARTBEAT_TIMEOUT,
            "application heartbeat timed out after 2 seconds"
        );
    }
}

impl Engine {
    async fn control(
        &self,
        session: &PadDeskSession,
        abr: &mut AbrController,
        video: &Video,
        heartbeat: &Mutex<Instant>,
    ) -> Result<ReclaimPolicy> {
        let sender = session.sender();
        loop {
            let frame = recv(session).await?;
            *heartbeat.lock().unwrap() = Instant::now();
            let now = self.clock.micros()?;
            match frame.decode()? {
                ControlMessage::Ping(ping) => {
                    sender
                        .send_control(
                            &ControlMessage::Pong(Pong {
                                seq: ping.seq,
                                client_tx_us: ping.client_tx_us,
                                host_rx_us: now,
                                host_tx_us: self.clock.micros()?,
                            }),
                            0,
                        )
                        .await?;
                }
                ControlMessage::TelemetryReport(report) => {
                    self.state.snapshot.send_modify(|state| {
                        if let Some(client) = &mut state.connected_client {
                            client.rx_fps_x10 = report.rx_fps_x10;
                            client.rtt_us = report.rtt_us;
                            client.bitrate_kbps = report.rx_kbps;
                        }
                    });
                    let previous = abr.settings();
                    let settings = abr.update(&report);
                    if settings != previous {
                        video.set_network(settings);
                    }
                }
                ControlMessage::SessionControl(SessionControl {
                    action: SessionAction::Disconnect(policy),
                }) => return Ok(policy),
                _ => {}
            }
        }
    }
}

enum Input {
    Touch(TouchFrame),
    Mouse(MouseEvent),
    Key(KeyEvent),
}

async fn receive_input(
    session: &PadDeskSession,
    worker: &mut Option<InputWorker>,
    video: &Video,
    heartbeat: &Mutex<Instant>,
    dry: bool,
    release_error: &mut Option<anyhow::Error>,
) -> Result<ReclaimPolicy> {
    let mut capture = video.capture_state.clone();
    let receiver = session.receiver();
    loop {
        let state = *capture.borrow_and_update();
        match state {
            CaptureState::Recovering => {
                if let Some(current) = worker.take() {
                    let exit = current.finish();
                    if let Err(error) = exit.release {
                        *release_error = Some(error);
                        bail!("input release failed during DXGI recovery");
                    }
                    exit.injection?;
                }
                video.recovery_input_released();
            }
            CaptureState::Ready(bounds) if worker.is_none() => {
                let mut input = InputWorker::start(bounds, dry, capture.clone())?;
                (&mut input.ready)
                    .await
                    .context("input worker did not restart")?;
                *worker = Some(input);
            }
            CaptureState::Ready(_) => {}
        }
        let frame = tokio::select! {
            biased;
            result = capture.changed() => { result?; continue; }
            _ = async { worker.as_mut().unwrap().alive.changed().await }, if worker.is_some() => {
                let exit = worker.take().unwrap().finish();
                *release_error = exit.release.err();
                exit.injection?;
                bail!("input worker stopped");
            }
            frame = receiver.recv_input() => frame?,
        };
        let Some(frame) = frame else {
            return Ok(ReclaimPolicy::GracePeriod);
        };
        *heartbeat.lock().unwrap() = Instant::now();
        let event = match frame.decode()? {
            ControlMessage::MouseEvent(event) => Input::Mouse(event),
            ControlMessage::TouchFrame(event) => Input::Touch(event),
            ControlMessage::KeyEvent(event) => Input::Key(event),
            ControlMessage::ForceIdrReq(_) => {
                video.force_idr();
                continue;
            }
            _ => continue,
        };
        if let Some(worker) = worker
            .as_ref()
            .filter(|_| !capture.has_changed().unwrap_or(true))
        {
            worker
                .messages
                .try_send(event)
                .context("input queue full or worker closed")?;
        }
    }
}

struct InputExit {
    injection: Result<()>,
    release: Result<()>,
}

struct InputWorker {
    messages: channel::Sender<Input>,
    stop: channel::Sender<()>,
    thread: Option<thread::JoinHandle<InputExit>>,
    ready: oneshot::Receiver<()>,
    alive: watch::Receiver<()>,
}

impl InputWorker {
    fn start(bounds: RectI32, dry: bool, capture: watch::Receiver<CaptureState>) -> Result<Self> {
        let (messages, events) = channel::bounded(128);
        let (stop, shutdown) = channel::bounded(1);
        let (ready, initialized) = oneshot::channel();
        let (alive, finished) = watch::channel(());
        let thread = thread::Builder::new()
            .name("paddesk-input".into())
            .spawn(move || {
                let exit = inject(bounds, dry, events, shutdown, ready, capture);
                drop(alive);
                exit
            })?;
        Ok(Self {
            messages,
            stop,
            thread: Some(thread),
            ready: initialized,
            alive: finished,
        })
    }

    fn finish(mut self) -> InputExit {
        self.join()
    }

    fn join(&mut self) -> InputExit {
        let _ = self.stop.try_send(());
        self.thread.take().map_or(
            InputExit {
                injection: Ok(()),
                release: Ok(()),
            },
            |thread| {
                thread.join().unwrap_or_else(|_| InputExit {
                    injection: Err(anyhow::anyhow!("input worker panicked")),
                    release: Err(anyhow::anyhow!("input state after worker panic is unknown")),
                })
            },
        )
    }
}

impl Drop for InputWorker {
    fn drop(&mut self) {
        let exit = self.join();
        if let Err(error) = exit.release {
            eprintln!("input release: {error:#}");
        }
    }
}

fn inject(
    bounds: RectI32,
    dry: bool,
    events: channel::Receiver<Input>,
    stop: channel::Receiver<()>,
    ready: oneshot::Sender<()>,
    capture: watch::Receiver<CaptureState>,
) -> InputExit {
    let initialized = (|| {
        // SAFETY: the pseudo-handle refers to this live thread and needs no close.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST)?;
        }
        let touch = (!dry).then(|| TouchInjector::new(bounds)).transpose()?;
        Ok::<_, anyhow::Error>(touch)
    })();
    let mut touch = match initialized {
        Ok(touch) => touch,
        Err(error) => {
            eprintln!("initializing input: {error:#}");
            return InputExit {
                injection: Err(error),
                release: Ok(()),
            };
        }
    };
    let mut mouse = (!dry).then(|| MouseKeyboardInjector::new(bounds));
    let _ = ready.send(());
    let mut total = 0;
    let result = (|| -> Result<()> {
        loop {
            let event = channel::select_biased! {
                recv(stop) -> _ => break,
                recv(events) -> event => event?,
            };
            if capture.has_changed().unwrap_or(true) {
                // The recovery worker may have invalidated these bounds
                // since the session task queued the event.
                continue;
            }
            total += 1;
            match event {
                Input::Touch(event) => {
                    if let Some(touch) = &mut touch {
                        touch.inject(&event)?;
                    }
                }
                Input::Mouse(event) => {
                    if let Some(mouse) = &mut mouse {
                        mouse.mouse(event)?;
                    }
                }
                Input::Key(event) => {
                    if let Some(mouse) = &mut mouse {
                        mouse.key(event)?;
                    }
                }
            }
        }
        Ok(())
    })();
    let release = retry_release(|| {
        let touch_result = touch
            .as_mut()
            .map(TouchInjector::release_all_active)
            .transpose();
        let mouse_result = mouse
            .as_mut()
            .map(MouseKeyboardInjector::release_all_active)
            .transpose();
        match (touch_result, mouse_result) {
            (Ok(_), Ok(_)) => Ok(()),
            (Err(touch), Err(mouse)) => bail!("touch: {touch}; mouse/keyboard: {mouse}"),
            (Err(error), _) => Err(error).context("releasing touch contacts"),
            (_, Err(error)) => Err(error).context("releasing mouse buttons and keys"),
        }
    });
    if dry {
        println!("dry-run input events={total}");
    }
    if let Err(error) = &result {
        eprintln!("input injection: {error:#}");
    }
    InputExit {
        injection: result,
        release,
    }
}

fn retry_release(mut release: impl FnMut() -> Result<()>) -> Result<()> {
    for delay in [10, 20, 40, 80, 100] {
        match release() {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("input release will retry: {error:#}"),
        }
        thread::sleep(Duration::from_millis(delay));
    }
    release()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_mode_explicitly_rejects_every_non_landscape_orientation() {
        let preset = DisplayPreset {
            width: 1920,
            height: 1200,
            hz: 60,
            codec: CodecId::H264,
        };
        let mut mode = DisplayConfigReq {
            width: 640,
            height: 400,
            refresh_hz: 60,
            orientation: 0,
            codec: preset.codec,
            quality_preset: QualityPreset::SharpOffice,
            target_bitrate_kbps: 12_000,
        };
        assert_eq!(
            validate_mode(preset, &mode).unwrap().orientation,
            Orientation::Landscape
        );
        for orientation in [1, 2, 3, 255] {
            mode.orientation = orientation;
            assert!(validate_mode(preset, &mode)
                .unwrap_err()
                .to_string()
                .contains("Only Landscape"));
        }
    }

    #[tokio::test]
    async fn silent_quic_peer_releases_input_at_application_timeout() {
        use paddesk_transport::{quic::QuicAddress, Transport};

        let scratch = tempfile::tempdir().unwrap();
        let config = HostConfig {
            backend: Backend::Mirror,
            source: Source::Synthetic,
            dry_run_input: true,
            ..HostConfig::default()
        };
        let bind = "127.0.0.1:0".parse().unwrap();
        let host_id = Arc::new(Identity::load_or_create(scratch.path().join("host.toml")).unwrap());
        let client_id =
            Arc::new(Identity::load_or_create(scratch.path().join("client.toml")).unwrap());
        let host = QuicTransport::listen(
            bind,
            host_id,
            TrustStore::new(scratch.path().join("host-trust.toml")),
        )
        .unwrap();
        let client = QuicTransport::client(
            bind,
            client_id,
            TrustStore::new(scratch.path().join("client-trust.toml")),
        )
        .unwrap();
        let address = QuicAddress {
            addr: host.local_addr().unwrap(),
            expected_id: None,
        };
        let (host, client) = tokio::join!(host.accept(), client.connect(address));
        let (host, client) = (host.unwrap(), client.unwrap());
        host.trust_loopback_peer().unwrap();
        client.trust_loopback_peer().unwrap();
        let host = PadDeskSession::from(host);
        let client = PadDeskSession::from(client);
        // The client opens the control stream and keeps QUIC alive without
        // sending any application-level control traffic after the setup probe.
        client
            .sender()
            .send_control(
                &ControlMessage::Ping(Ping {
                    seq: 1,
                    client_tx_us: 1,
                }),
                0,
            )
            .await
            .unwrap();
        assert!(matches!(
            recv(&host).await.unwrap().decode().unwrap(),
            ControlMessage::Ping(_)
        ));
        let mut display = Display {
            backend: Box::new(SyntheticMirror),
            active: None,
            video: None,
        };
        let mode = DisplayConfigReq {
            width: 640,
            height: 400,
            refresh_hz: 60,
            orientation: 0,
            codec: CodecId::H264,
            quality_preset: QualityPreset::SharpOffice,
            target_bitrate_kbps: 4000,
        };
        let client_probe = async {
            let ack = recv(&client).await.unwrap();
            assert!(
                matches!(ack.decode().unwrap(), ControlMessage::DisplayConfigAck(ack) if ack.ok)
            );
            client
                .sender()
                .send_input(
                    &ControlMessage::KeyEvent(KeyEvent {
                        seq: 1,
                        scancode: 0x1e,
                        flags: KeyEvent::DOWN,
                        reserved: 0,
                        modifiers: 0,
                    }),
                    0,
                )
                .await
                .unwrap();
            Instant::now()
        };
        let id = host.peer_id().unwrap();
        let incoming = Incoming {
            session: host,
            usb_serial: None,
        };
        let engine = test_engine(config, scratch.path().into(), id);
        let mut input = None;
        let negotiated = Negotiated {
            peer: Peer {
                id,
                usb_serial: None,
            },
            name: "silent peer".into(),
            offer: mode,
            preset: engine.state.snapshot.borrow().display_preset,
        };
        let (outcome, start) = time::timeout(Duration::from_secs(12), async {
            tokio::join!(
                engine.stream(&mut display, &mut input, &incoming, negotiated),
                client_probe
            )
        })
        .await
        .unwrap();
        assert_eq!(outcome.unwrap(), ReclaimPolicy::GracePeriod);
        assert!((Duration::from_millis(1850)..Duration::from_secs(3)).contains(&start.elapsed()));
        assert!(time::timeout(Duration::from_millis(50), client.closed())
            .await
            .is_err());
        assert!(display.active.is_some());
        display.reclaim().unwrap();
    }

    fn test_engine(config: HostConfig, path: PathBuf, id: DeviceId) -> Engine {
        let (snapshot, _) = watch::channel(HostSnapshot {
            running: true,
            host_id: id,
            host_name: "test host".into(),
            local_ipv4_addresses: Vec::new(),
            listen_port: None,
            vdd_probe_info: None,
            vdd_probe_error: None,
            connected_client: None,
            usb_devices: Vec::new(),
            pairing_request: None,
            trusted_devices: Vec::new(),
            display_preset: DisplayPreset {
                width: config.width,
                height: config.height,
                hz: config.hz,
                codec: config.codec,
            },
            error: None,
            reclaim_error: None,
        });
        Engine {
            config,
            clock: Clock::new().unwrap(),
            state: Arc::new(Shared {
                snapshot,
                approval: Mutex::new(None),
                next_request: 1.into(),
                trust: TrustStore::new(path.join("trust.toml")),
            }),
            path,
            transport: None,
        }
    }

    #[tokio::test]
    async fn controller_approves_lan_pairing_revokes_pin_and_shuts_down() {
        use paddesk_transport::{quic::QuicAddress, Transport};

        let scratch = tempfile::tempdir().unwrap();
        let (notices, mut pairing) = mpsc::channel(1);
        let (host, mut events) = start(HostConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            enable_usb: false,
            backend: Backend::Mirror,
            source: Source::Synthetic,
            dry_run_input: true,
            state_dir: Some(scratch.path().join("host")),
            pairing_requests: Some(notices),
            ..HostConfig::default()
        })
        .await
        .unwrap();
        let initial = host.snapshot();
        let address = QuicAddress {
            addr: ([127, 0, 0, 1], initial.listen_port.unwrap()).into(),
            expected_id: Some(paddesk_transport::identity::discovery_id(initial.host_id)),
        };
        let identity =
            Arc::new(Identity::load_or_create(scratch.path().join("client.toml")).unwrap());
        let client = QuicTransport::client(
            ([127, 0, 0, 1], 0).into(),
            identity.clone(),
            TrustStore::new(scratch.path().join("client-trust.toml")),
        )
        .unwrap();
        time::timeout(Duration::from_secs(5), async {
            let client: PadDeskSession = client.connect(address).await.unwrap().into();
            let tx = client.sender();
            tx.send_control(
                &ControlMessage::ClientHello(ClientHello {
                    proto_ver: PROTOCOL_VERSION,
                    device_id: identity.device_id(),
                    device_name: "LAN test client".into(),
                    platform: Platform::Windows,
                    screen_w: 640,
                    screen_h: 400,
                    max_refresh_hz: 60,
                    dpi: 96,
                    decoders: vec![CodecCap::H264],
                    link_hint: LinkType::Lan,
                }),
                0,
            )
            .await
            .unwrap();
            assert!(matches!(recv(&client).await.unwrap().decode().unwrap(),
                ControlMessage::ServerHello(hello) if hello.auth_state == AuthState::PairRequired));
            let frame = recv(&client).await.unwrap();
            let ControlMessage::PairChallenge(challenge) = frame.decode().unwrap() else {
                panic!("expected PairChallenge");
            };
            let request = pairing.recv().await.unwrap();
            assert_eq!(
                host.snapshot().pairing_request.unwrap().request_id,
                request.request_id
            );
            let lan = client.lan().unwrap();
            let reply = lan.answer_pairing(&challenge, &request.pin).unwrap();
            tx.send_control(&ControlMessage::PairConfirm(reply), 0)
                .await
                .unwrap();
            assert!(time::timeout(Duration::from_millis(40), recv(&client))
                .await
                .is_err());
            host.approve_pairing(request.request_id, true).unwrap();
            let frame = recv(&client).await.unwrap();
            let ControlMessage::PairConfirm(proof) = frame.decode().unwrap() else {
                panic!("expected PairConfirm");
            };
            lan.finish_pairing(&challenge, &request.pin, &proof)
                .unwrap();
            events
                .wait_for(|state| state.trusted_devices.contains(&identity.device_id()))
                .await
                .unwrap();
            assert!(host.revoke_trusted_device(identity.device_id()).unwrap());
            assert!(host.snapshot().trusted_devices.is_empty());

            host.update_display_preset(2160, 1350, 90, CodecId::Hevc)
                .unwrap();
            assert_eq!(host.snapshot().display_preset.hz, 90);
            host.disconnect_client(true).await.unwrap();
            client.closed().await;
            host.shutdown().await.unwrap();
            assert!(!host.snapshot().running);
        })
        .await
        .unwrap();
    }

    #[test]
    fn transient_release_failure_retries_the_same_injector() {
        let mut attempts = 0;
        retry_release(|| {
            attempts += 1;
            ensure!(attempts >= 2, "Win32 refused release");
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 2);
    }
}
