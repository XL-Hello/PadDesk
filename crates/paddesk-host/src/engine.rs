use std::{io::Write, path::PathBuf, sync::Arc, thread, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use crossbeam_channel as channel;
use paddesk_display::*;
use paddesk_input::{MouseKeyboardInjector, TouchInjector};
use paddesk_protocol::*;
use paddesk_transport::{
    abr::{AbrController, AbrLink},
    discovery::{Advertisement, MdnsAdvertiser},
    identity::{DeviceId, Identity, TrustStore},
    quic::QuicTransport,
    ReceivedMessage, TransportSession,
};
use tokio::{
    sync::oneshot,
    time::{self, Instant},
};
use windows::Win32::{
    System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
    UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
};

use crate::{
    video::{Clock, Video},
    Args, Backend, Source,
};

struct Display {
    backend: Box<dyn VirtualDisplayBackend>,
    active: Option<(DeviceId, VirtualDisplayHandle, DisplayModeSpec)>,
    video: Option<(DisplayConfigReq, Video)>,
}

impl Display {
    fn attach(&mut self, peer: DeviceId, mode: DisplayModeSpec) -> Result<&VirtualDisplayHandle> {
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

pub async fn run(args: Args) -> Result<()> {
    ensure!(
        args.width >= 16 && args.height >= 16 && args.hz != 0,
        "invalid mode limits"
    );
    // SAFETY: installs process DPI awareness before creating Win32 input or display resources.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let path = args.state_dir.clone().unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
            .join("PadDesk/host")
    });
    std::fs::create_dir_all(&path)?;
    let identity = Arc::new(Identity::load_or_create(path.join("identity.toml"))?);
    let trust = TrustStore::new(path.join("trusted_devices.toml"));
    let transport = QuicTransport::listen(args.bind, identity.clone(), trust)?;
    let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PadDesk Host".into());
    let mut advert = Advertisement::new(identity.discovery_id(), name.clone());
    advert.port = transport.local_addr()?.port();
    advert.codecs = vec![format!("{:?}", args.codec).to_lowercase()];
    let _mdns = if args.bind.ip().is_loopback() {
        None
    } else {
        match MdnsAdvertiser::start(&advert) {
            Ok(advertiser) => Some(advertiser),
            Err(error) => {
                eprintln!("mDNS unavailable: {error}");
                None
            }
        }
    };
    let mirror = PhysicalMirrorBackend::default();
    let backend: Box<dyn VirtualDisplayBackend> = match args.backend {
        Backend::Vdd => Box::new(VddBackend::default()),
        Backend::Mirror
            if args.source == Source::Synthetic
                && args.dry_run_input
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
    let listening = transport.local_addr()?;
    println!("listening {listening}");
    std::io::stdout().flush()?;
    let operation = serve(&args, &transport, &identity, &name, &clock, &mut display);
    let result = tokio::select! {
        result = operation => result,
        signal = tokio::signal::ctrl_c() => signal.map_err(Into::into),
    };
    let reclaim = display.reclaim();
    result.and(reclaim)
}

async fn serve(
    args: &Args,
    transport: &QuicTransport,
    identity: &Identity,
    name: &str,
    clock: &Clock,
    display: &mut Display,
) -> Result<()> {
    let mut grace = None;
    loop {
        let incoming = match grace {
            Some(deadline) => match time::timeout_at(deadline, transport.incoming()).await {
                Ok(incoming) => incoming?,
                Err(_) => {
                    display.reclaim()?;
                    grace = None;
                    continue;
                }
            },
            None => transport.incoming().await?,
        };
        let deadline = grace.unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        let connection = time::timeout_at(deadline, async {
            let session = transport.accept_incoming(incoming).await?;
            match negotiate(args, identity, name, &session, display).await {
                Ok(offer) => Ok((session, offer)),
                Err(error) => {
                    session.close();
                    Err(error)
                }
            }
        })
        .await;
        let (session, offer) = match connection {
            Ok(Ok(accepted)) => accepted,
            Ok(Err(error)) => {
                eprintln!("session negotiation: {error:#}");
                continue;
            }
            Err(_) => continue,
        };
        let outcome = stream(args, clock, display, &session, offer).await;
        if let Some((_, video)) = &display.video {
            video.pause();
        }
        session.close();
        if let Err(error) = outcome {
            eprintln!("session ended: {error:#}");
        }
        grace = display
            .active
            .as_ref()
            .map(|_| Instant::now() + Duration::from_secs(args.grace_secs));
    }
}

async fn recv(session: &TransportSession) -> Result<ReceivedMessage> {
    session
        .receiver()
        .recv_control()
        .await?
        .context("control stream closed")
}

async fn negotiate(
    args: &Args,
    identity: &Identity,
    name: &str,
    session: &TransportSession,
    display: &Display,
) -> Result<DisplayConfigReq> {
    let frame = recv(session).await?;
    let ControlMessage::ClientHello(hello) = frame.decode()? else {
        bail!("expected ClientHello")
    };
    ensure!(
        hello.proto_ver == PROTOCOL_VERSION,
        "incompatible peer protocol"
    );
    ensure!(
        display
            .active
            .as_ref()
            .is_none_or(|(id, _, _)| *id == session.peer_id()),
        "host is within reconnect grace period"
    );
    let sender = session.sender();
    let auto = args.auto_trust
        && frame.header.flags & HELLO_TRUST_LOOPBACK != 0
        && session.trust_loopback_peer().is_ok();
    let pair = !auto && (!session.is_trusted() || frame.header.flags & HELLO_PEER_PINNED == 0);
    let codec = match args.codec {
        crate::Codec::Hevc => CodecCap::Hevc8Bit,
        crate::Codec::H264 => CodecCap::H264,
    };
    sender
        .send_control(
            &ControlMessage::ServerHello(ServerHello {
                proto_ver: PROTOCOL_VERSION,
                host_id: identity.device_id(),
                host_name: name.into(),
                auth_state: if pair {
                    AuthState::PairRequired
                } else {
                    AuthState::Trusted
                },
                encoders: vec![codec],
                vdd_available: args.backend == Backend::Vdd
                    && display.backend.probe().is_ok_and(|p| p.available),
            }),
            if args.dry_run_input {
                SERVER_DRY_RUN_INPUT
            } else {
                0
            },
        )
        .await?;
    if pair {
        let pending = session.start_pairing()?;
        println!(
            "Pairing PIN for {}: {}",
            hello.device_name.escape_default(),
            pending.pin()
        );
        std::io::stdout().flush()?;
        sender
            .send_control(&ControlMessage::PairChallenge(pending.message()), 0)
            .await?;
        let reply = recv(session).await?;
        let ControlMessage::PairConfirm(proof) = reply.decode()? else {
            bail!("expected PairConfirm")
        };
        let proof = session.accept_pairing(pending, &proof)?;
        sender
            .send_control(&ControlMessage::PairConfirm(proof), 0)
            .await?;
    }
    let mode = recv(session).await?;
    let ControlMessage::DisplayConfigReq(mode) = mode.decode()? else {
        bail!("expected DisplayConfigReq")
    };
    Ok(mode)
}

fn validate_mode(args: &Args, mode: &DisplayConfigReq) -> Result<DisplayModeSpec> {
    ensure!(mode.codec == args.codec.into(), "codec disabled on host");
    ensure!(
        (16..=args.width).contains(&mode.width)
            && mode.width.is_multiple_of(2)
            && (16..=args.height).contains(&mode.height)
            && mode.height.is_multiple_of(2)
            && (1..=args.hz).contains(&mode.refresh_hz),
        "requested mode is outside host limits or not even-sized"
    );
    let orientation = match mode.orientation {
        0 => Orientation::Landscape,
        1 => Orientation::Portrait,
        2 => Orientation::Flipped,
        3 => Orientation::PortraitFlipped,
        _ => bail!("invalid orientation"),
    };
    Ok(DisplayModeSpec {
        width: mode.width.into(),
        height: mode.height.into(),
        refresh_hz: mode.refresh_hz.into(),
        orientation,
        scale_percent: 100,
    })
}

async fn stream(
    args: &Args,
    clock: &Clock,
    display: &mut Display,
    session: &TransportSession,
    mode: DisplayConfigReq,
) -> Result<()> {
    let sender = session.sender();
    let mut abr = AbrController::new(AbrLink::Lan, mode.target_bitrate_kbps);
    let prepared = async {
        let handle = display
            .attach(session.peer_id(), validate_mode(args, &mode)?)?
            .clone();
        let mut injector = InputWorker::start(handle.virtual_bounds, args.dry_run_input)?;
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
                args.source,
                handle,
                &mode,
                *clock,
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
            (&mut injector.ready)
                .await
                .context("input thread stopped during initialization")??;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok::<_, anyhow::Error>(injector)
    }
    .await;
    sender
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
        .await?;
    if prepared.is_err() {
        // Allow the reliable rejection to reach the peer before closing QUIC.
        let _ = time::timeout(Duration::from_secs(1), recv(session)).await;
    }
    let mut input = prepared?;
    let (_, video) = display.video.as_ref().context("video worker unavailable")?;
    tokio::select! {
        biased;
        result = &mut input.done => result.context("input thread stopped")?,
        result = control(session, clock, &mut abr, video) => result,
        result = receive_input(session, &input.messages, video) => result,
        result = video.send_frames(&sender) => result,
        result = video.send_cursor(&sender) => result,
    }
}

async fn control(
    session: &TransportSession,
    clock: &Clock,
    abr: &mut AbrController,
    video: &Video,
) -> Result<()> {
    let sender = session.sender();
    loop {
        let frame = recv(session).await?;
        let now = clock.micros()?;
        match frame.decode()? {
            ControlMessage::Ping(ping) => {
                sender
                    .send_control(
                        &ControlMessage::Pong(Pong {
                            seq: ping.seq,
                            client_tx_us: ping.client_tx_us,
                            host_rx_us: now,
                            host_tx_us: clock.micros()?,
                        }),
                        0,
                    )
                    .await?;
            }
            ControlMessage::TelemetryReport(report) => {
                let previous = abr.settings();
                let settings = abr.update(&report);
                if settings != previous {
                    video.set_network(settings);
                }
            }
            ControlMessage::SessionControl(SessionControl {
                action: SessionAction::Disconnect(_),
            }) => return Ok(()),
            _ => {}
        }
    }
}

enum Input {
    Touch(TouchFrame),
    Mouse(MouseEvent),
    Key(KeyEvent),
}

async fn receive_input(
    session: &TransportSession,
    input: &channel::Sender<Input>,
    video: &Video,
) -> Result<()> {
    while let Some(frame) = session.receiver().recv_input().await? {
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
        input
            .try_send(event)
            .context("input queue full or worker closed")?;
    }
    Ok(())
}

struct InputWorker {
    messages: channel::Sender<Input>,
    stop: channel::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
    ready: oneshot::Receiver<Result<()>>,
    done: oneshot::Receiver<Result<()>>,
}

impl InputWorker {
    fn start(bounds: RectI32, dry: bool) -> Result<Self> {
        let (messages, events) = channel::bounded(128);
        let (stop, shutdown) = channel::bounded(1);
        let (ready, initialized) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("paddesk-input".into())
            .spawn(move || {
                let result = inject(bounds, dry, events, shutdown, ready);
                let _ = done.send(result);
            })?;
        Ok(Self {
            messages,
            stop,
            thread: Some(thread),
            ready: initialized,
            done: finished,
        })
    }
}

impl Drop for InputWorker {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn inject(
    bounds: RectI32,
    dry: bool,
    events: channel::Receiver<Input>,
    stop: channel::Receiver<()>,
    ready: oneshot::Sender<Result<()>>,
) -> Result<()> {
    // SAFETY: the pseudo-handle refers to this live thread and needs no close.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST)?;
    }
    let mut touch = if dry {
        None
    } else {
        Some(TouchInjector::new(bounds)?)
    };
    let mut mouse = if dry {
        None
    } else {
        Some(MouseKeyboardInjector::new(bounds))
    };
    let _ = ready.send(Ok(()));
    let mut total = 0;
    let result = (|| -> Result<()> {
        loop {
            let event = channel::select_biased! {
                recv(stop) -> _ => break,
                recv(events) -> event => event?,
            };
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
    let touch_result = touch
        .as_mut()
        .map(TouchInjector::release_all_active)
        .transpose();
    let mouse_result = mouse
        .as_mut()
        .map(MouseKeyboardInjector::release_all_active)
        .transpose();
    if dry {
        println!("dry-run input events={total}");
    }
    result?;
    touch_result?;
    mouse_result?;
    Ok(())
}
