use std::{
    collections::VecDeque,
    sync::{
        atomic::{
            AtomicBool, AtomicU32,
            Ordering::{Relaxed, SeqCst},
        },
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use paddesk_capture::{
    adapters, CaptureEvent, CapturedTexture, CursorShape, CursorUpdate, DesktopCapture,
    GraphicsDevice,
};
use paddesk_codec::{
    EncodedFrame, EncoderConfig, GpuColorConverter, Nv12Surface, VideoEncoder, WmfHardwareEncoder,
};
use paddesk_display::VirtualDisplayHandle;
use paddesk_protocol::{
    CodecId, ControlMessage, CursorMove, CursorShapeUpdate, DisplayConfigReq, VideoFlags,
};
use paddesk_transport::{abr::AbrSettings, fec::VideoPacketizer, TransportError, TransportSender};
use tokio::sync::{oneshot, watch, Notify};
use windows::{
    core::Interface,
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        System::{
            Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL},
        },
    },
};

use crate::Source;

#[derive(Clone, Copy)]
pub struct Clock(i64);

impl Clock {
    pub fn new() -> Result<Self> {
        let mut frequency = 0;
        // SAFETY: frequency points to a writable i64.
        unsafe { QueryPerformanceFrequency(&mut frequency)? };
        Ok(Self(frequency))
    }

    pub fn micros(self) -> Result<u64> {
        let mut counter = 0;
        // SAFETY: counter points to a writable i64. QPC is shared with DXGI capture timestamps.
        unsafe { QueryPerformanceCounter(&mut counter)? };
        Ok(((i128::from(counter) * 1_000_000) / i128::from(self.0)) as u64)
    }
}

struct Mta;

impl Mta {
    fn new() -> Result<Self> {
        // SAFETY: initialization is paired with Drop on the same dedicated thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Mta {
    fn drop(&mut self) {
        // SAFETY: the worker has dropped its COM resources and owns one initialization.
        unsafe { CoUninitialize() }
    }
}

struct Shared {
    frames: Mutex<VecDeque<(u32, EncodedFrame)>>,
    ready: Notify,
    stopped: AtomicBool,
    paused: AtomicBool,
    generation: AtomicU32,
    force_idr: AtomicBool,
    bitrate: AtomicU32,
    fec: AtomicU32,
}

impl Shared {
    fn push(&self, id: u32, frame: EncodedFrame) {
        let mut frames = self.frames.lock().unwrap();
        if frames.len() == 2 {
            if let Some(index) = frames.iter().position(|(_, old)| !old.idr) {
                frames.remove(index);
            } else if frame.idr {
                frames.pop_front();
            } else {
                return;
            }
        }
        frames.push_back((id, frame));
        self.ready.notify_one();
    }
}

pub struct Video {
    shared: Arc<Shared>,
    cursor: watch::Receiver<Option<CursorUpdate>>,
    done: watch::Receiver<Option<String>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Video {
    pub fn start(
        source: Source,
        handle: VirtualDisplayHandle,
        mode: &DisplayConfigReq,
        clock: Clock,
        bitrate: u32,
    ) -> Result<(Self, oneshot::Receiver<Result<()>>)> {
        let shared = Arc::new(Shared {
            frames: Mutex::new(VecDeque::with_capacity(2)),
            ready: Notify::new(),
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            generation: AtomicU32::new(0),
            force_idr: AtomicBool::new(true),
            bitrate: AtomicU32::new(bitrate),
            fec: AtomicU32::new(0.05f32.to_bits()),
        });
        let config = EncoderConfig {
            size: (mode.width.into(), mode.height.into()),
            fps: mode.refresh_hz.into(),
            bitrate_kbps: bitrate,
        };
        let codec = mode.codec;
        let (ready, initialized) = oneshot::channel();
        let (cursor_send, cursor) = watch::channel(None);
        let (finished, done) = watch::channel(None);
        let worker_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("paddesk-capture-encode".into())
            .spawn(move || {
                let result = (|| {
                    let _mta = Mta::new()?;
                    // SAFETY: the pseudo-handle refers to this live worker thread.
                    unsafe {
                        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL)?;
                    }
                    let mut pipeline = match Pipeline::new(source, handle, config, codec) {
                        Ok(pipeline) => pipeline,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return Ok(());
                        }
                    };
                    let _ = ready.send(Ok(()));
                    let result = pipeline.encode(&worker_shared, &cursor_send, clock);
                    pipeline.report();
                    result
                })();
                let outcome = result.err().map_or_else(
                    || "video worker stopped".into(),
                    |error| format!("{error:#}"),
                );
                if !worker_shared.stopped.load(Relaxed) {
                    eprintln!("capture and encode worker: {outcome}");
                }
                finished.send_replace(Some(outcome));
                worker_shared.ready.notify_one();
            })?;
        Ok((
            Self {
                shared,
                cursor,
                done,
                thread: Some(thread),
            },
            initialized,
        ))
    }

    pub fn force_idr(&self) {
        self.shared.force_idr.store(true, Relaxed);
    }

    pub fn is_alive(&self) -> bool {
        self.done.borrow().is_none()
    }

    pub fn pause(&self) {
        self.shared.paused.store(true, SeqCst);
        self.shared.frames.lock().unwrap().clear();
    }

    pub fn resume(&self) {
        self.shared.generation.fetch_add(1, SeqCst);
        self.shared.fec.store(0.05f32.to_bits(), Relaxed);
        self.shared.paused.store(false, SeqCst);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    pub fn set_network(&self, settings: AbrSettings) {
        self.shared.bitrate.store(settings.bitrate_kbps, Relaxed);
        self.shared
            .fec
            .store(settings.fec_parity_ratio.to_bits(), Relaxed);
    }

    pub async fn send_frames(&self, sender: &TransportSender) -> Result<()> {
        let mut packetizer = VideoPacketizer::default();
        loop {
            let notified = self.shared.ready.notified();
            let frame = self.shared.frames.lock().unwrap().pop_front();
            if let Some((id, frame)) = frame {
                let mut flags = VideoFlags::empty();
                flags.set(VideoFlags::IS_KEYFRAME, frame.idr);
                flags.set(VideoFlags::IS_STATIC_SHARP, frame.static_sharp);
                flags.set(VideoFlags::CODEC_HEVC, frame.codec == CodecId::Hevc);
                let max = sender
                    .max_video_datagram_bytes()
                    .context("peer has no QUIC datagram capacity")?;
                let fec = f32::from_bits(self.shared.fec.load(Relaxed));
                let packets = packetizer.packetize_with_limit(
                    id,
                    frame.capture_ts_us as u32,
                    flags,
                    &frame.annex_b,
                    fec,
                    max,
                )?;
                match sender.send_video_frame(packets) {
                    Ok(_) | Err(TransportError::VideoDropped) => {}
                    Err(error) => return Err(error.into()),
                }
            } else {
                if let Some(error) = &*self.done.borrow() {
                    anyhow::bail!("{error}");
                }
                notified.await;
            }
        }
    }

    pub async fn send_cursor(&self, sender: &TransportSender) -> Result<()> {
        tokio::select! {
            result = self.send_shapes(sender) => result,
            result = self.send_moves(sender) => result,
        }
    }

    async fn send_shapes(&self, sender: &TransportSender) -> Result<()> {
        let mut rx = self.cursor.clone();
        rx.mark_changed();
        let mut last_shape = None;
        loop {
            rx.changed().await?;
            let shape = rx
                .borrow_and_update()
                .as_ref()
                .and_then(|event| event.shape.clone());
            if let Some(shape) = shape.filter(|shape| Some(shape.id) != last_shape) {
                let pixels = lz4_flex::block::compress(&shape.rgba);
                sender
                    .send_cursor(
                        &ControlMessage::CursorShapeUpdate(CursorShapeUpdate {
                            shape_id: shape.id,
                            width: shape.width.try_into()?,
                            height: shape.height.try_into()?,
                            hotspot_x: shape.hotspot.0.try_into()?,
                            hotspot_y: shape.hotspot.1.try_into()?,
                            pixel_fmt: CursorShapeUpdate::RGBA32_LZ4,
                            pixel_bytes: &pixels,
                        }),
                        0,
                    )
                    .await?;
                last_shape = Some(shape.id);
            }
        }
    }

    async fn send_moves(&self, sender: &TransportSender) -> Result<()> {
        let mut rx = self.cursor.clone();
        rx.mark_changed();
        let mut seq = 0u16;
        // Repeat the latest location to recover a lost final datagram on a static screen.
        let mut retry = tokio::time::interval(Duration::from_millis(200));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                change = rx.changed() => change?,
                _ = retry.tick() => {}
            }
            if let Some(update) = &*rx.borrow_and_update() {
                sender.send_cursor_move(CursorMove {
                    seq,
                    shape_id_low32: update.shape_id.unwrap_or_default() as u32,
                    x_norm: update.x_norm,
                    y_norm: update.y_norm,
                    visible: u8::from(update.visible),
                    flags: 0,
                })?;
                seq = seq.wrapping_add(1);
            }
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Capture {
    Desktop(Box<DesktopCapture>),
    Synthetic(Pattern),
}

struct Pipeline {
    capture: Capture,
    converter: GpuColorConverter,
    encoder: WmfHardwareEncoder,
    bitrate: u32,
    period: Duration,
    latencies: VecDeque<f64>,
    count: u32,
    samples: u32,
    last_cursor: Option<Arc<CursorShape>>,
}

impl Pipeline {
    fn new(
        source: Source,
        handle: VirtualDisplayHandle,
        config: EncoderConfig,
        codec: CodecId,
    ) -> Result<Self> {
        let (graphics, input, capture) = match source {
            Source::Desktop => {
                let deadline = Instant::now() + Duration::from_secs(2);
                let capture = loop {
                    match DesktopCapture::for_display_name(&handle.gdi_device_name) {
                        Ok(capture) => break capture,
                        Err(error) if Instant::now() >= deadline => {
                            return Err(error).with_context(|| {
                                format!("DXGI capture of {}", handle.gdi_device_name)
                            });
                        }
                        Err(_) => thread::sleep(Duration::from_millis(50)),
                    }
                };
                let desc = capture.description().ModeDesc;
                (
                    capture.graphics().clone(),
                    (desc.Width, desc.Height),
                    Capture::Desktop(Box::new(capture)),
                )
            }
            Source::Synthetic => {
                let mut adapters = adapters()?
                    .into_iter()
                    .map(|adapter| {
                        // SAFETY: descriptor is copied from a live DXGI adapter.
                        let desc = unsafe { adapter.GetDesc1()? };
                        Ok((desc.VendorId != 0x8086, adapter))
                    })
                    .collect::<Result<Vec<_>>>()?;
                adapters.sort_by_key(|(other_vendor, _)| *other_vendor);
                let mut last_error = None;
                for (_, adapter) in adapters {
                    let candidate = (|| {
                        let graphics = GraphicsDevice::on_adapter(&adapter)?;
                        let pattern = Pattern::new(&graphics, config.size)?;
                        let encoder = WmfHardwareEncoder::new(graphics.clone(), codec, config)?;
                        Self::with_encoder(
                            Capture::Synthetic(pattern),
                            graphics,
                            config.size,
                            config,
                            encoder,
                        )
                    })();
                    match candidate {
                        Ok(pipeline) => return Ok(pipeline),
                        Err(error) => last_error = Some(error),
                    }
                }
                return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no DXGI adapter")));
            }
        };
        let encoder = WmfHardwareEncoder::new(graphics.clone(), codec, config)?;
        Self::with_encoder(capture, graphics, input, config, encoder)
    }

    fn with_encoder(
        capture: Capture,
        graphics: GraphicsDevice,
        input: (u32, u32),
        config: EncoderConfig,
        encoder: WmfHardwareEncoder,
    ) -> Result<Self> {
        println!("hardware encoder {}", encoder.name());
        let converter = GpuColorConverter::new(graphics, input, config.size, config.fps)?;
        Ok(Self {
            capture,
            converter,
            encoder,
            bitrate: config.bitrate_kbps,
            period: Duration::from_secs_f64(1. / f64::from(config.fps)),
            latencies: VecDeque::with_capacity(256),
            count: 0,
            samples: 0,
            last_cursor: None,
        })
    }

    fn encode(
        &mut self,
        shared: &Shared,
        cursor: &watch::Sender<Option<CursorUpdate>>,
        clock: Clock,
    ) -> Result<()> {
        let mut next_frame = Instant::now();
        let mut latest = None::<(CapturedTexture, u64, bool)>;
        let mut last_texture = None::<CapturedTexture>;
        let mut pending = None::<(Nv12Surface, u64)>;
        let mut synthetic_index = 0i32;
        let mut generation = 0;
        let mut require_idr = true;
        let arrow = synthetic_cursor();
        while !shared.stopped.load(Relaxed) {
            if shared.paused.load(SeqCst) {
                self.report();
                thread::park_timeout(Duration::from_millis(20));
                continue;
            }
            let current_generation = shared.generation.load(SeqCst);
            if generation != current_generation {
                generation = current_generation;
                shared.frames.lock().unwrap().clear();
                pending = None;
                require_idr = true;
                shared.force_idr.store(true, Relaxed);
            }
            while let Some(frame) = self
                .encoder
                .poll_output()
                .context("polling encoder output")?
            {
                if shared.paused.load(SeqCst) || shared.generation.load(SeqCst) != generation {
                    break;
                }
                if require_idr && !frame.idr {
                    continue;
                }
                require_idr = false;
                if self.latencies.len() == 256 {
                    self.latencies.pop_front();
                }
                self.latencies
                    .push_back(frame.encode_latency.as_secs_f64() * 1000.);
                self.samples += 1;
                shared.push(self.count, frame);
                self.count = self.count.wrapping_add(1);
            }
            let now = Instant::now();
            let force_idr = shared.force_idr.swap(false, Relaxed);
            if force_idr {
                self.encoder.force_keyframe();
            }
            let mut update = None;
            match &mut self.capture {
                Capture::Desktop(capture) => match capture
                    .acquire_next_frame(0)
                    .context("acquiring the desktop frame")?
                {
                    CaptureEvent::Frame {
                        texture,
                        capture_ts_us,
                        cursor,
                        ..
                    } => {
                        last_texture = Some(texture.clone());
                        latest = Some((texture, capture_ts_us, false));
                        update = cursor;
                    }
                    CaptureEvent::StaticSharpTrigger {
                        texture,
                        capture_ts_us,
                    } => {
                        latest = Some((texture, capture_ts_us, true));
                    }
                    CaptureEvent::CursorOnly(cursor) => update = Some(cursor),
                    CaptureEvent::FrameDropped { cursor } => update = cursor,
                    CaptureEvent::AccessLost => {
                        last_texture = None;
                        latest = None;
                        capture
                            .recreate()
                            .context("recreating desktop duplication")?;
                        self.encoder.force_keyframe();
                    }
                    CaptureEvent::Idle => {}
                },
                Capture::Synthetic(pattern) if now >= next_frame && pending.is_none() => {
                    pattern.render(synthetic_index);
                    pending = self
                        .converter
                        .convert(&pattern.texture)?
                        .map(|surface| Ok::<_, anyhow::Error>((surface, clock.micros()?)))
                        .transpose()?;
                    let seq = synthetic_index as u16;
                    update = Some(CursorUpdate {
                        x_norm: seq.wrapping_mul(401),
                        y_norm: seq.wrapping_mul(557),
                        visible: true,
                        shape_id: Some(arrow.id),
                        shape: Some(arrow.clone()),
                    });
                    synthetic_index = synthetic_index.wrapping_add(1);
                    next_frame = (next_frame + self.period).max(now);
                }
                Capture::Synthetic(_) => {}
            }
            if let Some(mut update) = update {
                if let Some(shape) = &update.shape {
                    self.last_cursor = Some(shape.clone());
                } else {
                    update.shape = self
                        .last_cursor
                        .as_ref()
                        .filter(|shape| Some(shape.id) == update.shape_id)
                        .cloned();
                }
                cursor.send_replace(Some(update));
            }
            if force_idr && latest.is_none() {
                if let Some(texture) = &last_texture {
                    latest = Some((texture.clone(), clock.micros()?, false));
                }
            }
            if now >= next_frame && pending.is_none() {
                if let Some((texture, timestamp, sharp)) = latest.take() {
                    if let Some(surface) = self
                        .converter
                        .convert(texture.texture())
                        .context("converting the acquired desktop surface to NV12")?
                    {
                        if sharp {
                            self.encoder.trigger_static_sharp();
                        }
                        pending = Some((surface, timestamp));
                        next_frame = now + self.period;
                    } else {
                        latest = Some((texture, timestamp, sharp));
                    }
                }
            }
            if let Some((surface, timestamp)) = &pending {
                if self
                    .encoder
                    .try_submit(surface, *timestamp)
                    .context("submitting an NV12 surface to the hardware encoder")?
                {
                    pending = None;
                }
            }
            let bitrate = shared.bitrate.load(Relaxed);
            if bitrate != self.bitrate && pending.is_none() {
                if let Err(error) = self.encoder.set_bitrate_kbps(bitrate) {
                    eprintln!("encoder rejected ABR update: {error}");
                }
                self.bitrate = bitrate;
            }
            thread::sleep(Duration::from_micros(500));
        }
        Ok(())
    }

    fn report(&mut self) {
        if self.latencies.is_empty() {
            return;
        }
        let samples = self.latencies.make_contiguous();
        samples.sort_by(f64::total_cmp);
        let percentile = |p| samples[(samples.len() * p as usize).div_ceil(100) - 1];
        println!(
            "encoded frames={} samples={} encode_ms P50={:.3} P95={:.3} Max={:.3}",
            self.samples,
            samples.len(),
            percentile(50),
            percentile(95),
            percentile(100)
        );
        self.latencies.clear();
        self.samples = 0;
    }
}

struct Pattern {
    texture: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    context: ID3D11DeviceContext1,
    width: i32,
    height: i32,
}

impl Pattern {
    fn new(graphics: &GraphicsDevice, (width, height): (u32, u32)) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        let mut target = None;
        // SAFETY: descriptors are initialized and the output slots remain live
        // during these device calls. Texture and view share the same device.
        unsafe {
            graphics
                .device()
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.context("creating GPU test pattern")?;
            graphics
                .device()
                .CreateRenderTargetView(&texture, None, Some(&mut target))?;
            Ok(Self {
                texture,
                target: target.context("creating GPU test pattern view")?,
                context: graphics.context().cast()?,
                width: width as i32,
                height: height as i32,
            })
        }
    }

    fn render(&self, frame: i32) {
        let x = frame.wrapping_mul(29).rem_euclid(self.width * 3 / 4);
        let y = frame.wrapping_mul(31).rem_euclid(self.height * 3 / 4);
        let columns = RECT {
            left: x,
            top: 0,
            right: x + self.width / 4,
            bottom: self.height,
        };
        let rows = RECT {
            left: 0,
            top: y,
            right: self.width,
            bottom: y + self.height / 4,
        };
        // SAFETY: this worker owns the live immediate context and view.
        unsafe {
            self.context
                .ClearRenderTargetView(&self.target, &[0.06, 0.08, 0.22, 1.0]);
            self.context
                .ClearView(&self.target, &[0.12, 0.65, 0.23, 1.0], Some(&[columns]));
            self.context
                .ClearView(&self.target, &[0.82, 0.26, 0.11, 1.0], Some(&[rows]));
        }
    }
}

fn synthetic_cursor() -> Arc<CursorShape> {
    let mut rgba = vec![0; 16 * 16 * 4];
    for y in 0..12 {
        for x in 0..=y / 2 {
            let offset = (y * 16 + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    Arc::new(CursorShape {
        width: 16,
        height: 16,
        hotspot: (0, 0),
        rgba,
        xor_mask: None,
        id: 1,
    })
}
