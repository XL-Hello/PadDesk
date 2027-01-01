#[cfg(windows)]
#[path = "../gpu_pattern.rs"]
mod gpu_pattern;

#[cfg(windows)]
mod windows_bench {
    use std::{
        error::Error,
        thread,
        time::{Duration, Instant},
    };

    use crate::gpu_pattern::GpuPattern;
    use paddesk_capture::{adapters, CaptureEvent, DesktopCapture, GraphicsDevice};
    use paddesk_codec::{
        inspect_annex_b, probe_hardware_encoders, CodecId, EncodedFrame, EncoderConfig,
        GpuColorConverter, VideoEncoder, WmfHardwareEncoder,
    };

    const FRAMES: usize = 120;
    const FPS: u32 = 60;
    const TIMEOUT: Duration = Duration::from_secs(5);
    type Result<T> = std::result::Result<T, Box<dyn Error>>;

    pub fn run() -> Result<()> {
        let mut intel = None;
        for adapter in adapters()? {
            // SAFETY: this is a live enumerated adapter; GetDesc1 copies its description.
            let desc = unsafe { adapter.GetDesc1()? };
            if desc.VendorId == 0x8086 {
                let name = String::from_utf16_lossy(&desc.Description);
                if intel.is_none() || name.trim_end_matches('\0') == "Intel(R) Graphics" {
                    intel = Some((adapter, desc, name.trim_end_matches('\0').to_owned()));
                }
            }
        }
        let (adapter, desc, name) = intel.ok_or("DXGI showed no Intel GPU")?;
        let graphics = GraphicsDevice::on_adapter(&adapter)?;
        println!(
            "Adapter: {name} (vendor={:#06x}, device={:#06x}, LUID={:08x}:{:08x})",
            desc.VendorId, desc.DeviceId, desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart,
        );
        let mut available = Vec::new();
        for codec in [CodecId::Hevc, CodecId::H264] {
            let system = probe_hardware_encoders(None, codec)?;
            let matched = probe_hardware_encoders(Some(graphics.adapter_luid()), codec)?;
            let names = |items: Vec<paddesk_codec::EncoderInfo>| {
                items
                    .into_iter()
                    .map(|info| info.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            println!("MFTEnumEx {codec:?}, system hardware: {}", names(system));
            if matched.is_empty() {
                println!("Intel {codec:?}: unavailable (no adapter-matched MFT)");
            } else {
                println!("Intel {codec:?}: {}", names(matched));
                available.push(codec);
            }
        }

        let mut capture = match DesktopCapture::on_device(graphics.clone(), None) {
            Ok(capture) => {
                let mode = capture.description().ModeDesc;
                println!("DXGI desktop source: {}x{}", mode.Width, mode.Height);
                Some(capture)
            }
            Err(err) => {
                println!(
                    "DXGI desktop duplication unavailable ({err}); using a synthetic GPU pattern"
                );
                None
            }
        };
        let mut failed = !available.contains(&CodecId::H264);
        for codec in available {
            for size in [(1920, 1200), (2880, 1800)] {
                if let Err(err) = bench(&graphics, &mut capture, codec, size) {
                    eprintln!("{codec:?} {}x{}@{FPS}: {err}", size.0, size.1);
                    failed = true;
                }
            }
        }
        if failed {
            return Err("one or more required hardware benchmark cases failed".into());
        }
        Ok(())
    }

    fn bench(
        graphics: &GraphicsDevice,
        capture: &mut Option<DesktopCapture>,
        codec: CodecId,
        size: (u32, u32),
    ) -> Result<()> {
        let config = EncoderConfig {
            size,
            fps: FPS,
            bitrate_kbps: 30_000,
            max_bitrate_kbps: None,
            gop_secs: None,
        };
        let mut encoder = WmfHardwareEncoder::new(graphics.clone(), codec, config)?;
        println!(
            "{codec:?} {}x{}@{FPS}: {} (async={}, rate_control={})",
            size.0,
            size.1,
            encoder.name(),
            encoder.is_async(),
            encoder.rate_control(),
        );
        for warning in encoder.tuning_warnings() {
            println!("  Driver rejected optional tuning: {warning}");
        }

        let input_size = capture.as_ref().map_or(size, |capture| {
            let mode = capture.description().ModeDesc;
            (mode.Width, mode.Height)
        });
        let mut converter = GpuColorConverter::new(graphics.clone(), input_size, size, FPS)?;
        let pattern = GpuPattern::new(graphics, input_size)?;
        let mut frames = Vec::with_capacity(FRAMES);
        let mut desktop_frames = 0;
        let start = Instant::now();
        for frame in 0..FRAMES {
            let deadline =
                start + Duration::from_nanos(frame as u64 * 1_000_000_000 / u64::from(FPS));
            poll_until(&mut encoder, &mut frames, deadline)?;

            let (captured, capture_ts_us) = match capture
                .as_mut()
                .map(|capture| capture.acquire_next_frame(0))
                .transpose()?
            {
                Some(CaptureEvent::Frame {
                    texture,
                    capture_ts_us,
                    ..
                }) => {
                    desktop_frames += 1;
                    (Some(texture), capture_ts_us)
                }
                Some(CaptureEvent::AccessLost) => {
                    return Err("DXGI lost desktop access during benchmarking".into())
                }
                _ => {
                    pattern.render(frame);
                    (None, start.elapsed().as_micros() as u64)
                }
            };
            let source = captured
                .as_ref()
                .map_or(&pattern.texture, |texture| texture.texture());
            let limit = Instant::now() + TIMEOUT;
            let nv12 = loop {
                if let Some(surface) = converter.convert(source)? {
                    break surface;
                }
                retry(&mut encoder, &mut frames, limit, "no recycled NV12 surface")?;
            };
            if frame == 60 {
                encoder.force_keyframe();
            }
            if frame == 90 {
                encoder.trigger_static_sharp();
            }
            if frame == 30 {
                encoder.set_bitrate_kbps(28_000)?;
            }
            while !encoder.try_submit(&nv12, capture_ts_us)? {
                retry(&mut encoder, &mut frames, limit, "MFT did not accept input")?;
            }
        }
        let limit = Instant::now() + TIMEOUT;
        while frames.len() < FRAMES {
            retry(
                &mut encoder,
                &mut frames,
                limit,
                "MFT did not return all 120 frames",
            )?;
        }
        let wall_fps = (FRAMES - 1) as f64 / start.elapsed().as_secs_f64();
        let bytes = frames
            .iter()
            .map(|frame| frame.annex_b.len())
            .sum::<usize>();
        let bitrate_mbps = (bytes as f64 * 8.0 * f64::from(FPS)) / (FRAMES as f64 * 1_000_000.0);
        let mut latency = frames
            .iter()
            .map(|frame| frame.encode_latency.as_secs_f64() * 1000.0)
            .collect::<Vec<_>>();
        latency.sort_by(f64::total_cmp);
        let percentile = |percent: usize| latency[(latency.len() * percent).div_ceil(100) - 1];
        let idrs = frames.iter().filter(|frame| frame.idr).count();
        let sharp = frames.iter().filter(|frame| frame.static_sharp).count();
        let valid = frames.iter().try_fold(true, |valid, frame| {
            let info = inspect_annex_b(codec, &frame.annex_b)?;
            Ok::<_, paddesk_codec::AnnexBError>(
                valid && info.idr == frame.idr && (!info.idr || info.parameter_sets_before_video),
            )
        })?;
        println!(
            "  frames={} desktop={} synthetic={} wall_fps={wall_fps:.2} encode_ms P50={:.3} P95={:.3} Max={:.3} avg_bitrate={bitrate_mbps:.3} Mb/s IDRs={idrs} parameter_sets_valid={valid} static_sharp={sharp}",
            frames.len(), desktop_frames, FRAMES - desktop_frames,
            percentile(50), percentile(95), percentile(100),
        );
        println!("  Zero-copy input: GPU desktop CopyResource or GPU pattern -> VideoProcessorBlt -> MFCreateDXGISurfaceBuffer; only compressed output read by CPU");
        if frames.len() != FRAMES
            || !valid
            || sharp != 1
            || ![0, 60, 90].iter().all(|&index| frames[index].idr)
            || !frames[90].static_sharp
        {
            return Err(
                "unexpected frame count, forced IDR, static refresh or Annex-B headers".into(),
            );
        }
        Ok(())
    }

    fn collect(encoder: &mut WmfHardwareEncoder, frames: &mut Vec<EncodedFrame>) -> Result<()> {
        while let Some(frame) = encoder.poll_output()? {
            frames.push(frame);
        }
        Ok(())
    }

    fn poll_until(
        encoder: &mut WmfHardwareEncoder,
        frames: &mut Vec<EncodedFrame>,
        deadline: Instant,
    ) -> Result<()> {
        loop {
            collect(encoder, frames)?;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(Duration::from_micros(400)));
        }
    }

    fn retry(
        encoder: &mut WmfHardwareEncoder,
        frames: &mut Vec<EncodedFrame>,
        limit: Instant,
        message: &'static str,
    ) -> Result<()> {
        collect(encoder, frames)?;
        if Instant::now() >= limit {
            return Err(message.into());
        }
        thread::sleep(Duration::from_micros(400));
        Ok(())
    }
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match windows_bench::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("qsv-bench: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("qsv-bench requires a Windows D3D11 device and Media Foundation");
    std::process::ExitCode::FAILURE
}
