use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufWriter, Write},
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use clap::{Parser, ValueEnum};
use paddesk_client_core::{discover, Client, ClientCapabilities, ClientConfig, Input, VideoFrame};
use paddesk_codec::{AccelerationPriority, CodecPolicy, CodecPreference};
use paddesk_protocol::{
    CodecId, DisplayConfigAck, DisplayConfigReq, KeyEvent, MouseEvent, Platform, QualityPreset,
    TouchFrame, TouchPoint, VideoFlags,
};
use paddesk_transport::quic::QuicAddress;
use winit::{
    application::ApplicationHandler,
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::{scancode::PhysicalKeyExtScancode, windows::WindowAttributesExtWindows},
    window::{Window, WindowId},
};

use crate::{
    decoder::{
        probe_decoder_codecs, recoverable_input_damage, DecodedFrame, HardwareOutputIncompatible,
        WmfHardwareDecoder,
    },
    renderer::Renderer,
};

#[derive(Clone, Copy, ValueEnum)]
enum Codec {
    Hevc,
    H264,
}

#[derive(Clone, Copy, ValueEnum)]
enum Accel {
    GpuFirst,
    #[value(name = "cpu-hw-first")]
    CpuHardwareFirst,
    SoftwareOnly,
}

impl From<Accel> for AccelerationPriority {
    fn from(value: Accel) -> Self {
        match value {
            Accel::GpuFirst => Self::GpuFirst,
            Accel::CpuHardwareFirst => Self::CpuHardwareFirst,
            Accel::SoftwareOnly => Self::SoftwareOnly,
        }
    }
}

#[derive(Parser)]
struct Args {
    #[arg(long)]
    connect: Option<SocketAddr>,
    #[arg(long)]
    pin: Option<String>,
    #[arg(long)]
    state_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 1920)]
    width: u16,
    #[arg(long, default_value_t = 1200)]
    height: u16,
    #[arg(long, default_value_t = 60)]
    hz: u16,
    /// Restrict the session to this codec. By default the viewer prefers H.264.
    #[arg(long, value_enum)]
    codec: Option<Codec>,
    #[arg(long, value_enum, default_value = "gpu-first")]
    accel: Accel,
    #[arg(long)]
    no_auto_fallback: bool,
    #[arg(long)]
    benchmark: bool,
    #[arg(long, requires = "benchmark")]
    windowed: bool,
    #[arg(long, default_value_t = 60)]
    frames: usize,
    #[arg(long, requires = "benchmark")]
    csv_out: Option<PathBuf>,
    #[arg(long)]
    hud: bool,
    /// Allow local certificate pinning when the loopback host also opts in.
    #[arg(long)]
    trust_loopback: bool,
}

pub fn run() -> Result<()> {
    let args = Args::parse();
    ensure!(args.frames != 0, "frame count must be positive");
    let requested_codec = args.codec.map(|codec| match codec {
        Codec::Hevc => CodecId::Hevc,
        Codec::H264 => CodecId::H264,
    });
    let policy = CodecPolicy {
        acceleration_priority: args.accel.into(),
        auto_fallback: !args.no_auto_fallback,
        codec_preference: if requested_codec == Some(CodecId::Hevc) {
            CodecPreference::AutoHevcFirst
        } else {
            CodecPreference::H264First
        },
    };
    let supported_codecs =
        probe_decoder_codecs(policy, (args.width, args.height), args.hz, requested_codec)?;
    ensure!(
        !supported_codecs.is_empty(),
        "no local decoder for {requested_codec:?} at {}x{}@{} under {policy:?}",
        args.width,
        args.height,
        args.hz
    );
    let capabilities = ClientCapabilities {
        max_width: args.width,
        max_height: args.height,
        max_refresh_hz: args.hz,
        supported_codecs,
    };
    let supported_codecs = capabilities.supported_codecs.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let client = match runtime.block_on(connect(&args, capabilities)) {
        Ok(client) => client,
        Err(error) => {
            // An OS stdin read cannot be cancelled when pairing expires.
            runtime.shutdown_background();
            return Err(error);
        }
    };
    let display = client.display.clone();
    check_advertised_codec(&display, &supported_codecs)?;
    let decoder = WmfHardwareDecoder::new(&display, policy)?;
    let mut session = Session {
        meter: args
            .benchmark
            .then(|| Meter::new(args.frames, args.csv_out))
            .transpose()?,
        client,
        decoder,
        policy,
        supported_codecs,
        decoder_revision: 0,
        display,
        display_generation: 0,
        queued: None,
        last_accepted: None,
        last_presented: None,
        waiting_for_idr: true,
        last_pli: None,
        queued_at: Instant::now(),
    };
    if session.meter.is_some() && session.client.dry_run_input {
        exercise_input(&session.client)?;
    }
    if args.benchmark && !args.windowed {
        runtime.block_on(async {
            let mut tick = tokio::time::interval(Duration::from_millis(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Some(frame) = session.step()? {
                    session.record(&frame, None)?;
                }
                if session.complete()? {
                    break;
                }
            }
            Ok::<(), anyhow::Error>(())
        })?;
        runtime.block_on(
            session
                .client
                .disconnect(paddesk_protocol::ReclaimPolicy::GracePeriod),
        )?;
    } else {
        let mut viewer = Viewer {
            session,
            window: None,
            renderer: None,
            current: None,
            error: None,
            input: PointerInput::default(),
            hud: args.hud,
            redraw: true,
            hud_text: Vec::new(),
        };
        EventLoop::new()?.run_app(&mut viewer)?;
        let disconnect = runtime.block_on(
            viewer
                .session
                .client
                .disconnect(paddesk_protocol::ReclaimPolicy::GracePeriod),
        );
        if let Some(error) = viewer.error {
            return Err(error);
        }
        disconnect?;
    }
    Ok(())
}

async fn connect(args: &Args, capabilities: ClientCapabilities) -> Result<Client> {
    let address = if let Some(addr) = args.connect {
        QuicAddress {
            addr,
            expected_id: None,
        }
    } else {
        tokio::time::timeout(Duration::from_secs(5), discover())
            .await
            .context("no PadDesk host discovered")??
    };
    let path = args.state_dir.clone().unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
            .join("PadDesk/client")
    });
    let config = ClientConfig {
        address,
        platform: Platform::Windows,
        device_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PadDesk Desktop".into()),
        mode: DisplayConfigReq {
            width: args.width,
            height: args.height,
            refresh_hz: args.hz,
            orientation: 0,
            codec: capabilities.supported_codecs[0],
            quality_preset: QualityPreset::SharpOffice,
            target_bitrate_kbps: 12_000,
        },
        pin: args.pin.clone(),
        trust_loopback: args.trust_loopback || args.benchmark,
    };
    tokio::time::timeout(
        Duration::from_secs(60),
        Client::connect_with_capabilities_and_pin_provider(
            &path,
            config,
            Some(capabilities),
            |_| async {
                tokio::task::spawn_blocking(|| {
                    eprint!("Enter the PIN displayed by the host: ");
                    let mut pin = String::new();
                    io::stdin().read_line(&mut pin)?;
                    Ok(pin)
                })
                .await?
            },
        ),
    )
    .await
    .context("timed out connecting to host")?
}

fn exercise_input(client: &Client) -> Result<()> {
    client.try_send_input(Input::Mouse(MouseEvent {
        seq: 1,
        mode: MouseEvent::REL,
        buttons: 0,
        x: 5,
        y: -5,
        wheel_v: 0,
        wheel_h: 0,
        client_ts_us: 0,
    }))?;
    for (seq, flags) in [(2, KeyEvent::DOWN), (3, 0)] {
        client.try_send_input(Input::Key(KeyEvent {
            seq,
            scancode: 0x1e,
            flags,
            reserved: 0,
            modifiers: 0,
        }))?;
    }
    for (seq, action) in [(4, TouchPoint::DOWN), (5, TouchPoint::UP)] {
        client.try_send_input(Input::Touch(TouchFrame::new(
            seq,
            0,
            &[TouchPoint {
                action,
                x_norm: 32768,
                y_norm: 32768,
                ..Default::default()
            }],
        )?))?;
    }
    Ok(())
}

struct Session {
    client: Client,
    decoder: WmfHardwareDecoder,
    policy: CodecPolicy,
    supported_codecs: Vec<CodecId>,
    display: DisplayConfigAck,
    display_generation: u64,
    decoder_revision: u64,
    meter: Option<Meter>,
    queued: Option<VideoFrame>,
    queued_at: Instant,
    last_accepted: Option<u32>,
    last_presented: Option<u32>,
    waiting_for_idr: bool,
    last_pli: Option<Instant>,
}

fn check_advertised_codec(display: &DisplayConfigAck, supported_codecs: &[CodecId]) -> Result<()> {
    ensure!(
        supported_codecs.contains(&display.applied_codec),
        "host selected {:?}, outside the viewer's advertised codecs {supported_codecs:?}",
        display.applied_codec
    );
    Ok(())
}

impl Session {
    fn recover(&mut self) -> Result<()> {
        self.decoder.reset()?;
        self.last_accepted = None;
        self.waiting_for_idr = true;
        self.request_idr()
    }

    fn handle_decoder_error(&mut self, error: anyhow::Error) -> Result<()> {
        if error.downcast_ref::<HardwareOutputIncompatible>().is_some() {
            self.decoder.fallback(&self.display, error)?;
            self.decoder_revision += 1;
            self.queued = None;
            self.last_accepted = None;
            self.waiting_for_idr = true;
            self.last_pli = None;
            return self.request_idr();
        }
        if recoverable_input_damage(&error) {
            eprintln!("decoder stream damage: {error:#}");
            self.queued = None;
            return self.recover();
        }
        Err(error)
    }

    fn request_idr(&mut self) -> Result<()> {
        let now = Instant::now();
        if self
            .last_pli
            .is_none_or(|previous| now - previous >= Duration::from_millis(200))
        {
            self.client
                .try_send_input(Input::RequestIdr(self.last_presented.unwrap_or(u32::MAX)))?;
            self.last_pli = Some(now);
        }
        Ok(())
    }

    fn step(&mut self) -> Result<Option<DecodedFrame>> {
        let display = self.client.display_config();
        if display.generation != self.display_generation {
            check_advertised_codec(&display.config, &self.supported_codecs)?;
            self.decoder = WmfHardwareDecoder::new(&display.config, self.policy)?;
            self.decoder_revision += 1;
            self.display = display.config;
            self.display_generation = display.generation;
            self.queued = None;
            self.last_accepted = None;
            self.last_presented = None;
            self.waiting_for_idr = true;
        }
        let result = self.decoder.poll();
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                self.handle_decoder_error(error.context("decode output"))?;
                None
            }
        };
        if self.decoder.stalled()
            || (self.queued.is_some() && self.queued_at.elapsed() > Duration::from_secs(1))
        {
            self.queued = None;
            self.recover()?;
        }
        if self.queued.is_none() {
            let (latest, closed) = self.client.try_next_frame();
            ensure!(
                !closed || latest.is_some() || output.is_some(),
                "host disconnected"
            );
            if let Some(frame) =
                latest.filter(|frame| frame.display.generation == self.display_generation)
            {
                if self
                    .last_accepted
                    .is_some_and(|previous| frame.frame.frame_id != previous.wrapping_add(1))
                {
                    self.recover()?;
                }
                let idr = frame.frame.vflags.contains(VideoFlags::IS_KEYFRAME);
                if !self.waiting_for_idr || idr {
                    self.queued_at = Instant::now();
                    self.queued = Some(frame);
                }
            }
        }
        if let Some(id) = self.queued.as_ref().map(|frame| frame.frame.frame_id) {
            if let Err(error) = self.decoder.submit(&mut self.queued, self.waiting_for_idr) {
                self.handle_decoder_error(error.context("decode input"))?;
            } else if self.queued.is_none() {
                self.last_accepted = Some(id);
                self.waiting_for_idr = false;
            }
        }
        if self.waiting_for_idr && self.queued.is_none() {
            self.request_idr()?;
        }
        Ok(output)
    }

    fn record(&mut self, frame: &DecodedFrame, present: Option<Duration>) -> Result<()> {
        self.last_presented = Some(frame.input.frame.frame_id);
        self.client.report_render(frame.decode_elapsed, present);
        if let Some(meter) = &mut self.meter {
            if meter.decoded.len() < meter.target {
                meter.record(frame, present)?;
            }
        }
        Ok(())
    }

    fn complete(&mut self) -> Result<bool> {
        let Some(meter) = &mut self.meter else {
            return Ok(false);
        };
        let hud = *self.client.hud.borrow();
        let cursor = self.client.cursor.borrow();
        if let Some(position) = cursor.movement {
            if meter.cursor_seq != Some(position.seq) {
                meter.cursor_seq = Some(position.seq);
                meter.cursor_moves += 1;
            }
        }
        meter.cursor_shape |= cursor.shape.is_some();
        if self.client.hud.has_changed().unwrap_or(false) {
            let _ = self.client.hud.borrow_and_update();
            if hud.clock_offset_us.is_some() {
                meter.rtts.push(hud.rtt_ms);
            }
        }
        if meter.decoded.len() == meter.target && !meter.rtts.is_empty() {
            meter.finish(hud)?;
            return Ok(true);
        }
        ensure!(
            meter.start.elapsed() < Duration::from_secs(30),
            "benchmark timed out after decoding {}/{} frames",
            meter.decoded.len(),
            meter.target
        );
        Ok(false)
    }
}

struct Meter {
    start: Instant,
    target: usize,
    decoded: Vec<f64>,
    transport: Vec<f64>,
    rtts: Vec<f64>,
    cursor_moves: usize,
    cursor_seq: Option<u16>,
    cursor_shape: bool,
    bytes: usize,
    csv: Option<BufWriter<File>>,
}

impl Meter {
    fn new(target: usize, path: Option<PathBuf>) -> Result<Self> {
        let mut csv = path.map(File::create).transpose()?.map(BufWriter::new);
        if let Some(csv) = &mut csv {
            writeln!(
                csv,
                "frame_id,capture_ts_us,recv_ts_us,decode_ms,present_ms,bytes,is_keyframe"
            )?;
        }
        Ok(Self {
            start: Instant::now(),
            target,
            decoded: Vec::new(),
            transport: Vec::new(),
            rtts: Vec::new(),
            cursor_moves: 0,
            cursor_seq: None,
            cursor_shape: false,
            bytes: 0,
            csv,
        })
    }

    fn record(&mut self, decoded: &DecodedFrame, present: Option<Duration>) -> Result<()> {
        let frame = &decoded.input.frame;
        let decode_ms = decoded.decode_elapsed.as_secs_f64() * 1000.;
        let bytes = frame.annex_b.len();
        self.bytes += bytes;
        self.decoded.push(decode_ms);
        if let Some(delay) = decoded.input.capture_to_recv_us {
            self.transport.push(delay as f64 / 1000.);
        }
        if let Some(csv) = &mut self.csv {
            let present_ms = present.map_or_else(String::new, |duration| {
                format!("{:.3}", duration.as_secs_f64() * 1000.)
            });
            writeln!(
                csv,
                "{},{},{},{decode_ms:.3},{present_ms},{bytes},{}",
                frame.frame_id,
                frame.capture_ts_us,
                decoded.input.recv_ts_us,
                u8::from(frame.vflags.contains(VideoFlags::IS_KEYFRAME))
            )?;
        }
        Ok(())
    }

    fn finish(&mut self, hud: paddesk_client_core::HudStats) -> Result<()> {
        if let Some(csv) = &mut self.csv {
            csv.flush()?;
        }
        println!("decoded frames={} bytes={} cursor_moves={} cursor_shape={} loss={:.2}% fec_recovered={}",
            self.decoded.len(), self.bytes, self.cursor_moves, self.cursor_shape, hud.loss_percent, hud.fec_recovered);
        print_percentiles("decode_ms", &mut self.decoded);
        print_percentiles("capture_to_recv_ms", &mut self.transport);
        print_percentiles("rtt_ms", &mut self.rtts);
        Ok(())
    }
}

fn print_percentiles(label: &str, samples: &mut [f64]) {
    if samples.is_empty() {
        println!("{label} unavailable");
        return;
    }
    samples.sort_by(f64::total_cmp);
    let pick = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
    println!(
        "{label} samples={} P50={:.3} P95={:.3} Max={:.3}",
        samples.len(),
        pick(50),
        pick(95),
        pick(100)
    );
}

struct Viewer {
    session: Session,
    window: Option<Window>,
    renderer: Option<Renderer>,
    current: Option<DecodedFrame>,
    error: Option<anyhow::Error>,
    input: PointerInput,
    hud: bool,
    redraw: bool,
    hud_text: Vec<u16>,
}

impl Viewer {
    fn tick(&mut self) -> Result<bool> {
        let Some(window) = &self.window else {
            return Ok(false);
        };
        let previous_revision = self.session.decoder_revision;
        let output = self.session.step()?;
        if self.session.decoder_revision != previous_revision {
            self.current.take();
            if let Some(renderer) = self.renderer.take() {
                renderer.release_swap_chain()?;
            }
            self.renderer = Some(Renderer::new(
                window,
                self.session.decoder.graphics(),
                &self.session.display,
                self.hud,
            )?);
        }
        let new_frame = output.is_some();
        if new_frame {
            self.current = output;
        }
        let cursor_changed = self.session.client.cursor.has_changed().unwrap_or(false);
        let hud_changed = if self.hud && self.session.client.hud.has_changed().unwrap_or(false) {
            let stats = *self.session.client.hud.borrow();
            self.hud_text = format!(
                "{:?}   {:.0} FPS   {:.1} ms RTT   {:.1} ms decode   {:.1}% loss   {} kbps",
                stats.codec,
                stats.rx_fps,
                stats.rtt_ms,
                stats.decode_ms,
                stats.loss_percent,
                stats.bitrate_kbps
            )
            .encode_utf16()
            .collect();
            true
        } else {
            false
        };
        let draw = new_frame || cursor_changed || hud_changed || std::mem::take(&mut self.redraw);
        let present = if let Some(frame) = self.current.as_ref().filter(|_| draw) {
            let cursor = self.session.client.cursor.borrow_and_update().clone();
            self.renderer
                .as_mut()
                .unwrap()
                .draw(window, frame, &cursor, &self.hud_text)?
        } else {
            None
        };
        if new_frame {
            self.session
                .record(self.current.as_ref().unwrap(), present)?;
        }
        if self.session.meter.is_none() && hud_changed {
            let _ = self.session.client.hud.borrow_and_update();
        }
        self.session.complete()
    }

    fn on_window(&mut self, event: WindowEvent) -> Result<bool> {
        let window = self.window.as_ref().context("no viewer window")?;
        let client = &self.session.client;
        match event {
            WindowEvent::CloseRequested => {
                ensure!(
                    self.session.meter.is_none(),
                    "window closed before benchmark completed"
                );
                return Ok(true);
            }
            WindowEvent::RedrawRequested => return self.tick(),
            WindowEvent::Resized(_) => self.redraw = true,
            WindowEvent::CursorEntered { .. } => window.set_cursor_visible(false),
            WindowEvent::CursorLeft { .. } => window.set_cursor_visible(true),
            WindowEvent::CursorMoved { position, .. } => {
                self.input.position = position;
                self.input.mouse(client, window.inner_size(), (0, 0))?;
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let bit = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 4,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 16,
                    MouseButton::Other(_) => 0,
                };
                if state.is_pressed() {
                    self.input.buttons |= bit;
                } else {
                    self.input.buttons &= !bit;
                }
                if bit != 0 {
                    self.input.mouse(client, window.inner_size(), (0, 0))?;
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (h, v) = match delta {
                    MouseScrollDelta::LineDelta(h, v) => (h * 120., v * 120.),
                    MouseScrollDelta::PixelDelta(delta) => {
                        (delta.x as f32 * 3., delta.y as f32 * 3.)
                    }
                };
                self.input
                    .mouse(client, window.inner_size(), (h as i16, v as i16))?;
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                if let Some(scan) = event.physical_key.to_scancode() {
                    self.input.key(client, scan, event.state)?;
                }
            }
            WindowEvent::Focused(false) => {
                self.input.release(client, window.inner_size())?;
                window.set_cursor_visible(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

impl ApplicationHandler for Viewer {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let result = (|| {
            let display = &self.session.display;
            let attributes = Window::default_attributes()
                .with_title("PadDesk")
                .with_drag_and_drop(false)
                .with_inner_size(PhysicalSize::new(
                    u32::from(display.applied_w.min(1280)),
                    u32::from(display.applied_h.min(800)),
                ));
            let window = event_loop.create_window(attributes)?;
            self.renderer = Some(Renderer::new(
                &window,
                self.session.decoder.graphics(),
                display,
                self.hud,
            )?);
            self.window = Some(window);
            Ok(())
        })();
        if let Err(error) = result {
            self.error = Some(error);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match self.on_window(event) {
            Ok(true) => event_loop.exit(),
            Ok(false) => {}
            Err(error) => {
                self.error = Some(error);
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(4),
        ));
    }
}

#[derive(Default)]
struct PointerInput {
    seq: u16,
    position: PhysicalPosition<f64>,
    buttons: u8,
    keys: BTreeSet<u32>,
}

impl PointerInput {
    fn mouse(
        &mut self,
        client: &Client,
        size: PhysicalSize<u32>,
        (h, v): (i16, i16),
    ) -> Result<()> {
        let norm = |p: f64, n: u32| {
            (p * 65535. / f64::from(n.saturating_sub(1).max(1)))
                .round()
                .clamp(0., 65535.) as u16 as i16
        };
        self.seq = self.seq.wrapping_add(1);
        client.try_send_input(Input::Mouse(MouseEvent {
            seq: self.seq,
            mode: MouseEvent::ABS,
            buttons: self.buttons,
            x: norm(self.position.x, size.width),
            y: norm(self.position.y, size.height),
            wheel_v: v,
            wheel_h: h,
            client_ts_us: 0,
        }))
    }

    fn key(&mut self, client: &Client, scan: u32, state: ElementState) -> Result<()> {
        if scan > 0xff && scan & 0xff00 != 0xe000 {
            return Ok(());
        }
        self.seq = self.seq.wrapping_add(1);
        let mut flags = if scan & 0xff00 == 0xe000 {
            KeyEvent::EXTENDED
        } else {
            0
        };
        if state.is_pressed() {
            self.keys.insert(scan);
            flags |= KeyEvent::DOWN;
        } else {
            self.keys.remove(&scan);
        }
        client.try_send_input(Input::Key(KeyEvent {
            seq: self.seq,
            scancode: (scan & 0xff) as u16,
            flags,
            reserved: 0,
            modifiers: 0,
        }))
    }

    fn release(&mut self, client: &Client, size: PhysicalSize<u32>) -> Result<()> {
        for scan in std::mem::take(&mut self.keys) {
            self.key(client, scan, ElementState::Released)?;
        }
        if self.buttons != 0 {
            self.buttons = 0;
            self.mouse(client, size, (0, 0))?;
        }
        Ok(())
    }
}
