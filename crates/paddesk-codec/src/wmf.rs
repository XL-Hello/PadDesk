use std::{
    collections::BTreeMap,
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

use paddesk_capture::{adapters, CaptureError, GraphicsDevice};
use windows::{
    core::{implement, Error as WinError, Interface, Ref, GUID, HRESULT},
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, LUID,
            REGDB_E_CLASSNOTREG, RPC_E_CHANGED_MODE, S_FALSE, S_OK, VARIANT_BOOL,
        },
        Graphics::{Direct3D11::ID3D11Texture2D, Dxgi::*},
        Media::MediaFoundation::*,
        System::{
            Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
            Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4},
        },
    },
};

use crate::{
    adapter_tier, converter::valid_nv12_size, plan_encoder_candidates, AccelerationPriority,
    AdapterEncoderInfo, AdapterLuid, AnnexBError, CodecId, CodecPolicy, CodecTier,
    EncoderCandidate, Nv12LayoutError, Nv12Surface, ParameterSets, SystemCodecCapabilities,
};

mod transfer;
use transfer::Nv12Transfer;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("encoder made no progress before the deadline")]
    Stalled,
    #[error(transparent)]
    Windows(#[from] WinError),
    #[error(transparent)]
    Capture(#[from] CaptureError),
    #[error(transparent)]
    Nv12(#[from] Nv12LayoutError),
    #[error(transparent)]
    AnnexB(#[from] AnnexBError),
    #[error("{0}")]
    Configuration(&'static str),
    #[error("encoder tuning {setting} failed: {status:?}")]
    EncoderTuning {
        setting: &'static str,
        status: HRESULT,
    },
    #[error("encoder cannot change its mean bitrate: {0:?}")]
    BitrateUpdateUnsupported(HRESULT),
    #[error("encoder bitrate update deferred until StaticSharp completes")]
    BitrateUpdateDeferred,
    #[error("encoder is incompatible: {0}")]
    Incompatible(&'static str),
    #[error("encoder media type rejected")]
    MediaTypeRejected(#[source] WinError),
    #[error("encoder attribute {attribute} could not be read")]
    Attribute {
        attribute: &'static str,
        #[source]
        source: WinError,
    },
    #[error("encoder media type negotiation failed: {0}")]
    Negotiation(String),
    #[error("encoder capability enumeration failed: {0}")]
    CapabilityProbe(String),
    #[error("no encoder for policy {policy:?}: {details}")]
    NoPolicyEncoder {
        policy: CodecPolicy,
        details: String,
    },
    #[error("encoder {codec:?} unavailable for the selected target: {details}")]
    NoEncoder { codec: CodecId, details: String },
}

impl CodecError {
    fn allows_fallback(&self) -> bool {
        match self {
            Self::Windows(error) | Self::Capture(CaptureError::Windows(error)) => {
                is_wmf_incompatibility(error.code())
            }
            Self::Incompatible(_)
            | Self::MediaTypeRejected(_)
            | Self::Negotiation(_)
            | Self::NoEncoder { .. } => true,
            _ => false,
        }
    }
}

/// HRESULTs that explicitly identify an unavailable component or format.
pub fn is_wmf_incompatibility(status: HRESULT) -> bool {
    matches!(
        status,
        CLASS_E_CLASSNOTAVAILABLE
            | REGDB_E_CLASSNOTREG
            | E_NOINTERFACE
            | E_NOTIMPL
            | DXGI_ERROR_UNSUPPORTED
            | MF_E_INVALIDMEDIATYPE
            | MF_E_INVALIDTYPE
            | MF_E_NO_MORE_TYPES
            | MF_E_TOPO_CODEC_NOT_FOUND
            | MF_E_UNSUPPORTED_D3D_TYPE
            | MF_E_UNSUPPORTED_FORMAT
            | MF_E_UNSUPPORTED_REPRESENTATION
            | MF_E_UNSUPPORTED_SERVICE
    )
}

type Result<T> = std::result::Result<T, CodecError>;

const MAX_IN_FLIGHT: usize = 2;
const NORMAL_QUALITY: u32 = 88;
const STATIC_SHARP_QUALITY: u32 = 95;
const STATIC_SHARP_MAX_BPS: u64 = 240_000_000;

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub size: (u32, u32),
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Ceiling for the continuous streaming mean and peak.
    pub max_bitrate_kbps: Option<u32>,
    /// Optional periodic GOP length in seconds (`None` defaults to 2 seconds).
    pub gop_secs: Option<u32>,
}

impl EncoderConfig {
    fn gop_size(self) -> u32 {
        match self.gop_secs {
            Some(secs) => self.fps.saturating_mul(secs.max(1)).clamp(60, 1200),
            None => self.fps.saturating_mul(2).clamp(60, 240),
        }
    }

    fn bitrate_targets(self) -> Result<(u32, u32)> {
        let ceiling = self
            .max_bitrate_kbps
            .map(bits_per_second)
            .transpose()?
            .unwrap_or(u32::MAX);
        let mean = bits_per_second(self.bitrate_kbps)?.min(ceiling);
        Ok((mean, (mean + mean / 2).min(ceiling)))
    }

    fn static_sharp_targets(self) -> Result<(u32, u32)> {
        let (normal, _) = self.bitrate_targets()?;
        // Preserve the idle IDR's per-frame budget as the synthetic PTS spacing shrinks.
        let mean = (u64::from(normal) * 2).saturating_mul(u64::from(self.fps.max(60))) / 60;
        Ok((
            mean.min(STATIC_SHARP_MAX_BPS) as u32,
            (mean + mean / 2).min(STATIC_SHARP_MAX_BPS) as u32,
        ))
    }

    fn startup_peak_bps(self, rate_control: &str) -> Result<u32> {
        let (_, peak) = self.bitrate_targets()?;
        // NVENC can lock the peak at startup. Reserve idle IDR headroom only
        // in CBR, where the continuous stream is governed by the mean target.
        // VBR must start at its normal peak to enforce a configured link cap.
        if rate_control == "CBR" {
            Ok(peak.max(self.static_sharp_targets()?.1))
        } else {
            Ok(peak)
        }
    }
}

#[derive(Debug)]
pub struct EncodedFrame {
    pub codec: CodecId,
    pub annex_b: Vec<u8>,
    pub capture_ts_us: u64,
    pub idr: bool,
    pub static_sharp: bool,
    /// Time from accepted encoder submission until a compressed sample is read.
    pub encode_latency: Duration,
}

/// Call poll_output regularly, including before the first input, to dispatch
/// NeedInput events and drain available samples. On backpressure the caller
/// retains ownership and can retry or drop the unsubmitted surface.
pub trait VideoEncoder {
    fn try_submit(&mut self, surface: &Nv12Surface, capture_ts_us: u64) -> Result<bool>;
    fn poll_output(&mut self) -> Result<Option<EncodedFrame>>;
    fn force_keyframe(&mut self);
    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<()>;
    fn trigger_static_sharp(&mut self);
}

#[derive(Debug)]
pub struct EncoderInfo {
    pub name: String,
    pub codec: CodecId,
}

/// With a LUID, returns hardware MFTs registered for that adapter only.
/// Without one, enumerates system-wide hardware MFTs with MFTEnumEx.
pub fn probe_hardware_encoders(adapter: Option<LUID>, codec: CodecId) -> Result<Vec<EncoderInfo>> {
    let _runtime = MfRuntime::new()?;
    enumerate(adapter, codec, true)?
        .iter()
        .map(|activate| {
            Ok(EncoderInfo {
                name: friendly_name(activate)?,
                codec,
            })
        })
        .collect()
}

struct SystemAdapter {
    adapter: IDXGIAdapter1,
    info: AdapterEncoderInfo,
}

fn adapter_info(desc: &DXGI_ADAPTER_DESC1) -> Option<AdapterEncoderInfo> {
    Some(AdapterEncoderInfo {
        name: String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .into(),
        vendor_id: desc.VendorId,
        device_id: desc.DeviceId,
        luid: luid_pair(desc.AdapterLuid),
        tier: adapter_tier(desc)?,
        codecs: Vec::new(),
    })
}

fn luid_pair(luid: LUID) -> AdapterLuid {
    (luid.HighPart, luid.LowPart)
}

fn system_adapters() -> Result<Vec<SystemAdapter>> {
    let mut result = Vec::new();
    for adapter in adapters()? {
        // SAFETY: the owned adapter is live, and its descriptor is returned by value.
        let desc = unsafe { adapter.GetDesc1()? };
        if let Some(info) = adapter_info(&desc) {
            result.push(SystemAdapter { adapter, info });
        }
    }
    Ok(result)
}

fn inspect_system(
    gpus: &mut [SystemAdapter],
    software_only: bool,
    notes: &mut Vec<String>,
) -> Result<SystemCodecCapabilities> {
    let mut registered = |luid, codec, hardware, label: &str| match enumerate(luid, codec, hardware)
    {
        Ok(activations) => Ok(!activations.is_empty()),
        Err(error) if !error.allows_fallback() => Err(error),
        Err(error) => {
            notes.push(format!("{label} {codec:?} enumeration: {error}"));
            Ok(false)
        }
    };
    let mut caps = SystemCodecCapabilities::default();
    if !software_only {
        for gpu in gpus {
            let (high, low) = gpu.info.luid;
            let luid = LUID {
                HighPart: high,
                LowPart: low,
            };
            for codec in [CodecId::Hevc, CodecId::H264] {
                if registered(Some(luid), codec, true, &gpu.info.name)? {
                    gpu.info.codecs.push(codec);
                }
            }
            caps.adapters.push(gpu.info.clone());
        }
    }
    for codec in [CodecId::Hevc, CodecId::H264] {
        if registered(None, codec, false, "CPU software")? {
            caps.software_codecs.push(codec);
        }
    }
    Ok(caps)
}

/// Enumerates registered per-adapter hardware and system software encoders.
/// Registration does not guarantee that an MFT accepts every video mode.
pub fn probe_system_codec_capabilities() -> Result<SystemCodecCapabilities> {
    let _runtime = MfRuntime::new()?;
    let mut notes = Vec::new();
    let caps = inspect_system(&mut system_adapters()?, false, &mut notes)?;
    if !notes.is_empty()
        && caps
            .adapters
            .iter()
            .all(|adapter| adapter.codecs.is_empty())
        && caps.software_codecs.is_empty()
    {
        return Err(CodecError::CapabilityProbe(notes.join(" | ")));
    }
    Ok(caps)
}

const ENCODER_PROGRESS_TIMEOUT: Duration = Duration::from_secs(2);

fn check_encoder_progress(now: Instant, start: Option<Instant>) -> Result<()> {
    if start.is_some_and(|start| now.saturating_duration_since(start) >= ENCODER_PROGRESS_TIMEOUT) {
        return Err(CodecError::Stalled);
    }
    Ok(())
}

fn check_input_progress(
    now: Instant,
    credit_wait_since: Option<Instant>,
    not_accepting_since: Option<Instant>,
) -> Result<()> {
    check_encoder_progress(now, credit_wait_since)?;
    check_encoder_progress(now, not_accepting_since)
}

struct PendingFrame {
    capture_ts_us: u64,
    submitted: Instant,
    static_sharp: bool,
}

pub struct WmfHardwareEncoder {
    mft: Transform,
    events: Option<IMFMediaEventGenerator>,
    api: ICodecAPI,
    _manager: Option<IMFDXGIDeviceManager>,
    graphics: GraphicsDevice,
    transfer: Option<Nv12Transfer>,
    tier: CodecTier,
    adapter_name: Option<String>,
    fallback_notes: Vec<String>,
    input: u32,
    output: u32,
    credits: u32,
    credit_wait_since: Option<Instant>,
    not_accepting_since: Option<Instant>,
    codec: CodecId,
    config: EncoderConfig,
    name: String,
    rate_control: &'static str,
    tuning_warnings: Vec<String>,
    pending: BTreeMap<i64, PendingFrame>,
    next_frame: i64,
    request_idr: bool,
    force_keyframe_supported: bool,
    request_sharp: bool,
    sharp_active: bool,
    annex_b: ParameterSets,
    #[cfg(test)]
    stream_changes: usize,
    _runtime: Rc<MfRuntime>,
}

impl WmfHardwareEncoder {
    pub fn new(graphics: GraphicsDevice, codec: CodecId, config: EncoderConfig) -> Result<Self> {
        validate_config(config)?;
        // SAFETY: the adapter belongs to the live capture device.
        let desc = unsafe {
            graphics
                .device()
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .cast::<IDXGIAdapter1>()?
                .GetDesc1()?
        };
        let info = adapter_info(&desc).ok_or(CodecError::Configuration(
            "legacy encoder requires a hardware capture adapter",
        ))?;
        let encoder = EncoderTarget::Hardware {
            graphics: graphics.clone(),
            info: &info,
        };
        Self::open_candidate(graphics, encoder, codec, config, Rc::new(MfRuntime::new()?))
    }

    /// Prefer HEVC, then try H.264 on the same adapter for recoverable HEVC initialization failures.
    /// Returns the HEVC failure reason when a fallback was needed.
    pub fn preferred(
        graphics: GraphicsDevice,
        config: EncoderConfig,
    ) -> Result<(Self, Option<CodecError>)> {
        match Self::new(graphics.clone(), CodecId::Hevc, config) {
            Ok(encoder) => Ok((encoder, None)),
            Err(err) if !err.allows_fallback() => Err(err),
            Err(hevc) => Ok((Self::new(graphics, CodecId::H264, config)?, Some(hevc))),
        }
    }

    pub fn open_with_policy(
        capture_graphics: GraphicsDevice,
        policy: CodecPolicy,
        client_codecs: &[CodecId],
        config: EncoderConfig,
    ) -> Result<Self> {
        Self::open_policy(Some(capture_graphics), policy, client_codecs, config)
    }

    /// Create synthetic NV12 input on the device returned by graphics().
    pub fn open_synthetic_with_policy(
        policy: CodecPolicy,
        client_codecs: &[CodecId],
        config: EncoderConfig,
    ) -> Result<Self> {
        Self::open_policy(None, policy, client_codecs, config)
    }

    fn open_policy(
        capture: Option<GraphicsDevice>,
        policy: CodecPolicy,
        client_codecs: &[CodecId],
        config: EncoderConfig,
    ) -> Result<Self> {
        validate_config(config)?;
        let runtime = Rc::new(MfRuntime::new()?);
        let mut gpus = system_adapters()?;
        let mut notes = Vec::new();
        let caps = inspect_system(
            &mut gpus,
            policy.acceleration_priority == AccelerationPriority::SoftwareOnly,
            &mut notes,
        )?;
        let capture_luid = capture
            .as_ref()
            .map(|graphics| luid_pair(graphics.adapter_luid()));
        let candidates = plan_encoder_candidates(capture_luid, &caps, policy, client_codecs);
        if let Some(luid) = capture_luid {
            if policy.acceleration_priority != AccelerationPriority::SoftwareOnly
                && !candidates
                    .iter()
                    .any(|candidate| candidate.adapter_luid == Some(luid))
            {
                notes.push("capture adapter has no encoder registered for a client codec".into());
            }
        }
        for candidate in candidates {
            match open_planned_candidate(&gpus, capture.as_ref(), candidate, config, &runtime) {
                Ok(mut encoder) => {
                    notes.append(&mut encoder.fallback_notes);
                    encoder.fallback_notes = notes;
                    return Ok(encoder);
                }
                Err(error) if !error.allows_fallback() => return Err(error),
                Err(error) => notes.push(format!(
                    "{:?} {:?} (adapter {:?}): {error}",
                    candidate.tier, candidate.codec, candidate.adapter_luid
                )),
            }
        }
        if notes.is_empty() {
            notes.push(format!(
                "no registered encoder matches client codecs {client_codecs:?}"
            ));
        }
        Err(CodecError::NoPolicyEncoder {
            policy,
            details: notes.join(" | "),
        })
    }

    fn open_candidate(
        graphics: GraphicsDevice,
        target: EncoderTarget<'_>,
        codec: CodecId,
        config: EncoderConfig,
        runtime: Rc<MfRuntime>,
    ) -> Result<Self> {
        let (tier, adapter_name, encode_graphics, prefer_cbr) = match &target {
            EncoderTarget::Hardware { graphics, info } => (
                info.tier,
                Some(info.name.clone()),
                Some(graphics),
                info.vendor_id == 0x10de && config.max_bitrate_kbps.is_some(),
            ),
            EncoderTarget::Software => (CodecTier::CpuSoftware, None, None, false),
        };
        let mut errors = Vec::new();
        for activation in enumerate(
            encode_graphics.map(GraphicsDevice::adapter_luid),
            codec,
            encode_graphics.is_some(),
        )? {
            let name = friendly_name(&activation)?;
            let result = (|| {
                let setup = setup_mft(encode_graphics, &activation, codec, config, prefer_cbr)?;
                let transfer = match encode_graphics {
                    Some(target) if target.device() == graphics.device() => None,
                    _ => Some(Nv12Transfer::new(
                        &graphics,
                        encode_graphics.cloned(),
                        config.size,
                    )?),
                };
                let mut encoder = Self {
                    mft: setup.transform,
                    credit_wait_since: setup.events.as_ref().map(|_| Instant::now()),
                    not_accepting_since: None,
                    events: setup.events,
                    api: setup.api,
                    _manager: setup.manager,
                    graphics: graphics.clone(),
                    transfer,
                    tier,
                    adapter_name: adapter_name.clone(),
                    fallback_notes: Vec::new(),
                    input: setup.input,
                    output: setup.output,
                    credits: 0,
                    codec,
                    config,
                    name: name.clone(),
                    rate_control: setup.rate_control,
                    tuning_warnings: setup.warnings,
                    pending: BTreeMap::new(),
                    next_frame: 0,
                    request_idr: false,
                    force_keyframe_supported: true,
                    request_sharp: false,
                    sharp_active: false,
                    annex_b: ParameterSets::new(codec),
                    #[cfg(test)]
                    stream_changes: 0,
                    _runtime: runtime.clone(),
                };
                encoder.seed_parameter_sets()?;
                Ok::<_, CodecError>(encoder)
            })();
            match result {
                Ok(mut encoder) => {
                    encoder.fallback_notes = errors;
                    return Ok(encoder);
                }
                Err(error) if !error.allows_fallback() => return Err(error),
                Err(error) => errors.push(format!("{name}: {error}")),
            }
        }
        Err(CodecError::NoEncoder {
            codec,
            details: if errors.is_empty() {
                format!("no registered {tier:?} MFT")
            } else {
                errors.join(" | ")
            },
        })
    }

    pub fn graphics(&self) -> &GraphicsDevice {
        &self.graphics
    }

    pub fn tier(&self) -> CodecTier {
        self.tier
    }

    pub fn adapter_name(&self) -> Option<&str> {
        self.adapter_name.as_deref()
    }

    pub fn zero_copy(&self) -> bool {
        self.transfer.is_none()
    }

    pub fn fallback_notes(&self) -> &[String] {
        &self.fallback_notes
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn codec(&self) -> CodecId {
        self.codec
    }
    pub fn is_async(&self) -> bool {
        self.events.is_some()
    }
    pub fn rate_control(&self) -> &str {
        self.rate_control
    }
    pub fn tuning_warnings(&self) -> &[String] {
        &self.tuning_warnings
    }

    fn process_output(&mut self) -> Result<Option<EncodedFrame>> {
        // SAFETY: MFT calls are serialized on the creating thread. Output
        // buffers/COM slots are valid for ProcessOutput, then released exactly once.
        unsafe {
            loop {
                let info = self.mft.inner.GetOutputStreamInfo(self.output)?;
                let provide = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
                let caller_sample = if info.dwFlags & provide != 0 {
                    None
                } else {
                    let sample = MFCreateSample()?;
                    let buffer = MFCreateAlignedMemoryBuffer(
                        info.cbSize.max(1),
                        info.cbAlignment.saturating_sub(1),
                    )?;
                    sample.AddBuffer(&buffer)?;
                    Some(sample)
                };
                let mut data = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.output,
                    pSample: ManuallyDrop::new(caller_sample),
                    ..Default::default()
                };
                let mut status = 0;
                let result =
                    self.mft
                        .inner
                        .ProcessOutput(0, std::slice::from_mut(&mut data), &mut status);
                let sample = ManuallyDrop::take(&mut data.pSample);
                drop(ManuallyDrop::take(&mut data.pEvents));
                match result {
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.renegotiate_output()?;
                        #[cfg(test)]
                        {
                            self.stream_changes += 1;
                        }
                        if self.events.is_some() {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                    Ok(()) => {}
                }
                let no_sample = MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32;
                if data.dwStatus & no_sample == no_sample {
                    return Ok(None);
                }
                let Some(sample) = sample else {
                    return Ok(None);
                };
                let time = sample.GetSampleTime()?;
                let pending = self.pending.remove(&time).ok_or(CodecError::Configuration(
                    "encoder emitted an unexpected sample timestamp",
                ))?;
                let encode_latency = pending.submitted.elapsed();
                if pending.static_sharp {
                    self.restore_bitrate()?;
                }
                let (annex_b, info) = self.annex_b.ensure_idr_headers(read_bitstream(&sample)?)?;
                return Ok(Some(EncodedFrame {
                    codec: self.codec,
                    annex_b,
                    capture_ts_us: pending.capture_ts_us,
                    idr: info.idr,
                    static_sharp: pending.static_sharp && info.idr,
                    encode_latency,
                }));
            }
        }
    }

    fn renegotiate_output(&mut self) -> Result<()> {
        // SAFETY: the active transform requested output renegotiation and is
        // accessed only on this thread with its negotiated stream ID.
        unsafe {
            let media_type = self.mft.inner.GetOutputAvailableType(self.output, 0)?;
            if media_type.GetGUID(&MF_MT_SUBTYPE)? != subtype(self.codec)
                || media_type.GetUINT64(&MF_MT_FRAME_SIZE)? != pair(self.config.size)
            {
                return Err(CodecError::Configuration(
                    "unexpected encoder output format change",
                ));
            }
            self.mft.inner.SetOutputType(self.output, &media_type, 0)?;
        }
        self.seed_parameter_sets()
    }

    fn seed_parameter_sets(&mut self) -> Result<()> {
        // SAFETY: the media type and owned blob buffer remain live for the
        // attribute reads on this thread.
        unsafe {
            let output_type = self.mft.inner.GetOutputCurrentType(self.output)?;
            match output_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                Ok(size) if size > 0 => {
                    let mut header = vec![0; size as usize];
                    output_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                    self.annex_b.seed(&header)?;
                }
                Ok(_) => {}
                Err(err) if err.code() == MF_E_ATTRIBUTENOTFOUND => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn dynamic_uint(&mut self, label: &'static str, key: &GUID, value: u32) -> Result<bool> {
        let status = set_tuning_value(&self.api, key, &uint_variant(value));
        let mut warnings = Vec::new();
        check_optional_tuning(label, status, &mut warnings)?;
        for warning in warnings {
            if !self.tuning_warnings.contains(&warning) {
                self.tuning_warnings.push(warning);
            }
        }
        Ok(status == S_OK)
    }

    fn apply_sharp_settings(&mut self) -> Result<()> {
        let (mean, peak) = self.config.static_sharp_targets()?;
        self.sharp_active = true;
        let result = (|| {
            self.dynamic_uint(
                "static sharp max bitrate",
                &CODECAPI_AVEncCommonMaxBitRate,
                peak,
            )?;
            self.dynamic_uint(
                "static sharp bitrate",
                &CODECAPI_AVEncCommonMeanBitRate,
                mean,
            )?;
            self.dynamic_quality("static sharp quality", STATIC_SHARP_QUALITY);
            Ok(())
        })();
        if result.is_err() {
            self.restore_bitrate()?;
        }
        result
    }

    fn dynamic_quality(&mut self, label: &'static str, value: u32) {
        self.optional_dynamic_uint(label, &CODECAPI_AVEncCommonQuality, value);
    }

    fn optional_dynamic_uint(&mut self, label: &'static str, key: &GUID, value: u32) {
        if let Err(error) = self.dynamic_uint(label, key, value) {
            let warning = error.to_string();
            if !self.tuning_warnings.contains(&warning) {
                self.tuning_warnings.push(warning);
            }
        }
    }

    fn restore_bitrate(&mut self) -> Result<()> {
        if self.sharp_active {
            let (normal, peak) = self.config.bitrate_targets()?;
            let mean_result =
                self.dynamic_uint("restore bitrate", &CODECAPI_AVEncCommonMeanBitRate, normal);
            let peak_result =
                self.dynamic_uint("restore max bitrate", &CODECAPI_AVEncCommonMaxBitRate, peak);
            self.dynamic_quality("restore quality", NORMAL_QUALITY);
            mean_result?;
            peak_result?;
            self.sharp_active = false;
        }
        Ok(())
    }

    /// Returns false for a transient rejection. Feed the sample and keep the request pending.
    fn apply_keyframe_request(&mut self) -> Result<bool> {
        if !self.force_keyframe_supported {
            return Ok(true);
        }
        let status = set_tuning_value(
            &self.api,
            &CODECAPI_AVEncVideoForceKeyFrame,
            &uint_variant(1),
        );
        if matches!(
            status,
            MF_E_NOTACCEPTING | MF_E_INVALIDREQUEST | MF_E_TRANSFORM_TYPE_NOT_SET
        ) {
            return Ok(false);
        }
        check_optional_tuning("force keyframe", status, &mut self.tuning_warnings)?;
        self.force_keyframe_supported = status == S_OK;
        Ok(true)
    }
}

enum EncoderTarget<'a> {
    Hardware {
        graphics: GraphicsDevice,
        info: &'a AdapterEncoderInfo,
    },
    Software,
}

fn validate_config(config: EncoderConfig) -> Result<()> {
    if !valid_nv12_size(config.size) || config.fps == 0 || config.fps > 10_000_000 {
        return Err(CodecError::Configuration(
            "invalid encoder dimensions or frame rate",
        ));
    }
    config.bitrate_targets()?;
    Ok(())
}

fn open_planned_candidate(
    gpus: &[SystemAdapter],
    capture: Option<&GraphicsDevice>,
    candidate: EncoderCandidate,
    config: EncoderConfig,
    runtime: &Rc<MfRuntime>,
) -> Result<WmfHardwareEncoder> {
    if let Some(luid) = candidate.adapter_luid {
        let gpu = gpus
            .iter()
            .find(|gpu| gpu.info.luid == luid)
            .ok_or(CodecError::Configuration("candidate adapter disappeared"))?;
        let graphics = match capture {
            Some(source) if luid_pair(source.adapter_luid()) == luid => source.clone(),
            _ => GraphicsDevice::on_adapter(&gpu.adapter)?,
        };
        return WmfHardwareEncoder::open_candidate(
            capture.cloned().unwrap_or_else(|| graphics.clone()),
            EncoderTarget::Hardware {
                graphics,
                info: &gpu.info,
            },
            candidate.codec,
            config,
            runtime.clone(),
        );
    }
    if let Some(capture) = capture {
        return WmfHardwareEncoder::open_candidate(
            capture.clone(),
            EncoderTarget::Software,
            candidate.codec,
            config,
            runtime.clone(),
        );
    }
    let mut reasons = Vec::new();
    for gpu in gpus {
        let result = GraphicsDevice::on_adapter(&gpu.adapter)
            .map_err(CodecError::from)
            .and_then(|graphics| {
                WmfHardwareEncoder::open_candidate(
                    graphics,
                    EncoderTarget::Software,
                    candidate.codec,
                    config,
                    runtime.clone(),
                )
            });
        match result {
            Ok(encoder) => return Ok(encoder),
            Err(error) if !error.allows_fallback() => return Err(error),
            Err(error) => reasons.push(format!("{}: {error}", gpu.info.name)),
        }
    }
    Err(CodecError::NoEncoder {
        codec: candidate.codec,
        details: format!(
            "no usable D3D11 input device for software encoder: {}",
            reasons.join(" | ")
        ),
    })
}

impl VideoEncoder for WmfHardwareEncoder {
    fn try_submit(&mut self, surface: &Nv12Surface, capture_ts_us: u64) -> Result<bool> {
        if self.pending.len() >= MAX_IN_FLIGHT
            || self.sharp_active
            || (self.request_sharp && !self.pending.is_empty())
            || (self.events.is_some() && self.credits == 0)
        {
            return Ok(false);
        }
        // SAFETY: texture and device references are live; GetDevice is read-only.
        let device = unsafe { surface.texture.GetDevice()? };
        if surface.size != self.config.size || device != *self.graphics.device() {
            return Err(CodecError::Configuration(
                "NV12 surface must match the negotiated dimensions and device",
            ));
        }
        let ticks = |frame: i64| frame * 10_000_000 / i64::from(self.config.fps);
        let pts = ticks(self.next_frame);
        let duration = ticks(self.next_frame + 1) - pts;
        let sample = if let Some(transfer) = &mut self.transfer {
            let Some(sample) = transfer.sample(&self.graphics, surface, pts, duration)? else {
                return Ok(false);
            };
            sample
        } else {
            wrap_surface(surface, pts, duration)?
        };
        if self.request_sharp {
            self.apply_sharp_settings()?;
        }
        let keyframe = if self.request_idr || self.request_sharp {
            self.apply_keyframe_request()
        } else {
            Ok(true)
        };
        if !matches!(keyframe, Ok(true)) {
            self.restore_bitrate()?;
        }
        let retry_idr = !keyframe?;
        let static_sharp = self.request_sharp && !retry_idr;
        let submitted = Instant::now();
        // SAFETY: sample owns live input storage matching the negotiated media type.
        // Async input is sent only after a NeedInput event provides a credit.
        let result = unsafe { self.mft.inner.ProcessInput(self.input, &sample, 0) };
        if let Err(err) = result {
            self.restore_bitrate()?;
            if err.code() == MF_E_NOTACCEPTING {
                self.not_accepting_since.get_or_insert(submitted);
                return Ok(false);
            }
            return Err(err.into());
        }
        self.not_accepting_since = None;
        if self.events.is_some() {
            self.credits -= 1;
            if self.credits == 0 {
                self.credit_wait_since = Some(submitted);
            }
        }
        self.pending.insert(
            pts,
            PendingFrame {
                capture_ts_us,
                submitted,
                static_sharp,
            },
        );
        self.next_frame += 1;
        self.request_idr = retry_idr;
        self.request_sharp &= retry_idr;
        Ok(true)
    }

    fn poll_output(&mut self) -> Result<Option<EncodedFrame>> {
        // Drain events that arrived while the capture worker was paused before
        // declaring the credit or sample deadline expired.
        let frame = if let Some(events) = self.events.clone() {
            let mut frame = None;
            for _ in 0..64 {
                // SAFETY: the event generator is alive and polling on the MFT
                // owner thread uses the nonblocking event retrieval contract.
                let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => event,
                    Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(err) => return Err(err.into()),
                };
                // SAFETY: event owns its IMFMediaEvent interface.
                let kind = unsafe {
                    event.GetStatus()?.ok()?;
                    event.GetType()?
                };
                if kind == METransformNeedInput.0 as u32 {
                    self.credits = self.credits.saturating_add(1);
                    self.credit_wait_since = None;
                    self.not_accepting_since = None;
                } else if kind == METransformHaveOutput.0 as u32 {
                    frame = self.process_output()?;
                    if frame.is_some() {
                        break;
                    }
                }
            }
            frame
        } else if self.pending.is_empty() {
            None
        } else {
            self.process_output()?
        };
        if frame.is_none() {
            let now = Instant::now();
            check_encoder_progress(
                now,
                self.pending.values().map(|sample| sample.submitted).min(),
            )?;
            check_input_progress(now, self.credit_wait_since, self.not_accepting_since)?;
        }
        Ok(frame)
    }

    fn force_keyframe(&mut self) {
        self.request_idr = true;
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<()> {
        if self.sharp_active {
            return Err(CodecError::BitrateUpdateDeferred);
        }
        let config = EncoderConfig {
            bitrate_kbps: kbps,
            ..self.config
        };
        let (bitrate, peak) = config.bitrate_targets()?;
        let status = set_tuning_value(
            &self.api,
            &CODECAPI_AVEncCommonMeanBitRate,
            &uint_variant(bitrate),
        );
        if unsupported_tuning_value(status) && status != MF_E_TRANSFORM_TYPE_NOT_SET {
            return Err(CodecError::BitrateUpdateUnsupported(status));
        }
        if status != S_OK {
            return Err(CodecError::EncoderTuning {
                setting: "dynamic bitrate",
                status,
            });
        }
        self.config = config;
        self.optional_dynamic_uint("dynamic max bitrate", &CODECAPI_AVEncCommonMaxBitRate, peak);
        Ok(())
    }

    fn trigger_static_sharp(&mut self) {
        self.request_sharp = true;
    }
}

struct Setup {
    transform: Transform,
    api: ICodecAPI,
    manager: Option<IMFDXGIDeviceManager>,
    events: Option<IMFMediaEventGenerator>,
    input: u32,
    output: u32,
    rate_control: &'static str,
    warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
enum MediaTypeDetail {
    Full,
    WithoutChromaSiting,
    WithoutProfile,
    Template,
}

fn setup_mft(
    graphics: Option<&GraphicsDevice>,
    activation: &IMFActivate,
    codec: CodecId,
    config: EncoderConfig,
    prefer_cbr: bool,
) -> Result<Setup> {
    let mut rejected = Vec::new();
    for detail in [
        MediaTypeDetail::Full,
        MediaTypeDetail::WithoutChromaSiting,
        MediaTypeDetail::WithoutProfile,
        MediaTypeDetail::Template,
    ] {
        for tune_before_types in [true, false] {
            match setup_attempt(
                graphics,
                activation,
                codec,
                config,
                prefer_cbr,
                detail,
                tune_before_types,
            ) {
                Ok(mut setup) => {
                    rejected.append(&mut setup.warnings);
                    setup.warnings = rejected;
                    return Ok(setup);
                }
                Err(CodecError::MediaTypeRejected(error)) => {
                    let order = if tune_before_types {
                        "ICodecAPI first"
                    } else {
                        "media types first"
                    };
                    rejected.push(format!("{detail:?}, {order}: {error}"));
                }
                Err(error) => return Err(error),
            }
        }
    }
    Err(CodecError::Negotiation(rejected.join(" | ")))
}

fn media_type_error(error: WinError) -> CodecError {
    if is_wmf_incompatibility(error.code())
        || matches!(error.code(), E_INVALIDARG | MF_E_TRANSFORM_TYPE_NOT_SET)
    {
        CodecError::MediaTypeRejected(error)
    } else {
        error.into()
    }
}

fn async_attribute(result: windows::core::Result<u32>) -> Result<bool> {
    match result {
        Ok(value) => Ok(value != 0),
        Err(source) if source.code() == MF_E_ATTRIBUTENOTFOUND => Ok(false),
        Err(source) => Err(CodecError::Attribute {
            attribute: "MF_TRANSFORM_ASYNC",
            source,
        }),
    }
}

fn setup_attempt(
    graphics: Option<&GraphicsDevice>,
    activation: &IMFActivate,
    codec: CodecId,
    config: EncoderConfig,
    prefer_cbr: bool,
    detail: MediaTypeDetail,
    tune_before_types: bool,
) -> Result<Setup> {
    // SAFETY: MF is active on this thread; all COM interfaces and stream ID
    // buffers are owned, and the device manager outlives transform shutdown.
    unsafe {
        let manager = if let Some(graphics) = graphics {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager =
                manager.ok_or(CodecError::Configuration("MF DXGI device manager missing"))?;
            manager.ResetDevice(graphics.device(), token)?;
            Some(manager)
        } else {
            None
        };
        let mut transform = Transform {
            inner: activation.ActivateObject()?,
            activation: activation.clone(),
            streaming: false,
        };
        let mft = &transform.inner;
        let asynchronous = match mft.GetAttributes() {
            Ok(attributes) => {
                let asynchronous = async_attribute(attributes.GetUINT32(&MF_TRANSFORM_ASYNC))?;
                if asynchronous {
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                }
                asynchronous
            }
            Err(error) if error.code() == E_NOTIMPL && graphics.is_none() => false,
            Err(error) => return Err(error.into()),
        };
        if let Some(manager) = &manager {
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        }
        let events = if asynchronous {
            Some(mft.cast()?)
        } else {
            None
        };
        let (mut input, mut output) = (0, 0);
        mft.GetStreamCount(&mut input, &mut output)?;
        if (input, output) != (1, 1) {
            return Err(CodecError::Incompatible(
                "encoder must expose one input and one output",
            ));
        }
        let (mut inputs, mut outputs) = ([0], [0]);
        if let Err(err) = mft.GetStreamIDs(&mut inputs, &mut outputs) {
            if err.code() != E_NOTIMPL {
                return Err(err.into());
            }
        }
        let (input, output) = (inputs[0], outputs[0]);
        let api: ICodecAPI = mft.cast()?;
        let before = tune_before_types
            .then(|| configure_api(&api, config, prefer_cbr))
            .transpose()?;
        let (bitrate, _) = config.bitrate_targets()?;
        set_encoder_types(mft, input, output, codec, config, bitrate, detail)?;

        let (rate_control, warnings) = match before {
            Some((mode, warnings)) if warnings.is_empty() => (mode, warnings),
            Some((mode, _)) => {
                let (after_mode, after_warnings) = configure_api(&api, config, prefer_cbr)?;
                (
                    if after_mode == "default" {
                        mode
                    } else {
                        after_mode
                    },
                    after_warnings,
                )
            }
            None => configure_api(&api, config, prefer_cbr)?,
        };
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.streaming = true;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(Setup {
            transform,
            api,
            manager,
            events,
            input,
            output,
            rate_control,
            warnings,
        })
    }
}

fn set_encoder_types(
    mft: &IMFTransform,
    input_id: u32,
    output_id: u32,
    codec: CodecId,
    config: EncoderConfig,
    bitrate: u32,
    detail: MediaTypeDetail,
) -> Result<()> {
    // SAFETY: the transform and type are used on their owning thread, with
    // stream IDs read from this transform and descriptors held through SetType.
    unsafe {
        let chroma = matches!(detail, MediaTypeDetail::Full);
        let output_type = if matches!(detail, MediaTypeDetail::Template) {
            let mut index = 0;
            loop {
                let ty = mft
                    .GetOutputAvailableType(output_id, index)
                    .map_err(media_type_error)?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? == subtype(codec) {
                    set_video_geometry(&ty, config)?;
                    set_color_attributes(&ty, false)?;
                    break ty;
                }
                index += 1;
            }
        } else {
            video_type(subtype(codec), config, chroma)?
        };
        output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        if matches!(
            detail,
            MediaTypeDetail::Full | MediaTypeDetail::WithoutChromaSiting
        ) {
            let profile = match codec {
                CodecId::Hevc => eAVEncH265VProfile_Main_420_8.0,
                CodecId::H264 => eAVEncH264VProfile_High.0,
            };
            output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
        }
        mft.SetOutputType(output_id, &output_type, 0)
            .map_err(media_type_error)?;
        let input_type = video_type(MFVideoFormat_NV12, config, chroma)?;
        input_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, config.size.0)?;
        mft.SetInputType(input_id, &input_type, 0)
            .map_err(media_type_error)?;
        Ok(())
    }
}

fn configure_api(
    api: &ICodecAPI,
    config: EncoderConfig,
    prefer_cbr: bool,
) -> Result<(&'static str, Vec<String>)> {
    let (bitrate, _) = config.bitrate_targets()?;
    let mut warnings = Vec::new();
    let enabled = boolean_variant(true);
    let common = set_tuning_value(api, &CODECAPI_AVEncCommonLowLatency, &enabled);
    if unsupported_tuning_value(common) {
        check_optional_tuning(
            "low latency",
            set_tuning_value(api, &CODECAPI_AVLowLatencyMode, &enabled),
            &mut warnings,
        )?;
    } else {
        check_optional_tuning("low latency", common, &mut warnings)?;
    }
    // Keep periodic keyframes every 2 seconds by default (or longer on lossless USB
    // where StaticSharp handles idle clarity and ForceIdrReq handles discontinuities).
    let gop_size = config.gop_size();
    // Size VBV to ~250 ms (256 KiB..2 MiB) so hardware encoders (notably NVENC)
    // do not burst multi-megabyte IDRs that clog USB/LAN and starve P-frames.
    let buffer_bytes = (bitrate / 32).clamp(256 * 1024, 2 * 1024 * 1024);
    // On RTX 4060 Ti, 60 exceeded the 10 ms encode budget at 2880x1800.
    let quality_vs_speed = 50;
    for (label, guid, value) in [
        (
            "B-picture count",
            CODECAPI_AVEncMPVDefaultBPictureCount,
            uint_variant(0),
        ),
        (
            "quality vs speed",
            CODECAPI_AVEncCommonQualityVsSpeed,
            uint_variant(quality_vs_speed),
        ),
        (
            "quality target",
            CODECAPI_AVEncCommonQuality,
            uint_variant(NORMAL_QUALITY),
        ),
        ("GOP size", CODECAPI_AVEncMPVGOPSize, uint_variant(gop_size)),
    ] {
        check_optional_tuning(label, set_tuning_value(api, &guid, &value), &mut warnings)?;
    }
    let rate_control = configure_rate_control(api, prefer_cbr, &mut warnings)?;
    let startup_peak = config.startup_peak_bps(rate_control)?;
    for (label, guid, value) in [
        ("mean bitrate", CODECAPI_AVEncCommonMeanBitRate, bitrate),
        (
            "maximum bitrate",
            CODECAPI_AVEncCommonMaxBitRate,
            startup_peak,
        ),
        ("buffer size", CODECAPI_AVEncCommonBufferSize, buffer_bytes),
    ] {
        check_optional_tuning(
            label,
            set_tuning_value(api, &guid, &uint_variant(value)),
            &mut warnings,
        )?;
    }
    Ok((rate_control, warnings))
}

struct Transform {
    inner: IMFTransform,
    activation: IMFActivate,
    streaming: bool,
}

impl Drop for Transform {
    fn drop(&mut self) {
        // SAFETY: shutdown is serialized after the last streaming call while
        // Media Foundation and the GPU device manager are still active.
        unsafe {
            if self.streaming {
                let _ = self.inner.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .inner
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
            if let Ok(shutdown) = self.inner.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activation.ShutdownObject();
            let _ = self.activation.DetachObject();
        }
    }
}

struct MfRuntime {
    co_initialized: bool,
    started: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

impl MfRuntime {
    fn new() -> Result<Self> {
        // SAFETY: CoInitializeEx is paired with CoUninitialize on this thread.
        let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if status != RPC_E_CHANGED_MODE {
            status.ok()?;
        }
        let mut runtime = Self {
            co_initialized: status.is_ok(),
            started: false,
            _thread_bound: PhantomData,
        };
        // SAFETY: startup occurs on the caller thread, outside all MF callbacks.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        runtime.started = true;
        Ok(runtime)
    }
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        // SAFETY: each successful startup/init is matched on its owning thread
        // after the transform and all other MF COM fields have been released.
        unsafe {
            if self.started {
                let _ = MFShutdown();
            }
            if self.co_initialized {
                CoUninitialize();
            }
        }
    }
}

fn enumerate(adapter: Option<LUID>, codec: CodecId, hardware: bool) -> Result<Vec<IMFActivate>> {
    let mut raw: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0;
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let flags = if hardware {
        MFT_ENUM_FLAG_HARDWARE
    } else {
        MFT_ENUM_FLAG_SYNCMFT
    } | MFT_ENUM_FLAG_SORTANDFILTER;
    // SAFETY: MF is started, descriptors/out parameters are valid, and each
    // returned COM reference is transferred once before freeing the native array.
    unsafe {
        if let Some(luid) = adapter {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.ok_or(CodecError::Configuration(
                "MF enumeration attributes missing",
            ))?;
            let mut luid_bytes = [0u8; 8];
            luid_bytes[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
            luid_bytes[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
            attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid_bytes)?;
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&output),
                &attributes,
                &mut raw,
                &mut count,
            )?;
        } else {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&output),
                &mut raw,
                &mut count,
            )?;
        }
        let activations: Vec<IMFActivate> = (0..count as usize)
            .filter_map(|i| raw.add(i).read())
            .collect();
        CoTaskMemFree(Some(raw.cast()));
        if hardware {
            return Ok(activations);
        }
        let mut software = Vec::new();
        for activation in activations {
            match activation.GetItemType(&MFT_ENUM_HARDWARE_URL_Attribute) {
                Ok(_) => {}
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => software.push(activation),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(software)
    }
}

fn friendly_name(activation: &IMFActivate) -> Result<String> {
    // SAFETY: attributes belong to the live activation. The string slice
    // provides writable storage including the terminating NUL.
    unsafe {
        let mut name =
            vec![0; activation.GetStringLength(&MFT_FRIENDLY_NAME_Attribute)? as usize + 1];
        let mut len = 0;
        activation.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, Some(&mut len))?;
        Ok(String::from_utf16_lossy(&name[..len as usize]))
    }
}

fn subtype(codec: CodecId) -> GUID {
    match codec {
        CodecId::Hevc => MFVideoFormat_HEVC,
        CodecId::H264 => MFVideoFormat_H264,
    }
}

fn pair((high, low): (u32, u32)) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

fn video_type(subtype: GUID, config: EncoderConfig, chroma: bool) -> Result<IMFMediaType> {
    // SAFETY: the media type is owned, and each GUID lives through its call.
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        set_video_geometry(&media_type, config)?;
        set_color_attributes(&media_type, chroma)?;
        Ok(media_type)
    }
}

fn set_video_geometry(media_type: &IMFMediaType, config: EncoderConfig) -> Result<()> {
    // SAFETY: the type and attribute keys are live.
    unsafe {
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.size))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pair((config.fps, 1)))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair((1, 1)))?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    }
    Ok(())
}

fn set_color_attributes(media_type: &IMFMediaType, chroma: bool) -> Result<()> {
    // SAFETY: the type and all referenced attribute keys are live.
    unsafe {
        media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        if chroma {
            media_type.SetUINT32(
                &MF_MT_VIDEO_CHROMA_SITING,
                MFVideoChromaSubsampling_MPEG2.0 as u32,
            )?;
        }
        Ok(())
    }
}

fn bits_per_second(kbps: u32) -> Result<u32> {
    kbps.checked_mul(1000)
        .filter(|&bps| bps > 0 && bps <= u32::MAX / 3 * 2)
        .ok_or(CodecError::Configuration("encoder bitrate out of range"))
}

fn set_tuning_value(api: &ICodecAPI, key: &GUID, value: &VARIANT) -> HRESULT {
    // SAFETY: the codec API is live on its owning thread, and the key and
    // scalar VARIANT references remain valid through this synchronous call.
    // SetValue can return S_FALSE for a read-only property. Keep the raw status.
    unsafe { (api.vtable().SetValue)(api.as_raw(), key, value) }
}

fn unsupported_tuning_value(status: HRESULT) -> bool {
    matches!(
        status,
        S_FALSE
            | E_INVALIDARG
            | E_NOTIMPL
            | MF_E_UNSUPPORTED_REPRESENTATION
            | MF_E_ATTRIBUTENOTFOUND
            | MF_E_TRANSFORM_TYPE_NOT_SET
            | MF_E_INVALIDMEDIATYPE
            | MF_E_INVALIDTYPE
    )
}

fn check_optional_tuning(
    setting: &'static str,
    status: HRESULT,
    warnings: &mut Vec<String>,
) -> Result<()> {
    if status != S_OK {
        let error = CodecError::EncoderTuning { setting, status };
        if !unsupported_tuning_value(status) {
            return Err(error);
        }
        warnings.push(error.to_string());
    }
    Ok(())
}

fn configure_rate_control(
    api: &ICodecAPI,
    prefer_cbr: bool,
    warnings: &mut Vec<String>,
) -> Result<&'static str> {
    let cbr = (eAVEncCommonRateControlMode_CBR, "CBR", "rate control CBR");
    let low_delay_vbr = (
        eAVEncCommonRateControlMode_LowDelayVBR,
        "LowDelayVBR",
        "rate control LowDelayVBR",
    );
    // Capped NVENC sessions need CBR for the dynamic mean to affect an idle IDR.
    let modes = if prefer_cbr {
        [cbr, low_delay_vbr]
    } else {
        [low_delay_vbr, cbr]
    };
    for (mode, name, label) in modes {
        let result = set_tuning_value(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            &uint_variant(mode.0 as u32),
        );
        if result == S_OK {
            return Ok(name);
        }
        check_optional_tuning(label, result, warnings)?;
    }
    Ok("default")
}

fn uint_variant(value: u32) -> VARIANT {
    variant(VT_UI4, VARIANT_0_0_0 { ulVal: value })
}

fn boolean_variant(value: bool) -> VARIANT {
    variant(
        VT_BOOL,
        VARIANT_0_0_0 {
            boolVal: VARIANT_BOOL(if value { -1 } else { 0 }),
        },
    )
}

fn variant(vt: windows::Win32::System::Variant::VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                Anonymous: value,
                ..Default::default()
            }),
        },
    }
}

#[implement(IMFAsyncCallback)]
struct SampleLease {
    // MF calls back when the last consumer releases the sample. Keep the
    // surface leased until MF drops this callback, including error/flush paths.
    _surface: Nv12Surface,
}

impl IMFAsyncCallback_Impl for SampleLease_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, _: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        Ok(())
    }
}

fn wrap_surface(surface: &Nv12Surface, pts: i64, duration: i64) -> Result<IMFSample> {
    // SAFETY: surface index 0 is a valid subresource. MF keeps the DXGI
    // resource alive, while the tracked sample keeps the pool lease alive.
    unsafe {
        let tracked = MFCreateTrackedSample()?;
        let sample: IMFSample = tracked.cast()?;
        let buffer =
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, surface.texture.as_ref(), 0, false)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        let callback: IMFAsyncCallback = SampleLease {
            _surface: surface.clone(),
        }
        .into();
        tracked.SetAllocator(&callback, None)?;
        Ok(sample)
    }
}

fn read_bitstream(sample: &IMFSample) -> Result<Vec<u8>> {
    // SAFETY: this is compressed MFT output. Lock makes len bytes readable
    // until Unlock, and the resulting Vec owns its bytes independently.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let guard = BitstreamLock(&buffer);
        let bytes = if len == 0 {
            Vec::new()
        } else {
            if data.is_null() {
                return Err(CodecError::Configuration("MFT bitstream buffer missing"));
            }
            std::slice::from_raw_parts(data, len as usize).to_vec()
        };
        drop(guard);
        Ok(bytes)
    }
}

struct BitstreamLock<'a>(&'a IMFMediaBuffer);

impl Drop for BitstreamLock<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard is created after exactly one successful Lock and
        // is dropped while the compressed output buffer is still alive.
        let _ = unsafe { self.0.Unlock() };
    }
}

#[cfg(test)]
mod hardware_tests;

#[cfg(test)]
mod progress_tests {
    use super::*;

    #[test]
    fn deadline_detects_a_stalled_sample_or_missing_input_credit() {
        let start = Instant::now();
        let deadline = start + ENCODER_PROGRESS_TIMEOUT;
        assert!(check_encoder_progress(deadline, None).is_ok());
        assert!(check_encoder_progress(deadline - Duration::from_millis(1), Some(start)).is_ok());
        assert!(matches!(
            check_encoder_progress(deadline, Some(start)),
            Err(CodecError::Stalled)
        ));
    }

    #[test]
    fn rejected_input_expires_even_with_available_credit() {
        let rejected = Instant::now();
        let deadline = rejected + ENCODER_PROGRESS_TIMEOUT;
        assert!(
            check_input_progress(deadline - Duration::from_millis(1), None, Some(rejected)).is_ok()
        );
        assert!(matches!(
            check_input_progress(deadline, None, Some(rejected)),
            Err(CodecError::Stalled)
        ));
        assert!(check_input_progress(deadline, None, None).is_ok());
    }
}

#[cfg(test)]
mod tuning_tests {
    use super::*;
    use windows::Win32::{
        Foundation::{E_FAIL, E_OUTOFMEMORY},
        Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED,
    };

    #[test]
    fn gop_size_defaults_to_two_seconds_and_honors_override() {
        let mut config = EncoderConfig {
            size: (2880, 1800),
            fps: 120,
            bitrate_kbps: 80_000,
            max_bitrate_kbps: Some(100_000),
            gop_secs: None,
        };
        assert_eq!(config.gop_size(), 240);
        config.fps = 60;
        assert_eq!(config.gop_size(), 120);
        config.gop_secs = Some(8);
        assert_eq!(config.gop_size(), 480);
        config.fps = 90;
        assert_eq!(config.gop_size(), 720);
        config.fps = 120;
        assert_eq!(config.gop_size(), 960);
        config.fps = 240;
        assert_eq!(config.gop_size(), 1200);
        config.gop_secs = Some(0);
        config.fps = 30;
        assert_eq!(config.gop_size(), 60);
    }

    #[test]
    fn startup_peak_only_reserves_sharp_headroom_in_cbr() {
        let config = EncoderConfig {
            size: (2880, 1800),
            fps: 120,
            bitrate_kbps: 100_000,
            max_bitrate_kbps: Some(100_000),
            gop_secs: None,
        };
        assert_eq!(config.startup_peak_bps("LowDelayVBR").unwrap(), 100_000_000);
        assert_eq!(config.startup_peak_bps("default").unwrap(), 100_000_000);
        assert_eq!(config.startup_peak_bps("CBR").unwrap(), 240_000_000);
    }

    #[test]
    fn continuous_mean_and_peak_respect_the_ceiling() {
        let mut config = EncoderConfig {
            size: (1920, 1200),
            fps: 60,
            bitrate_kbps: 20_000,
            max_bitrate_kbps: None,
            gop_secs: None,
        };
        assert_eq!(config.bitrate_targets().unwrap(), (20_000_000, 30_000_000));
        config.max_bitrate_kbps = Some(26_000);
        assert_eq!(config.bitrate_targets().unwrap(), (20_000_000, 26_000_000));
        config.bitrate_kbps = 28_000;
        assert_eq!(config.bitrate_targets().unwrap(), (26_000_000, 26_000_000));
    }

    #[test]
    fn static_sharp_preserves_per_frame_budget_at_high_refresh() {
        let mut config = EncoderConfig {
            size: (2880, 1800),
            fps: 60,
            bitrate_kbps: 30_000,
            max_bitrate_kbps: Some(30_000),
            gop_secs: None,
        };
        assert_eq!(config.bitrate_targets().unwrap(), (30_000_000, 30_000_000));
        assert_eq!(
            config.static_sharp_targets().unwrap(),
            (60_000_000, 90_000_000)
        );
        config.fps = 120;
        assert_eq!(
            config.static_sharp_targets().unwrap(),
            (120_000_000, 180_000_000)
        );
    }

    #[test]
    fn static_sharp_caps_extreme_targets_without_overflow() {
        let mut config = EncoderConfig {
            size: (2880, 1800),
            fps: 120,
            bitrate_kbps: 100_000,
            max_bitrate_kbps: Some(100_000),
            gop_secs: None,
        };
        assert_eq!(
            config.static_sharp_targets().unwrap(),
            (240_000_000, 240_000_000)
        );
        config.fps = u32::MAX;
        config.bitrate_kbps = (u32::MAX / 3 * 2) / 1000;
        config.max_bitrate_kbps = None;
        assert_eq!(
            config.static_sharp_targets().unwrap(),
            (240_000_000, 240_000_000)
        );
    }

    #[test]
    fn optional_tuning_warns_only_for_unsupported_values() {
        let mut warnings = Vec::new();
        check_optional_tuning("low latency", S_OK, &mut warnings).unwrap();
        assert!(warnings.is_empty());

        let unsupported = [
            S_FALSE,
            E_INVALIDARG,
            E_NOTIMPL,
            MF_E_UNSUPPORTED_REPRESENTATION,
            MF_E_ATTRIBUTENOTFOUND,
        ];
        for status in unsupported {
            assert!(unsupported_tuning_value(status));
            check_optional_tuning("low latency", status, &mut warnings).unwrap();
            assert!(warnings.last().unwrap().contains(&format!("{status:?}")));
        }

        for status in [DXGI_ERROR_DEVICE_REMOVED, E_OUTOFMEMORY, E_FAIL] {
            assert!(!unsupported_tuning_value(status));
            let error = check_optional_tuning("low latency", status, &mut warnings).unwrap_err();
            assert!(!error.allows_fallback());
            assert!(
                matches!(error, CodecError::EncoderTuning { status: actual, .. } if actual == status)
            );
        }
        assert_eq!(warnings.len(), unsupported.len());
    }

    #[test]
    fn negotiation_does_not_relax_fatal_device_or_memory_errors() {
        for status in [DXGI_ERROR_DEVICE_REMOVED, E_OUTOFMEMORY, E_FAIL] {
            assert!(!media_type_error(WinError::from(status)).allows_fallback());
            assert!(!CodecError::Windows(WinError::from(status)).allows_fallback());
        }
        assert!(media_type_error(WinError::from(MF_E_INVALIDMEDIATYPE)).allows_fallback());
        assert!(media_type_error(WinError::from(E_INVALIDARG)).allows_fallback());
        assert!(!CodecError::Windows(WinError::from(E_INVALIDARG)).allows_fallback());
    }

    #[test]
    fn async_attribute_only_defaults_when_missing() {
        assert!(!async_attribute(Err(WinError::from(MF_E_ATTRIBUTENOTFOUND))).unwrap());
        assert!(async_attribute(Ok(1)).unwrap());
        for status in [E_OUTOFMEMORY, MF_E_INVALIDTYPE, E_FAIL] {
            let error = async_attribute(Err(WinError::from(status))).unwrap_err();
            assert!(!error.allows_fallback());
            assert!(
                matches!(error, CodecError::Attribute { source, .. } if source.code() == status)
            );
        }
    }
}
