use std::{cell::Cell, io::Write, net::IpAddr, path::PathBuf, sync::Arc, thread, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use crossbeam_channel as channel;
use paddesk_display::*;
use paddesk_input::{MouseKeyboardInjector, TouchInjector};
use paddesk_protocol::*;
use paddesk_transport::{
    abr::{AbrController, AbrLink},
    discovery::{Advertisement, BroadcastAdvertiser, MdnsAdvertiser},
    identity::{DeviceId, Identity, TrustStore},
    quic::QuicTransport,
    ReceivedMessage, TransportSession,
};
use tokio::{
    sync::{oneshot, watch},
    time::{self, Instant},
};
use windows::Win32::{
    System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
    UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
};

use crate::{
    video::{CaptureState, Clock, Video},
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
    let broadcaster = match args.bind.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => match BroadcastAdvertiser::bind(ip, &advert).await {
            Ok(advertiser) => Some(advertiser),
            Err(error) => {
                eprintln!("UDP discovery unavailable: {error}");
                None
            }
        },
        _ => None,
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
    let announce = async {
        if let Some(advertiser) = broadcaster {
            if let Err(error) = advertiser.run().await {
                eprintln!("UDP discovery stopped: {error}");
            }
        }
        std::future::pending::<()>().await;
    };
    let result = tokio::select! {
        result = operation => result,
        _ = announce => unreachable!("discovery lifetime is bound to host"),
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
        let policy = outcome?;
        if policy == ReclaimPolicy::ReclaimNow || display.active.is_none() {
            // Attach may have published a marker before failing. Retry while
            // this host still owns it, including when active was never set.
            let mut result = display.reclaim();
            for _ in 0..3 {
                if result.is_ok() {
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
                result = display.reclaim();
            }
            result?;
            grace = None;
        } else {
            grace = Some(Instant::now() + Duration::from_secs(args.grace_secs));
        }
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

async fn stream(
    args: &Args,
    clock: &Clock,
    display: &mut Display,
    session: &TransportSession,
    mode: DisplayConfigReq,
) -> Result<ReclaimPolicy> {
    let sender = session.sender();
    let mut abr = AbrController::new(AbrLink::Lan, mode.target_bitrate_kbps);
    let prepared = async {
        let handle = display
            .attach(session.peer_id(), validate_mode(args, &mode)?)?
            .clone();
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
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let (_, video) = display.video.as_ref().context("video worker unavailable")?;
        let mut capture = video.capture_state.clone();
        let state = *capture.borrow_and_update();
        let injector = if let CaptureState::Ready(bounds) = state {
            let mut input = InputWorker::start(bounds, args.dry_run_input, capture)?;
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
    let mut input = match prepared {
        Ok(input) => input,
        Err(error) => {
            eprintln!("session preparation: {error:#}");
            return Ok(ReclaimPolicy::ReclaimNow);
        }
    };
    let (_, video) = display.video.as_ref().context("video worker unavailable")?;
    let heartbeat = Cell::new(Instant::now());
    let mut release_error = None;
    let outcome = tokio::select! {
        biased;
        result = watch_heartbeat(&heartbeat) => result,
        result = control(session, clock, &mut abr, video, &heartbeat) => result,
        result = receive_input(session, &mut input, video, &heartbeat, args.dry_run_input, &mut release_error) => result,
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

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);

async fn watch_heartbeat(heartbeat: &Cell<Instant>) -> Result<ReclaimPolicy> {
    loop {
        time::sleep_until(heartbeat.get() + HEARTBEAT_TIMEOUT).await;
        ensure!(
            Instant::now() < heartbeat.get() + HEARTBEAT_TIMEOUT,
            "application heartbeat timed out after 2 seconds"
        );
    }
}

async fn control(
    session: &TransportSession,
    clock: &Clock,
    abr: &mut AbrController,
    video: &Video,
    heartbeat: &Cell<Instant>,
) -> Result<ReclaimPolicy> {
    let sender = session.sender();
    loop {
        let frame = recv(session).await?;
        heartbeat.set(Instant::now());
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
                action: SessionAction::Disconnect(policy),
            }) => return Ok(policy),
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
    worker: &mut Option<InputWorker>,
    video: &Video,
    heartbeat: &Cell<Instant>,
    dry: bool,
    release_error: &mut Option<anyhow::Error>,
) -> Result<ReclaimPolicy> {
    let mut capture = video.capture_state.clone();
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
            frame = session.receiver().recv_input() => frame?,
        };
        let Some(frame) = frame else {
            return Ok(ReclaimPolicy::GracePeriod);
        };
        heartbeat.set(Instant::now());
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
    use clap::Parser;

    #[test]
    fn display_mode_explicitly_rejects_every_non_landscape_orientation() {
        let args = Args::parse_from(["paddesk-host"]);
        let mut mode = DisplayConfigReq {
            width: 640,
            height: 400,
            refresh_hz: 60,
            orientation: 0,
            codec: args.codec.into(),
            quality_preset: QualityPreset::SharpOffice,
            target_bitrate_kbps: 12_000,
        };
        assert_eq!(
            validate_mode(&args, &mode).unwrap().orientation,
            Orientation::Landscape
        );
        for orientation in [1, 2, 3, 255] {
            mode.orientation = orientation;
            assert!(validate_mode(&args, &mode)
                .unwrap_err()
                .to_string()
                .contains("Only Landscape"));
        }
    }

    #[tokio::test]
    async fn silent_quic_peer_releases_input_at_application_timeout() {
        use paddesk_transport::{quic::QuicAddress, Transport};

        let scratch = tempfile::tempdir().unwrap();
        let args = Args::parse_from([
            "paddesk-host",
            "--backend",
            "mirror",
            "--source",
            "synthetic",
            "--dry-run-input",
        ]);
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
        let clock = Clock::new().unwrap();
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
        let (outcome, start) = time::timeout(Duration::from_secs(12), async {
            tokio::join!(
                stream(&args, &clock, &mut display, &host, mode),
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
