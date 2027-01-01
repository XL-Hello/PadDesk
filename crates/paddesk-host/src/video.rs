use std::{
    collections::VecDeque,
    sync::{
        atomic::{
            AtomicBool, AtomicU32, AtomicU64,
            Ordering::{Acquire, Relaxed, Release, SeqCst},
        },
        mpsc as std_mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use paddesk_capture::{
    CaptureEvent, CapturedTexture, CursorShape, CursorUpdate, DesktopCapture, GraphicsDevice,
};
use paddesk_codec::{
    CodecError, EncodedFrame, EncoderConfig, GpuColorConverter, Nv12Surface, VideoEncoder,
    WmfHardwareEncoder,
};
use paddesk_display::{display_outputs, DisplayOutput, Orientation, RectI32, VirtualDisplayHandle};
use paddesk_protocol::{
    CodecId, ControlMessage, CursorMove, CursorShapeUpdate, TelemetryReport, UsbVideoHeader,
    VideoFlags,
};
use paddesk_transport::{abr::AbrSettings, fec::VideoPacketizer, SessionSender, TransportError};
use tokio::sync::{oneshot, watch, Notify, Semaphore};
use windows::{
    core::{w, Interface, PCWSTR},
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{Direct3D11::*, Dxgi::Common::*, Gdi::UpdateWindow},
        System::{
            Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_BORDER, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
        },
    },
};

use crate::{
    diag_error, diag_info, diag_warn, AccelerationPriority, ActiveEncoderInfo, CodecPolicy,
    CodecTier, Source,
};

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

#[derive(Clone, Copy, Debug, Default)]
pub struct HostStreamMetrics {
    pub tx_bitrate_kbps: u32,
    pub tx_in_flight: bool,
    pub tx_fps_x10: u16,
    pub pace_fps_x10: u16,
    pub encode_p50_us: u32,
    pub encode_p95_us: u32,
    pub dropped_frames: u32,
    pub idr_frames: u32,
    pub static_sharp_frames: u32,
    pub client_idr_requests: u32,
}

const PACER_MAX_PERIOD_US: u64 = 33_333;
const PACER_HOLD_DURATION: Duration = Duration::from_secs(4);
const PACER_RECOVERY_TICKS: u8 = 15;
const PACER_DECODE_STALE_AFTER: Duration = Duration::from_secs(4);
const PACER_WARMUP_DURATION: Duration = Duration::from_secs(1);
const PACER_BACKOFF_DEBOUNCE: Duration = Duration::from_millis(500);
const POST_IDR_MIN_GUARD_HI_RES_US: u64 = 24_000;
const POST_IDR_MAX_GUARD_HI_RES_US: u64 = 38_000;
const POST_IDR_MIN_GUARD_STD_US: u64 = 16_000;
const POST_IDR_MAX_GUARD_STD_US: u64 = 28_000;

struct FramePacer {
    base_period_us: u64,
    max_period_us: u64,
    effective_period_us: u64,
    hi_res: bool,
    generation_started_at: Instant,
    generation_idr_sent: bool,
    last_decode_us: u32,
    last_decode_at: Option<Instant>,
    last_backoff_at: Option<Instant>,
    hold_until: Option<Instant>,
    idr_guard_until: Option<Instant>,
    healthy_ticks: u8,
    zero_decode_streak: u8,
}

impl FramePacer {
    fn new(size: (u32, u32), fps: u32, now: Instant) -> Self {
        let base_period_us = (1_000_000u64 / u64::from(fps.max(1))).max(1);
        let max_period_us = PACER_MAX_PERIOD_US.max(base_period_us);
        let hi_res = u64::from(size.0) * u64::from(size.1) >= 2048 * 1200;
        Self {
            base_period_us,
            max_period_us,
            effective_period_us: base_period_us,
            hi_res,
            generation_started_at: now,
            generation_idr_sent: false,
            last_decode_us: 0,
            last_decode_at: None,
            last_backoff_at: None,
            hold_until: None,
            idr_guard_until: None,
            healthy_ticks: 0,
            zero_decode_streak: 0,
        }
    }

    fn reset_generation(&mut self, now: Instant) {
        self.effective_period_us = self.base_period_us;
        self.generation_started_at = now;
        self.generation_idr_sent = false;
        self.last_decode_us = 0;
        self.last_decode_at = None;
        self.last_backoff_at = None;
        self.hold_until = None;
        self.idr_guard_until = None;
        self.healthy_ticks = 0;
        self.zero_decode_streak = 0;
    }

    #[cfg(test)]
    fn effective_period(&self) -> Duration {
        Duration::from_micros(self.effective_period_us)
    }

    fn pace_fps_x10(&self) -> u16 {
        ((10_000_000u64 + self.effective_period_us / 2) / self.effective_period_us)
            .min(u64::from(u16::MAX)) as u16
    }

    fn fresh_decode_us(&self, now: Instant) -> u32 {
        if self
            .last_decode_at
            .is_some_and(|at| now.saturating_duration_since(at) <= PACER_DECODE_STALE_AFTER)
        {
            self.last_decode_us
        } else {
            0
        }
    }

    fn post_idr_guard(&self, now: Instant) -> Duration {
        let (min_us, max_us) = if self.hi_res {
            (POST_IDR_MIN_GUARD_HI_RES_US, POST_IDR_MAX_GUARD_HI_RES_US)
        } else {
            (POST_IDR_MIN_GUARD_STD_US, POST_IDR_MAX_GUARD_STD_US)
        };
        let decode_based = u64::from(self.fresh_decode_us(now)).saturating_mul(5) / 4;
        let guard_us = decode_based
            .clamp(min_us, max_us)
            .max(self.effective_period_us);
        Duration::from_micros(guard_us)
    }

    fn note_idr_sent(&mut self, now: Instant) -> Instant {
        self.generation_idr_sent = true;
        let until = now + self.post_idr_guard(now);
        self.idr_guard_until = Some(until);
        until
    }

    fn idr_guard_until(&self, now: Instant) -> Option<Instant> {
        self.idr_guard_until.filter(|until| now < *until)
    }

    /// Back off only on lossless USB links after warmup, when no IDR is already
    /// pending and outside the backoff debounce window. LAN packet-loss PLIs
    /// arrive immediately on the Input stream ahead of 200 ms telemetry reports
    /// and are handled via `update_telemetry` decode-latency checks instead.
    /// Returns `(old_fps_x10, new_fps_x10, applied, decode_us)`.
    fn note_client_idr_request(
        &mut self,
        is_usb: bool,
        idr_pending: bool,
        now: Instant,
    ) -> (u16, u16, bool, u32) {
        let before = self.pace_fps_x10();
        let decode_us = self.fresh_decode_us(now);
        let warmed_up = self.generation_idr_sent
            && now.saturating_duration_since(self.generation_started_at) >= PACER_WARMUP_DURATION;
        let debounced = self
            .last_backoff_at
            .is_some_and(|last| now.saturating_duration_since(last) < PACER_BACKOFF_DEBOUNCE);
        if !is_usb || !warmed_up || idr_pending || debounced {
            return (before, before, false, decode_us);
        }
        let step_up = (self.effective_period_us.saturating_mul(5) / 4)
            .max(self.effective_period_us.saturating_add(3_000));
        let decode_target = u64::from(decode_us).saturating_mul(3) / 4;
        self.effective_period_us = step_up
            .max(decode_target)
            .clamp(self.base_period_us, self.max_period_us);
        self.healthy_ticks = 0;
        self.zero_decode_streak = 0;
        self.last_backoff_at = Some(now);
        self.hold_until = Some(now + PACER_HOLD_DURATION);
        (before, self.pace_fps_x10(), true, decode_us)
    }

    fn update_telemetry(
        &mut self,
        decode_avg_us: u32,
        queue_depth: u8,
        tx_fps_x10: u16,
        now: Instant,
    ) -> (u16, u16) {
        let before = self.pace_fps_x10();
        if decode_avg_us > 0 {
            self.last_decode_us = decode_avg_us;
            self.last_decode_at = Some(now);
            self.zero_decode_streak = 0;
        } else if tx_fps_x10 >= 100 {
            self.zero_decode_streak = self.zero_decode_streak.saturating_add(1);
        } else {
            self.zero_decode_streak = 0;
        }
        // Proactive backoff when client decode latency outstrips 2-in-flight pacing.
        if decode_avg_us > 0
            && u64::from(decode_avg_us) > self.effective_period_us.saturating_mul(3) / 2
        {
            let target = (u64::from(decode_avg_us).saturating_mul(3) / 4)
                .clamp(self.base_period_us, self.max_period_us);
            if target > self.effective_period_us {
                self.effective_period_us = target;
                self.healthy_ticks = 0;
                self.last_backoff_at = Some(now);
                self.hold_until = Some(now + PACER_HOLD_DURATION);
                return (before, self.pace_fps_x10());
            }
        }
        if queue_depth > 0 {
            self.healthy_ticks = 0;
            return (before, self.pace_fps_x10());
        }
        if self.effective_period_us <= self.base_period_us {
            self.healthy_ticks = 0;
            return (before, before);
        }
        if self.hold_until.is_some_and(|until| now < until) {
            self.healthy_ticks = 0;
            return (before, before);
        }
        // Never treat repeated decode_avg_us == 0 ticks under high FPS as healthy:
        // that is the signature of client decoder freeze/discard loops. A single
        // empty 200 ms bucket during sporadic 10–15 FPS typing merely pauses recovery.
        let active_healthy = decode_avg_us > 0
            && u64::from(decode_avg_us) <= self.effective_period_us.saturating_mul(11) / 10;
        let idle_healthy = decode_avg_us == 0 && tx_fps_x10 < 100;
        if active_healthy || idle_healthy {
            self.healthy_ticks = self.healthy_ticks.saturating_add(1);
            if self.healthy_ticks >= PACER_RECOVERY_TICKS {
                let reduced = (self.effective_period_us.saturating_mul(92) / 100)
                    .min(self.effective_period_us.saturating_sub(1_000));
                self.effective_period_us = reduced.max(self.base_period_us);
                self.healthy_ticks = 0;
            }
        } else if decode_avg_us > 0 || self.zero_decode_streak >= 2 {
            self.healthy_ticks = 0;
        }
        (before, self.pace_fps_x10())
    }
}

/// Lock ordering invariant: whenever both `frames` and `pacer` are held,
/// always acquire `frames` before `pacer`.
struct Shared {
    frames: Mutex<FrameQueue>,
    pacer: Mutex<FramePacer>,
    next_frame_id: AtomicU32,
    tx_in_flight: AtomicBool,
    tx_in_flight_idr: AtomicBool,
    sent_bytes: AtomicU64,
    fec_worker: Arc<Semaphore>,
    recovery_released: AtomicBool,
    capture_refresh: AtomicBool,
    ready: Notify,
    stopped: AtomicBool,
    paused: AtomicBool,
    generation: AtomicU32,
    idr_requested: AtomicU32,
    idr_completed: AtomicU32,
    bitrate: AtomicU32,
    fec: AtomicU32,
    tx_bitrate_kbps: AtomicU32,
    tx_fps_x10: AtomicU32,
    pace_fps_x10: AtomicU32,
    effective_period_us: AtomicU64,
    encode_p50_us: AtomicU32,
    encode_p95_us: AtomicU32,
    dropped_frames: AtomicU32,
    idr_frames: AtomicU32,
    static_sharp_frames: AtomicU32,
    client_idr_requests: AtomicU32,
}

const MIN_DISCONTINUITY_IDR_INTERVAL: Duration = Duration::from_millis(800);

#[derive(Default)]
struct FrameQueue {
    pending: Option<EncodedFrame>,
    awaiting_idr: bool,
    repairing_idr: bool,
    last_idr_or_repair_request: Option<Instant>,
}

impl FrameQueue {
    fn push(&mut self, frame: EncodedFrame, now: Instant) -> u32 {
        if frame.idr {
            self.awaiting_idr = false;
            self.repairing_idr = false;
            self.last_idr_or_repair_request = Some(now);
            return u32::from(self.pending.replace(frame).is_some());
        }
        if self.awaiting_idr {
            return 1;
        }
        if self.pending.is_some() {
            // Any dropped delta can be a reference. Keep an already queued IDR.
            return 1 + self.discontinuity();
        }
        self.pending = Some(frame);
        0
    }

    fn discontinuity(&mut self) -> u32 {
        self.awaiting_idr = true;
        u32::from(self.pending.take_if(|frame| !frame.idr).is_some())
    }

    fn can_request_repair_idr(&self, now: Instant) -> bool {
        self.awaiting_idr
            && self.pending.is_none()
            && self
                .last_idr_or_repair_request
                .is_none_or(|last| now.duration_since(last) >= MIN_DISCONTINUITY_IDR_INTERVAL)
    }
}

struct Transmission<'a> {
    in_flight: &'a AtomicBool,
    in_flight_idr: &'a AtomicBool,
}

struct IdrAttempt {
    request: Option<u32>,
    repair: bool,
}

impl Drop for Transmission<'_> {
    fn drop(&mut self) {
        self.in_flight_idr.store(false, Release);
        self.in_flight.store(false, Release);
    }
}

enum SendSlot<'a> {
    Ready(EncodedFrame, Transmission<'a>),
    GuardedUntil(Instant),
    Empty,
}

impl Shared {
    fn new(frame_start: u32, bitrate_kbps: u32, size: (u32, u32), fps: u32) -> Self {
        let pacer = FramePacer::new(size, fps, Instant::now());
        let pace_fps_x10 = u32::from(pacer.pace_fps_x10());
        let effective_period_us = pacer.effective_period_us;
        Self {
            frames: Mutex::new(FrameQueue::default()),
            pacer: Mutex::new(pacer),
            next_frame_id: AtomicU32::new(frame_start),
            tx_in_flight: AtomicBool::new(false),
            tx_in_flight_idr: AtomicBool::new(false),
            sent_bytes: AtomicU64::new(0),
            fec_worker: Arc::new(Semaphore::new(1)),
            recovery_released: AtomicBool::new(false),
            capture_refresh: AtomicBool::new(false),
            ready: Notify::new(),
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            generation: AtomicU32::new(0),
            idr_requested: AtomicU32::new(1),
            idr_completed: AtomicU32::new(0),
            bitrate: AtomicU32::new(bitrate_kbps),
            fec: AtomicU32::new(0.05f32.to_bits()),
            tx_bitrate_kbps: AtomicU32::new(0),
            tx_fps_x10: AtomicU32::new(0),
            pace_fps_x10: AtomicU32::new(pace_fps_x10),
            effective_period_us: AtomicU64::new(effective_period_us),
            encode_p50_us: AtomicU32::new(0),
            encode_p95_us: AtomicU32::new(0),
            dropped_frames: AtomicU32::new(0),
            idr_frames: AtomicU32::new(0),
            static_sharp_frames: AtomicU32::new(0),
            client_idr_requests: AtomicU32::new(0),
        }
    }

    fn effective_period(&self) -> Duration {
        Duration::from_micros(self.effective_period_us.load(Relaxed).max(1))
    }

    fn note_idr_sent(&self, now: Instant) {
        self.pacer.lock().unwrap().note_idr_sent(now);
    }

    fn idr_guard_until(&self, now: Instant) -> Option<Instant> {
        self.pacer.lock().unwrap().idr_guard_until(now)
    }

    fn is_idr_guarded(&self, now: Instant) -> bool {
        self.pending_idr().is_none()
            && (self.tx_in_flight_idr.load(Acquire) || self.idr_guard_until(now).is_some())
    }

    fn note_client_idr_request(&self, is_usb: bool, now: Instant) {
        self.client_idr_requests.fetch_add(1, Relaxed);
        let idr_pending = self.pending_idr().is_some();
        let (before, after, applied, decode_us) = {
            let mut pacer = self.pacer.lock().unwrap();
            let result = pacer.note_client_idr_request(is_usb, idr_pending, now);
            self.effective_period_us
                .store(pacer.effective_period_us, Relaxed);
            self.pace_fps_x10.store(u32::from(result.1), Relaxed);
            result
        };
        diag_warn!(
            "session",
            "client requested ForceIdrReq usb={} pacer_backoff={} dec={:.1}ms pace_fps={:.1}->{:.1}",
            is_usb,
            applied,
            decode_us as f64 / 1000.0,
            f32::from(before) / 10.0,
            f32::from(after) / 10.0
        );
        self.request_idr();
    }

    fn update_client_telemetry(&self, report: &TelemetryReport, tx_fps_x10: u16, now: Instant) {
        let (before, after) = {
            let mut pacer = self.pacer.lock().unwrap();
            let result =
                pacer.update_telemetry(report.decode_avg_us, report.queue_depth, tx_fps_x10, now);
            self.effective_period_us
                .store(pacer.effective_period_us, Relaxed);
            self.pace_fps_x10.store(u32::from(result.1), Relaxed);
            result
        };
        if after != before {
            diag_info!(
                "pacer",
                "pace_fps {:.1} -> {:.1} (dec={:.1}ms q={} tx_fps={:.1})",
                f32::from(before) / 10.0,
                f32::from(after) / 10.0,
                report.decode_avg_us as f64 / 1000.0,
                report.queue_depth,
                f32::from(tx_fps_x10) / 10.0
            );
        }
    }

    fn request_idr(&self) {
        self.idr_requested.fetch_add(1, SeqCst);
    }

    fn pending_idr(&self) -> Option<u32> {
        let completed = self.idr_completed.load(SeqCst);
        let requested = self.idr_requested.load(SeqCst);
        (completed != requested).then_some(requested)
    }

    fn begin_generation(&self) {
        {
            let mut frames = self.frames.lock().unwrap();
            self.generation.fetch_add(1, SeqCst);
            *frames = FrameQueue::default();
        }
        {
            let mut pacer = self.pacer.lock().unwrap();
            pacer.reset_generation(Instant::now());
            self.effective_period_us
                .store(pacer.effective_period_us, Relaxed);
            self.pace_fps_x10
                .store(u32::from(pacer.pace_fps_x10()), Relaxed);
        }
        self.request_idr();
    }

    fn idr_for_submission(
        &self,
        generation: u32,
        require_idr: bool,
        now: Instant,
    ) -> Option<IdrAttempt> {
        let frames = self.frames.lock().unwrap();
        if self.paused.load(SeqCst) || self.generation.load(SeqCst) != generation {
            return None;
        }
        let request = self.pending_idr();
        let repair = request.is_none()
            && !self.tx_in_flight.load(Acquire)
            && frames.can_request_repair_idr(now);
        (require_idr || request.is_some() || repair).then_some(IdrAttempt { request, repair })
    }

    fn push(&self, frame: EncodedFrame, generation: u32, idr_request: Option<u32>) {
        let mut frames = self.frames.lock().unwrap();
        if self.paused.load(SeqCst) || self.generation.load(SeqCst) != generation {
            return;
        }
        if frame.idr {
            if let Some(request) = idr_request {
                self.idr_completed.store(request, SeqCst);
            }
        }
        let dropped = frames.push(frame, Instant::now());
        drop(frames);
        self.dropped_frames.fetch_add(dropped, Relaxed);
        self.ready.notify_one();
    }

    fn discontinuity(&self) {
        let mut frames = self.frames.lock().unwrap();
        // An IDR queued after a failed send already repairs that gap.
        let dropped = if frames.pending.as_ref().is_some_and(|frame| frame.idr) {
            0
        } else {
            frames.discontinuity()
        };
        self.dropped_frames.fetch_add(1 + dropped, Relaxed);
    }

    #[cfg(test)]
    fn take_for_send(&self) -> Option<(EncodedFrame, Transmission<'_>)> {
        match self.take_for_send_or_guard(Instant::now()) {
            SendSlot::Ready(frame, tx) => Some((frame, tx)),
            SendSlot::GuardedUntil(_) | SendSlot::Empty => None,
        }
    }

    fn take_for_send_or_guard(&self, now: Instant) -> SendSlot<'_> {
        let mut frames = self.frames.lock().unwrap();
        let Some(pending) = frames.pending.as_ref() else {
            return SendSlot::Empty;
        };
        if !pending.idr {
            // Lock order: frames -> pacer.
            if let Some(until) = self.pacer.lock().unwrap().idr_guard_until(now) {
                return SendSlot::GuardedUntil(until);
            }
        }
        let frame = frames.pending.take().unwrap();
        self.tx_in_flight_idr.store(frame.idr, Release);
        self.tx_in_flight.store(true, Release);
        SendSlot::Ready(
            frame,
            Transmission {
                in_flight: &self.tx_in_flight,
                in_flight_idr: &self.tx_in_flight_idr,
            },
        )
    }

    fn allocate_frame_id(&self) -> u32 {
        self.next_frame_id.fetch_add(1, Relaxed)
    }

    fn is_tx_backpressured(&self, now: Instant) -> bool {
        let frames = self.frames.lock().unwrap();
        let transmitting = self.tx_in_flight.load(Acquire);
        let urgent_idr = self.pending_idr().is_some();
        (frames.pending.is_some() && (transmitting || !urgent_idr))
            || (frames.awaiting_idr
                && !urgent_idr
                && (transmitting || !(frames.repairing_idr || frames.can_request_repair_idr(now))))
    }

    fn needs_static_frame(&self, now: Instant) -> bool {
        if self.pending_idr().is_some() {
            return true;
        }
        let frames = self.frames.lock().unwrap();
        !self.tx_in_flight.load(Acquire)
            && (frames.repairing_idr || frames.can_request_repair_idr(now))
    }

    fn repair_submitted(&self, generation: u32, now: Instant) {
        let mut frames = self.frames.lock().unwrap();
        if self.generation.load(SeqCst) == generation {
            frames.repairing_idr = true;
            frames.last_idr_or_repair_request = Some(now);
        }
    }

    fn metrics(&self) -> HostStreamMetrics {
        HostStreamMetrics {
            tx_bitrate_kbps: self.tx_bitrate_kbps.load(Relaxed),
            tx_in_flight: self.tx_in_flight.load(Relaxed),
            tx_fps_x10: self.tx_fps_x10.load(Relaxed).min(u32::from(u16::MAX)) as u16,
            pace_fps_x10: self.pace_fps_x10.load(Relaxed).min(u32::from(u16::MAX)) as u16,
            encode_p50_us: self.encode_p50_us.load(Relaxed),
            encode_p95_us: self.encode_p95_us.load(Relaxed),
            dropped_frames: self.dropped_frames.load(Relaxed),
            idr_frames: self.idr_frames.load(Relaxed),
            static_sharp_frames: self.static_sharp_frames.load(Relaxed),
            client_idr_requests: self.client_idr_requests.load(Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CaptureState {
    Ready(RectI32),
    Recovering,
}

pub struct Video {
    shared: Arc<Shared>,
    cursor: watch::Receiver<Option<CursorUpdate>>,
    done: watch::Receiver<Option<String>>,
    pub capture_state: watch::Receiver<CaptureState>,
    capture_status: watch::Sender<CaptureState>,
    source: Source,
    pub encoder_info: watch::Receiver<Option<ActiveEncoderInfo>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Video {
    pub fn start(
        source: Source,
        handle: VirtualDisplayHandle,
        config: EncoderConfig,
        clock: Clock,
        frame_start: u32,
        codec_policy: CodecPolicy,
        client_codecs: Vec<CodecId>,
    ) -> Result<(Self, oneshot::Receiver<Result<ActiveEncoderInfo>>)> {
        let shared = Arc::new(Shared::new(
            frame_start,
            config.bitrate_kbps,
            config.size,
            config.fps,
        ));
        let (ready, initialized) = oneshot::channel();
        let (encoder_status, encoder_info) = watch::channel(None);
        let (cursor_send, cursor) = watch::channel(None);
        let (finished, done) = watch::channel(None);
        let (capture_status, capture_state) = watch::channel(CaptureState::Recovering);
        let worker_capture_status = capture_status.clone();
        let worker_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("paddesk-capture-encode".into())
            .spawn(move || {
                let result = (|| {
                    let setup = (|| {
                        let mta = Mta::new()?;
                        // SAFETY: the pseudo-handle refers to this live worker thread.
                        unsafe {
                            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL)?;
                        }
                        let (pipeline, output) = Pipeline::new(
                            source,
                            &handle,
                            config,
                            codec_policy,
                            &client_codecs,
                            &worker_shared,
                        )?;
                        Ok((mta, pipeline, output))
                    })();
                    let (_mta, mut pipeline, output) = match setup {
                        Ok(setup) => setup,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return Ok(());
                        }
                    };
                    let bounds = output
                        .as_ref()
                        .map_or(handle.virtual_bounds, |output| output.handle.virtual_bounds);
                    worker_capture_status.send_if_modified(|state| {
                        if worker_shared.capture_refresh.load(SeqCst) {
                            return false;
                        }
                        *state = CaptureState::Ready(bounds);
                        true
                    });
                    encoder_status.send_replace(Some(pipeline.info.clone()));
                    let _ = ready.send(Ok(pipeline.info.clone()));
                    let result = pipeline.encode(
                        &worker_shared,
                        &cursor_send,
                        &worker_capture_status,
                        &encoder_status,
                        output.as_ref(),
                        clock,
                    );
                    pipeline.shutdown();
                    result
                })();
                let outcome = result.err().map_or_else(
                    || "video worker stopped".into(),
                    |error| format!("{error:#}"),
                );
                if !worker_shared.stopped.load(Relaxed) {
                    diag_error!("video", "capture and encode worker exited: {outcome}");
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
                capture_state,
                capture_status,
                source,
                encoder_info,
                thread: Some(thread),
            },
            initialized,
        ))
    }

    pub fn force_idr(&self) {
        self.shared.request_idr();
    }

    pub fn note_client_idr_request(&self, is_usb: bool) {
        self.shared.note_client_idr_request(is_usb, Instant::now());
    }

    pub fn update_client_telemetry(&self, report: &TelemetryReport, tx_fps_x10: u16) {
        self.shared
            .update_client_telemetry(report, tx_fps_x10, Instant::now());
    }

    pub fn is_alive(&self) -> bool {
        self.done.has_changed().is_ok() && self.done.borrow().is_none()
    }

    pub async fn ended<T>(&self) -> Result<T> {
        let mut done = self.done.clone();
        loop {
            if let Some(error) = &*done.borrow_and_update() {
                anyhow::bail!("{error}");
            }
            done.changed()
                .await
                .context("video worker panicked or exited")?;
        }
    }

    pub fn pause(&self) {
        self.shared.paused.store(true, SeqCst);
        self.shared.frames.lock().unwrap().pending = None;
    }

    pub fn resume(&self) {
        self.shared.begin_generation();
        self.shared.paused.store(false, SeqCst);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    pub fn recovery_input_released(&self) {
        self.shared.recovery_released.store(true, SeqCst);
    }

    pub fn refresh_capture_position(&self, bounds: Option<RectI32>) {
        let changed = self.capture_status.send_if_modified(|state| {
            if matches!(*state, CaptureState::Ready(current) if Some(current) == bounds) {
                return false;
            }
            if self.source == Source::Synthetic {
                *state = bounds.map_or(CaptureState::Recovering, CaptureState::Ready);
            } else {
                // Suspend input immediately, even if DXGI has yet to report AccessLost.
                self.shared.capture_refresh.store(true, SeqCst);
                *state = CaptureState::Recovering;
            }
            true
        });
        if changed {
            if let Some(thread) = &self.thread {
                thread.thread().unpark();
            }
        }
    }

    pub fn set_network(&self, settings: AbrSettings) {
        self.shared.bitrate.store(settings.bitrate_kbps, Relaxed);
        self.shared
            .fec
            .store(settings.fec_parity_ratio.to_bits(), Relaxed);
    }

    pub fn stream_metrics(&self) -> HostStreamMetrics {
        self.shared.metrics()
    }

    pub async fn send_frames(&self, sender: &SessionSender) -> Result<()> {
        let mut packetizer = VideoPacketizer::default();
        let mut done = self.done.clone();
        loop {
            if let Some(error) = &*done.borrow_and_update() {
                anyhow::bail!("{error}");
            }
            let notified = self.shared.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.shared.take_for_send_or_guard(Instant::now()) {
                SendSlot::Ready(frame, _transmission) => {
                    let is_idr = frame.idr;
                    let mut flags = VideoFlags::empty();
                    flags.set(VideoFlags::IS_KEYFRAME, is_idr);
                    flags.set(VideoFlags::IS_STATIC_SHARP, frame.static_sharp);
                    flags.set(VideoFlags::CODEC_HEVC, frame.codec == CodecId::Hevc);
                    let bytes = frame.annex_b.len() as u64;
                    let result = if matches!(sender, SessionSender::Usb(_)) {
                        let header = UsbVideoHeader {
                            frame_id: self.shared.allocate_frame_id(),
                            capture_ts_us: frame.capture_ts_us as u32,
                            vflags: flags,
                            reserved: 0,
                        };
                        match sender.send_usb_video(header, frame.annex_b.into()) {
                            Ok(submission) => submission.wait().await,
                            Err(error) => Err(error),
                        }
                    } else {
                        let max = sender
                            .max_video_datagram_bytes()
                            .context("peer has no QUIC datagram capacity")?;
                        let fec = f32::from_bits(self.shared.fec.load(Relaxed));
                        let permit = self.shared.fec_worker.clone().acquire_owned().await?;
                        // Packetization needs the ID in its headers. Commit it only
                        // after the await so cancellation leaves the boundary intact.
                        let id = self.shared.next_frame_id.load(Relaxed);
                        let (worker, packets) = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            let packets = packetizer.packetize_with_limit(
                                id,
                                frame.capture_ts_us as u32,
                                flags,
                                &frame.annex_b,
                                fec,
                                max,
                            );
                            (packetizer, packets)
                        })
                        .await?;
                        packetizer = worker;
                        let packets = packets.map_err(TransportError::from)?;
                        let allocated = self.shared.allocate_frame_id();
                        debug_assert_eq!(allocated, id);
                        match sender.send_lan_video(packets) {
                            Ok(submission) => submission.wait().await,
                            Err(error) => Err(error),
                        }
                    };
                    match result {
                        Ok(()) => {
                            self.shared.sent_bytes.fetch_add(bytes, Relaxed);
                            if is_idr {
                                self.shared.note_idr_sent(Instant::now());
                            }
                        }
                        Err(TransportError::VideoDropped) => self.shared.discontinuity(),
                        Err(error) => return Err(error.into()),
                    }
                }
                SendSlot::GuardedUntil(until) => {
                    tokio::select! {
                        change = done.changed() => change?,
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(until)) => {}
                        _ = &mut notified => {}
                    }
                }
                SendSlot::Empty => {
                    tokio::select! {
                        change = done.changed() => change?,
                        _ = &mut notified => {}
                    }
                }
            }
        }
    }

    pub fn stop_and_next_frame(self) -> u32 {
        let shared = self.shared.clone();
        drop(self);
        shared.next_frame_id.load(Relaxed)
    }

    pub async fn send_cursor(&self, sender: &SessionSender, seq: &mut u16) -> Result<()> {
        tokio::select! {
            result = self.send_shapes(sender) => result,
            result = self.send_moves(sender, seq) => result,
        }
    }

    async fn send_shapes(&self, sender: &SessionSender) -> Result<()> {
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

    async fn send_moves(&self, sender: &SessionSender, seq: &mut u16) -> Result<()> {
        let mut rx = self.cursor.clone();
        rx.mark_changed();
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
                    seq: *seq,
                    shape_id_low32: update.shape_id.unwrap_or_default() as u32,
                    x_norm: update.x_norm,
                    y_norm: update.y_norm,
                    visible: u8::from(update.visible),
                    flags: 0,
                })?;
                *seq = seq.wrapping_add(1);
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

fn retry_capture<T>(mut attempt: impl FnMut() -> Result<T>, stopped: &AtomicBool) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        thread::sleep(Duration::from_millis(50));
        anyhow::ensure!(!stopped.load(Relaxed), "capture recovery cancelled");
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) if Instant::now() >= deadline => {
                return Err(error).context("rebuilding DXGI/WMF pipeline");
            }
            Err(_) => {}
        }
    }
}

fn resolve_capture_output<'a>(
    original: &DisplayOutput,
    outputs: &'a [DisplayOutput],
) -> Result<&'a DisplayOutput> {
    let mut matches = outputs.iter().filter(|output| {
        output.handle.backend_id == original.handle.backend_id
            && if !original.monitor_device_path.is_empty() {
                output
                    .monitor_device_path
                    .eq_ignore_ascii_case(&original.monitor_device_path)
            } else {
                !original.adapter_device_path.is_empty()
                    && output
                        .adapter_device_path
                        .eq_ignore_ascii_case(&original.adapter_device_path)
            }
    });
    let output = matches
        .next()
        .context("capture display missing after DXGI access loss")?;
    anyhow::ensure!(
        matches.next().is_none(),
        "capture display identity is ambiguous"
    );
    anyhow::ensure!(
        output.orientation == Orientation::Landscape,
        "capture output is rotated"
    );
    Ok(output)
}

fn capture_bounds(capture: &DesktopCapture) -> RectI32 {
    let bounds = capture.bounds();
    RectI32 {
        left: bounds.left,
        top: bounds.top,
        width: bounds.right - bounds.left,
        height: bounds.bottom - bounds.top,
    }
}

fn capture_output<'a>(
    handle: &VirtualDisplayHandle,
    outputs: &'a [DisplayOutput],
) -> Result<&'a DisplayOutput> {
    outputs
        .iter()
        .find(|output| {
            let live = &output.handle;
            live.backend_id == handle.backend_id
                && live.adapter_luid == handle.adapter_luid
                && live.target_id == handle.target_id
        })
        .context("capture display target is no longer active")
}

struct InitialRedraw(HWND);

impl InitialRedraw {
    fn show(bounds: RectI32) -> windows::core::Result<Self> {
        // SAFETY: the static class name is NUL-terminated and no caller-owned
        // pointers are passed. This window is painted and destroyed on this thread.
        unsafe {
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP | WS_VISIBLE | WS_BORDER,
                bounds.left,
                bounds.top,
                1,
                1,
                None,
                None,
                None,
                None,
            )?;
            let _ = UpdateWindow(window);
            Ok(Self(window))
        }
    }
}

impl Drop for InitialRedraw {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and still live on its creating thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

enum Capture {
    Desktop(Box<DesktopCapture>),
    Synthetic(Pattern),
}

enum EncodeTarget {
    Desktop(GraphicsDevice),
    Synthetic,
}

struct PendingEncode {
    surface: Nv12Surface,
    timestamp: u64,
    sharp: bool,
    generation: u32,
}

#[derive(Default)]
struct SlotState<T> {
    pending: Option<T>,
    stop: bool,
    error: Option<String>,
}

struct EncodeChannel<T> {
    state: Mutex<SlotState<T>>,
    notify: Condvar,
}

impl<T> EncodeChannel<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState {
                pending: None,
                stop: false,
                error: None,
            }),
            notify: Condvar::new(),
        }
    }

    /// Replaces any unconsumed frame with the newest frame (bounded depth 1, drop-oldest).
    /// Returns true if an older frame was dropped before encoding.
    fn submit_latest(&self, item: T) -> bool {
        let mut state = self.state.lock().unwrap();
        let dropped = state.pending.replace(item).is_some();
        self.notify.notify_one();
        dropped
    }

    fn take_pending(&self) -> Option<T> {
        self.state.lock().unwrap().pending.take()
    }

    fn clear_pending(&self) {
        self.state.lock().unwrap().pending = None;
    }

    fn check_error(&self) -> Result<()> {
        if let Some(error) = self.state.lock().unwrap().error.as_ref() {
            anyhow::bail!("{error}");
        }
        Ok(())
    }

    fn set_error(&self, error: String) {
        self.state.lock().unwrap().error = Some(error);
    }

    fn request_stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stop = true;
        state.pending = None;
        self.notify.notify_all();
    }

    fn is_stopped(&self) -> bool {
        self.state.lock().unwrap().stop
    }

    fn wait_timeout(&self, duration: Duration) {
        let state = self.state.lock().unwrap();
        if state.stop || state.pending.is_some() {
            return;
        }
        let _ = self.notify.wait_timeout(state, duration);
    }
}

struct EncodeWorker {
    channel: Arc<EncodeChannel<PendingEncode>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl EncodeWorker {
    fn start(
        target: EncodeTarget,
        config: EncoderConfig,
        codec_policy: CodecPolicy,
        client_codecs: Vec<CodecId>,
        shared: Arc<Shared>,
    ) -> Result<(Self, ActiveEncoderInfo, GraphicsDevice)> {
        let channel = Arc::new(EncodeChannel::<PendingEncode>::new());
        let worker_channel = channel.clone();
        let (init_tx, init_rx) =
            std_mpsc::sync_channel::<Result<(ActiveEncoderInfo, GraphicsDevice)>>(1);
        let thread = thread::Builder::new()
            .name("paddesk-encode-worker".into())
            .spawn(move || {
                let setup = (|| {
                    let mta = Mta::new()?;
                    // SAFETY: the pseudo-handle refers to this live worker thread.
                    unsafe {
                        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL)?;
                    }
                    let encoder = match target {
                        EncodeTarget::Desktop(graphics) => WmfHardwareEncoder::open_with_policy(
                            graphics,
                            codec_policy,
                            &client_codecs,
                            config,
                        )?,
                        EncodeTarget::Synthetic => WmfHardwareEncoder::open_synthetic_with_policy(
                            codec_policy,
                            &client_codecs,
                            config,
                        )?,
                    };
                    let info = build_encoder_info(&encoder, codec_policy, &client_codecs);
                    let graphics = encoder.graphics().clone();
                    Ok((mta, encoder, info, graphics))
                })();
                let (_mta, mut encoder, info, graphics) = match setup {
                    Ok(setup) => setup,
                    Err(error) => {
                        let _ = init_tx.send(Err(error));
                        return;
                    }
                };
                println!(
                    "encoder {} ({:?}, {})",
                    info.name,
                    info.codec,
                    info.tier.label()
                );
                diag_info!(
                    "encoder",
                    "opened name={} codec={:?} tier={:?} adapter={:?} zero_copy={} rc={} size={}x{}@{} target_kbps={} warnings={:?} fallback={:?}",
                    info.name,
                    info.codec,
                    info.tier,
                    info.adapter_name,
                    info.zero_copy,
                    info.rate_control,
                    config.size.0,
                    config.size.1,
                    config.fps,
                    config.bitrate_kbps,
                    info.tuning_warnings,
                    info.fallback_notes
                );
                if init_tx.send(Ok((info, graphics))).is_err() {
                    return;
                }
                let mut latencies = VecDeque::with_capacity(256);
                let mut samples = 0u32;
                let mut window_start = Instant::now();
                let mut window_frames = 0u32;
                let mut window_lats_us = Vec::with_capacity(128);
                let mut bitrate = config.bitrate_kbps;
                let mut unsupported_bitrate = None;
                let mut bitrate_retry_at = Instant::now();
                let mut generation = shared.generation.load(SeqCst);
                let mut require_idr = true;
                let mut in_hand = None::<PendingEncode>;
                let mut in_flight = 0usize;
                let mut stale_outputs = 0usize;
                let mut submitted_idr: Option<IdrAttempt> = None;
                let mut logged_warnings = encoder.tuning_warnings().len();
                let result = (|| -> Result<()> {
                    while !shared.stopped.load(Relaxed) && !worker_channel.is_stopped() {
                        if shared.paused.load(SeqCst) {
                            report_latencies(&mut latencies, &mut samples);
                            in_hand = None;
                            worker_channel.clear_pending();
                            worker_channel.wait_timeout(Duration::from_millis(20));
                            continue;
                        }
                        let current_generation = shared.generation.load(SeqCst);
                        if generation != current_generation {
                            generation = current_generation;
                            in_hand = None;
                            worker_channel.clear_pending();
                            window_start = Instant::now();
                            shared.sent_bytes.store(0, Relaxed);
                            window_frames = 0;
                            window_lats_us.clear();
                            require_idr = true;
                            stale_outputs = in_flight;
                            submitted_idr = None;
                        }
                        while let Some(frame) =
                            encoder.poll_output().context("polling encoder output")?
                        {
                            in_flight -= 1;
                            if stale_outputs != 0 {
                                stale_outputs -= 1;
                                continue;
                            }
                            let request = submitted_idr.take().and_then(|attempt| attempt.request);
                            if shared.paused.load(SeqCst)
                                || shared.generation.load(SeqCst) != generation
                            {
                                break;
                            }
                            if require_idr && !frame.idr {
                                continue;
                            }
                            require_idr = false;
                            if latencies.len() == 256 {
                                latencies.pop_front();
                            }
                            let lat_us = frame
                                .encode_latency
                                .as_micros()
                                .min(u128::from(u32::MAX))
                                as u32;
                            latencies.push_back(frame.encode_latency.as_secs_f64() * 1000.);
                            window_lats_us.push(lat_us);
                            window_frames = window_frames.saturating_add(1);
                            if frame.idr {
                                shared.idr_frames.fetch_add(1, Relaxed);
                            }
                            if frame.static_sharp {
                                shared.static_sharp_frames.fetch_add(1, Relaxed);
                            }
                            samples += 1;
                            shared.push(frame, generation, request);
                        }
                        let elapsed = window_start.elapsed();
                        if elapsed >= Duration::from_millis(500) {
                            let secs = elapsed.as_secs_f64();
                            if secs > 0.0 {
                                let bytes = shared.sent_bytes.swap(0, Relaxed);
                                let kbps = ((bytes as f64 * 8.0) / (secs * 1000.0))
                                    .round()
                                    .clamp(0.0, f64::from(u32::MAX))
                                    as u32;
                                let fps_x10 = ((f64::from(window_frames) / secs) * 10.0)
                                    .round()
                                    .clamp(0.0, f64::from(u16::MAX))
                                    as u32;
                                shared.tx_bitrate_kbps.store(kbps, Relaxed);
                                shared.tx_fps_x10.store(fps_x10, Relaxed);
                                if !window_lats_us.is_empty() {
                                    window_lats_us.sort_unstable();
                                    let p50 = window_lats_us[(window_lats_us.len() * 50).div_ceil(100) - 1];
                                    let p95 = window_lats_us[(window_lats_us.len() * 95).div_ceil(100) - 1];
                                    shared.encode_p50_us.store(p50, Relaxed);
                                    shared.encode_p95_us.store(p95, Relaxed);
                                    window_lats_us.clear();
                                }
                            }
                            window_start = Instant::now();
                            window_frames = 0;
                        }
                        let target_bitrate = shared.bitrate.load(Relaxed);
                        if target_bitrate != bitrate
                            && unsupported_bitrate != Some(target_bitrate)
                            && Instant::now() >= bitrate_retry_at
                        {
                            match encoder.set_bitrate_kbps(target_bitrate) {
                                Ok(()) => {
                                    bitrate = target_bitrate;
                                    unsupported_bitrate = None;
                                }
                                Err(CodecError::BitrateUpdateDeferred) => {}
                                Err(error) => {
                                    if matches!(error, CodecError::BitrateUpdateUnsupported(_)) {
                                        unsupported_bitrate = Some(target_bitrate);
                                    } else {
                                        bitrate_retry_at = Instant::now() + Duration::from_secs(1);
                                    }
                                    diag_warn!("encoder", "ABR bitrate update {bitrate}->{target_bitrate} kbps rejected: {error}");
                                    eprintln!("encoder rejected ABR update: {error}");
                                }
                            }
                        }
                        if let Some(newer) = worker_channel.take_pending() {
                            if in_hand.replace(newer).is_some() {
                                shared.dropped_frames.fetch_add(1, Relaxed);
                            }
                        }
                        if let Some(frame) = &in_hand {
                            if frame.generation != generation {
                                in_hand = None;
                                continue;
                            }
                            let now = Instant::now();
                            if stale_outputs != 0
                                || submitted_idr.is_some()
                                || shared.is_tx_backpressured(now)
                                || (!frame.sharp && shared.is_idr_guarded(now))
                            {
                                // Keep polling WMF while the sender drains its pending frame
                                // or the client finishes decoding a freshly sent IDR.
                                thread::sleep(Duration::from_millis(1));
                                continue;
                            }
                            let idr = shared.idr_for_submission(generation, require_idr, now);
                            if shared.paused.load(SeqCst)
                                || shared.generation.load(SeqCst) != generation
                            {
                                continue;
                            }
                            if idr.is_some() {
                                // Associate completion only with the output of this submission.
                                if in_flight != 0 {
                                    thread::sleep(Duration::from_millis(1));
                                    continue;
                                }
                                encoder.force_keyframe();
                            }
                            if frame.sharp {
                                encoder.trigger_static_sharp();
                            }
                            let accepted = encoder
                                .try_submit(&frame.surface, frame.timestamp)
                                .context("submitting an NV12 surface to the hardware encoder")?;
                            let warnings = encoder.tuning_warnings();
                            for warning in &warnings[logged_warnings..] {
                                diag_warn!("encoder", "{warning}");
                            }
                            logged_warnings = warnings.len();
                            if accepted {
                                in_hand = None;
                                in_flight += 1;
                                if idr.as_ref().is_some_and(|attempt| attempt.repair) {
                                    shared.repair_submitted(generation, now);
                                }
                                submitted_idr = idr;
                            } else {
                                thread::sleep(Duration::from_millis(1));
                            }
                        }
                        worker_channel.wait_timeout(Duration::from_micros(500));
                    }
                    Ok(())
                })();
                report_latencies(&mut latencies, &mut samples);
                if let Err(error) = result {
                    worker_channel.set_error(format!("{error:#}"));
                }
            })?;
        match init_rx.recv() {
            Ok(Ok((info, graphics))) => Ok((
                Self {
                    channel,
                    thread: Some(thread),
                },
                info,
                graphics,
            )),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                anyhow::bail!("encode worker exited during initialization")
            }
        }
    }

    fn submit_latest(
        &self,
        surface: Nv12Surface,
        timestamp: u64,
        sharp: bool,
        generation: u32,
    ) -> bool {
        self.channel.submit_latest(PendingEncode {
            surface,
            timestamp,
            sharp,
            generation,
        })
    }

    fn check_error(&self) -> Result<()> {
        self.channel.check_error()
    }
}

impl Drop for EncodeWorker {
    fn drop(&mut self) {
        self.channel.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn build_encoder_info(
    encoder: &WmfHardwareEncoder,
    codec_policy: CodecPolicy,
    client_codecs: &[CodecId],
) -> ActiveEncoderInfo {
    let codec = encoder.codec();
    let tier = encoder.tier();
    let mut fallback_notes = encoder.fallback_notes().to_vec();
    let preferred = codec_policy.codec_preference.codecs()[0];
    if codec != preferred && client_codecs.contains(&preferred) {
        fallback_notes.push(format!("首选编码 {preferred:?} 未生效，已使用 {codec:?}"));
    }
    if tier == CodecTier::CpuSoftware
        && codec_policy.acceleration_priority != AccelerationPriority::SoftwareOnly
        && fallback_notes.is_empty()
    {
        fallback_notes.push("硬件编码器不可用，已使用 CPU 软件编码".into());
    }
    ActiveEncoderInfo {
        name: encoder.name().into(),
        codec,
        tier,
        adapter_name: encoder.adapter_name().map(str::to_owned),
        zero_copy: encoder.zero_copy(),
        rate_control: encoder.rate_control().into(),
        tuning_warnings: encoder.tuning_warnings().to_vec(),
        fallback_notes,
    }
}

fn report_latencies(latencies: &mut VecDeque<f64>, samples: &mut u32) {
    if latencies.is_empty() {
        return;
    }
    let slice = latencies.make_contiguous();
    slice.sort_by(f64::total_cmp);
    let percentile = |p| slice[(slice.len() * p as usize).div_ceil(100) - 1];
    println!(
        "encoded frames={} samples={} encode_ms P50={:.3} P95={:.3} Max={:.3}",
        *samples,
        slice.len(),
        percentile(50),
        percentile(95),
        percentile(100)
    );
    latencies.clear();
    *samples = 0;
}

/// Drops the previous active resource before invoking the recovery builder so
/// single-session hardware encoder quotas are released before reopening.
fn replace_after_drop<T>(slot: &mut Option<T>, rebuild: impl FnOnce() -> Result<T>) -> Result<()> {
    *slot = None;
    *slot = Some(rebuild()?);
    Ok(())
}

struct ActivePipeline {
    capture: Capture,
    converter: GpuColorConverter,
    encoder: EncodeWorker,
}

struct Pipeline {
    active: Option<ActivePipeline>,
    config: EncoderConfig,
    codec: CodecId,
    codec_policy: CodecPolicy,
    info: ActiveEncoderInfo,
    period: Duration,
    last_cursor: Option<Arc<CursorShape>>,
}

impl Pipeline {
    fn new(
        source: Source,
        handle: &VirtualDisplayHandle,
        config: EncoderConfig,
        codec_policy: CodecPolicy,
        client_codecs: &[CodecId],
        shared: &Arc<Shared>,
    ) -> Result<(Self, Option<DisplayOutput>)> {
        match source {
            Source::Desktop => {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    anyhow::ensure!(!shared.stopped.load(Relaxed), "capture startup cancelled");
                    let captured = (|| {
                        let outputs = display_outputs()?;
                        let output = capture_output(handle, &outputs)?;
                        let capture =
                            DesktopCapture::for_display_name(&output.handle.gdi_device_name)?;
                        anyhow::ensure!(
                            capture_bounds(&capture) == output.handle.virtual_bounds,
                            "DXGI/CCD bounds differ during capture startup"
                        );
                        Ok((capture, output.clone()))
                    })();
                    let attempt = match captured {
                        Ok((capture, output)) => {
                            let (active, info) = Self::open_desktop(
                                capture,
                                config,
                                codec_policy,
                                client_codecs,
                                shared,
                            )?;
                            // The desktop can move during encoder initialization as well.
                            (|| {
                                let outputs = display_outputs()?;
                                let live = capture_output(handle, &outputs)?;
                                anyhow::ensure!(
                                    live.handle == output.handle,
                                    "display target moved during encoder startup"
                                );
                                Ok((
                                    Self::from_active(active, info, config, codec_policy),
                                    Some(live.clone()),
                                ))
                            })()
                        }
                        Err(error) => Err(error),
                    };
                    match attempt {
                        Ok(started) => return Ok(started),
                        Err(error) if Instant::now() >= deadline => return Err(error),
                        Err(_) => thread::sleep(Duration::from_millis(50)),
                    }
                }
            }
            Source::Synthetic => {
                let (encoder, info, graphics) = EncodeWorker::start(
                    EncodeTarget::Synthetic,
                    config,
                    codec_policy,
                    client_codecs.to_vec(),
                    shared.clone(),
                )?;
                let pattern = Pattern::new(&graphics, config.size)?;
                let converter =
                    GpuColorConverter::new(graphics, config.size, config.size, config.fps)?;
                Ok((
                    Self::from_active(
                        ActivePipeline {
                            capture: Capture::Synthetic(pattern),
                            converter,
                            encoder,
                        },
                        info,
                        config,
                        codec_policy,
                    ),
                    None,
                ))
            }
        }
    }

    fn open_desktop(
        capture: DesktopCapture,
        config: EncoderConfig,
        codec_policy: CodecPolicy,
        client_codecs: &[CodecId],
        shared: &Arc<Shared>,
    ) -> Result<(ActivePipeline, ActiveEncoderInfo)> {
        let desc = capture.description();
        anyhow::ensure!(
            desc.Rotation == DXGI_MODE_ROTATION_IDENTITY,
            "DXGI output is rotated"
        );
        let input = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        if input != config.size {
            diag_warn!(
                "capture",
                "capture input size {}x{} differs from encoder output {}x{}",
                input.0,
                input.1,
                config.size.0,
                config.size.1
            );
        }
        let (encoder, info, graphics) = EncodeWorker::start(
            EncodeTarget::Desktop(capture.graphics().clone()),
            config,
            codec_policy,
            client_codecs.to_vec(),
            shared.clone(),
        )?;
        let converter = GpuColorConverter::new(graphics, input, config.size, config.fps)?;
        Ok((
            ActivePipeline {
                capture: Capture::Desktop(Box::new(capture)),
                converter,
                encoder,
            },
            info,
        ))
    }

    fn from_active(
        active: ActivePipeline,
        info: ActiveEncoderInfo,
        config: EncoderConfig,
        codec_policy: CodecPolicy,
    ) -> Self {
        Self {
            active: Some(active),
            config,
            codec: info.codec,
            codec_policy,
            info,
            period: Duration::from_secs_f64(1. / f64::from(config.fps)),
            last_cursor: None,
        }
    }

    fn shutdown(&mut self) {
        self.active = None;
    }

    fn encode(
        &mut self,
        shared: &Arc<Shared>,
        cursor: &watch::Sender<Option<CursorUpdate>>,
        capture_status: &watch::Sender<CaptureState>,
        encoder_status: &watch::Sender<Option<ActiveEncoderInfo>>,
        output: Option<&DisplayOutput>,
        clock: Clock,
    ) -> Result<()> {
        let mut next_frame = Instant::now();
        let mut latest = None::<(CapturedTexture, u64, bool)>;
        let mut last_texture = None::<CapturedTexture>;
        let mut next_redraw = Instant::now() + Duration::from_millis(250);
        let mut redraw_attempts = 0;
        let mut redraw = None::<(InitialRedraw, Instant)>;
        let mut synthetic_index = 0i32;
        let mut generation = shared.generation.load(SeqCst);
        let arrow = synthetic_cursor();
        while !shared.stopped.load(Relaxed) {
            if shared.paused.load(SeqCst) {
                redraw = None;
                thread::park_timeout(Duration::from_millis(20));
                continue;
            }
            let current_generation = shared.generation.load(SeqCst);
            if generation != current_generation {
                generation = current_generation;
                latest = None;
            }
            let mut update = None;
            let mut access_lost = false;
            let refresh = shared.capture_refresh.swap(false, SeqCst);
            if !refresh {
                let active = self.active.as_mut().context("video pipeline unavailable")?;
                active.encoder.check_error()?;
                match &mut active.capture {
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
                            last_texture = Some(texture.clone());
                            latest = Some((texture, capture_ts_us, true));
                        }
                        CaptureEvent::CursorOnly(cursor) => update = Some(cursor),
                        CaptureEvent::FrameDropped { cursor } => update = cursor,
                        CaptureEvent::AccessLost => access_lost = true,
                        CaptureEvent::Idle => {}
                    },
                    Capture::Synthetic(pattern) if Instant::now() >= next_frame => {
                        let now = Instant::now();
                        let seq = synthetic_index as u16;
                        update = Some(CursorUpdate {
                            x_norm: seq.wrapping_mul(401),
                            y_norm: seq.wrapping_mul(557),
                            visible: true,
                            shape_id: Some(arrow.id),
                            shape: Some(arrow.clone()),
                        });
                        if !shared.is_tx_backpressured(now) && !shared.is_idr_guarded(now) {
                            pattern.render(synthetic_index);
                            if let Some(surface) = active.converter.convert(&pattern.texture)? {
                                active.encoder.submit_latest(
                                    surface,
                                    clock.micros()?,
                                    false,
                                    generation,
                                );
                            }
                        }
                        synthetic_index = synthetic_index.wrapping_add(1);
                        let period = shared.effective_period().max(self.period);
                        next_frame = (next_frame + period).max(now);
                    }
                    Capture::Synthetic(_) => {}
                }
            }
            if access_lost || refresh {
                if !access_lost && refresh {
                    let unchanged_bounds = output.and_then(|original| {
                        let active = self.active.as_ref()?;
                        let Capture::Desktop(capture) = &active.capture else {
                            return None;
                        };
                        let current = capture_bounds(capture);
                        let outputs = display_outputs().ok()?;
                        let live = resolve_capture_output(original, &outputs).ok()?;
                        (live.handle.virtual_bounds == current).then_some(current)
                    });
                    if let Some(bounds) = unchanged_bounds {
                        capture_status.send_if_modified(|state| {
                            if shared.capture_refresh.load(SeqCst) {
                                return false;
                            }
                            *state = CaptureState::Ready(bounds);
                            true
                        });
                        continue;
                    }
                }
                diag_warn!(
                    "capture",
                    "rebuilding desktop capture access_lost={access_lost} position_refresh={refresh}"
                );
                redraw = None;
                last_texture = None;
                latest = None;
                shared.recovery_released.store(false, SeqCst);
                shared.begin_generation();
                cursor.send_replace(None);
                capture_status.send_replace(CaptureState::Recovering);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !shared.recovery_released.load(SeqCst) {
                    if shared.stopped.load(Relaxed) {
                        return Ok(());
                    }
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "timed out releasing input for DXGI recovery"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                let bounds =
                    self.recover(output.context("missing capture display identity")?, shared)?;
                diag_info!(
                    "capture",
                    "DXGI AccessLost recovery complete bounds={bounds:?}"
                );
                next_redraw = Instant::now() + Duration::from_millis(250);
                redraw_attempts = 0;
                encoder_status.send_replace(Some(self.info.clone()));
                capture_status.send_if_modified(|state| {
                    // A second move can arrive while DXGI is reopening the output.
                    if shared.capture_refresh.load(SeqCst) {
                        return false;
                    }
                    *state = CaptureState::Ready(bounds);
                    true
                });
                continue;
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
            let now = Instant::now();
            if redraw
                .as_ref()
                .is_some_and(|(_, deadline)| now >= *deadline)
                || last_texture.is_some()
            {
                redraw = None;
            }
            if output.is_some_and(|output| !output.physical)
                && last_texture.is_none()
                && redraw_attempts < 2
                && now >= next_redraw
            {
                if let CaptureState::Ready(bounds) = *capture_status.borrow() {
                    match InitialRedraw::show(bounds) {
                        // Give DWM a chance to compose while DXGI polling continues.
                        Ok(window) => redraw = Some((window, now + Duration::from_millis(50))),
                        Err(error) => {
                            diag_warn!("capture", "initial desktop redraw failed: {error}")
                        }
                    }
                }
                redraw_attempts += 1;
                next_redraw = now + Duration::from_secs(1);
            }
            if latest.is_none() {
                if let Some(texture) = last_texture
                    .as_ref()
                    .filter(|_| shared.needs_static_frame(now))
                {
                    latest = Some((texture.clone(), clock.micros()?, false));
                }
            }
            let urgent_idr = shared.pending_idr().is_some();
            let can_submit_video = (now >= next_frame || urgent_idr)
                && latest.is_some()
                && !shared.is_tx_backpressured(now)
                && (latest.as_ref().is_some_and(|(_, _, sharp)| *sharp)
                    || !shared.is_idr_guarded(now));
            if can_submit_video {
                let (texture, timestamp, sharp) = latest.take().unwrap();
                let active = self.active.as_mut().context("video pipeline unavailable")?;
                if let Some(surface) = active
                    .converter
                    .convert(texture.texture())
                    .context("converting the acquired desktop surface to NV12")?
                {
                    if active
                        .encoder
                        .submit_latest(surface, timestamp, sharp, generation)
                    {
                        shared.dropped_frames.fetch_add(1, Relaxed);
                    }
                    let period = shared.effective_period().max(self.period);
                    next_frame = (next_frame + period).max(now);
                } else {
                    latest = Some((texture, timestamp, sharp));
                }
            }
            thread::sleep(Duration::from_micros(500));
        }
        Ok(())
    }

    fn recover(&mut self, original: &DisplayOutput, shared: &Arc<Shared>) -> Result<RectI32> {
        let old_notes = self.info.fallback_notes.clone();
        let codec_policy = self.codec_policy;
        let codec = self.codec;
        let base_config = self.config;
        let mut recovered_info = None;
        let mut recovered_bounds = None;
        replace_after_drop(&mut self.active, || {
            let (active, info, bounds) = retry_capture(
                || {
                    let outputs = display_outputs()?;
                    let output = resolve_capture_output(original, &outputs)?;
                    let config = EncoderConfig {
                        bitrate_kbps: shared.bitrate.load(Relaxed),
                        ..base_config
                    };
                    let capture = DesktopCapture::for_display_name(&output.handle.gdi_device_name)?;
                    anyhow::ensure!(
                        capture_bounds(&capture) == output.handle.virtual_bounds,
                        "DXGI/CCD bounds differ after recovery"
                    );
                    let (active, info) =
                        Self::open_desktop(capture, config, codec_policy, &[codec], shared)?;
                    Ok((active, info, output.handle.virtual_bounds))
                },
                &shared.stopped,
            )?;
            recovered_info = Some(info);
            recovered_bounds = Some(bounds);
            Ok(active)
        })?;
        let mut info = recovered_info.expect("recovery info set on success");
        for note in old_notes {
            if !info.fallback_notes.contains(&note) {
                info.fallback_notes.push(note);
            }
        }
        self.info = info;
        Ok(recovered_bounds.expect("recovery bounds set on success"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_access_loss_retries_and_uses_fresh_bounds_for_the_same_display() {
        let mut output = DisplayOutput {
            handle: VirtualDisplayHandle {
                backend_id: "mtt-vdd".into(),
                adapter_luid: (1, 1),
                target_id: 1,
                gdi_device_name: "DISPLAY2".into(),
                virtual_bounds: RectI32 {
                    left: -640,
                    top: 0,
                    width: 640,
                    height: 400,
                },
            },
            friendly_name: String::new(),
            monitor_device_path: "monitor-path".into(),
            adapter_device_path: "adapter-path".into(),
            primary: false,
            physical: false,
            refresh_hz: (60, 1),
            orientation: Orientation::Landscape,
        };
        let original = output.clone();
        output.handle.virtual_bounds.top = -600;
        output.handle.gdi_device_name = "DISPLAY4".into();
        let live = capture_output(&original.handle, std::slice::from_ref(&output)).unwrap();
        assert_eq!(live.handle.virtual_bounds.top, -600);
        assert_eq!(live.handle.gdi_device_name, "DISPLAY4");
        output.handle.target_id = 7;
        output.handle.virtual_bounds.left = 1920;
        output.handle.virtual_bounds.top = -600;
        output.handle.virtual_bounds.width = 800;
        let outputs = [output];
        assert!(capture_output(&original.handle, &outputs).is_err());
        let mut attempts = 0;
        let start = Instant::now();
        let recovered = retry_capture(
            || {
                attempts += 1;
                anyhow::ensure!(attempts == 2, "DXGI access lost during the first reopen");
                resolve_capture_output(&original, &outputs)
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(attempts, 2);
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(recovered.handle.target_id, 7);
        assert_eq!(
            recovered.handle.virtual_bounds,
            RectI32 {
                left: 1920,
                top: -600,
                width: 800,
                height: 400
            }
        );
        let mut rotated = outputs;
        rotated[0].orientation = Orientation::Portrait;
        assert!(resolve_capture_output(&original, &rotated).is_err());
    }

    fn encoded(idr: bool) -> EncodedFrame {
        EncodedFrame {
            codec: CodecId::H264,
            annex_b: Vec::new(),
            capture_ts_us: 0,
            idr,
            static_sharp: false,
            encode_latency: Duration::ZERO,
        }
    }

    #[test]
    fn pre_encode_backpressure_preserves_one_transmit_slot() {
        let shared = Shared::new(0, 12_000, (1920, 1200), 60);
        let now = Instant::now();
        shared.idr_completed.store(1, SeqCst);
        assert!(!shared.is_tx_backpressured(now));

        shared.push(encoded(true), 0, None);
        assert!(shared.is_tx_backpressured(now));
        shared.request_idr();
        assert!(!shared.is_tx_backpressured(now));

        let (_, sending) = shared.take_for_send().unwrap();
        assert!(!shared.is_tx_backpressured(now));
        shared.push(encoded(false), 0, None);
        assert!(shared.is_tx_backpressured(now));
        drop(sending);
        assert!(!shared.tx_in_flight.load(Relaxed));
        assert!(!shared.is_tx_backpressured(now));
    }

    #[test]
    fn discontinuity_idr_waits_for_cooldown_and_an_idle_sender() {
        let shared = Shared::new(0, 12_000, (1920, 1200), 60);
        let now = Instant::now();
        shared.idr_completed.store(1, SeqCst);
        assert_eq!(shared.frames.lock().unwrap().push(encoded(true), now), 0);
        let (_, sending) = shared.take_for_send().unwrap();
        shared.discontinuity();

        let due = now + MIN_DISCONTINUITY_IDR_INTERVAL;
        assert!(shared.idr_for_submission(0, false, due).is_none());
        drop(sending);
        for elapsed_ms in [0, 16, 32, 799] {
            let tick = now + Duration::from_millis(elapsed_ms);
            assert!(shared.idr_for_submission(0, false, tick).is_none());
            assert!(shared.is_tx_backpressured(tick));
            assert_eq!(shared.frames.lock().unwrap().push(encoded(false), tick), 1);
        }
        shared.request_idr();
        assert!(!shared.is_tx_backpressured(now));
        shared.idr_completed.store(2, SeqCst);
        assert!(shared.idr_for_submission(0, false, due).unwrap().repair);
        assert!(!shared.is_tx_backpressured(due));
        shared.repair_submitted(0, due);
        let next = due + Duration::from_millis(16);
        assert!(shared.idr_for_submission(0, false, next).is_none());
        assert!(shared.needs_static_frame(next));
        let mut queue = shared.frames.lock().unwrap();
        assert_eq!(queue.push(encoded(true), due), 0);
        assert!(!queue.awaiting_idr);
    }

    #[test]
    fn resumed_generation_keeps_its_idr_request_until_current_idr_output() {
        let shared = Shared::new(0, 12_000, (1920, 1200), 60);
        let now = Instant::now();
        let old_attempt = shared.idr_for_submission(0, true, now).unwrap();
        shared.begin_generation();
        assert!(shared.idr_for_submission(0, true, now).is_none());
        shared.push(encoded(true), 0, old_attempt.request);
        assert!(shared.take_for_send().is_none());

        let resumed = shared.idr_for_submission(1, true, now).unwrap();
        assert_eq!(resumed.request, shared.pending_idr());
        assert_ne!(resumed.request, old_attempt.request);
        assert!(shared.needs_static_frame(now));
        shared.push(encoded(false), 1, resumed.request);
        assert_eq!(shared.pending_idr(), resumed.request);

        shared.request_idr();
        shared.push(encoded(true), 1, resumed.request);
        let newer = shared.idr_for_submission(1, false, now).unwrap();
        assert_ne!(newer.request, resumed.request);
        shared.push(encoded(true), 1, newer.request);
        assert!(!shared.needs_static_frame(now));
        assert!(shared.idr_for_submission(1, false, now).is_none());
        assert!(shared.idr_for_submission(1, true, now).is_some());
    }

    #[test]
    fn ids_are_consecutive_after_queue_drops_and_suppressed_frames() {
        let shared = Shared::new(20, 12_000, (1920, 1200), 60);
        shared.push(encoded(true), 0, None);
        shared.push(encoded(false), 0, None);
        shared.push(encoded(false), 0, None);
        let (frame, sending) = shared.take_for_send().unwrap();
        assert!(frame.idr);
        assert_eq!(shared.allocate_frame_id(), 20);
        drop(sending);

        shared.push(encoded(true), 0, None);
        let (_, sending) = shared.take_for_send().unwrap();
        assert_eq!(shared.allocate_frame_id(), 21);
        drop(sending);

        shared.push(encoded(false), 0, None);
        shared.push(encoded(false), 0, None);
        assert!(shared.take_for_send().is_none());
        assert_eq!(shared.next_frame_id.load(Relaxed), 22);
        assert_eq!(shared.metrics().dropped_frames, 4);
    }

    #[test]
    fn encode_channel_keeps_only_the_latest_frame_without_blocking() {
        let channel = EncodeChannel::new();
        assert!(!channel.submit_latest(1u32));
        assert!(channel.submit_latest(2u32));
        assert_eq!(channel.take_pending(), Some(2u32));
        assert_eq!(channel.take_pending(), None);
    }

    #[test]
    fn recovery_releases_single_session_quota_before_rebuilding() {
        struct SessionLease(Arc<AtomicU32>);
        impl Drop for SessionLease {
            fn drop(&mut self) {
                self.0.fetch_sub(1, SeqCst);
            }
        }

        let active_sessions = Arc::new(AtomicU32::new(1));
        let mut slot = Some(SessionLease(active_sessions.clone()));
        replace_after_drop(&mut slot, || {
            anyhow::ensure!(
                active_sessions.load(SeqCst) == 0,
                "previous hardware session was still active during rebuild"
            );
            active_sessions.fetch_add(1, SeqCst);
            Ok(SessionLease(active_sessions.clone()))
        })
        .unwrap();
        assert_eq!(active_sessions.load(SeqCst), 1);
        drop(slot);
        assert_eq!(active_sessions.load(SeqCst), 0);
    }

    #[test]
    fn pacer_backs_off_on_usb_force_idr_after_warmup_and_ignores_lan_and_startup() {
        let start = Instant::now();
        let mut pacer = FramePacer::new((2880, 1800), 120, start);
        assert_eq!(pacer.pace_fps_x10(), 1200);

        // Routine startup ForceIdrReq before first IDR or warmup must not throttle.
        let (before, after, applied, _) = pacer.note_client_idr_request(true, false, start);
        assert!(!applied);
        assert_eq!((before, after), (1200, 1200));

        pacer.note_idr_sent(start);
        let (_, _, applied, _) =
            pacer.note_client_idr_request(true, false, start + Duration::from_millis(500));
        assert!(!applied);

        let warmed = start + PACER_WARMUP_DURATION;
        // LAN ForceIdrReq (even with zero prior telemetry) must not throttle pacing.
        let (before, after, applied, _) = pacer.note_client_idr_request(false, false, warmed);
        assert!(!applied);
        assert_eq!((before, after), (1200, 1200));

        // Already-pending IDR must not double-backoff.
        let (_, _, applied, _) = pacer.note_client_idr_request(true, true, warmed);
        assert!(!applied);

        // USB ForceIdrReq after warmup backs off immediately, debounces rapid repeats,
        // and respects the 30 FPS floor.
        pacer.update_telemetry(12_000, 0, 900, warmed);
        let (before, after, applied, decode_us) =
            pacer.note_client_idr_request(true, false, warmed);
        assert!(applied);
        assert_eq!(decode_us, 12_000);
        assert!(after < before);
        assert!(pacer.effective_period() >= Duration::from_millis(11));

        // Within 500 ms debounce window, a second PLI does not multi-step.
        let (_, after_debounced, applied, _) =
            pacer.note_client_idr_request(true, false, warmed + Duration::from_millis(200));
        assert!(!applied);
        assert_eq!(after_debounced, after);

        let mut now = warmed;
        for _ in 0..10 {
            now += Duration::from_millis(600);
            pacer.note_client_idr_request(true, false, now);
        }
        assert_eq!(
            pacer.effective_period(),
            Duration::from_micros(PACER_MAX_PERIOD_US)
        );
        assert_eq!(pacer.pace_fps_x10(), 300);

        // Generation reset clears backoff state cleanly.
        pacer.reset_generation(now + Duration::from_secs(1));
        assert_eq!(pacer.pace_fps_x10(), 1200);
    }

    #[test]
    fn pacer_proactively_backs_off_on_high_decode_and_rejects_freeze_false_recovery() {
        let start = Instant::now();
        let mut pacer = FramePacer::new((2880, 1800), 90, start);
        assert_eq!(pacer.pace_fps_x10(), 900);

        // 24 ms decode latency exceeds 1.5x of 11.1 ms (90 Hz) -> proactively step to ~18 ms (~55 FPS).
        let (before, after) = pacer.update_telemetry(24_000, 0, 800, start);
        assert_eq!(before, 900);
        assert!(
            (500..600).contains(&after),
            "unexpected paced fps_x10={after}"
        );
        let backed_off = pacer.effective_period();

        // After the 4s hold window, repeated decode_avg_us == 0 under high tx_fps (500ms freeze)
        // must NOT trigger recovery.
        let mut now = start + PACER_HOLD_DURATION + Duration::from_millis(200);
        for _ in 0..30 {
            now += Duration::from_millis(200);
            pacer.update_telemetry(0, 0, 750, now);
        }
        assert_eq!(pacer.effective_period(), backed_off);

        // A single isolated empty 200 ms bucket during active decoding does not wipe progress.
        for i in 0..PACER_RECOVERY_TICKS {
            now += Duration::from_millis(200);
            if i == 5 {
                pacer.update_telemetry(0, 0, 120, now);
                now += Duration::from_millis(200);
            }
            pacer.update_telemetry(9_000, 0, 550, now);
        }
        assert!(pacer.effective_period() < backed_off);
    }

    #[test]
    fn post_idr_guard_blocks_non_idr_atomically_and_yields_to_urgent_idr() {
        let start = Instant::now();
        let shared = Shared::new(0, 80_000, (2880, 1800), 120);
        shared.idr_completed.store(1, SeqCst);

        // Default hi-res guard without decode telemetry is clamped to 24 ms.
        shared.note_idr_sent(start);
        let until = shared.idr_guard_until(start).unwrap();
        assert_eq!(
            until.duration_since(start),
            Duration::from_micros(POST_IDR_MIN_GUARD_HI_RES_US)
        );
        assert!(shared.is_idr_guarded(start + Duration::from_millis(20)));
        assert!(!shared.is_idr_guarded(start + Duration::from_millis(25)));

        // Non-IDR frame queued while guard is active returns GuardedUntil without popping.
        shared.push(encoded(false), 0, None);
        assert!(matches!(
            shared.take_for_send_or_guard(start + Duration::from_millis(10)),
            SendSlot::GuardedUntil(deadline) if deadline == until
        ));
        // Once guard expires, the same queued non-IDR is popped cleanly.
        assert!(matches!(
            shared.take_for_send_or_guard(start + Duration::from_millis(25)),
            SendSlot::Ready(frame, _) if !frame.idr
        ));

        // High decode latency (28 ms) expands guard to 1.25x = 35 ms (within 38 ms cap).
        let t2 = start + Duration::from_secs(1);
        let report = TelemetryReport {
            rtt_us: 3_000,
            jitter_us: 0,
            loss_permille: 0,
            fec_recovered: 0,
            decode_avg_us: 28_000,
            render_avg_us: 0,
            rx_fps_x10: 600,
            rx_kbps: 40_000,
            queue_depth: 0,
            flags: 0,
        };
        shared.update_client_telemetry(&report, 600, t2);
        shared.note_idr_sent(t2);
        let until2 = shared.idr_guard_until(t2).unwrap();
        assert_eq!(until2.duration_since(t2), Duration::from_millis(35));

        // A newly pushed IDR bypasses the guard immediately in take_for_send_or_guard.
        shared.push(encoded(true), 0, None);
        assert!(matches!(
            shared.take_for_send_or_guard(t2 + Duration::from_millis(5)),
            SendSlot::Ready(frame, _) if frame.idr
        ));

        // Urgent IDR request bypasses is_idr_guarded.
        assert!(shared.is_idr_guarded(t2 + Duration::from_millis(5)));
        shared.request_idr();
        assert!(!shared.is_idr_guarded(t2 + Duration::from_millis(5)));

        // Generation reset clears any previous guard immediately.
        shared.begin_generation();
        assert!(shared
            .idr_guard_until(t2 + Duration::from_millis(5))
            .is_none());
    }
}
