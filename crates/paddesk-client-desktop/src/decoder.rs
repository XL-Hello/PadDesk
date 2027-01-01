use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use paddesk_capture::{adapters, GraphicsDevice};
use paddesk_client_core::VideoFrame;
use paddesk_codec::{
    adapter_tier, is_wmf_incompatibility, pack_nv12, AdapterLuid, CodecPolicy, CodecTier,
};
use paddesk_protocol::{CodecId, ColorRange, DisplayConfigAck, VideoFlags};
use windows::{
    core::{Interface, GUID, HRESULT},
    Win32::{
        Foundation::{E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, RPC_E_CHANGED_MODE, VARIANT_BOOL},
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::*,
        System::{
            Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
            Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4},
        },
    },
};

struct MfRuntime {
    com_owned: bool,
    started: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

impl MfRuntime {
    fn new() -> Result<Self> {
        // SAFETY: calls are paired with cleanup on the owning application thread.
        let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if status != RPC_E_CHANGED_MODE {
            status.ok()?;
        }
        let mut runtime = Self {
            com_owned: status.is_ok(),
            started: false,
            _thread_bound: PhantomData,
        };
        // SAFETY: startup occurs outside an MF work queue and is paired with MFShutdown.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        }
        runtime.started = true;
        Ok(runtime)
    }
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        // SAFETY: this guard is thread-bound and releases its own startup/init references.
        unsafe {
            if self.started {
                let _ = MFShutdown();
            }
            if self.com_owned {
                CoUninitialize();
            }
        }
    }
}

struct Transform {
    inner: IMFTransform,
    activation: IMFActivate,
    hardware: bool,
}

impl Drop for Transform {
    fn drop(&mut self) {
        // SAFETY: the transform and its activation are live and only used on the owning thread.
        unsafe {
            let _ = self
                .inner
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.inner.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if self.hardware {
                let _ = self.inner.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            let _ = self.activation.ShutdownObject();
        }
    }
}

pub struct DecodedFrame {
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
    pub input: VideoFrame,
    pub decode_elapsed: Duration,
    // Keep the decoder's pool lease until the renderer replaces this frame.
    _lease: FrameLease,
}

pub struct WmfHardwareDecoder {
    transform: Transform,
    events: Option<IMFMediaEventGenerator>,
    _manager: Option<IMFDXGIDeviceManager>,
    software: Option<SoftwareOutput>,
    graphics: GraphicsDevice,
    input: u32,
    output: u32,
    credits: usize,
    tick: i64,
    duration: i64,
    pending: BTreeMap<i64, (VideoFrame, Instant)>,
    retained_tail: usize,
    has_output: bool,
    policy: CodecPolicy,
    tried: HashSet<DecoderId>,
    runtime: Rc<MfRuntime>,
}

impl WmfHardwareDecoder {
    pub fn new(mode: &DisplayConfigAck, policy: CodecPolicy) -> Result<Self> {
        let runtime = Rc::new(MfRuntime::new()?);
        let mut tried = HashSet::new();
        let selected = select_decoder(mode, policy, &mut tried)?;
        Ok(Self::from_selected(mode, policy, runtime, tried, selected))
    }

    fn from_selected(
        mode: &DisplayConfigAck,
        policy: CodecPolicy,
        runtime: Rc<MfRuntime>,
        tried: HashSet<DecoderId>,
        selected: SelectedDecoder,
    ) -> Self {
        let SelectedDecoder {
            opened,
            graphics,
            tier,
            path,
            label,
            name,
            rejected,
        } = selected;
        let kind = if path == DecodePath::Software {
            "software"
        } else {
            "hardware"
        };
        let scheduling = if opened.events.is_some() {
            "async"
        } else {
            "sync"
        };
        println!(
            "{kind} decoder {name} ({}, {path:?}, {scheduling}) on {label}",
            tier.label()
        );
        for reason in rejected {
            println!("decoder fallback: {reason}");
        }
        Self {
            transform: opened.transform,
            events: opened.events,
            _manager: opened.manager,
            software: opened.software,
            graphics,
            input: opened.input,
            output: opened.output,
            credits: 0,
            tick: 0,
            duration: 10_000_000 / i64::from(mode.applied_hz.max(1)),
            pending: BTreeMap::new(),
            retained_tail: usize::from(
                path == DecodePath::Software && mode.applied_codec == CodecId::Hevc,
            ),
            has_output: false,
            policy,
            tried,
            runtime,
        }
    }

    pub fn fallback(&mut self, mode: &DisplayConfigAck, reason: anyhow::Error) -> Result<()> {
        if !self.policy.auto_fallback {
            return Err(reason.context(
                "hardware decoder rejected the stream and automatic fallback is disabled",
            ));
        }
        eprintln!("decoder fallback for {:?}: {reason:#}", mode.applied_codec);
        let selected = select_decoder(mode, self.policy, &mut self.tried).with_context(|| {
            format!("hardware decoder failed ({reason:#}); no replacement decoder could be opened")
        })?;
        *self = Self::from_selected(
            mode,
            self.policy,
            self.runtime.clone(),
            std::mem::take(&mut self.tried),
            selected,
        );
        Ok(())
    }

    pub fn graphics(&self) -> &GraphicsDevice {
        &self.graphics
    }

    pub fn reset(&mut self) -> Result<()> {
        // SAFETY: the transform remains alive on its owner thread; flushing abandons pending samples.
        unsafe {
            self.transform
                .inner
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            self.transform
                .inner
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        self.credits = 0;
        self.pending.clear();
        self.has_output = false;
        Ok(())
    }

    pub fn submit(&mut self, queued: &mut Option<VideoFrame>, discontinuity: bool) -> Result<()> {
        let Some(frame) = queued.as_ref() else {
            return Ok(());
        };
        if self.pending.len() >= 8 || !self.can_submit() {
            return Ok(());
        }
        let timestamp = self.tick * self.duration;
        let sample = sample(
            &frame.frame.annex_b,
            timestamp,
            self.duration,
            frame.frame.vflags.contains(VideoFlags::IS_KEYFRAME),
            discontinuity,
        )?;
        let start = Instant::now();
        if self.submit_sample(&sample)? {
            self.pending
                .insert(timestamp, (queued.take().unwrap(), start));
        }
        Ok(())
    }

    fn can_submit(&self) -> bool {
        self.events.is_none() || self.credits != 0
    }

    fn submit_sample(&mut self, sample: &IMFSample) -> Result<bool> {
        // SAFETY: sample and transform are live on the decoder thread. Media Foundation
        // retains a reference when it accepts the compressed sample.
        match unsafe { self.transform.inner.ProcessInput(self.input, sample, 0) } {
            Ok(()) => {
                self.credits = self.credits.saturating_sub(1);
                self.tick += 1;
                Ok(true)
            }
            Err(error) if error.code() == MF_E_NOTACCEPTING => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn poll(&mut self) -> Result<Option<DecodedFrame>> {
        if self.events.is_none() && self.pending.is_empty() {
            return Ok(None);
        }
        Ok(self.poll_raw()?.and_then(|frame| self.associate(frame)))
    }

    fn poll_raw(&mut self) -> Result<Option<DecodedFrameRaw>> {
        let Some(events) = self.events.clone() else {
            return self.output_frame();
        };
        for _ in 0..64 {
            // SAFETY: event polling is nonblocking and the generator belongs to this live MFT.
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            // SAFETY: event is a live, owned COM reference for both reads.
            let kind = unsafe {
                event.GetStatus()?.ok()?;
                event.GetType()?
            };
            if kind == METransformNeedInput.0 as u32 {
                self.credits = self.credits.saturating_add(1);
            } else if kind == METransformHaveOutput.0 as u32 {
                if let Some(frame) = self.output_frame()? {
                    return Ok(Some(frame));
                }
            }
        }
        Ok(None)
    }

    pub fn stalled(&self) -> bool {
        // The inbox software HEVC decoder can retain the most recent frame
        // until the next input or drain even with low-latency mode enabled.
        if self.has_output && self.pending.len() <= self.retained_tail {
            return false;
        }
        self.pending
            .values()
            .next()
            .is_some_and(|(_, start)| start.elapsed() > Duration::from_secs(1))
    }

    fn output_frame(&mut self) -> Result<Option<DecodedFrameRaw>> {
        // SAFETY: ProcessOutput writes only the supplied buffer and status. COM
        // samples/events are moved from the ManuallyDrop slots exactly once.
        unsafe {
            loop {
                let info = self.transform.inner.GetOutputStreamInfo(self.output)?;
                let provided = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32;
                let caller_sample = if info.dwFlags & provided == 0 {
                    if self.software.is_none() {
                        return Err(HardwareOutputIncompatible(
                            "transform requires caller-allocated memory",
                        )
                        .into());
                    }
                    let sample = MFCreateSample()?;
                    let buffer = MFCreateAlignedMemoryBuffer(
                        info.cbSize.max(1),
                        info.cbAlignment.saturating_sub(1),
                    )?;
                    sample.AddBuffer(&buffer)?;
                    Some(sample)
                } else {
                    None
                };
                let mut buffer = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.output,
                    pSample: ManuallyDrop::new(caller_sample),
                    ..Default::default()
                };
                let mut status = 0;
                let result = self.transform.inner.ProcessOutput(
                    0,
                    std::slice::from_mut(&mut buffer),
                    &mut status,
                );
                let sample = ManuallyDrop::take(&mut buffer.pSample);
                drop(ManuallyDrop::take(&mut buffer.pEvents));
                match result {
                    Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        return Ok(None)
                    }
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let hardware = self.software.is_none();
                        let ty = set_nv12(&self.transform.inner, self.output, hardware).map_err(
                            |error| {
                                if hardware
                                    && allows_candidate_fallback(&error)
                                    && error.downcast_ref::<HardwareOutputIncompatible>().is_none()
                                {
                                    error.context(HardwareOutputIncompatible(
                                        "stream change no longer offers hardware NV12",
                                    ))
                                } else {
                                    error
                                }
                            },
                        )?;
                        if let Some(software) = &mut self.software {
                            software.set_type(&self.graphics, &ty)?;
                        }
                        if self.events.is_some() {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                    Ok(()) => {}
                }
                let no_sample = MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32;
                if buffer.dwStatus & no_sample == no_sample {
                    return Ok(None);
                }
                let Some(sample) = sample else {
                    return Ok(None);
                };
                if let Some(software) = &mut self.software {
                    let timestamp = sample.GetSampleTime()?;
                    let texture = software.upload(&self.graphics, &sample)?;
                    return Ok(Some(DecodedFrameRaw {
                        texture: texture.as_ref().clone(),
                        subresource: 0,
                        timestamp,
                        lease: FrameLease::Software { _texture: texture },
                    }));
                }
                return hardware_frame(&self.graphics, sample).map(Some);
            }
        }
    }

    fn associate(&mut self, frame: DecodedFrameRaw) -> Option<DecodedFrame> {
        let (input, started) = self.pending.remove(&frame.timestamp)?;
        self.has_output = true;
        Some(DecodedFrame {
            texture: frame.texture,
            subresource: frame.subresource,
            input,
            decode_elapsed: started.elapsed(),
            _lease: frame.lease,
        })
    }
}

struct DecodedFrameRaw {
    texture: ID3D11Texture2D,
    subresource: u32,
    timestamp: i64,
    lease: FrameLease,
}

enum FrameLease {
    Hardware { _sample: IMFSample },
    Software { _texture: Arc<ID3D11Texture2D> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DecodePath {
    HardwareMft,
    Dxva,
    Software,
}

struct Opened {
    transform: Transform,
    events: Option<IMFMediaEventGenerator>,
    manager: Option<IMFDXGIDeviceManager>,
    software: Option<SoftwareOutput>,
    input: u32,
    output: u32,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DecoderId {
    luid: AdapterLuid,
    path: DecodePath,
    activation: ActivationId,
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum ActivationId {
    Class(GUID),
    Registered { name: String, index: usize },
}

struct SelectedDecoder {
    opened: Opened,
    graphics: GraphicsDevice,
    path: DecodePath,
    tier: CodecTier,
    name: String,
    label: String,
    rejected: Vec<String>,
}

#[derive(Debug)]
struct NoCompatibleDecoder;

impl fmt::Display for NoCompatibleDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no compatible Media Foundation decoder")
    }
}

#[derive(Debug)]
pub struct HardwareOutputIncompatible(&'static str);

impl fmt::Display for HardwareOutputIncompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "hardware decoder output incompatible with D3D11: {}",
            self.0
        )
    }
}

impl std::error::Error for HardwareOutputIncompatible {}

#[derive(Debug)]
struct AttributeQuery(&'static str);

impl fmt::Display for AttributeQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "decoder attribute {} could not be read", self.0)
    }
}

fn error_hresult(error: &anyhow::Error) -> Option<HRESULT> {
    error
        .downcast_ref::<windows::core::Error>()
        .map(windows::core::Error::code)
        .or_else(
            || match error.downcast_ref::<paddesk_capture::CaptureError>() {
                Some(paddesk_capture::CaptureError::Windows(error)) => Some(error.code()),
                _ => None,
            },
        )
}

fn allows_candidate_fallback(error: &anyhow::Error) -> bool {
    error.downcast_ref::<AttributeQuery>().is_none()
        && (error.downcast_ref::<NoCompatibleDecoder>().is_some()
            || error.downcast_ref::<HardwareOutputIncompatible>().is_some()
            || error_hresult(error).is_some_and(is_wmf_incompatibility))
}

pub fn recoverable_input_damage(error: &anyhow::Error) -> bool {
    matches!(
        error_hresult(error),
        Some(MF_E_INVALID_STREAM_DATA | MF_E_INVALID_FILE_FORMAT)
    )
}

fn record_rejection(rejected: &mut Vec<String>, label: &str, error: anyhow::Error) -> Result<()> {
    if !allows_candidate_fallback(&error) {
        return Err(error.context(label.to_owned()));
    }
    rejected.push(format!("{label}: {error:#}"));
    Ok(())
}

pub fn probe_decoder_codecs(
    policy: CodecPolicy,
    size: (u16, u16),
    hz: u16,
    requested: Option<CodecId>,
) -> Result<Vec<CodecId>> {
    let _runtime = MfRuntime::new()?;
    let mut codecs = Vec::new();
    for codec in policy
        .codec_preference
        .codecs()
        .into_iter()
        .filter(|&codec| requested.is_none_or(|requested| codec == requested))
    {
        let mode = DisplayConfigAck {
            ok: true,
            applied_w: size.0,
            applied_h: size.1,
            applied_hz: hz,
            applied_codec: codec,
            color_range: ColorRange::Limited,
            error_msg: None,
        };
        match select_decoder(&mode, policy, &mut HashSet::new()) {
            Ok(_) => codecs.push(codec),
            Err(error) if error.downcast_ref::<NoCompatibleDecoder>().is_some() => {
                eprintln!("local decoder probe: {error:#}");
            }
            Err(error) => return Err(error).context(format!("probe local {codec:?} decoder")),
        }
    }
    Ok(codecs)
}

fn select_decoder(
    mode: &DisplayConfigAck,
    policy: CodecPolicy,
    tried: &mut HashSet<DecoderId>,
) -> Result<SelectedDecoder> {
    let mut gpus = Vec::new();
    for adapter in adapters()? {
        // SAFETY: the live adapter returns a descriptor by value.
        let desc = unsafe { adapter.GetDesc1()? };
        if let Some(tier) = adapter_tier(&desc) {
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_owned();
            gpus.push((tier, name, adapter));
        }
    }
    let mut rejected = Vec::new();
    for &tier in policy.acceleration_priority.tiers() {
        let before = rejected.len();
        for (_, label, adapter) in gpus
            .iter()
            .filter(|gpu| gpu.0 == tier || tier == CodecTier::CpuSoftware)
        {
            let graphics = match GraphicsDevice::on_adapter(adapter) {
                Ok(graphics) => graphics,
                Err(error) => {
                    record_rejection(&mut rejected, label, error.into())?;
                    continue;
                }
            };
            let strategies: &[DecodePath] = if tier == CodecTier::CpuSoftware {
                &[DecodePath::Software]
            } else {
                &[DecodePath::HardwareMft, DecodePath::Dxva]
            };
            for &path in strategies {
                if path == DecodePath::Dxva {
                    match dxva_available(&graphics, mode) {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(error) => {
                            record_rejection(&mut rejected, label, error)?;
                            continue;
                        }
                    }
                }
                let activations = match enumerate(&graphics, mode.applied_codec, path) {
                    Ok(activations) => activations,
                    Err(error) => {
                        record_rejection(&mut rejected, label, error)?;
                        continue;
                    }
                };
                for (index, activation) in activations.into_iter().enumerate() {
                    let luid = graphics.adapter_luid();
                    let name = decoder_name(&activation)?;
                    // SAFETY: the registered activation and its CLSID attribute are live.
                    let id = match unsafe { activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) } {
                        Ok(clsid) => ActivationId::Class(clsid),
                        // Packaged decoders can omit CLSID. Use their name and
                        // position in this adapter/path's registered list.
                        Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => {
                            ActivationId::Registered {
                                name: name.clone(),
                                index,
                            }
                        }
                        Err(error) => {
                            return Err(anyhow::Error::from(error)
                                .context(AttributeQuery("MFT_TRANSFORM_CLSID_Attribute")))
                        }
                    };
                    if !tried.insert(DecoderId {
                        luid: (luid.HighPart, luid.LowPart),
                        path,
                        activation: id,
                    }) {
                        continue;
                    }
                    match open(activation, &graphics, mode, path) {
                        Ok(opened) => {
                            return Ok(SelectedDecoder {
                                opened,
                                graphics,
                                path,
                                tier,
                                name,
                                label: label.clone(),
                                rejected,
                            })
                        }
                        Err(error) => record_rejection(
                            &mut rejected,
                            &format!("{label} / {name} ({path:?})"),
                            error,
                        )?,
                    }
                }
            }
        }
        if !policy.auto_fallback && rejected.len() != before {
            break;
        }
        if rejected.len() == before {
            rejected.push(format!(
                "{} has no remaining {:?} decoder candidate",
                tier.label(),
                mode.applied_codec
            ));
        }
    }
    Err(anyhow::anyhow!(
        "{:?}, {:?} (auto_fallback={}): {}",
        mode.applied_codec,
        policy.acceleration_priority,
        policy.auto_fallback,
        rejected.join(" | ")
    )
    .context(NoCompatibleDecoder))
}

fn hardware_frame(graphics: &GraphicsDevice, sample: IMFSample) -> Result<DecodedFrameRaw> {
    // SAFETY: the sample owns the buffer. GetResource returns an owned COM
    // reference on success, and the sample remains leased while the frame is used.
    unsafe {
        if sample.GetBufferCount()? == 0 {
            return Err(HardwareOutputIncompatible("output sample has no video buffer").into());
        }
        let buffer = sample
            .GetBufferByIndex(0)?
            .cast::<IMFDXGIBuffer>()
            .map_err(|error| {
                if error.code() == E_NOINTERFACE {
                    anyhow::Error::from(error)
                        .context(HardwareOutputIncompatible("output is in system memory"))
                } else {
                    error.into()
                }
            })?;
        let mut resource = ptr::null_mut();
        buffer
            .GetResource(&ID3D11Texture2D::IID, &mut resource)
            .map_err(|error| {
                if error.code() == E_NOINTERFACE {
                    anyhow::Error::from(error)
                        .context(HardwareOutputIncompatible("output is not a D3D11 texture"))
                } else {
                    error.into()
                }
            })?;
        if resource.is_null() {
            return Err(HardwareOutputIncompatible("output contains a null D3D11 texture").into());
        }
        let texture = ID3D11Texture2D::from_raw(resource);
        let subresource = buffer.GetSubresourceIndex()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_NV12 || texture.GetDevice()? != *graphics.device() {
            return Err(
                HardwareOutputIncompatible("output is not NV12 on the renderer's device").into(),
            );
        }
        Ok(DecodedFrameRaw {
            texture,
            subresource,
            timestamp: sample.GetSampleTime()?,
            lease: FrameLease::Hardware { _sample: sample },
        })
    }
}

fn dxva_available(graphics: &GraphicsDevice, mode: &DisplayConfigAck) -> Result<bool> {
    let profiles: &[_] = match mode.applied_codec {
        CodecId::H264 => &[
            D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
            D3D11_DECODER_PROFILE_H264_VLD_FGT,
        ],
        CodecId::Hevc => &[D3D11_DECODER_PROFILE_HEVC_VLD_MAIN],
    };
    let video: ID3D11VideoDevice = graphics.device().cast()?;
    // SAFETY: the device is live; profiles and mode descriptors are local.
    unsafe {
        for index in 0..video.GetVideoDecoderProfileCount() {
            let profile = video.GetVideoDecoderProfile(index)?;
            if profiles.contains(&profile)
                && video
                    .CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12)?
                    .as_bool()
            {
                let desc = D3D11_VIDEO_DECODER_DESC {
                    Guid: profile,
                    SampleWidth: mode.applied_w.into(),
                    SampleHeight: mode.applied_h.into(),
                    OutputFormat: DXGI_FORMAT_NV12,
                };
                if video.GetVideoDecoderConfigCount(&desc)? > 0 {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn open(
    activation: IMFActivate,
    graphics: &GraphicsDevice,
    mode: &DisplayConfigAck,
    path: DecodePath,
) -> Result<Opened> {
    // SAFETY: MF is started on this thread. Device, buffers and attribute references
    // remain live during setup, and the owned transform and manager outlive streaming.
    unsafe {
        let hardware = path != DecodePath::Software;
        let manager = if hardware {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("D3D11 manager unavailable")?;
            manager.ResetDevice(graphics.device(), token)?;
            Some(manager)
        } else {
            None
        };
        let transform = Transform {
            inner: activation.ActivateObject()?,
            activation,
            hardware,
        };
        let inner = &transform.inner;
        let attributes = inner.GetAttributes()?;
        let events = configure_mft(
            &attributes,
            || {
                if let Some(manager) = &manager {
                    if optional_u32(&attributes, &MF_SA_D3D11_AWARE, "MF_SA_D3D11_AWARE")? == 0 {
                        return Err(anyhow::anyhow!("MFT lacks D3D11 acceleration")
                            .context(NoCompatibleDecoder));
                    }
                    inner.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                }
                Ok(())
            },
            || Ok(inner.cast::<IMFMediaEventGenerator>()?),
        )?;
        enable_low_latency(inner, &attributes, mode.applied_codec)?;
        let mut input = [0];
        let mut output = [0];
        match inner.GetStreamIDs(&mut input, &mut output) {
            Ok(()) => {}
            Err(error) if error.code() == E_NOTIMPL => {}
            Err(error) => return Err(error.into()),
        }
        let input_id = input[0];
        let output_id = output[0];
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, &subtype(mode.applied_codec))?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            u64::from(mode.applied_w) << 32 | u64::from(mode.applied_h),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, u64::from(mode.applied_hz) << 32 | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        inner
            .SetInputType(input_id, &media, 0)
            .map_err(format_rejection)?;
        let ty = set_nv12(inner, output_id, hardware)?;
        let software = if hardware {
            None
        } else {
            Some(SoftwareOutput::new(graphics, &ty)?)
        };
        inner.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        inner.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(Opened {
            transform,
            events,
            manager,
            software,
            input: input_id,
            output: output_id,
        })
    }
}

fn configure_mft<T>(
    attributes: &IMFAttributes,
    bind_device: impl FnOnce() -> Result<()>,
    event_generator: impl FnOnce() -> Result<T>,
) -> Result<Option<T>> {
    let asynchronous = optional_u32(attributes, &MF_TRANSFORM_ASYNC, "MF_TRANSFORM_ASYNC")? != 0;
    if asynchronous {
        // SAFETY: this is the live transform attribute store on its owner thread.
        unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)? };
    }
    bind_device()?;
    asynchronous.then(event_generator).transpose()
}

fn optional_u32(attributes: &IMFAttributes, key: &GUID, name: &'static str) -> Result<u32> {
    // SAFETY: the live attribute store and key remain valid through the query.
    match unsafe { attributes.GetUINT32(key) } {
        Ok(value) => Ok(value),
        Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => Ok(0),
        Err(error) => Err(anyhow::Error::from(error).context(AttributeQuery(name))),
    }
}

fn format_rejection(error: windows::core::Error) -> anyhow::Error {
    if matches!(error.code(), E_INVALIDARG | MF_E_TRANSFORM_TYPE_NOT_SET) {
        anyhow::Error::from(error).context(NoCompatibleDecoder)
    } else {
        error.into()
    }
}

fn enable_low_latency(
    transform: &IMFTransform,
    attributes: &IMFAttributes,
    codec: CodecId,
) -> Result<()> {
    // SAFETY: the interfaces are live and accessed on the decoder thread;
    // the scalar VARIANT has no owned allocation.
    unsafe {
        let optional = |result: windows::core::Result<()>| match result {
            Err(error)
                if matches!(
                    error.code(),
                    E_NOTIMPL
                        | E_INVALIDARG
                        | MF_E_UNSUPPORTED_REPRESENTATION
                        | MF_E_ATTRIBUTENOTFOUND
                ) =>
            {
                Ok(())
            }
            result => result,
        };
        optional(attributes.SetUINT32(&MF_LOW_LATENCY, 1))?;
        let api = match transform.cast::<ICodecAPI>() {
            Ok(api) => api,
            Err(error) if error.code() == E_NOINTERFACE => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        // Microsoft's H.264 decoder takes UINT32; the HEVC decoder takes BOOL.
        let (kind, value) = match codec {
            CodecId::H264 => (VT_UI4, VARIANT_0_0_0 { ulVal: 1 }),
            CodecId::Hevc => (
                VT_BOOL,
                VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL(-1),
                },
            ),
        };
        let flag = VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: kind,
                    Anonymous: value,
                    ..Default::default()
                }),
            },
        };
        optional(api.SetValue(&CODECAPI_AVLowLatencyMode, &flag))?;
        Ok(())
    }
}

fn set_nv12(transform: &IMFTransform, stream: u32, hardware: bool) -> Result<IMFMediaType> {
    // SAFETY: this live transform is accessed on the owner thread at a type change.
    unsafe {
        for index in 0.. {
            match transform.GetOutputAvailableType(stream, index) {
                Ok(ty)
                    if ty
                        .GetGUID(&MF_MT_SUBTYPE)
                        .context(AttributeQuery("MF_MT_SUBTYPE"))?
                        == MFVideoFormat_NV12 =>
                {
                    transform
                        .SetOutputType(stream, &ty, 0)
                        .map_err(format_rejection)?;
                    let info = transform.GetOutputStreamInfo(stream)?;
                    let provided = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                        as u32;
                    if hardware && info.dwFlags & provided == 0 {
                        return Err(HardwareOutputIncompatible(
                            "NV12 negotiation requires caller-allocated output",
                        )
                        .into());
                    }
                    return Ok(transform.GetOutputCurrentType(stream)?);
                }
                Ok(_) => {}
                Err(err) => return Err(err).context("decoder has no NV12 output"),
            }
        }
    }
    unreachable!()
}

struct SoftwareOutput {
    size: (u32, u32),
    stride: usize,
    packed: Vec<u8>,
    slots: [Arc<ID3D11Texture2D>; 3],
}

impl SoftwareOutput {
    fn new(graphics: &GraphicsDevice, ty: &IMFMediaType) -> Result<Self> {
        let (size, stride) = Self::layout(ty)?;
        let slots = [
            Arc::new(upload_texture(graphics, size)?),
            Arc::new(upload_texture(graphics, size)?),
            Arc::new(upload_texture(graphics, size)?),
        ];
        Ok(Self {
            size,
            stride,
            packed: Vec::new(),
            slots,
        })
    }

    fn set_type(&mut self, graphics: &GraphicsDevice, ty: &IMFMediaType) -> Result<()> {
        let (size, stride) = Self::layout(ty)?;
        if size != self.size {
            *self = Self::new(graphics, ty)?;
        } else {
            self.stride = stride;
        }
        Ok(())
    }

    fn layout(ty: &IMFMediaType) -> Result<((u32, u32), usize)> {
        // SAFETY: the negotiated media type is live and its attributes are read-only.
        unsafe {
            let size = ty
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .context(AttributeQuery("MF_MT_FRAME_SIZE"))?;
            let size = ((size >> 32) as u32, size as u32);
            let valid = |value: u32| {
                value != 0
                    && value.is_multiple_of(2)
                    && value <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
            };
            ensure!(
                valid(size.0) && valid(size.1),
                "invalid NV12 decoder dimensions {size:?}"
            );
            let stride = match ty.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                Ok(value) => value as i32,
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => size.0 as i32,
                Err(error) => return Err(error.into()),
            };
            ensure!(
                stride >= size.0 as i32,
                "invalid NV12 decoder stride {stride}"
            );
            Ok((size, stride as usize))
        }
    }

    fn upload(
        &mut self,
        graphics: &GraphicsDevice,
        sample: &IMFSample,
    ) -> Result<Arc<ID3D11Texture2D>> {
        // SAFETY: sample storage remains owned while copying. The software MFT
        // supplies system memory, and the destination is on this protected context.
        unsafe {
            let buffer = if sample.GetBufferCount()? == 1 {
                sample.GetBufferByIndex(0)?
            } else {
                sample.ConvertToContiguousBuffer()?
            };
            match buffer.cast::<IMF2DBuffer>() {
                Ok(buffer_2d) => {
                    // The 2D buffer owns the actual pitch. This call strips its
                    // row padding and puts the Y and UV planes in native order.
                    let len = self.size.0 as usize * self.size.1 as usize * 3 / 2;
                    ensure!(
                        buffer_2d.GetContiguousLength()? as usize == len,
                        "unexpected NV12 2D buffer size"
                    );
                    self.packed.resize(len, 0);
                    buffer_2d.ContiguousCopyTo(&mut self.packed)?;
                }
                Err(error) if error.code() == E_NOINTERFACE => {
                    let (mut data, mut len) = (ptr::null_mut(), 0);
                    buffer.Lock(&mut data, None, Some(&mut len))?;
                    let guard = MemoryLock(&buffer);
                    ensure!(!data.is_null(), "empty decoder memory buffer");
                    let data = std::slice::from_raw_parts(data, len as usize);
                    pack_nv12(data, self.stride, self.size, &mut self.packed)?;
                    drop(guard);
                }
                Err(error) => return Err(error.into()),
            }
            let slot = match self.slots.iter().find(|slot| Arc::strong_count(slot) == 1) {
                Some(slot) => slot.clone(),
                None => Arc::new(upload_texture(graphics, self.size)?),
            };
            graphics.context().UpdateSubresource(
                slot.as_ref(),
                0,
                None,
                self.packed.as_ptr().cast(),
                self.size.0,
                0,
            );
            graphics.device().GetDeviceRemovedReason()?;
            Ok(slot)
        }
    }
}

struct MemoryLock<'a>(&'a IMFMediaBuffer);

impl Drop for MemoryLock<'_> {
    fn drop(&mut self) {
        // SAFETY: a successful Lock established the guard for this live buffer.
        let _ = unsafe { self.0.Unlock() };
    }
}

fn upload_texture(graphics: &GraphicsDevice, size: (u32, u32)) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: descriptor and output slot are valid for this synchronous call.
    unsafe {
        graphics
            .device()
            .CreateTexture2D(&desc, None, Some(&mut texture))?
    };
    texture.context("software decoder upload texture missing")
}

fn enumerate(
    graphics: &GraphicsDevice,
    codec: CodecId,
    path: DecodePath,
) -> Result<Vec<IMFActivate>> {
    let mut raw: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    // SAFETY: the enumeration writes to live output slots. Each returned reference
    // is transferred to Rust once, then the native array is freed.
    unsafe {
        if path == DecodePath::HardwareMft {
            let luid = graphics.adapter_luid();
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.context("decoder enumeration attributes missing")?;
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
            bytes[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
            attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &bytes)?;
            MFTEnum2(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                None,
                &attributes,
                &mut raw,
                &mut count,
            )?;
        } else {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                None,
                &mut raw,
                &mut count,
            )?;
        }
        let activations: Vec<IMFActivate> = (0..count as usize)
            .filter_map(|i| raw.add(i).read())
            .collect();
        CoTaskMemFree(Some(raw.cast()));
        if path == DecodePath::HardwareMft {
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

fn sample(
    bytes: &[u8],
    timestamp: i64,
    duration: i64,
    keyframe: bool,
    discontinuity: bool,
) -> Result<IMFSample> {
    // SAFETY: the MF buffer is allocated to the compressed length. Lock exposes
    // writable memory for that length and is paired with Unlock before handing it off.
    unsafe {
        let len = bytes.len().try_into()?;
        let sample = MFCreateSample()?;
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut output = ptr::null_mut();
        buffer.Lock(&mut output, None, None)?;
        let guard = MemoryLock(&buffer);
        ensure!(!output.is_null(), "decoder input buffer missing");
        ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        drop(guard);
        buffer.SetCurrentLength(len)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(timestamp)?;
        sample.SetSampleDuration(duration)?;
        if keyframe {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        if discontinuity {
            sample.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
        }
        Ok(sample)
    }
}

fn decoder_name(activation: &IMFActivate) -> Result<String> {
    // SAFETY: the UTF-16 buffer includes a terminator slot and the activation is live.
    unsafe {
        let mut name =
            vec![0; activation.GetStringLength(&MFT_FRIENDLY_NAME_Attribute)? as usize + 1];
        let mut count = 0;
        activation.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, Some(&mut count))?;
        Ok(String::from_utf16_lossy(&name[..count as usize]))
    }
}

fn subtype(codec: CodecId) -> windows::core::GUID {
    match codec {
        CodecId::H264 => MFVideoFormat_H264,
        CodecId::Hevc => MFVideoFormat_HEVC,
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, thread};

    use paddesk_codec::{
        AccelerationPriority, EncoderConfig, GpuColorConverter, VideoEncoder, WmfHardwareEncoder,
    };
    use paddesk_protocol::ColorRange;

    use super::*;

    const COUNT: usize = 30;
    const SIZE: (u32, u32) = (640, 358);

    #[test]
    fn async_hardware_unlocks_before_binding_while_sync_dxva_skips_events() -> Result<()> {
        let _runtime = MfRuntime::new()?;
        for (path, asynchronous) in [(DecodePath::HardwareMft, true), (DecodePath::Dxva, false)] {
            let mut attributes = None;
            // SAFETY: the writable output slot lives through the MF call on this thread.
            unsafe { MFCreateAttributes(&mut attributes, 2)? };
            let attributes = attributes.context("test decoder attributes")?;
            if asynchronous {
                // SAFETY: the test owns the attribute store and simulates an async MFT.
                unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC, 1)? };
            }
            let bound = Cell::new(false);
            let events = configure_mft(
                &attributes,
                || {
                    let unlocked = optional_u32(
                        &attributes,
                        &MF_TRANSFORM_ASYNC_UNLOCK,
                        "MF_TRANSFORM_ASYNC_UNLOCK",
                    )?;
                    assert_eq!(unlocked != 0, asynchronous, "{path:?}");
                    bound.set(true);
                    Ok(())
                },
                || {
                    assert!(bound.get(), "{path:?} queried events before device binding");
                    Ok(())
                },
            )?;
            assert!(bound.get());
            assert_eq!(events.is_some(), asynchronous, "{path:?}");
        }
        Ok(())
    }

    #[test]
    fn unknown_and_system_errors_never_advance_decoder_candidates() {
        use windows::Win32::{
            Foundation::{E_FAIL, E_OUTOFMEMORY},
            Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED,
        };

        for status in [
            E_FAIL,
            E_OUTOFMEMORY,
            DXGI_ERROR_DEVICE_REMOVED,
            E_INVALIDARG,
        ] {
            let error = anyhow::Error::from(windows::core::Error::from(status)).context("open MFT");
            assert!(!allows_candidate_fallback(&error));
            assert_eq!(error_hresult(&error), Some(status));
        }
        let error = format_rejection(windows::core::Error::from(E_INVALIDARG));
        assert!(allows_candidate_fallback(&error));
        assert_eq!(error_hresult(&error), Some(E_INVALIDARG));
        let error = anyhow::Error::from(windows::core::Error::from(MF_E_INVALIDTYPE))
            .context(AttributeQuery("MF_TRANSFORM_ASYNC"));
        assert!(!allows_candidate_fallback(&error));
    }

    #[test]
    fn software_probe_respects_an_explicit_codec_limit() -> Result<()> {
        let policy = CodecPolicy {
            acceleration_priority: AccelerationPriority::SoftwareOnly,
            auto_fallback: false,
            ..CodecPolicy::default()
        };
        let size = (SIZE.0 as u16, SIZE.1 as u16);
        let automatic = probe_decoder_codecs(policy, size, 60, None)?;
        assert!(automatic.contains(&CodecId::H264));
        assert_eq!(
            probe_decoder_codecs(policy, size, 60, Some(CodecId::H264))?,
            [CodecId::H264]
        );
        assert_eq!(
            probe_decoder_codecs(policy, size, 60, Some(CodecId::Hevc))?,
            automatic
                .into_iter()
                .filter(|codec| *codec == CodecId::Hevc)
                .collect::<Vec<_>>(),
        );
        Ok(())
    }

    #[test]
    fn system_memory_output_advances_to_remaining_decoders_only() -> Result<()> {
        let mode = test_mode(CodecId::H264);
        let mut decoder = WmfHardwareDecoder::new(&mode, CodecPolicy::default())?;
        if decoder.software.is_some() {
            println!("runtime downgrade test skipped: no usable hardware H.264 decoder");
            return Ok(());
        }
        let memory_output = |decoder: &WmfHardwareDecoder| -> Result<anyhow::Error> {
            let sample = sample(&[0; 32], 0, 1, false, false)?;
            let error = hardware_frame(decoder.graphics(), sample)
                .err()
                .context("system-memory output passed the hardware texture check")?;
            assert!(error.downcast_ref::<HardwareOutputIncompatible>().is_some());
            Ok(error)
        };
        decoder.policy.auto_fallback = false;
        let tried = decoder.tried.len();
        let error = decoder
            .fallback(&mode, memory_output(&decoder)?)
            .unwrap_err();
        assert!(error.to_string().contains("fallback is disabled"));
        assert_eq!(decoder.tried.len(), tried);

        decoder.policy.auto_fallback = true;
        while decoder.software.is_none() {
            let tried = decoder.tried.len();
            decoder.fallback(&mode, memory_output(&decoder)?)?;
            assert!(decoder.tried.len() > tried, "reopened a rejected decoder");
        }
        assert!(decoder._manager.is_none());
        Ok(())
    }

    fn test_mode(codec: CodecId) -> DisplayConfigAck {
        DisplayConfigAck {
            ok: true,
            applied_w: SIZE.0 as u16,
            applied_h: SIZE.1 as u16,
            applied_hz: 60,
            applied_codec: codec,
            color_range: ColorRange::Limited,
            error_msg: None,
        }
    }

    #[test]
    fn native_gpu_and_software_decode_annex_b_to_nv12() -> Result<()> {
        for (codec, encoder_priority) in [
            (CodecId::H264, AccelerationPriority::SoftwareOnly),
            (CodecId::H264, AccelerationPriority::GpuFirst),
            (CodecId::Hevc, AccelerationPriority::GpuFirst),
        ] {
            let mut encoder = WmfHardwareEncoder::open_synthetic_with_policy(
                CodecPolicy {
                    acceleration_priority: encoder_priority,
                    auto_fallback: false,
                    ..CodecPolicy::default()
                },
                &[codec],
                EncoderConfig {
                    size: SIZE,
                    fps: 60,
                    bitrate_kbps: 2_000,
                    max_bitrate_kbps: None,
                    gop_secs: None,
                },
            )?;
            assert_eq!(
                encoder.zero_copy(),
                encoder_priority != AccelerationPriority::SoftwareOnly
            );
            let graphics = encoder.graphics().clone();
            let mut converter = GpuColorConverter::new(graphics.clone(), SIZE, SIZE, 60)?;
            let picture = pattern(&graphics)?;
            let mut bitstream = Vec::new();
            for index in 0..COUNT {
                let surface = converter
                    .convert(&picture)?
                    .context("test NV12 pool slot")?;
                let deadline = Instant::now() + Duration::from_secs(2);
                while !encoder.try_submit(&surface, index as u64)? {
                    assert!(encoder.poll_output()?.is_none());
                    ensure!(
                        Instant::now() < deadline,
                        "encoder did not accept frame {index}"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                loop {
                    if let Some(frame) = encoder.poll_output()? {
                        bitstream.push(frame);
                        break;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "encoder produced no frame {index}"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
            }
            let mode = test_mode(codec);
            for decoder_priority in [
                AccelerationPriority::GpuFirst,
                AccelerationPriority::SoftwareOnly,
            ] {
                if codec == CodecId::Hevc
                    && decoder_priority == AccelerationPriority::SoftwareOnly
                    && enumerate(&graphics, codec, DecodePath::Software)?.is_empty()
                {
                    println!(
                        "HEVC software decode unavailable: no registered synchronous HEVC MFT"
                    );
                    continue;
                }
                let mut decoder = WmfHardwareDecoder::new(
                    &mode,
                    CodecPolicy {
                        acceleration_priority: decoder_priority,
                        auto_fallback: false,
                        ..CodecPolicy::default()
                    },
                )?;
                assert_eq!(
                    decoder.software.is_some(),
                    decoder_priority == AccelerationPriority::SoftwareOnly
                );
                let start = Instant::now();
                let mut decoded = 0;
                let mut submitted = 0;
                let mut draining_at = None;
                let mut progress = start;
                while decoded < COUNT {
                    if let Some(frame) = decoder.poll_raw()? {
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        // SAFETY: the decoded texture retains its sample/pool lease.
                        unsafe { frame.texture.GetDesc(&mut desc) };
                        assert_eq!(desc.Format, DXGI_FORMAT_NV12);
                        assert_eq!(desc.Usage, D3D11_USAGE_DEFAULT);
                        assert!(desc.Width >= SIZE.0 && desc.Height >= SIZE.1);
                        assert!(frame.subresource < desc.ArraySize * desc.MipLevels);
                        assert_eq!(frame.timestamp, decoded as i64 * decoder.duration);
                        if decoded == 0 {
                            check_renderer_input(decoder.graphics(), &frame)?;
                        }
                        decoded += 1;
                        progress = Instant::now();
                    }
                    if let Some(frame) = bitstream.get(submitted) {
                        if decoder.can_submit() {
                            let sample = sample(
                                &frame.annex_b,
                                submitted as i64 * decoder.duration,
                                decoder.duration,
                                frame.idr,
                                submitted == 0,
                            )?;
                            if decoder.submit_sample(&sample)? {
                                submitted += 1;
                                progress = Instant::now();
                            }
                        }
                    }
                    if submitted == COUNT
                        && decoded < COUNT
                        && decoder.retained_tail != 0
                        && draining_at.is_none()
                    {
                        // SAFETY: the test has delivered the final complete
                        // access unit. Drain emits any HEVC reorder tail.
                        unsafe {
                            decoder.transform.inner.ProcessMessage(
                                MFT_MESSAGE_NOTIFY_END_OF_STREAM,
                                decoder.input as usize,
                            )?;
                            decoder
                                .transform
                                .inner
                                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
                        }
                        draining_at = Some(decoded);
                    }
                    ensure!(
                        progress.elapsed() < Duration::from_secs(2),
                        "{codec:?} {decoder_priority:?} stalled: {submitted} submitted, {decoded} decoded"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                println!(
                    "{codec:?} {:?} encode -> {decoder_priority:?} decode: {decoded} NV12 frames in {:?} (drain at {draining_at:?})",
                    encoder.tier(), start.elapsed()
                );
            }
        }
        Ok(())
    }

    fn pattern(graphics: &GraphicsDevice) -> Result<ID3D11Texture2D> {
        let (width, height) = SIZE;
        let pixels = [32u8, 80, 192, 255].repeat((width * height) as usize);
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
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
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: the BGRA allocation covers the descriptor dimensions and
        // survives the device's synchronous copy.
        unsafe {
            graphics
                .device()
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))?
        };
        texture.context("test BGRA source")
    }

    fn check_renderer_input(graphics: &GraphicsDevice, frame: &DecodedFrameRaw) -> Result<()> {
        let device: ID3D11VideoDevice = graphics.device().cast()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: SIZE.0,
            InputHeight: SIZE.1,
            OutputWidth: SIZE.0,
            OutputHeight: SIZE.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            ..Default::default()
        };
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: frame.subresource,
                },
            },
            ..Default::default()
        };
        let mut view = None;
        // SAFETY: the texture and slice are retained by the frame lease and
        // both the enumerator and view use the decoder's device.
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&content)?;
            device.CreateVideoProcessorInputView(
                &frame.texture,
                &enumerator,
                &input,
                Some(&mut view),
            )?;
        }
        ensure!(view.is_some(), "renderer input view missing");
        Ok(())
    }
}
