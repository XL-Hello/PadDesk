use std::{error::Error, sync::Mutex, thread};

use paddesk_capture::adapters;
use windows::Win32::{
    Graphics::{
        Direct3D11::*,
        Dxgi::{Common::*, DXGI_ADAPTER_FLAG_SOFTWARE},
    },
    System::Variant::VariantClear,
};

use super::*;
use crate::{annex_b_units, gpu_pattern::GpuPattern, inspect_annex_b, GpuColorConverter};

const FPS: u32 = 60;
const FRAMES: usize = 120;
const ABR_FRAME: usize = 30;
const FORCE_IDR_FRAME: usize = 60;
const SHARP_FRAME: usize = 90;

type TestResult<T = ()> = std::result::Result<T, Box<dyn Error>>;
static HARDWARE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn software_h264_encodes_staged_nv12_and_repeats_idr_headers() -> TestResult {
    let capabilities = probe_system_codec_capabilities()?;
    assert!(capabilities.software_codecs.contains(&CodecId::H264));
    let size = (640, 358);
    let mut encoder = WmfHardwareEncoder::open_synthetic_with_policy(
        CodecPolicy {
            acceleration_priority: AccelerationPriority::SoftwareOnly,
            ..CodecPolicy::default()
        },
        &[CodecId::H264],
        EncoderConfig {
            size,
            fps: FPS,
            bitrate_kbps: 2_000,
            max_bitrate_kbps: None,
            gop_secs: None,
        },
    )?;
    assert_eq!(encoder.tier(), CodecTier::CpuSoftware);
    assert!(!encoder.zero_copy());
    assert!(!encoder.is_async());
    println!(
        "{}: rate_control={}, warnings={:?}",
        encoder.name(),
        encoder.rate_control(),
        encoder.tuning_warnings()
    );
    let graphics = encoder.graphics().clone();
    let pattern = GpuPattern::new(&graphics, size)?;
    let mut converter = GpuColorConverter::new(graphics, size, size, FPS)?;
    let start = Instant::now();
    let mut total = 0;
    let mut idrs = 0;
    for index in 0..30 {
        if index == 10 {
            encoder.set_bitrate_kbps(1_800)?;
            encoder.force_keyframe();
        }
        if index == 20 {
            encoder.trigger_static_sharp();
        }
        pattern.render(index);
        let frame = converter
            .convert(&pattern.texture)?
            .expect("NV12 pool slot");
        assert!(encoder.try_submit(&frame, index as u64)?);
        let deadline = Instant::now() + ENCODER_PROGRESS_TIMEOUT;
        let frame = loop {
            if let Some(frame) = encoder
                .poll_output()
                .map_err(|error| format!("frame {index}: {error}"))?
            {
                break frame;
            }
            assert!(Instant::now() < deadline, "software MFT stalled");
            thread::yield_now();
        };
        let info = inspect_annex_b(CodecId::H264, &frame.annex_b)?;
        assert_eq!(frame.capture_ts_us, index as u64);
        if matches!(index, 0 | 10 | 20) {
            assert!(frame.idr, "expected requested IDR at frame {index}");
        }
        if frame.idr {
            assert!(info.parameter_sets_before_video);
            idrs += 1;
        }
        total += frame.annex_b.len();
    }
    println!(
        "{} {:?}: 30 H.264 frames, {idrs} IDR, {total} bytes, {:?}, {:?}",
        encoder.name(),
        encoder.tier(),
        start.elapsed(),
        encoder.tuning_warnings()
    );
    Ok(())
}

fn hardware_h264_target(gpus: &[SystemAdapter]) -> TestResult<Option<&SystemAdapter>> {
    for gpu in gpus {
        let (high, low) = gpu.info.luid;
        let luid = LUID {
            HighPart: high,
            LowPart: low,
        };
        match enumerate(Some(luid), CodecId::H264, true) {
            Ok(mfts) if !mfts.is_empty() => return Ok(Some(gpu)),
            Ok(_) => {}
            Err(error) if error.allows_fallback() => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

#[test]
fn staged_nv12_can_feed_a_separate_hardware_device() -> TestResult {
    let _hardware = HARDWARE_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let runtime = Rc::new(MfRuntime::new()?);
    let gpus = system_adapters()?;
    let Some(gpu) = hardware_h264_target(&gpus)? else {
        println!("separate-device transfer skipped: no registered hardware H.264 MFT");
        return Ok(());
    };
    let source = GraphicsDevice::on_adapter(&gpu.adapter)?;
    let target = GraphicsDevice::on_adapter(&gpu.adapter)?;
    assert_eq!(
        luid_pair(source.adapter_luid()),
        luid_pair(target.adapter_luid())
    );
    check_staged_transfer(source, target, &gpu.info, runtime)
}

#[test]
fn staged_nv12_can_feed_a_different_adapter_luid() -> TestResult {
    let _hardware = HARDWARE_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let runtime = Rc::new(MfRuntime::new()?);
    let gpus = system_adapters()?;
    let Some(target) = hardware_h264_target(&gpus)? else {
        println!("cross-LUID transfer skipped: no registered hardware H.264 MFT");
        return Ok(());
    };
    let Some(source) = gpus.iter().find(|gpu| gpu.info.luid != target.info.luid) else {
        println!("cross-LUID transfer skipped: only one hardware adapter LUID");
        return Ok(());
    };
    let source = GraphicsDevice::on_adapter(&source.adapter)?;
    let graphics = GraphicsDevice::on_adapter(&target.adapter)?;
    assert_ne!(
        luid_pair(source.adapter_luid()),
        luid_pair(graphics.adapter_luid())
    );
    check_staged_transfer(source, graphics, &target.info, runtime)
}

fn check_staged_transfer(
    source: GraphicsDevice,
    target: GraphicsDevice,
    info: &AdapterEncoderInfo,
    runtime: Rc<MfRuntime>,
) -> TestResult {
    assert_ne!(source.device(), target.device());
    let source_luid = luid_pair(source.adapter_luid());
    let target_luid = luid_pair(target.adapter_luid());
    let size = (640, 358);
    let mut encoder = WmfHardwareEncoder::open_candidate(
        source.clone(),
        EncoderTarget::Hardware {
            graphics: target,
            info,
        },
        CodecId::H264,
        EncoderConfig {
            size,
            fps: FPS,
            bitrate_kbps: 2_000,
            max_bitrate_kbps: None,
            gop_secs: None,
        },
        runtime,
    )?;
    assert!(!encoder.zero_copy());
    let pattern = GpuPattern::new(&source, size)?;
    let mut converter = GpuColorConverter::new(source, size, size, FPS)?;
    for index in 0..6 {
        pattern.render(index);
        let surface = converter
            .convert(&pattern.texture)?
            .ok_or("transfer input pool exhausted")?;
        let deadline = Instant::now() + ENCODER_PROGRESS_TIMEOUT;
        while !encoder.try_submit(&surface, index as u64)? {
            assert!(encoder.poll_output()?.is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        let output = loop {
            if let Some(output) = encoder.poll_output()? {
                break output;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(output.capture_ts_us, index as u64);
        let info = inspect_annex_b(CodecId::H264, &output.annex_b)?;
        if index == 0 {
            assert!(info.idr && info.parameter_sets_before_video);
        }
    }
    println!(
        "{}: 6 H.264 frames through staging and upload, source LUID {source_luid:?}, target LUID {target_luid:?}",
        encoder.name()
    );
    Ok(())
}

#[test]
fn hardware_gpu_encoding() {
    let _hardware = HARDWARE_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut failures = Vec::new();
    let mut tested = false;
    for adapter in adapters().expect("enumerate DXGI adapters") {
        // SAFETY: the enumerated adapter is live and GetDesc1 returns a value.
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(desc) => desc,
            Err(err) => {
                failures.push(format!("read DXGI adapter description: {err}"));
                continue;
            }
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let name = String::from_utf16_lossy(&desc.Description);
        let luid = desc.AdapterLuid;
        let adapter_label = format!(
            "{} (PCI {:04x}:{:04x}, LUID {:08x}:{:08x})",
            name.trim_end_matches('\0'),
            desc.VendorId,
            desc.DeviceId,
            luid.HighPart,
            luid.LowPart,
        );
        let mut registered = Vec::new();
        for codec in [CodecId::Hevc, CodecId::H264] {
            match probe_hardware_encoders(Some(luid), codec) {
                Ok(encoders) if encoders.is_empty() => {
                    println!("{adapter_label} {codec:?}: no registered hardware MFT");
                }
                Ok(_) => registered.push(codec),
                Err(err) => failures.push(format!("{adapter_label} {codec:?} MFT probe: {err}")),
            }
        }
        if registered.is_empty() {
            continue;
        }
        let graphics = match GraphicsDevice::on_adapter(&adapter) {
            Ok(graphics) => graphics,
            Err(err) => {
                failures.push(format!("{adapter_label} D3D11 device: {err}"));
                continue;
            }
        };

        tested = true;
        for codec in registered {
            for size in [(1920, 1200), (2880, 1800)] {
                let label = format!("{adapter_label} {codec:?} {}x{}@{FPS}", size.0, size.1);
                if let Err(err) = run_case(&graphics, codec, size, &label) {
                    failures.push(format!("{label}: {err}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    if !tested {
        println!("GPU encoding skipped: no adapter-matched HEVC or H.264 hardware MFT");
    }
}

#[test]
fn rtx_4060_ti_high_refresh_static_sharp() -> TestResult {
    let _hardware = HARDWARE_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for adapter in adapters()? {
        // SAFETY: the enumerated adapter remains live during GetDesc1.
        let desc = unsafe { adapter.GetDesc1()? };
        let name = String::from_utf16_lossy(&desc.Description);
        if desc.VendorId != 0x10de || !name.contains("RTX 4060 Ti") {
            continue;
        }
        let graphics = GraphicsDevice::on_adapter(&adapter)?;
        let size = (2880, 1800);
        let detail = (0..6)
            .map(|phase| detailed_desktop_texture(&graphics, size, phase))
            .collect::<TestResult<Vec<_>>>()?;
        let mut failures = Vec::new();
        for fps in [120, 60] {
            compare_converter_chroma(&graphics, &detail[0], size, fps)?;
            for codec in [CodecId::Hevc, CodecId::H264] {
                let config = EncoderConfig {
                    size,
                    fps,
                    bitrate_kbps: 100_000,
                    max_bitrate_kbps: Some(100_000),
                    gop_secs: None,
                };
                let starved_config = EncoderConfig {
                    bitrate_kbps: 26_000,
                    max_bitrate_kbps: Some(26_000),
                    ..config
                };
                if fps == 120 {
                    for (config, source_fps) in [(starved_config, 50), (config, 120)] {
                        if let Err(error) =
                            check_continuous_bitrate(&graphics, &detail, config, codec, source_fps)
                        {
                            failures.push(error.to_string());
                        }
                    }
                }
                let starved = benchmark_static_sharp(
                    &graphics,
                    &detail[0],
                    starved_config,
                    codec,
                    D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                )?;
                if fps == 120
                    && (starved.sharp.idr <= starved.normal.idr
                        || starved.sharp.coded_bytes <= starved.normal.coded_bytes)
                {
                    failures.push(format!(
                        "{codec:?}@{fps} with the 26 Mbps ceiling: StaticSharp {} B ({} coded) vs normal IDR {} B ({} coded)",
                        starved.sharp.idr, starved.sharp.coded_bytes, starved.normal.idr, starved.normal.coded_bytes,
                    ));
                }
                for usage in [
                    D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
                ] {
                    let sample =
                        benchmark_static_sharp(&graphics, &detail[0], config, codec, usage)?;
                    if sample.sharp.idr < sample.normal.idr
                        || sample.sharp.idr <= starved.normal.idr
                        || sample.sharp.coded_bytes < sample.normal.coded_bytes
                        || sample.sharp.coded_bytes <= starved.normal.coded_bytes
                    {
                        failures.push(format!(
                            "{codec:?}@{fps}: StaticSharp {} B vs normal {} B and starved {} B",
                            sample.sharp.idr, sample.normal.idr, starved.normal.idr
                        ));
                    }
                    if usage == D3D11_VIDEO_USAGE_OPTIMAL_SPEED {
                        let (p95, budget) = if fps == 120 {
                            (sample.sharp.pipeline_p95, 8.33)
                        } else {
                            (sample.sharp.encode_p95, 10.0)
                        };
                        if p95 >= budget {
                            failures.push(format!(
                                "{codec:?}@{fps}: P95 {p95:.3} ms exceeds {budget} ms"
                            ));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        return Ok(());
    }
    println!("RTX 4060 Ti benchmark skipped: adapter unavailable");
    Ok(())
}

fn compare_converter_chroma(
    graphics: &GraphicsDevice,
    source: &ID3D11Texture2D,
    size: (u32, u32),
    fps: u32,
) -> TestResult {
    // Read back the two untimed outputs to compare the NV12 chroma planes.
    let staging = transfer::texture(graphics, size, true)?;
    let convert = |usage| -> TestResult<Vec<u8>> {
        let mut converter =
            GpuColorConverter::with_usage(graphics.clone(), size, size, fps, usage)?;
        let surface = converter.convert(source)?.ok_or("NV12 pool slot missing")?;
        let mut pixels = Vec::new();
        transfer::readback(graphics, &surface, &staging, &mut pixels)?;
        Ok(pixels.split_off((size.0 * size.1) as usize))
    };
    let speed = convert(D3D11_VIDEO_USAGE_OPTIMAL_SPEED)?;
    let quality = convert(D3D11_VIDEO_USAGE_OPTIMAL_QUALITY)?;
    let differences = speed.iter().zip(&quality).filter(|(a, b)| a != b).count();
    println!(
        "RTX 4060 Ti {}x{}@{fps}: quality vs speed differ in {differences}/{} chroma samples",
        size.0,
        size.1,
        speed.len()
    );
    Ok(())
}

fn detailed_desktop_texture(
    graphics: &GraphicsDevice,
    size: (u32, u32),
    phase: u32,
) -> TestResult<ID3D11Texture2D> {
    let (width, height) = size;
    let pixels: Vec<u32> = (0..height)
        .flat_map(|y| {
            (0..width).map(move |x| {
                // Deterministic small strokes, gutters and colored rows resembling a dense editor.
                let cell = (x / 7 + y / 13 * 617 + phase * 104_729).wrapping_mul(0x9e3779b9);
                let inside_text = x % 340 < 295 && x % 7 < 5 && y % 13 < 9;
                let stroke = (cell.rotate_left(y % 13) >> (x % 7)) & 1 != 0;
                if inside_text && stroke {
                    [0xffe6e6e6, 0xff82bee2, 0xff92dc91, 0xffdfad83][(cell >> 29) as usize % 4]
                } else {
                    0xff242527
                }
            })
        })
        .collect();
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
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: width * 4,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: pixels and descriptor remain valid for the synchronous upload on the shared device.
    unsafe {
        graphics
            .device()
            .CreateTexture2D(&desc, Some(&data), Some(&mut texture))?
    };
    texture.ok_or_else(|| "benchmark texture missing".into())
}

fn check_continuous_bitrate(
    graphics: &GraphicsDevice,
    detail: &[ID3D11Texture2D],
    config: EncoderConfig,
    codec: CodecId,
    source_fps: usize,
) -> TestResult {
    let mut converter =
        GpuColorConverter::new(graphics.clone(), config.size, config.size, config.fps)?;
    let mut encoder = WmfHardwareEncoder::new(graphics.clone(), codec, config)?;
    assert!(encoder.zero_copy());
    let label = format!(
        "{codec:?}@{} continuous {} kbps, {source_fps} Hz desktop updates",
        config.fps, config.bitrate_kbps,
    );
    let mut bytes = 0;
    let mut p_frames = 0;
    let warmup = config.fps as usize;
    // Alternate different dense desktop surfaces to keep the rate control busy.
    for index in 0..3 * warmup {
        let texture_index = (index * source_fps / config.fps as usize) % detail.len();
        let surface = converter
            .convert(&detail[texture_index])?
            .ok_or("NV12 pool slot missing")?;
        let deadline = Instant::now() + ENCODER_PROGRESS_TIMEOUT;
        submit_benchmark_input(&mut encoder, &surface, index, deadline, &label)?;
        let frame = poll_benchmark_output(&mut encoder, deadline, &label)?;
        if index >= warmup && !frame.idr {
            p_frames += 1;
            bytes += frame.annex_b.len();
        }
    }
    let p_mbps = bytes as f64 * 8.0 * f64::from(config.fps) / f64::from(p_frames) / 1_000_000.0;
    let target = f64::from(config.bitrate_kbps) / 1_000.0;
    println!("RTX 4060 Ti {label}: {p_frames} dense inter frames at {p_mbps:.2} Mbps");
    if !(target * 0.8..=target * 1.1).contains(&p_mbps) {
        return Err(format!(
            "{label}: sustained inter-frame rate {p_mbps:.2} Mbps outside 80–110% of target"
        )
        .into());
    }
    Ok(())
}

fn submit_benchmark_input(
    encoder: &mut WmfHardwareEncoder,
    surface: &Nv12Surface,
    index: usize,
    deadline: Instant,
    label: &str,
) -> TestResult {
    while !encoder.try_submit(surface, index as u64)? {
        assert!(
            encoder.poll_output()?.is_none(),
            "{label}: unexpected pending output"
        );
        assert!(Instant::now() < deadline, "{label}: no input credit");
        thread::yield_now();
    }
    Ok(())
}

fn poll_benchmark_output(
    encoder: &mut WmfHardwareEncoder,
    deadline: Instant,
    label: &str,
) -> TestResult<EncodedFrame> {
    loop {
        if let Some(frame) = encoder.poll_output()? {
            return Ok(frame);
        }
        assert!(Instant::now() < deadline, "{label}: no encoded output");
        thread::yield_now();
    }
}

struct SharpBenchmark {
    normal: IdrRun,
    sharp: IdrRun,
}

struct IdrRun {
    idr: usize,
    coded_bytes: usize,
    encode_p95: f64,
    pipeline_p95: f64,
}

fn benchmark_static_sharp(
    graphics: &GraphicsDevice,
    detail: &ID3D11Texture2D,
    config: EncoderConfig,
    codec: CodecId,
    usage: D3D11_VIDEO_USAGE,
) -> TestResult<SharpBenchmark> {
    // Start from identical rate-control history. A dense normal IDR in the
    // same session can deplete the VBV before the StaticSharp sample.
    let normal = benchmark_idr(graphics, detail, config, codec, usage, false)?;
    let sharp = benchmark_idr(graphics, detail, config, codec, usage, true)?;
    Ok(SharpBenchmark { normal, sharp })
}

fn benchmark_idr(
    graphics: &GraphicsDevice,
    detail: &ID3D11Texture2D,
    config: EncoderConfig,
    codec: CodecId,
    usage: D3D11_VIDEO_USAGE,
    sharp: bool,
) -> TestResult<IdrRun> {
    let EncoderConfig {
        size,
        fps,
        bitrate_kbps,
        ..
    } = config;
    let mut converter = GpuColorConverter::with_usage(graphics.clone(), size, size, fps, usage)?;
    let mut encoder = WmfHardwareEncoder::new(graphics.clone(), codec, config)?;
    assert!(encoder.zero_copy());
    let usage_label = if usage == D3D11_VIDEO_USAGE_OPTIMAL_SPEED {
        "speed"
    } else {
        "quality"
    };
    let label = format!(
        "RTX 4060 Ti {codec:?} {}x{}@{fps} {usage_label} {bitrate_kbps} kbps",
        size.0, size.1,
    );
    println!("{label}: {} ({})", encoder.name(), encoder.rate_control());
    let pattern = GpuPattern::new(graphics, size)?;
    let normal = codec_uint(&encoder, &CODECAPI_AVEncCommonMeanBitRate)
        .map_err(|error| format!("{label}: read mean bitrate: {error}"))?;
    let peak = codec_uint(&encoder, &CODECAPI_AVEncCommonMaxBitRate)
        .map_err(|error| format!("{label}: read peak bitrate: {error}"))?;
    let (expected_mean, normal_peak) = config.bitrate_targets()?;
    assert_eq!(normal, expected_mean);
    assert_eq!(peak, normal_peak.max(config.static_sharp_targets()?.1));
    let quality = codec_uint(&encoder, &CODECAPI_AVEncCommonQuality).ok();
    let cadence = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut encode = Vec::new();
    let mut pipeline = Vec::new();
    let mut idr = 0;
    let mut coded_bytes = 0;
    let mut p_bytes = 0;
    let mut p_frames = 0;
    for index in 0..=FORCE_IDR_FRAME {
        let probe = index == FORCE_IDR_FRAME;
        let source = if probe {
            thread::sleep(Duration::from_millis(150));
            if sharp {
                encoder.trigger_static_sharp();
            } else {
                encoder.force_keyframe();
            }
            detail
        } else {
            pattern.render(index);
            &pattern.texture
        };
        let start = Instant::now();
        let surface = converter
            .convert(source)
            .map_err(|error| format!("{label}: convert frame {index}: {error}"))?
            .ok_or("NV12 pool slot missing")?;
        let deadline = start + ENCODER_PROGRESS_TIMEOUT;
        submit_benchmark_input(&mut encoder, &surface, index, deadline, &label)?;
        if probe && sharp {
            let targets = config.static_sharp_targets()?;
            assert_eq!(
                codec_uint(&encoder, &CODECAPI_AVEncCommonMeanBitRate)?,
                targets.0
            );
            println!(
                "{label}: sharp mean/peak {}/{}, requested {}/{}, quality={:?}, warnings={:?}",
                codec_uint(&encoder, &CODECAPI_AVEncCommonMeanBitRate)?,
                codec_uint(&encoder, &CODECAPI_AVEncCommonMaxBitRate)?,
                targets.0,
                targets.1,
                codec_uint(&encoder, &CODECAPI_AVEncCommonQuality).ok(),
                encoder.tuning_warnings(),
            );
        }
        let frame = poll_benchmark_output(&mut encoder, deadline, &label)?;
        let elapsed = start.elapsed();
        assert_eq!(frame.capture_ts_us, index as u64);
        if probe {
            assert!(
                frame.idr && frame.static_sharp == sharp,
                "{label}: unexpected probe output, sharp={sharp}"
            );
            idr = frame.annex_b.len();
            // Exclude filler, metadata and parameter sets from the picture comparison.
            coded_bytes = annex_b_units(&frame.annex_b)
                .filter(|unit| {
                    unit.first().is_some_and(|header| match codec {
                        CodecId::H264 => header & 31 == 5,
                        CodecId::Hevc => matches!((header >> 1) & 63, 19 | 20),
                    })
                })
                .map(<[u8]>::len)
                .sum();
            assert!(!encoder.sharp_active);
            assert_eq!(
                codec_uint(&encoder, &CODECAPI_AVEncCommonMeanBitRate)?,
                normal
            );
            let restored_peak = codec_uint(&encoder, &CODECAPI_AVEncCommonMaxBitRate)?;
            assert!(restored_peak == peak || restored_peak == normal_peak);
            assert_eq!(
                codec_uint(&encoder, &CODECAPI_AVEncCommonQuality).ok(),
                quality
            );
        } else if index >= 10 {
            if !frame.idr {
                p_bytes += frame.annex_b.len();
                p_frames += 1;
            }
            encode.push(frame.encode_latency.as_secs_f64() * 1000.0);
            pipeline.push(elapsed.as_secs_f64() * 1000.0);
        }
        thread::sleep(cadence.saturating_sub(start.elapsed()));
    }
    encode.sort_by(f64::total_cmp);
    pipeline.sort_by(f64::total_cmp);
    let percentile =
        |samples: &[f64], percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
    let encode_p95 = percentile(&encode, 95);
    let pipeline_p95 = percentile(&pipeline, 95);
    assert!(p_frames > 0, "{label}: no continuous inter frames");
    let p_mbps = p_bytes as f64 * 8.0 * f64::from(fps) / f64::from(p_frames) / 1_000_000.0;
    println!(
        "{label}: encode P50/P95 {:.3}/{encode_p95:.3} ms, convert+encode P50/P95 {:.3}/{pipeline_p95:.3} ms, inter frames={p_frames} at {p_mbps:.2} Mbps, IDR={idr} B ({coded_bytes} B coded, StaticSharp={sharp}), restored mean/peak={normal}/{} bps quality={quality:?}, warnings={:?}",
        percentile(&encode, 50), percentile(&pipeline, 50), codec_uint(&encoder, &CODECAPI_AVEncCommonMaxBitRate)?, encoder.tuning_warnings(),
    );
    assert!(
        p_mbps <= f64::from(bitrate_kbps) * 1.1 / 1_000.0,
        "{label}: continuous inter-frame rate {p_mbps:.2} Mbps exceeded target plus 10%"
    );
    Ok(IdrRun {
        idr,
        coded_bytes,
        encode_p95,
        pipeline_p95,
    })
}

fn run_case(
    graphics: &GraphicsDevice,
    codec: CodecId,
    size: (u32, u32),
    label: &str,
) -> TestResult {
    let mut converter = GpuColorConverter::new(graphics.clone(), size, size, FPS)?;
    let mut encoder = WmfHardwareEncoder::new(
        graphics.clone(),
        codec,
        EncoderConfig {
            size,
            fps: FPS,
            bitrate_kbps: 30_000,
            max_bitrate_kbps: None,
            gop_secs: None,
        },
    )?;
    assert!(encoder.zero_copy());
    println!(
        "{label}: {} (async={}, rate_control={})",
        encoder.name(),
        encoder.is_async(),
        encoder.rate_control()
    );
    for warning in encoder.tuning_warnings() {
        println!("  optional tuning warning: {warning}");
    }
    match codec_uint(&encoder, &CODECAPI_AVEncCommonMaxBitRate) {
        Ok(bitrate) => println!("  configured maximum bitrate: {bitrate} bps"),
        Err(err)
            if err
                .downcast_ref::<WinError>()
                .is_some_and(|err| unsupported_tuning_value(err.code())) =>
        {
            println!("  maximum bitrate readback unsupported: {err}");
        }
        Err(err) => return Err(err),
    }

    let pattern = GpuPattern::new(graphics, size)?;
    let start = Instant::now();
    let mut submitted = 0;
    let mut output = Vec::with_capacity(FRAMES);
    let mut surface = None;
    let mut abr_bitrate = None;
    let mut sharp_bitrate = None;
    let mut restored_bitrate = None;
    let timeout = start + Duration::from_secs(10);
    while output.len() < FRAMES {
        if let Some(frame) = encoder.poll_output()? {
            if frame.static_sharp {
                restored_bitrate = Some(mean_bitrate(&encoder)?);
            }
            output.push(frame);
        }
        if Instant::now() >= timeout {
            return Err(format!("deadline reached ({submitted} in, {} out)", output.len()).into());
        }
        let submit_at =
            start + Duration::from_nanos(submitted as u64 * 1_000_000_000 / u64::from(FPS));
        if submitted < FRAMES && Instant::now() >= submit_at {
            if surface.is_none() {
                pattern.render(submitted);
                surface = converter.convert(&pattern.texture)?;
                if surface.is_some() {
                    match submitted {
                        ABR_FRAME => {
                            encoder.set_bitrate_kbps(28_000)?;
                            abr_bitrate = Some(mean_bitrate(&encoder)?);
                        }
                        FORCE_IDR_FRAME => encoder.force_keyframe(),
                        SHARP_FRAME => encoder.trigger_static_sharp(),
                        _ => {}
                    }
                }
            }
            let accepted = match &surface {
                Some(nv12) => encoder.try_submit(nv12, capture_ts_us(submitted))?,
                None => false,
            };
            if accepted {
                if submitted == SHARP_FRAME {
                    sharp_bitrate = Some(mean_bitrate(&encoder)?);
                }
                submitted += 1;
                surface = None;
                continue;
            }
        }
        thread::sleep(Duration::from_micros(400));
    }

    if submitted != FRAMES || !encoder.pending.is_empty() {
        return Err("input and output counts differ".into());
    }
    let mut idrs = Vec::new();
    let mut latencies = Vec::with_capacity(FRAMES);
    for (index, frame) in output.iter().enumerate() {
        let info = inspect_annex_b(codec, &frame.annex_b)?;
        if frame.capture_ts_us != capture_ts_us(index) {
            return Err(format!(
                "output {index}: unordered timestamp {}",
                frame.capture_ts_us
            )
            .into());
        }
        if frame.idr != info.idr || (info.idr && !info.parameter_sets_before_video) {
            return Err(format!("output {index}: invalid Annex-B IDR or parameter sets").into());
        }
        if frame.static_sharp != (index == SHARP_FRAME) {
            return Err(format!("output {index}: unexpected StaticSharp flag").into());
        }
        if info.idr {
            idrs.push(index);
        }
        latencies.push(frame.encode_latency.as_secs_f64() * 1000.0);
    }
    latencies.sort_by(f64::total_cmp);
    let percentile = |percent: usize| latencies[(FRAMES * percent).div_ceil(100) - 1];
    println!(
        "  frames={FRAMES}, timestamps in order, P50={:.3} ms, P95={:.3} ms, Max={:.3} ms, IDR indices={idrs:?}, all IDRs have parameter sets, stream changes={}, ABR={abr_bitrate:?} bps, StaticSharp boost={sharp_bitrate:?} bps, restore={restored_bitrate:?} bps",
        percentile(50),
        percentile(95),
        percentile(100),
        encoder.stream_changes,
    );
    if ![0, FORCE_IDR_FRAME, SHARP_FRAME]
        .iter()
        .all(|index| idrs.contains(index))
    {
        return Err("initial, forced or StaticSharp frame was not an IDR".into());
    }
    if (abr_bitrate, sharp_bitrate, restored_bitrate)
        != (Some(28_000_000), Some(56_000_000), Some(28_000_000))
    {
        return Err("unexpected ABR or StaticSharp bitrate readback".into());
    }
    Ok(())
}

fn mean_bitrate(encoder: &WmfHardwareEncoder) -> TestResult<u32> {
    codec_uint(encoder, &CODECAPI_AVEncCommonMeanBitRate)
}

fn codec_uint(encoder: &WmfHardwareEncoder, property: &GUID) -> TestResult<u32> {
    // SAFETY: the codec API is live on this thread. Only read the union's
    // unsigned member for VT_UI4, then clear the returned VARIANT.
    unsafe {
        let mut value = encoder.api.GetValue(property)?;
        let raw = &*value.Anonymous.Anonymous;
        let bitrate = match raw.vt {
            VT_UI4 => Some(raw.Anonymous.ulVal),
            _ => None,
        };
        VariantClear(&mut value)?;
        bitrate.ok_or_else(|| "ICodecAPI GetValue did not return VT_UI4".into())
    }
}

fn capture_ts_us(index: usize) -> u64 {
    5_000_000 + index as u64 * 1_000_000 / u64::from(FPS)
}
