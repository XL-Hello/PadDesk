use std::{
    collections::HashMap,
    future::Future,
    io::Write,
    net::IpAddr,
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
    thread,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use crossbeam_channel as channel;
use paddesk_client_core::ClientCapabilities;
use paddesk_codec::EncoderConfig;
use paddesk_display::*;
use paddesk_input::{MouseKeyboardInjector, TouchInjector};
use paddesk_protocol::*;
use paddesk_transport::{
    abr::{AbrController, AbrLink, AbrSettings},
    adb::{connect_usb_android, discover_usb_android_devices},
    discovery::{Advertisement, BroadcastAdvertiser, MdnsAdvertiser},
    identity::{discovery_id, DeviceId, Identity, TrustStore},
    quic::{QuicAddress, QuicTransport},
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
    devices::{self, Target},
    diag_error, diag_info, diag_warn, probe_system_codec_capabilities, validate_bitrate,
    video::{CaptureState, Clock, Video},
    Action, ActiveEncoderInfo, Backend, CodecPolicy, Command, CommandReply, ConnectedClient,
    DisplayPlacementPreference, DisplayPreset, HostConfig, HostController, HostEventRx,
    HostSnapshot, LiveCommand, PairingRequest, PlacementCommand, SavedDisplayLayout, Shared,
    Source, SystemCodecCapabilities, USB2_MAX_BITRATE_KBPS,
};

#[derive(Clone, PartialEq, Eq)]
struct Peer {
    id: DeviceId,
    usb_serial: Option<String>,
}

struct Display {
    backend: Box<dyn VirtualDisplayBackend>,
    active: Option<(Peer, VirtualDisplayHandle, DisplayModeSpec)>,
    video: Option<DisplayVideo>,
    placement: PlacementState,
}

struct PlacementState {
    path: PathBuf,
    preference: DisplayPlacementPreference,
    remembered: Option<SavedDisplayLayout>,
}

impl PlacementState {
    fn load(path: PathBuf, preference: DisplayPlacementPreference) -> Self {
        Self {
            remembered: devices::load_app_settings(&path).remembered_display_layout,
            path,
            preference,
        }
    }

    fn remember(&mut self, backend: &dyn VirtualDisplayBackend, handle: &VirtualDisplayHandle) {
        let result = (|| {
            let layout = backend
                .current_layout(handle)?
                .map(SavedDisplayLayout::from);
            if let Some(layout) = layout.filter(|layout| Some(*layout) != self.remembered) {
                devices::update_app_settings(&self.path, |settings| {
                    settings.remembered_display_layout = Some(layout);
                })?;
                self.remembered = Some(layout);
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = result {
            diag_warn!("display", "could not remember display placement: {error:#}");
        }
    }
}

struct DisplayVideo {
    request: DisplayConfigReq,
    client_codecs: Vec<CodecId>,
    max_bitrate_kbps: Option<u32>,
    gop_secs: Option<u32>,
    worker: Video,
}

impl Display {
    fn attach(&mut self, peer: Peer, mode: DisplayModeSpec) -> Result<&VirtualDisplayHandle> {
        match &mut self.active {
            Some((owner, handle, current)) => {
                ensure!(*owner == peer, "display reserved for the previous peer");
                if *current != mode {
                    self.video.take();
                    let preference = self.placement.preference;
                    let layout = (preference != DisplayPlacementPreference::Auto)
                        .then(|| preference.resolve(self.placement.remembered));
                    *handle = self.backend.reconfigure_layout(handle, &mode, layout)?;
                    *current = mode;
                } else {
                    *handle = self.backend.refresh_handle(handle)?;
                }
                println!("display resumed");
            }
            None => {
                let handle = self.backend.attach_and_configure_layout(
                    &mode,
                    self.placement.preference.resolve(self.placement.remembered),
                )?;
                println!("display attached {}", handle.backend_id);
                self.active = Some((peer, handle, mode));
            }
        }
        let handle = &self.active.as_ref().unwrap().1;
        self.placement.remember(self.backend.as_ref(), handle);
        Ok(handle)
    }

    fn set_placement(&mut self, preference: DisplayPlacementPreference) -> Result<()> {
        let mut remembered = None;
        let mut rollback = None;
        let applied = (|| -> Result<()> {
            if let Some((_, handle, mode)) = &mut self.active {
                if let Some(current) = self.backend.current_layout(handle)? {
                    if preference == DisplayPlacementPreference::Auto {
                        remembered = Some(current.into());
                    } else {
                        let layout = preference.resolve(self.placement.remembered);
                        *handle = self
                            .backend
                            .reconfigure_layout(handle, mode, Some(layout))?;
                        rollback = Some(current);
                        // Remember the actual alignment applied by CCD.
                        remembered = Some(
                            self.backend
                                .current_layout(handle)?
                                .unwrap_or(layout)
                                .into(),
                        );
                    }
                }
            }
            devices::update_app_settings(&self.placement.path, |settings| {
                settings.display_placement = preference;
                if let Some(layout) = remembered {
                    settings.remembered_display_layout = Some(layout);
                }
            })
        })();
        if let Err(error) = applied {
            if let (Some(layout), Some((_, handle, mode))) = (rollback, &mut self.active) {
                *handle = self
                    .backend
                    .reconfigure_layout(handle, mode, Some(layout))
                    .map_err(|restore| {
                        anyhow::anyhow!("{error:#}; restoring display placement: {restore}")
                    })?;
            }
            return Err(error);
        }
        self.placement.preference = preference;
        self.placement.remembered = remembered.or(self.placement.remembered);
        Ok(())
    }

    fn reclaim(&mut self) -> Result<()> {
        if let Some((_, handle, _)) = &self.active {
            self.video.take();
            self.placement.remember(self.backend.as_ref(), handle);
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

fn probe_codecs() -> SystemCodecCapabilities {
    probe_system_codec_capabilities().unwrap_or_else(|error| {
        eprintln!("probing system codec capabilities: {error}");
        SystemCodecCapabilities::default()
    })
}

pub fn probe_available_codecs() -> Vec<CodecId> {
    probe_codecs().available_codecs(CodecPolicy::default())
}

fn codec_cap(codec: CodecId) -> CodecCap {
    match codec {
        CodecId::Hevc => CodecCap::Hevc8Bit,
        CodecId::H264 => CodecCap::H264,
    }
}

pub async fn start(config: HostConfig) -> Result<(HostController, HostEventRx)> {
    let preset = DisplayPreset::from(&config);
    preset.validate()?;
    let codec_capabilities = tokio::task::spawn_blocking(probe_codecs).await?;
    let codec_policy = config.codec_policy;
    let available_encoders = codec_capabilities.available_codecs(codec_policy);
    // SAFETY: installs process DPI awareness before creating Win32 input or display resources.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let path = config.state_directory();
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
        advert.codecs = available_encoders
            .iter()
            .map(|codec| match codec {
                CodecId::Hevc => "hevc".into(),
                CodecId::H264 => "h264".into(),
            })
            .collect();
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
        placement: PlacementState::load(path.join("app_settings.toml"), config.display_placement),
    };
    display.backend.cleanup_orphans()?;
    let clock = Clock::new()?;
    let preset_path = path.join("device_presets.toml");
    let device_presets = devices::load_presets(&preset_path)?;
    let (snapshot, events) = watch::channel(HostSnapshot {
        running: true,
        display_placement: config.display_placement,
        host_id: identity.device_id(),
        host_name: name,
        local_ipv4_addresses,
        listen_port: listening.map(|addr| addr.port()),
        vdd_probe_info,
        vdd_probe_error,
        connected_client: None,
        usb_devices: Vec::new(),
        discovered_devices: Vec::new(),
        codec_policy,
        codec_capabilities,
        available_encoders: available_encoders.clone(),
        device_presets,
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
        devices: Mutex::default(),
        preset_path,
        live: Mutex::new(None),
    });
    let (commands, mut requests) = mpsc::channel(8);
    let (placements, mut placement_requests) = mpsc::channel(8);
    let controller = HostController {
        state: state.clone(),
        commands,
        placements,
        events: events.clone(),
    };
    let host = Engine {
        config,
        path,
        clock,
        state,
        transport,
        identity,
        available_encoders,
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
        let lan = async {
            if host.config.enable_lan {
                devices::discover_lan(&host.state).await;
            }
            std::future::pending::<()>().await;
        };
        let result = tokio::select! {
            result = host.serve(&mut requests, &mut placement_requests, &mut display) => result,
            _ = announce => unreachable!("discovery lifetime is bound to host"),
            _ = usb => unreachable!("USB discovery lifetime is bound to host"),
            _ = lan => unreachable!("LAN discovery lifetime is bound to host"),
        };
        let reclaim = reclaim_with_retry(&mut display).await;
        drop(display);
        host.state.snapshot.send_modify(|state| {
            state.running = false;
            state.connected_client = None;
            state.refresh_device_status();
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
    identity: Arc<Identity>,
    available_encoders: Vec<CodecId>,
}

struct Incoming {
    session: PadDeskSession,
    usb_serial: Option<String>,
    // Keep the dialling endpoint alive for the established reverse session.
    _endpoint: Option<QuicTransport>,
}

struct Selection {
    target: Target,
    preset: DisplayPreset,
    reply: CommandReply,
}

impl Engine {
    async fn discover_usb(&self) {
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let devices = discover_usb_android_devices().await;
            let mut catalog = self.state.devices.lock().unwrap();
            catalog.set_usb(devices);
            catalog.publish(&self.state);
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
                            || self.state.devices.lock().unwrap().is_usb_standby(&device.serial)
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
                                _endpoint: None,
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
                        _endpoint: None,
                    })
                }
                Ok(Err(error)) => eprintln!("QUIC handshake: {error}"),
                Err(_) => {}
            }
        }
    }

    async fn dial(&self, target: &Target) -> Result<Incoming> {
        match target {
            Target::Usb(device) => {
                let tunnel = connect_usb_android(device, &self.path).await?;
                Ok(Incoming {
                    session: PadDeskSession::Usb(UsbSession::new(
                        tunnel.into_stream(),
                        UsbRole::Host,
                        device.speed.link_type(),
                    )),
                    usb_serial: Some(device.serial.clone()),
                    _endpoint: None,
                })
            }
            Target::Lan(id, addresses) => {
                let endpoint = QuicTransport::client(
                    ([0, 0, 0, 0], 0).into(),
                    self.identity.clone(),
                    self.state.trust.clone(),
                )?;
                let mut last = None;
                for addr in addresses {
                    let address = QuicAddress {
                        addr: *addr,
                        expected_id: Some(*id),
                    };
                    match time::timeout(Duration::from_secs(3), endpoint.connect_to_client(address))
                        .await
                    {
                        Ok(Ok(session)) => {
                            return Ok(Incoming {
                                session: session.into(),
                                usb_serial: None,
                                _endpoint: Some(endpoint),
                            })
                        }
                        Ok(Err(error)) => {
                            last = Some(
                                anyhow::Error::from(error).context(format!("connect to {addr}")),
                            )
                        }
                        Err(_) => last = Some(anyhow::anyhow!("connection to {addr} timed out")),
                    }
                }
                Err(last.unwrap_or_else(|| anyhow::anyhow!("client has no usable IPv4 address")))
            }
        }
    }

    async fn serve(
        &self,
        commands: &mut mpsc::Receiver<Command>,
        placements: &mut mpsc::Receiver<PlacementCommand>,
        display: &mut Display,
    ) -> Result<()> {
        let mut grace = None;
        let mut input = None;
        let mut selection = None;
        loop {
            let next = {
                let operation =
                    self.serve_next(display, &mut input, grace, selection.take(), placements);
                tokio::select! {
                    biased;
                    command = commands.recv() => Err(command),
                    result = operation => Ok(result),
                }
            };
            if let Some(input) = input.take() {
                input
                    .finish()
                    .release
                    .context("input release exhausted retries")?;
            }
            self.state.snapshot.send_if_modified(|state| {
                let changed = state.connected_client.take().is_some();
                state.refresh_device_status();
                changed
            });
            let (policy, reply) = match next {
                Ok(result) => (result?, None),
                Err(Some(Command {
                    action: Action::Disconnect(policy),
                    reply,
                })) => {
                    diag_info!(
                        "session",
                        "host requested disconnect reclaim_policy={policy:?}"
                    );
                    (Some(policy), Some(reply))
                }
                Err(Some(Command {
                    action: Action::Connect(target, preset),
                    reply,
                })) => {
                    diag_info!(
                        "session",
                        "switching client reclaim_policy={:?}",
                        ReclaimPolicy::ReclaimNow
                    );
                    selection = Some(Selection {
                        target,
                        preset,
                        reply,
                    });
                    (Some(ReclaimPolicy::ReclaimNow), None)
                }
                Err(_) => {
                    diag_info!("session", "host shutting down reclaim_policy=ReclaimNow");
                    break;
                }
            };
            let Some(policy) = policy else { continue };
            if let Some(video) = &display.video {
                video.worker.pause();
            }
            let result = if policy == ReclaimPolicy::ReclaimNow || display.active.is_none() {
                grace = None;
                reclaim_with_retry(display).await
            } else {
                grace = Some(Instant::now() + Duration::from_secs(self.config.grace_secs));
                Ok(())
            };
            if let Some(reply) = reply {
                respond(reply, &result);
            }
            if result.is_err() {
                if let Some(selection) = selection.take() {
                    respond(selection.reply, &result);
                }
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
        selection: Option<Selection>,
        placements: &mut mpsc::Receiver<PlacementCommand>,
    ) -> Result<Option<ReclaimPolicy>> {
        let reserved = display.active.as_ref().map(|(peer, _, _)| peer.clone());
        let (incoming, chosen, pending) = if let Some(selection) = selection {
            let dial = self
                .wait_with_placement(
                    time::timeout(Duration::from_secs(15), self.dial(&selection.target)),
                    display,
                    input,
                    placements,
                )
                .await?;
            let incoming = match dial.context("dial timed out").and_then(|result| result) {
                Ok(incoming) => incoming,
                Err(error) => {
                    respond(selection.reply, &Err(error));
                    return Ok(None);
                }
            };
            (
                incoming,
                Some(selection.preset),
                Some((selection.target.key(), selection.reply, selection.preset)),
            )
        } else {
            let accept = async {
                tokio::select! {
                    incoming = self.accept_lan() => incoming,
                    incoming = self.accept_usb(reserved.as_ref()) => Ok(incoming),
                }
            };
            let accept = self.wait_with_placement(accept, display, input, placements);
            let incoming = if let Some(deadline) = grace {
                match time::timeout_at(deadline, accept).await {
                    Ok(incoming) => incoming??,
                    Err(_) => return Ok(Some(ReclaimPolicy::ReclaimNow)),
                }
            } else {
                accept.await??
            };
            (incoming, None, None)
        };
        let deadline = grace.unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        let negotiation = self
            .wait_with_placement(
                time::timeout_at(
                    deadline,
                    self.negotiate(&incoming, reserved.as_ref(), chosen),
                ),
                display,
                input,
                placements,
            )
            .await?
            .context("session negotiation timed out")
            .and_then(|result| result);
        let negotiated = match negotiation {
            Ok(negotiated) => negotiated,
            Err(error) => {
                if let Some((_, reply, _)) = pending {
                    respond(reply, &Err(error));
                } else {
                    eprintln!("session negotiation: {error:#}");
                }
                return Ok(None);
            }
        };
        self.stream(display, input, &incoming, negotiated, pending, placements)
            .await
            .map(Some)
    }

    async fn wait_with_placement<T>(
        &self,
        operation: impl Future<Output = T>,
        display: &mut Display,
        input: &mut Option<InputWorker>,
        placements: &mut mpsc::Receiver<PlacementCommand>,
    ) -> Result<T> {
        tokio::pin!(operation);
        loop {
            tokio::select! {
                result = &mut operation => return Ok(result),
                Some(command) = placements.recv() => self.apply_placement(display, input, command)?,
            }
        }
    }

    fn apply_placement(
        &self,
        display: &mut Display,
        input: &mut Option<InputWorker>,
        command: PlacementCommand,
    ) -> Result<()> {
        let relocating = self.config.backend == Backend::Vdd
            && display.active.is_some()
            && command.preference != DisplayPlacementPreference::Auto;
        if relocating {
            if let Some(worker) = input.take() {
                if let Err(error) = worker.finish().release {
                    let result = Err(error).context("releasing input before moving the display");
                    respond(command.reply, &result);
                    return result;
                }
            }
        }
        let result = display.set_placement(command.preference);
        if relocating {
            if let Some((_, handle, _)) = &mut display.active {
                // Also use live bounds if CCD had to restore the previous topology.
                let bounds = if result.is_ok() {
                    Some(handle.virtual_bounds)
                } else {
                    display.backend.refresh_handle(handle).ok().map(|live| {
                        *handle = live;
                        handle.virtual_bounds
                    })
                };
                if let Some(video) = &display.video {
                    video.worker.refresh_capture_position(bounds);
                }
            }
        }
        if result.is_ok() {
            self.state.snapshot.send_modify(|state| {
                state.display_placement = command.preference;
            });
        }
        respond(command.reply, &result);
        Ok(())
    }
}

fn respond(reply: CommandReply, result: &Result<()>) {
    let _ = reply.send(
        result
            .as_ref()
            .copied()
            .map_err(|error| format!("{error:#}")),
    );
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
        reserved: Option<&Peer>,
        chosen: Option<DisplayPreset>,
    ) -> Result<Negotiated> {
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
            reserved.is_none_or(|owner| *owner == peer),
            "host is within reconnect grace period"
        );
        let caps = ClientCapabilities::from_hello(&hello);
        caps.validate()?;
        let standby = frame.header.flags & HELLO_STANDBY != 0;
        if let Some(serial) = &peer.usb_serial {
            let mut catalog = self.state.devices.lock().unwrap();
            catalog.record_usb(
                serial.clone(),
                hello.device_name.clone(),
                caps.clone(),
                standby,
            );
            catalog.publish(&self.state);
            ensure!(
                !standby || chosen.is_some(),
                "USB standby is waiting for device selection"
            );
        }
        let codec = common_codec(&self.available_encoders, &caps.supported_codecs)?;
        let sender = session.sender();
        let lan = session.lan();
        let outbound = lan.is_some() && chosen.is_some();
        ensure!(
            !outbound || standby,
            "LAN peer did not enter standby negotiation"
        );
        let pair = lan.filter(|lan| {
            let auto = self.config.auto_trust
                && frame.header.flags & HELLO_TRUST_LOOPBACK != 0
                && lan.trust_loopback_peer().is_ok();
            !auto && (!lan.is_trusted() || frame.header.flags & HELLO_PEER_PINNED == 0)
        });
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
        } | if standby { SERVER_SELECTS_DISPLAY } else { 0 };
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
                    encoders: self
                        .available_encoders
                        .iter()
                        .copied()
                        .map(codec_cap)
                        .collect(),
                    vdd_available: self.config.backend == Backend::Vdd
                        && VddBackend::default()
                            .probe()
                            .is_ok_and(|probe| probe.available),
                }),
                flags,
            )
            .await?;

        if let Some(lan) = pair {
            let pending = if outbound {
                lan.start_host_approval()?
            } else {
                lan.start_pairing()?
            };
            let require_approval = !outbound && self.config.require_pairing_approval;
            let request = PairingRequest {
                request_id: self.state.next_request.fetch_add(1, Ordering::Relaxed),
                device_id: peer.id,
                device_name: hello.device_name.clone(),
                pin: pending.pin().into(),
                outbound,
            };
            let (approve, approval) = oneshot::channel();
            if require_approval {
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
                if require_approval {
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
        let requested = if standby {
            None
        } else {
            let frame = recv(session).await?;
            let ControlMessage::DisplayConfigReq(mode) = frame.decode()? else {
                bail!("expected DisplayConfigReq")
            };
            Some(mode)
        };
        let key = peer
            .usb_serial
            .clone()
            .unwrap_or_else(|| hex::encode(discovery_id(peer.id)));
        let explicit_preset = chosen.or_else(|| {
            self.state
                .snapshot
                .borrow()
                .device_presets
                .get(&key)
                .copied()
        });
        let mut offer = if let Some(preset) = explicit_preset {
            selected_mode(preset, &caps, &self.available_encoders)?
        } else {
            requested.context("standby client needs a selected preset")?
        };
        // A legacy request supplies display parameters. The codec strategy is global.
        offer.codec = codec;
        Ok(Negotiated {
            peer,
            name: hello.device_name,
            offer,
            caps,
            live: frame.header.flags & HELLO_LIVE_DISPLAY != 0,
        })
    }
}

pub(crate) fn common_codec(host: &[CodecId], client: &[CodecId]) -> Result<CodecId> {
    host.iter()
        .copied()
        .find(|codec| client.contains(codec))
        .context("host codec policy and client have no codec in common")
}

fn selected_mode(
    preset: DisplayPreset,
    caps: &ClientCapabilities,
    encoders: &[CodecId],
) -> Result<DisplayConfigReq> {
    preset.validate()?;
    let codec = common_codec(encoders, &caps.supported_codecs)?;
    let width = preset.width.min(caps.max_width) & !1;
    let height = preset.height.min(caps.max_height).min(width) & !1;
    Ok(DisplayConfigReq {
        width,
        height,
        refresh_hz: preset.hz.min(caps.max_refresh_hz),
        orientation: 0,
        codec,
        quality_preset: QualityPreset::SharpOffice,
        target_bitrate_kbps: preset.target_bitrate_kbps,
    })
}

fn validate_mode(caps: &ClientCapabilities, mode: &DisplayConfigReq) -> Result<DisplayModeSpec> {
    ensure!(
        (16..=3840.min(caps.max_width)).contains(&mode.width)
            && mode.width.is_multiple_of(2)
            && (16..=2160.min(caps.max_height)).contains(&mode.height)
            && mode.height.is_multiple_of(2)
            && mode.width >= mode.height
            && (1..=240.min(caps.max_refresh_hz)).contains(&mode.refresh_hz),
        "requested mode exceeds negotiated hardware bounds or is not even-sized"
    );
    validate_bitrate(mode.target_bitrate_kbps)?;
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
    caps: ClientCapabilities,
    live: bool,
}

struct LiveStatus<'a>(&'a Shared);

impl Drop for LiveStatus<'_> {
    fn drop(&mut self) {
        self.0.live.lock().unwrap().take();
    }
}

enum StreamEvent {
    End(&'static str, Result<ReclaimPolicy>),
    Reconfigure(LiveCommand),
    Placement(PlacementCommand),
}

fn display_ack(
    mode: &DisplayConfigReq,
    result: std::result::Result<&ActiveEncoderInfo, &anyhow::Error>,
) -> ControlMessage<'static> {
    ControlMessage::DisplayConfigAck(DisplayConfigAck {
        ok: result.is_ok(),
        applied_w: mode.width,
        applied_h: mode.height,
        applied_hz: mode.refresh_hz,
        applied_codec: result.map_or(mode.codec, |encoder| encoder.codec),
        color_range: ColorRange::Limited,
        error_msg: result.err().map(|error| format!("{error:#}")),
    })
}

impl Engine {
    async fn prepare_video(
        &self,
        display: &mut Display,
        peer: Peer,
        mode: &DisplayConfigReq,
        caps: &ClientCapabilities,
        network: (AbrSettings, Option<u32>, Option<u32>),
        frame_start: u32,
    ) -> Result<(Option<InputWorker>, ActiveEncoderInfo)> {
        let (settings, max_bitrate_kbps, gop_secs) = network;
        let spec = validate_mode(caps, mode)?;
        let handle = display.attach(peer, spec)?.clone();
        let (video, encoder) = if let Some(cached) = display.video.as_ref().filter(|cached| {
            &cached.request == mode
                && cached.client_codecs == caps.supported_codecs
                && cached.max_bitrate_kbps == max_bitrate_kbps
                && cached.gop_secs == gop_secs
                && cached.worker.is_alive()
        }) {
            let info = cached
                .worker
                .encoder_info
                .borrow()
                .clone()
                .context("active encoder unavailable")?;
            cached.worker.set_network(settings);
            cached
                .worker
                .refresh_capture_position(Some(handle.virtual_bounds));
            cached.worker.resume();
            (&cached.worker, info)
        } else {
            display.video.take();
            let config = EncoderConfig {
                size: (mode.width.into(), mode.height.into()),
                fps: mode.refresh_hz.into(),
                bitrate_kbps: settings.bitrate_kbps,
                max_bitrate_kbps,
                gop_secs,
            };
            let (worker, ready) = Video::start(
                self.config.source,
                handle,
                config,
                self.clock,
                frame_start,
                self.config.codec_policy,
                caps.supported_codecs.clone(),
            )?;
            display.video = Some(DisplayVideo {
                request: mode.clone(),
                client_codecs: caps.supported_codecs.clone(),
                max_bitrate_kbps,
                gop_secs,
                worker,
            });
            let info = time::timeout(Duration::from_secs(10), ready)
                .await?
                .context("video thread stopped during initialization")??;
            let video = &display.video.as_ref().unwrap().worker;
            video.set_network(settings);
            (video, info)
        };
        let mut capture = video.capture_state.clone();
        let state = *capture.borrow_and_update();
        if let CaptureState::Ready(bounds) = state {
            let mut input = InputWorker::start(bounds, self.config.dry_run_input, capture)?;
            (&mut input.ready)
                .await
                .context("input thread stopped during initialization")?;
            Ok((Some(input), encoder))
        } else {
            Ok((None, encoder))
        }
    }

    async fn stream(
        &self,
        display: &mut Display,
        input: &mut Option<InputWorker>,
        incoming: &Incoming,
        negotiated: Negotiated,
        mut pending: Option<(String, CommandReply, DisplayPreset)>,
        placements: &mut mpsc::Receiver<PlacementCommand>,
    ) -> Result<ReclaimPolicy> {
        let Negotiated {
            peer,
            name,
            offer: mut mode,
            caps,
            live,
        } = negotiated;
        let session = &incoming.session;
        let sender = session.sender();
        let link = if session.lan().is_some() {
            AbrLink::Lan
        } else {
            AbrLink::Usb
        };
        let max_bitrate_kbps = (session.link() == LinkType::Usb2).then_some(USB2_MAX_BITRATE_KBPS);
        // Lossless USB does not need 2-second periodic IDRs during motion; StaticSharp
        // handles idle clarity and ForceIdrReq handles any real discontinuity.
        let gop_secs = (session.link() != LinkType::Lan).then_some(8);
        let bitrate_limit = max_bitrate_kbps.unwrap_or(u32::MAX);
        let mut abr = AbrController::for_mode(
            link,
            mode.target_bitrate_kbps.min(bitrate_limit),
            mode.width,
            mode.height,
            mode.refresh_hz,
        );
        diag_info!(
            "session",
            "starting stream peer={} link={:?} mode={}x{}@{} requested_kbps={} effective_max_kbps={} abr_floor_kbps={} client_codecs={:?}",
            name,
            session.link(),
            mode.width,
            mode.height,
            mode.refresh_hz,
            mode.target_bitrate_kbps,
            abr.max_kbps(),
            abr.min_kbps(),
            caps.supported_codecs
        );
        let key = peer
            .usb_serial
            .clone()
            .unwrap_or_else(|| hex::encode(discovery_id(peer.id)));
        let prepared = async {
            common_codec(&self.available_encoders, &caps.supported_codecs)?;
            let (worker, encoder) = self
                .prepare_video(
                    display,
                    peer.clone(),
                    &mode,
                    &caps,
                    (abr.settings(), max_bitrate_kbps, gop_secs),
                    0,
                )
                .await?;
            *input = worker;
            if let Some((key, _, preset)) = pending.as_ref() {
                self.state.save_preset(key.clone(), *preset)?;
            }
            Ok(encoder)
        }
        .await;
        if let Err(error) = sender
            .send_control(&display_ack(&mode, prepared.as_ref()), 0)
            .await
        {
            diag_warn!(
                "session",
                "display ACK failed reclaim_policy=ReclaimNow: {error}"
            );
            if let Some((_, reply, _)) = pending.take() {
                respond(reply, &Err(error.into()));
            }
            return Ok(ReclaimPolicy::ReclaimNow);
        }
        let encoder = match prepared {
            Ok(encoder) => encoder,
            Err(error) => {
                diag_error!(
                    "session",
                    "session preparation failed reclaim_policy=ReclaimNow: {error:#}"
                );
                if let Some((_, reply, _)) = pending.take() {
                    respond(reply, &Err(error));
                } else {
                    eprintln!("session preparation: {error:#}");
                }
                // Give the peer time to consume the reliable rejection.
                let _ = time::timeout(Duration::from_secs(1), recv(session)).await;
                return Ok(ReclaimPolicy::ReclaimNow);
            }
        };
        let (apply, mut settings) = mpsc::channel(2);
        *self.state.live.lock().unwrap() = live.then_some(apply);
        let _live = LiveStatus(&self.state);
        self.state.snapshot.send_modify(|state| {
            state.connected_client = Some(ConnectedClient {
                device_id: peer.id,
                device_name: name,
                link: session.link(),
                usb_serial: incoming.usb_serial.clone(),
                width: mode.width,
                height: mode.height,
                hz: mode.refresh_hz,
                codec: encoder.codec,
                encoder: Some(encoder),
                rx_fps_x10: 0,
                tx_fps_x10: 0,
                rtt_us: 0,
                bitrate_kbps: 0,
                target_bitrate_kbps: mode.target_bitrate_kbps,
                abr_bitrate_kbps: abr.settings().bitrate_kbps,
                tx_bitrate_kbps: 0,
                encode_p50_us: 0,
                decode_avg_us: 0,
                loss_permille: 0,
                queue_depth: 0,
                capabilities: caps.clone(),
                address: session.lan().map(|lan| lan.peer_address().to_string()),
            });
            state.refresh_device_status();
        });
        if let Some((_, reply, _)) = pending.take() {
            respond(reply, &Ok(()));
        }

        let heartbeat = Mutex::new(Instant::now());
        let mut cursor_seq = 0;
        loop {
            let video = &display
                .video
                .as_ref()
                .context("video worker unavailable")?
                .worker;
            let mut release_error = None;
            let mut capture_ready = |bounds| {
                if let Some((_, handle, _)) = &mut display.active {
                    if handle.virtual_bounds != bounds {
                        handle.virtual_bounds = bounds;
                        display.placement.remember(display.backend.as_ref(), handle);
                    }
                }
            };
            let outcome = tokio::select! {
                biased;
                Some(command) = placements.recv() => StreamEvent::Placement(command),
                Some(command) = settings.recv() => StreamEvent::Reconfigure(command),
                result = watch_heartbeat(&heartbeat) => StreamEvent::End("heartbeat", result),
                result = self.control(session, &mut abr, video, &heartbeat) => StreamEvent::End("control channel", result),
                result = receive_input(session, input, video, &heartbeat, self.config.dry_run_input, &mut release_error, &mut capture_ready) => StreamEvent::End("input channel", result),
                result = video.ended() => StreamEvent::End("video worker", result),
                result = publish_encoder_changes(video, &self.state) => StreamEvent::End("encoder status", result),
                result = video.send_frames(&sender) => StreamEvent::End("video transmission", result.map(|()| ReclaimPolicy::GracePeriod)),
                result = video.send_cursor(&sender, &mut cursor_seq) => StreamEvent::End("cursor transmission", result.map(|()| ReclaimPolicy::GracePeriod)),
            };
            let next = match outcome {
                StreamEvent::End(reason, outcome) => {
                    if let Some(input) = input.take() {
                        if let Err(error) = input.finish().release {
                            release_error = Some(error);
                        }
                    }
                    if let Some(error) = release_error {
                        diag_warn!("session", "session ended reason=input release reclaim_policy=ReclaimNow: {error:#}");
                        return Err(error).context("input release exhausted retries");
                    }
                    let policy = if !video.is_alive()
                        || matches!(*video.capture_state.borrow(), CaptureState::Recovering)
                    {
                        ReclaimPolicy::ReclaimNow
                    } else {
                        outcome
                            .as_ref()
                            .copied()
                            .unwrap_or(ReclaimPolicy::GracePeriod)
                    };
                    if let Err(error) = outcome {
                        diag_warn!(
                            "session",
                            "session ended reason={reason} reclaim_policy={policy:?}: {error:#}"
                        );
                        eprintln!("session ended: {error:#}");
                    } else {
                        diag_info!(
                            "session",
                            "session ended reason={reason} reclaim_policy={policy:?}"
                        );
                    }
                    return Ok(policy);
                }
                StreamEvent::Reconfigure(command) => command,
                StreamEvent::Placement(command) => {
                    self.apply_placement(display, input, command)?;
                    *heartbeat.lock().unwrap() = Instant::now();
                    continue;
                }
            };
            let prepared =
                selected_mode(next.preset, &caps, &self.available_encoders).and_then(|mode| {
                    validate_mode(&caps, &mode)?;
                    Ok(mode)
                });
            let new_mode = match prepared {
                Ok(mode) => mode,
                Err(error) => {
                    respond(next.reply, &Err(error));
                    continue;
                }
            };
            if new_mode == mode {
                respond(
                    next.reply,
                    &self.state.save_preset(key.clone(), next.preset),
                );
                continue;
            }
            if let Some(worker) = input.take() {
                worker
                    .finish()
                    .release
                    .context("releasing input before display reconfiguration")?;
            }
            let old_video = display
                .video
                .take()
                .context("video worker unavailable")?
                .worker;
            let active_codec = old_video
                .encoder_info
                .borrow()
                .as_ref()
                .context("active encoder unavailable")?
                .codec;
            let boundary = old_video.stop_and_next_frame();
            let new_abr = AbrController::for_mode(
                link,
                new_mode.target_bitrate_kbps.min(bitrate_limit),
                new_mode.width,
                new_mode.height,
                new_mode.refresh_hz,
            );
            diag_info!(
                "session",
                "reconfiguring stream mode={}x{}@{} requested_kbps={} effective_max_kbps={} abr_floor_kbps={}",
                new_mode.width,
                new_mode.height,
                new_mode.refresh_hz,
                new_mode.target_bitrate_kbps,
                new_abr.max_kbps(),
                new_abr.min_kbps()
            );
            let reconfigured = async {
                let (worker, encoder) = self
                    .prepare_video(
                        display,
                        peer.clone(),
                        &new_mode,
                        &caps,
                        (new_abr.settings(), max_bitrate_kbps, gop_secs),
                        boundary,
                    )
                    .await?;
                *input = worker;
                self.state.save_preset(key.clone(), next.preset)?;
                Ok(encoder)
            }
            .await;
            let encoder = match reconfigured {
                Ok(encoder) => encoder,
                Err(error) => {
                    respond(next.reply, &Err(error));
                    if let Some(worker) = input.take() {
                        worker
                            .finish()
                            .release
                            .context("releasing input before display rollback")?;
                    }
                    display.video.take();
                    // The client still has its previous decoder during a rollback.
                    let mut rollback_caps = caps.clone();
                    rollback_caps.supported_codecs = vec![active_codec];
                    match self
                        .prepare_video(
                            display,
                            peer.clone(),
                            &mode,
                            &rollback_caps,
                            (abr.settings(), max_bitrate_kbps, gop_secs),
                            boundary,
                        )
                        .await
                    {
                        Ok((restored, _)) => *input = restored,
                        Err(error) => {
                            diag_warn!(
                                "session",
                                "display rollback failed reclaim_policy=ReclaimNow: {error:#}"
                            );
                            eprintln!("display rollback failed: {error:#}");
                            return Ok(ReclaimPolicy::ReclaimNow);
                        }
                    }
                    *heartbeat.lock().unwrap() = Instant::now();
                    continue;
                }
            };
            let published = async {
                sender
                    .send_control(&ControlMessage::DisplayVideoBoundary(boundary), 0)
                    .await?;
                sender
                    .send_control(&display_ack(&new_mode, Ok(&encoder)), 0)
                    .await?;
                // Control and video can be delivered in either order. Wait until
                // the client has installed this config before sending new video.
                time::timeout(HEARTBEAT_TIMEOUT, async {
                    loop {
                        let frame = recv(session).await?;
                        match frame.decode()? {
                            ControlMessage::DisplayVideoBoundary(first) if first == boundary => {
                                return Ok(())
                            }
                            ControlMessage::SessionControl(SessionControl {
                                action: SessionAction::Disconnect(_),
                            }) => bail!("client disconnected during reconfiguration"),
                            _ => {}
                        }
                    }
                })
                .await
                .context("client did not acknowledge the new display mode")?
            }
            .await;
            if let Err(error) = &published {
                diag_warn!(
                    "session",
                    "display reconfiguration ended session reclaim_policy=ReclaimNow: {error:#}"
                );
                respond(next.reply, &published);
                return Ok(ReclaimPolicy::ReclaimNow);
            }
            mode = new_mode;
            abr = new_abr;
            if let Some(video) = &display.video {
                video.worker.force_idr();
            }
            *heartbeat.lock().unwrap() = Instant::now();
            self.state.snapshot.send_modify(|state| {
                if let Some(client) = &mut state.connected_client {
                    client.width = mode.width;
                    client.height = mode.height;
                    client.hz = mode.refresh_hz;
                    client.codec = encoder.codec;
                    client.encoder = Some(encoder);
                    client.target_bitrate_kbps = mode.target_bitrate_kbps;
                    client.abr_bitrate_kbps = abr.settings().bitrate_kbps;
                    client.bitrate_kbps = 0;
                    client.tx_bitrate_kbps = 0;
                }
            });
            respond(next.reply, &Ok(()));
        }
    }
}

async fn publish_encoder_changes(video: &Video, state: &Shared) -> Result<ReclaimPolicy> {
    let mut updates = video.encoder_info.clone();
    loop {
        let encoder = updates.borrow_and_update().clone();
        state.snapshot.send_if_modified(|snapshot| {
            let Some(client) = &mut snapshot.connected_client else {
                return false;
            };
            if encoder
                .as_ref()
                .is_some_and(|info| info.codec == client.codec)
                && client.encoder != encoder
            {
                client.encoder = encoder;
                true
            } else {
                false
            }
        });
        updates.changed().await.context("video encoder stopped")?;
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
        let mut telemetry_ticks = 0u64;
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
                    let metrics = video.stream_metrics();
                    video.update_client_telemetry(&report, metrics.tx_fps_x10);
                    let metrics = video.stream_metrics();
                    let previous = abr.settings();
                    let settings = abr.update_with_activity(
                        &report,
                        metrics.tx_bitrate_kbps,
                        metrics.tx_in_flight,
                    );
                    if settings != previous {
                        video.set_network(settings);
                        diag_warn!(
                            "abr",
                            "bitrate {} -> {} kbps (reason={} floor={} max={} fec={:.0}% rtt={:.1}ms loss={}‰ q={} dec={:.1}ms tx={}k rx={}k)",
                            previous.bitrate_kbps,
                            settings.bitrate_kbps,
                            abr.last_reason(),
                            abr.min_kbps(),
                            abr.max_kbps(),
                            settings.fec_parity_ratio * 100.0,
                            report.rtt_us as f64 / 1000.0,
                            report.loss_permille,
                            report.queue_depth,
                            report.decode_avg_us as f64 / 1000.0,
                            metrics.tx_bitrate_kbps,
                            report.rx_kbps
                        );
                    }
                    telemetry_ticks = telemetry_ticks.wrapping_add(1);
                    if telemetry_ticks.is_multiple_of(10) {
                        diag_info!(
                            "stream",
                            "link={:?} effective_max={}k abr={}k tx={}k rx={}k tx_fps={:.1} rx_fps={:.1} pace_fps={:.1} enc_p50={:.1}ms enc_p95={:.1}ms dec={:.1}ms rtt={:.1}ms loss={}‰ fec_rec={} q={} idr={} sharp={} client_idr={} dropped={}",
                            session.link(),
                            abr.max_kbps(),
                            settings.bitrate_kbps,
                            metrics.tx_bitrate_kbps,
                            report.rx_kbps,
                            f32::from(metrics.tx_fps_x10) / 10.0,
                            f32::from(report.rx_fps_x10) / 10.0,
                            f32::from(metrics.pace_fps_x10) / 10.0,
                            metrics.encode_p50_us as f64 / 1000.0,
                            metrics.encode_p95_us as f64 / 1000.0,
                            report.decode_avg_us as f64 / 1000.0,
                            report.rtt_us as f64 / 1000.0,
                            report.loss_permille,
                            report.fec_recovered,
                            report.queue_depth,
                            metrics.idr_frames,
                            metrics.static_sharp_frames,
                            metrics.client_idr_requests,
                            metrics.dropped_frames
                        );
                    }
                    self.state.snapshot.send_modify(|state| {
                        if let Some(client) = &mut state.connected_client {
                            client.rx_fps_x10 = report.rx_fps_x10;
                            client.tx_fps_x10 = metrics.tx_fps_x10;
                            client.rtt_us = report.rtt_us;
                            client.bitrate_kbps = report.rx_kbps;
                            client.abr_bitrate_kbps = settings.bitrate_kbps;
                            client.tx_bitrate_kbps = metrics.tx_bitrate_kbps;
                            client.encode_p50_us = metrics.encode_p50_us;
                            client.decode_avg_us = report.decode_avg_us;
                            client.loss_permille = report.loss_permille;
                            client.queue_depth = report.queue_depth;
                        }
                    });
                }
                ControlMessage::SessionControl(SessionControl {
                    action: SessionAction::Disconnect(policy),
                }) => {
                    diag_info!("session", "client requested disconnect policy={policy:?}");
                    return Ok(policy);
                }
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
    capture_ready: &mut impl FnMut(RectI32),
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
            CaptureState::Ready(bounds) => {
                capture_ready(bounds);
                if worker.is_none() {
                    let mut input = InputWorker::start(bounds, dry, capture.clone())?;
                    (&mut input.ready)
                        .await
                        .context("input worker did not restart")?;
                    *worker = Some(input);
                }
            }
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
                video.note_client_idr_request(session.link() != LinkType::Lan);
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
    fn resolves_automatic_and_explicit_placement() {
        use DisplayPlacementPreference::*;
        let layout = DisplayLayout {
            edge: RelativePlacement::LeftOfPrimary,
            offset: -360,
            secondary_anchor: None,
        };
        assert_eq!(Auto.resolve(None), RelativePlacement::RightOfPrimary.into());
        assert_eq!(Auto.resolve(Some(layout.into())), layout);
        assert_eq!(Left.resolve(Some(layout.into())), layout);
        let anchored = DisplayLayout {
            secondary_anchor: Some(RectI32 {
                left: -2880,
                top: -360,
                width: 1920,
                height: 1200,
            }),
            ..layout
        };
        assert_eq!(Auto.resolve(Some(anchored.into())), anchored);
        assert_eq!(Left.resolve(Some(anchored.into())), layout);
        for (preference, edge) in [
            (Right, RelativePlacement::RightOfPrimary),
            (Above, RelativePlacement::AbovePrimary),
            (Below, RelativePlacement::BelowPrimary),
        ] {
            assert_eq!(preference.resolve(Some(layout.into())), edge.into());
        }
    }

    #[test]
    fn same_mode_attach_refreshes_live_bounds_and_remembers_them() {
        struct MovedDisplay;

        impl VirtualDisplayBackend for MovedDisplay {
            fn probe(&self) -> Result<BackendProbeInfo, DisplayError> {
                unreachable!("attaching the same mode only reads the active output")
            }
            fn attach_and_configure(
                &mut self,
                mode: &DisplayModeSpec,
                placement: RelativePlacement,
            ) -> Result<VirtualDisplayHandle, DisplayError> {
                SyntheticMirror.attach_and_configure(mode, placement)
            }
            fn reconfigure(
                &mut self,
                _: &VirtualDisplayHandle,
                _: &DisplayModeSpec,
            ) -> Result<VirtualDisplayHandle, DisplayError> {
                panic!("unchanged display mode must not reconfigure the output")
            }
            fn refresh_handle(
                &self,
                handle: &VirtualDisplayHandle,
            ) -> Result<VirtualDisplayHandle, DisplayError> {
                let mut current = handle.clone();
                current.virtual_bounds.left = -2880;
                current.virtual_bounds.top = -360;
                Ok(current)
            }
            fn current_layout(
                &self,
                handle: &VirtualDisplayHandle,
            ) -> Result<Option<DisplayLayout>, DisplayError> {
                Ok(Some(DisplayLayout {
                    edge: if handle.virtual_bounds.left < 0 {
                        RelativePlacement::LeftOfPrimary
                    } else {
                        RelativePlacement::RightOfPrimary
                    },
                    offset: handle.virtual_bounds.top,
                    secondary_anchor: None,
                }))
            }
            fn detach_and_reclaim(&mut self, _: &VirtualDisplayHandle) -> Result<(), DisplayError> {
                Ok(())
            }
            fn cleanup_orphans(&mut self) -> Result<usize, DisplayError> {
                Ok(0)
            }
        }

        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("app_settings.toml");
        let peer = Peer {
            id: Identity::load_or_create(scratch.path().join("identity.toml"))
                .unwrap()
                .device_id(),
            usb_serial: None,
        };
        let mode = DisplayModeSpec {
            width: 2880,
            height: 1800,
            refresh_hz: 60,
            orientation: Orientation::Landscape,
            scale_percent: 100,
        };
        let mut display = Display {
            backend: Box::new(MovedDisplay),
            active: None,
            video: None,
            placement: PlacementState::load(path.clone(), DisplayPlacementPreference::Auto),
        };
        assert_eq!(
            display
                .attach(peer.clone(), mode.clone())
                .unwrap()
                .virtual_bounds
                .left,
            0
        );
        let bounds = display.attach(peer, mode).unwrap().virtual_bounds;
        assert_eq!((bounds.left, bounds.top), (-2880, -360));
        assert_eq!(
            devices::load_app_settings(&path).remembered_display_layout,
            Some(SavedDisplayLayout {
                edge: RelativePlacement::LeftOfPrimary,
                offset: -360,
                secondary_anchor: None,
            })
        );
    }

    fn tablet_caps() -> ClientCapabilities {
        ClientCapabilities {
            max_width: 2880,
            max_height: 1800,
            max_refresh_hz: 120,
            supported_codecs: vec![CodecId::Hevc, CodecId::H264],
        }
    }

    #[test]
    fn accepts_native_tablet_resolution_with_either_codec() {
        let caps = tablet_caps();
        let preferred = DisplayPreset::from(&HostConfig::default());
        assert_eq!(
            (preferred.width, preferred.height, preferred.hz),
            (1920, 1200, 60)
        );
        for codec in [CodecId::Hevc, CodecId::H264] {
            let request = DisplayConfigReq {
                width: 2880,
                height: 1800,
                refresh_hz: 120,
                orientation: 0,
                codec,
                quality_preset: QualityPreset::SharpOffice,
                target_bitrate_kbps: 85_000,
            };
            let mode = validate_mode(&caps, &request).unwrap();
            assert_eq!(
                (mode.width, mode.height, mode.refresh_hz),
                (2880, 1800, 120)
            );
            assert_eq!(mode.orientation, Orientation::Landscape);
            assert_eq!(
                AbrController::new(AbrLink::Lan, request.target_bitrate_kbps)
                    .settings()
                    .bitrate_kbps,
                85_000
            );
        }
    }

    #[test]
    fn display_mode_rejects_non_landscape() {
        let caps = tablet_caps();
        let mut mode = selected_mode(
            DisplayPreset::from(&HostConfig::default()),
            &caps,
            &[CodecId::H264],
        )
        .unwrap();
        for orientation in [1, 2, 3, 255] {
            mode.orientation = orientation;
            assert!(validate_mode(&caps, &mode)
                .unwrap_err()
                .to_string()
                .contains("Only Landscape"));
        }
    }

    #[test]
    fn host_preset_clamps_to_client_caps_and_uses_common_codec() {
        let caps = ClientCapabilities {
            max_width: 1919,
            max_height: 1199,
            max_refresh_hz: 75,
            supported_codecs: vec![CodecId::H264],
        };
        let preset = DisplayPreset {
            width: 2880,
            height: 1800,
            hz: 120,
            codec: CodecId::Hevc,
            target_bitrate_kbps: 61_000,
        };
        let mode = selected_mode(preset, &caps, &[CodecId::H264, CodecId::Hevc]).unwrap();
        assert_eq!((mode.width, mode.height, mode.refresh_hz), (1918, 1198, 75));
        assert_eq!(mode.codec, CodecId::H264);
        assert_eq!(mode.target_bitrate_kbps, 61_000);
        assert!(selected_mode(preset, &caps, &[CodecId::Hevc]).is_err());
    }

    #[test]
    fn global_policy_determines_common_codec_across_acceleration_tiers() {
        use crate::{AccelerationPriority::*, AdapterEncoderInfo, CodecPreference::*, CodecTier};

        let caps = SystemCodecCapabilities {
            adapters: vec![
                AdapterEncoderInfo {
                    name: "Discrete".into(),
                    vendor_id: 0x10de,
                    device_id: 1,
                    luid: (0, 1),
                    tier: CodecTier::DiscreteGpu,
                    codecs: vec![CodecId::Hevc, CodecId::H264],
                },
                AdapterEncoderInfo {
                    name: "Integrated".into(),
                    vendor_id: 0x8086,
                    device_id: 2,
                    luid: (0, 2),
                    tier: CodecTier::IntegratedGpu,
                    codecs: vec![CodecId::H264],
                },
            ],
            software_codecs: vec![CodecId::H264],
        };
        let tablet = tablet_caps();
        let preset = DisplayPreset::from(&HostConfig::default());
        for (acceleration_priority, codec_preference, auto_fallback, expected) in [
            (
                GpuFirst,
                AutoHevcFirst,
                false,
                vec![CodecId::Hevc, CodecId::H264],
            ),
            (
                GpuFirst,
                H264First,
                false,
                vec![CodecId::H264, CodecId::Hevc],
            ),
            (
                CpuHardwareFirst,
                AutoHevcFirst,
                false,
                vec![CodecId::Hevc, CodecId::H264],
            ),
            (
                CpuHardwareFirst,
                AutoHevcFirst,
                true,
                vec![CodecId::Hevc, CodecId::H264],
            ),
            (SoftwareOnly, AutoHevcFirst, true, vec![CodecId::H264]),
            (SoftwareOnly, H264First, false, vec![CodecId::H264]),
        ] {
            let codecs = caps.available_codecs(CodecPolicy {
                acceleration_priority,
                codec_preference,
                auto_fallback,
            });
            assert_eq!(codecs, expected);
            assert_eq!(
                selected_mode(preset, &tablet, &codecs).unwrap().codec,
                expected[0]
            );
        }
        // Single-format H.264 client must remain eligible when a mixed GPU has H.264 on its capture adapter.
        let strict_gpu = caps.available_codecs(CodecPolicy {
            acceleration_priority: GpuFirst,
            codec_preference: AutoHevcFirst,
            auto_fallback: false,
        });
        assert_eq!(
            common_codec(&strict_gpu, &[CodecId::H264]).unwrap(),
            CodecId::H264
        );
        assert!(validate_bitrate(crate::MAX_TARGET_BITRATE_KBPS).is_ok());
        assert!(validate_bitrate(crate::MAX_TARGET_BITRATE_KBPS + 1).is_err());

        let software_only = SystemCodecCapabilities {
            adapters: vec![],
            ..caps
        };
        let codecs = software_only.available_codecs(CodecPolicy::default());
        assert_eq!(
            common_codec(&codecs, &[CodecId::H264]).unwrap(),
            CodecId::H264
        );
        assert!(common_codec(&codecs, &[CodecId::Hevc]).is_err());
    }

    #[test]
    fn display_ack_uses_the_opened_encoder_after_fallback() {
        let mode = selected_mode(
            DisplayPreset::from(&HostConfig::default()),
            &tablet_caps(),
            &[CodecId::Hevc, CodecId::H264],
        )
        .unwrap();
        assert_eq!(mode.codec, CodecId::Hevc);
        let encoder = ActiveEncoderInfo {
            name: "Software MFT".into(),
            codec: CodecId::H264,
            tier: crate::CodecTier::CpuSoftware,
            adapter_name: None,
            zero_copy: false,
            rate_control: "CBR".into(),
            tuning_warnings: Vec::new(),
            fallback_notes: vec!["HEVC encoder initialization failed".into()],
        };
        let ControlMessage::DisplayConfigAck(ack) = display_ack(&mode, Ok(&encoder)) else {
            panic!("expected DisplayConfigAck")
        };
        assert!(ack.ok);
        assert_eq!(ack.applied_codec, CodecId::H264);
        assert!(ack.error_msg.is_none());
    }

    #[tokio::test]
    async fn standby_client_pins_host_once_and_streams_through_live_reconfigure() {
        use paddesk_client_core::{ClientStandby, ClientStandbyConfig};
        use paddesk_transport::discovery::{ClientAdvertisement, DiscoveredClient};
        use std::sync::atomic::AtomicUsize;

        let scratch = tempfile::tempdir().unwrap();
        let host_dir = scratch.path().join("host");
        let client_dir = scratch.path().join("client");
        let (pairing, mut codes) = mpsc::channel(4);
        let (host, _) = start(HostConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            enable_usb: false,
            backend: Backend::Mirror,
            source: Source::Synthetic,
            codec_policy: CodecPolicy {
                acceleration_priority: crate::AccelerationPriority::SoftwareOnly,
                codec_preference: crate::CodecPreference::H264First,
                ..CodecPolicy::default()
            },
            dry_run_input: true,
            state_dir: Some(host_dir.clone()),
            pairing_requests: Some(pairing),
            ..HostConfig::default()
        })
        .await
        .unwrap();
        assert!(host.snapshot().available_encoders.contains(&CodecId::H264));
        let config = ClientStandbyConfig {
            state_dir: client_dir.clone(),
            device_name: "Test tablet".into(),
            platform: Platform::Android,
            capabilities: tablet_caps(),
            listen_port: 0,
        };
        let initial = DisplayPreset {
            width: 640,
            height: 400,
            hz: 60,
            codec: CodecId::Hevc,
            target_bitrate_kbps: 12_000,
        };
        let updated = DisplayPreset {
            width: 800,
            height: 480,
            hz: 75,
            codec: CodecId::Hevc,
            target_bitrate_kbps: 18_000,
        };
        let prompts = Arc::new(AtomicUsize::new(0));
        let (approve, mut approvals) = mpsc::channel(4);

        time::timeout(Duration::from_secs(45), async {
            let mut previous: Option<paddesk_client_core::Client> = None;
            for attempt in 0..2 {
                let standby = ClientStandby::bind(config.clone()).unwrap();
                let port = standby.local_addr().unwrap().port();
                let identity = Identity::load_or_create(client_dir.join("identity.toml")).unwrap();
                let id = identity.discovery_id();
                let key = hex::encode(id);
                let announced = DiscoveredClient {
                    advertisement: ClientAdvertisement {
                        id,
                        name: config.device_name.clone(),
                        port,
                        max_width: 2880,
                        max_height: 1800,
                        max_refresh_hz: 120,
                        codecs: vec!["hevc".into(), "h264".into()],
                    },
                    // Production discovery filters loopback. Inject only the
                    // discovery result and use real TLS, streaming and control.
                    addresses: vec![([127, 0, 0, 1], port).into()],
                };
                {
                    let mut catalog = host.state.devices.lock().unwrap();
                    catalog.register_test_client(announced);
                    catalog.publish(&host.state);
                }
                let approve = approve.clone();
                let prompts = prompts.clone();
                let accept = standby.accept(move |name, code| {
                    prompts.fetch_add(1, Ordering::Relaxed);
                    let approve = approve.clone();
                    async move {
                        approve.send((name, code)).await.unwrap();
                        Ok(true)
                    }
                });
                let (client, connected) =
                    tokio::join!(accept, host.connect_device(key.clone(), initial));
                connected.unwrap();
                let client = client.unwrap();
                assert_eq!(client.display.applied_w, initial.width);
                assert_eq!(client.display.applied_codec, CodecId::H264);
                let snapshot = host.snapshot();
                let connected = snapshot.connected_client.as_ref().unwrap();
                let encoder = connected.encoder.as_ref().unwrap();
                assert_eq!(connected.codec, client.display.applied_codec);
                assert_eq!(encoder.codec, connected.codec);
                assert_eq!(encoder.tier, crate::CodecTier::CpuSoftware);
                assert!(snapshot.discovered_devices.iter().any(|device| {
                    device.device_id == key && device.trusted && device.connected
                }));
                assert!(TrustStore::new(client_dir.join("trusted_devices.toml"))
                    .lookup(snapshot.host_id)
                    .unwrap()
                    .is_some());
                if attempt == 0 {
                    let (host_name, entered) = approvals.try_recv().unwrap();
                    let shown = codes.try_recv().unwrap();
                    assert!(shown.outbound);
                    assert_eq!(host_name, snapshot.host_name);
                    assert_eq!(entered, shown.pin);
                    assert!(
                        entered.len() == 6 && entered.bytes().all(|byte| byte.is_ascii_digit())
                    );

                    let original = client.next_frame().await.unwrap();
                    assert_eq!(original.display.generation, 0);
                    assert!(original.frame.vflags.contains(VideoFlags::IS_KEYFRAME));
                    host.set_display_placement(DisplayPlacementPreference::Left)
                        .await
                        .unwrap();
                    assert_eq!(
                        host.snapshot().display_placement,
                        DisplayPlacementPreference::Left
                    );
                    assert!(host.snapshot().connected_client.is_some());
                    assert_eq!(client.display_config().generation, 0);
                    host.apply_live_settings(updated).await.unwrap();
                    let display = client.display_config();
                    assert_eq!(display.generation, 1);
                    assert_eq!(display.config.applied_codec, CodecId::H264);
                    assert_eq!(
                        host.snapshot()
                            .connected_client
                            .unwrap()
                            .encoder
                            .unwrap()
                            .codec,
                        display.config.applied_codec
                    );
                    assert_eq!(
                        (
                            display.config.applied_w,
                            display.config.applied_h,
                            display.config.applied_hz
                        ),
                        (updated.width, updated.height, updated.hz)
                    );
                    let first = client.next_frame().await.unwrap();
                    assert_eq!(first.display.generation, 1);
                    assert!(first.frame.vflags.contains(VideoFlags::IS_KEYFRAME));
                    let persisted =
                        devices::load_presets(&host_dir.join("device_presets.toml")).unwrap();
                    assert_eq!(persisted[&key], updated);
                    assert_eq!(
                        host.snapshot().connected_client.unwrap().width,
                        updated.width
                    );
                } else {
                    assert!(codes.try_recv().is_err());
                    assert!(approvals.try_recv().is_err());
                }
                if let Some(old) = previous.take() {
                    while old.next_frame().await.is_some() {}
                    client.disconnect(true).await.unwrap();
                } else {
                    previous = Some(client);
                }
            }
            assert_eq!(prompts.load(Ordering::Relaxed), 1);
            host.shutdown().await.unwrap();
        })
        .await
        .unwrap();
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
            placement: PlacementState::load(
                scratch.path().join("app_settings.toml"),
                config.display_placement,
            ),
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
            _endpoint: None,
        };
        let engine = test_engine(config, scratch.path().into(), id);
        let mut input = None;
        let (_placement, mut placements) = mpsc::channel(1);
        let negotiated = Negotiated {
            peer: Peer {
                id,
                usb_serial: None,
            },
            name: "silent peer".into(),
            offer: mode,
            caps: tablet_caps(),
            live: false,
        };
        let (outcome, start) = time::timeout(Duration::from_secs(12), async {
            tokio::join!(
                engine.stream(
                    &mut display,
                    &mut input,
                    &incoming,
                    negotiated,
                    None,
                    &mut placements
                ),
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
            display_placement: config.display_placement,
            host_id: id,
            host_name: "test host".into(),
            local_ipv4_addresses: Vec::new(),
            listen_port: None,
            vdd_probe_info: None,
            vdd_probe_error: None,
            connected_client: None,
            usb_devices: Vec::new(),
            codec_policy: config.codec_policy,
            codec_capabilities: SystemCodecCapabilities {
                software_codecs: vec![CodecId::H264],
                ..SystemCodecCapabilities::default()
            },
            available_encoders: vec![CodecId::H264],
            discovered_devices: Vec::new(),
            device_presets: Default::default(),
            pairing_request: None,
            trusted_devices: Vec::new(),
            display_preset: DisplayPreset::from(&config),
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
                devices: Mutex::default(),
                preset_path: path.join("device_presets.toml"),
                live: Mutex::new(None),
            }),
            identity: Arc::new(Identity::load_or_create(path.join("test-engine.toml")).unwrap()),
            available_encoders: vec![CodecId::H264],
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
