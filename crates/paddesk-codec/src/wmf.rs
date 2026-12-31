use std::{
    collections::BTreeMap,
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

use paddesk_capture::GraphicsDevice;
use windows::{
    core::{implement, Error as WinError, Interface, Ref, GUID},
    Win32::{
        Foundation::{E_NOTIMPL, LUID, RPC_E_CHANGED_MODE, VARIANT_BOOL},
        Graphics::Direct3D11::ID3D11Texture2D,
        Media::MediaFoundation::*,
        System::{
            Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
            Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4},
        },
    },
};

use crate::{converter::valid_nv12_size, AnnexBError, CodecId, Nv12Surface, ParameterSets};

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("hardware encoder made no progress before the deadline")]
    Stalled,
    #[error(transparent)]
    Windows(#[from] WinError),
    #[error(transparent)]
    AnnexB(#[from] AnnexBError),
    #[error("{0}")]
    Configuration(&'static str),
    #[error("hardware encoder {codec:?} unavailable on the selected adapter: {details}")]
    NoEncoder { codec: CodecId, details: String },
}

type Result<T> = std::result::Result<T, CodecError>;

const MAX_IN_FLIGHT: usize = 2;

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub size: (u32, u32),
    pub fps: u32,
    pub bitrate_kbps: u32,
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
    enumerate(adapter, codec)?
        .iter()
        .map(|activate| {
            Ok(EncoderInfo {
                name: friendly_name(activate)?,
                codec,
            })
        })
        .collect()
}

const ENCODER_PROGRESS_TIMEOUT: Duration = Duration::from_secs(2);

fn check_encoder_progress(now: Instant, start: Option<Instant>) -> Result<()> {
    if start.is_some_and(|start| now.saturating_duration_since(start) >= ENCODER_PROGRESS_TIMEOUT) {
        return Err(CodecError::Stalled);
    }
    Ok(())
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
    _manager: IMFDXGIDeviceManager,
    graphics: GraphicsDevice,
    input: u32,
    output: u32,
    credits: u32,
    credit_wait_since: Option<Instant>,
    codec: CodecId,
    config: EncoderConfig,
    name: String,
    rate_control: &'static str,
    tuning_warnings: Vec<String>,
    pending: BTreeMap<i64, PendingFrame>,
    next_frame: i64,
    request_idr: bool,
    request_sharp: bool,
    sharp_active: bool,
    annex_b: ParameterSets,
    _runtime: MfRuntime,
}

impl WmfHardwareEncoder {
    pub fn new(graphics: GraphicsDevice, codec: CodecId, config: EncoderConfig) -> Result<Self> {
        if !valid_nv12_size(config.size) || config.fps == 0 || config.fps > 10_000_000 {
            return Err(CodecError::Configuration(
                "invalid encoder dimensions or frame rate",
            ));
        }
        let bitrate = bits_per_second(config.bitrate_kbps)?;
        let runtime = MfRuntime::new()?;
        let mut errors = Vec::new();
        for activation in enumerate(Some(graphics.adapter_luid()), codec)? {
            let name = friendly_name(&activation)?;
            match setup_mft(&graphics, activation, codec, config, bitrate) {
                Ok(setup) => {
                    let mut encoder = Self {
                        mft: setup.transform,
                        credit_wait_since: setup.events.as_ref().map(|_| Instant::now()),
                        events: setup.events,
                        api: setup.api,
                        _manager: setup.manager,
                        graphics,
                        input: setup.input,
                        output: setup.output,
                        credits: 0,
                        codec,
                        config,
                        name,
                        rate_control: setup.rate_control,
                        tuning_warnings: setup.warnings,
                        pending: BTreeMap::new(),
                        next_frame: 0,
                        request_idr: false,
                        request_sharp: false,
                        sharp_active: false,
                        annex_b: ParameterSets::new(codec),
                        _runtime: runtime,
                    };
                    encoder.seed_parameter_sets()?;
                    return Ok(encoder);
                }
                Err(err) => errors.push(format!("{name}: {err}")),
            }
        }
        Err(CodecError::NoEncoder {
            codec,
            details: if errors.is_empty() {
                "no registered MFT".into()
            } else {
                errors.join(" | ")
            },
        })
    }

    /// Prefer HEVC, then try H.264 on the same adapter if HEVC initialization fails.
    /// Returns the HEVC failure reason when a fallback was needed.
    pub fn preferred(
        graphics: GraphicsDevice,
        config: EncoderConfig,
    ) -> Result<(Self, Option<CodecError>)> {
        match Self::new(graphics.clone(), CodecId::Hevc, config) {
            Ok(encoder) => Ok((encoder, None)),
            Err(hevc) => Ok((Self::new(graphics, CodecId::H264, config)?, Some(hevc))),
        }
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
                    static_sharp: pending.static_sharp,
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
            set_color_attributes(&media_type)?;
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

    fn restore_bitrate(&mut self) -> Result<()> {
        if self.sharp_active {
            set_uint(
                &self.api,
                &CODECAPI_AVEncCommonMeanBitRate,
                bits_per_second(self.config.bitrate_kbps)?,
            )?;
            self.sharp_active = false;
        }
        Ok(())
    }
}

impl VideoEncoder for WmfHardwareEncoder {
    fn try_submit(&mut self, surface: &Nv12Surface, capture_ts_us: u64) -> Result<bool> {
        if self.pending.len() >= MAX_IN_FLIGHT
            || self.sharp_active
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
        let sample = wrap_surface(surface, pts, duration)?;
        if self.request_idr || self.request_sharp {
            set_uint(&self.api, &CODECAPI_AVEncVideoForceKeyFrame, 1)?;
        }
        if self.request_sharp {
            let normal = bits_per_second(self.config.bitrate_kbps)?;
            let boosted = normal + normal / 2;
            set_uint(&self.api, &CODECAPI_AVEncCommonMeanBitRate, boosted)?;
            self.sharp_active = true;
        }
        let submitted = Instant::now();
        // SAFETY: sample is a live DXGI-backed MF sample on the manager's device.
        // Async input is sent only after a NeedInput event provides a credit.
        let result = unsafe { self.mft.inner.ProcessInput(self.input, &sample, 0) };
        if let Err(err) = result {
            self.restore_bitrate()?;
            if err.code() == MF_E_NOTACCEPTING && self.events.is_none() {
                return Ok(false);
            }
            return Err(err.into());
        }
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
                static_sharp: self.request_sharp,
            },
        );
        self.next_frame += 1;
        self.request_idr = false;
        self.request_sharp = false;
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
            check_encoder_progress(now, self.credit_wait_since)?;
        }
        Ok(frame)
    }

    fn force_keyframe(&mut self) {
        self.request_idr = true;
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<()> {
        let bitrate = bits_per_second(kbps)?;
        if !self.sharp_active {
            set_uint(&self.api, &CODECAPI_AVEncCommonMeanBitRate, bitrate)?;
        }
        self.config.bitrate_kbps = kbps;
        Ok(())
    }

    fn trigger_static_sharp(&mut self) {
        self.request_sharp = true;
    }
}

struct Setup {
    transform: Transform,
    api: ICodecAPI,
    manager: IMFDXGIDeviceManager,
    events: Option<IMFMediaEventGenerator>,
    input: u32,
    output: u32,
    rate_control: &'static str,
    warnings: Vec<String>,
}

fn setup_mft(
    graphics: &GraphicsDevice,
    activation: IMFActivate,
    codec: CodecId,
    config: EncoderConfig,
    bitrate: u32,
) -> Result<Setup> {
    // SAFETY: startup is active on this thread, all COM interfaces are owned,
    // and out parameters and the D3D manager remain live for their calls.
    unsafe {
        let inner: IMFTransform = activation.ActivateObject()?;
        let mut transform = Transform {
            inner,
            activation,
            streaming: false,
        };
        let mft = &transform.inner;
        let attributes = mft.GetAttributes()?;
        let events = if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            Some(mft.cast()?)
        } else {
            None
        };
        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or(CodecError::Configuration("MF DXGI device manager missing"))?;
        manager.ResetDevice(graphics.device(), token)?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let (mut input, mut output) = (0, 0);
        mft.GetStreamCount(&mut input, &mut output)?;
        if (input, output) != (1, 1) {
            return Err(CodecError::Configuration(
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
        let mut warnings = Vec::new();
        api.SetValue(&CODECAPI_AVEncCommonLowLatency, &boolean_variant(true))?;
        set_uint(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0)?;
        let controls = [
            (
                "quality vs speed",
                CODECAPI_AVEncCommonQualityVsSpeed,
                uint_variant(40),
            ),
            ("GOP size", CODECAPI_AVEncMPVGOPSize, uint_variant(300)),
        ];
        for (label, guid, value) in controls {
            if let Err(err) = api.SetValue(&guid, &value) {
                warnings.push(format!("{label}: {err}"));
            }
        }
        let rate_control = if set_uint(
            &api,
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
        )
        .is_ok()
        {
            "LowDelayVBR"
        } else {
            set_uint(
                &api,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
            )?;
            "CBR"
        };
        for (label, guid, value) in [
            ("mean bitrate", CODECAPI_AVEncCommonMeanBitRate, bitrate),
            (
                "maximum bitrate",
                CODECAPI_AVEncCommonMaxBitRate,
                bitrate + bitrate / 2,
            ),
        ] {
            if let Err(err) = set_uint(&api, &guid, value) {
                warnings.push(format!("{label}: {err}"));
            }
        }
        let output_type = video_type(subtype(codec), config)?;
        output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        let profile = match codec {
            CodecId::Hevc => eAVEncH265VProfile_Main_420_8.0,
            CodecId::H264 => eAVEncH264VProfile_High.0,
        };
        output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
        mft.SetOutputType(output, &output_type, 0)?;
        let input_type = video_type(MFVideoFormat_NV12, config)?;
        mft.SetInputType(input, &input_type, 0)?;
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

fn enumerate(adapter: Option<LUID>, codec: CodecId) -> Result<Vec<IMFActivate>> {
    let mut raw: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0;
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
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
        let result = (0..count as usize)
            .filter_map(|i| raw.add(i).read())
            .collect();
        CoTaskMemFree(Some(raw.cast()));
        Ok(result)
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

fn video_type(subtype: GUID, config: EncoderConfig) -> Result<IMFMediaType> {
    // SAFETY: the media type is owned, and each GUID lives through its call.
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.size))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pair((config.fps, 1)))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair((1, 1)))?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        set_color_attributes(&media_type)?;
        Ok(media_type)
    }
}

fn set_color_attributes(media_type: &IMFMediaType) -> Result<()> {
    // SAFETY: the type and all referenced attribute keys are live.
    unsafe {
        media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        media_type.SetUINT32(
            &MF_MT_VIDEO_CHROMA_SITING,
            MFVideoChromaSubsampling_MPEG2.0 as u32,
        )?;
        Ok(())
    }
}

fn bits_per_second(kbps: u32) -> Result<u32> {
    kbps.checked_mul(1000)
        .filter(|&bps| bps > 0 && bps <= u32::MAX / 3 * 2)
        .ok_or(CodecError::Configuration("encoder bitrate out of range"))
}

fn set_uint(api: &ICodecAPI, key: &GUID, value: u32) -> Result<()> {
    // SAFETY: the VARIANT is a plain VT_UI4 and is valid through SetValue.
    unsafe { api.SetValue(key, &uint_variant(value))? };
    Ok(())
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
}
