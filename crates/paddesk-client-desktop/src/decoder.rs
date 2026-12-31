use std::{
    collections::BTreeMap,
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use paddesk_capture::{adapters, GraphicsDevice};
use paddesk_client_core::VideoFrame;
use paddesk_protocol::{CodecId, DisplayConfigAck, VideoFlags};
use windows::{
    core::Interface,
    Win32::{
        Foundation::{E_NOTIMPL, RPC_E_CHANGED_MODE},
        Graphics::{Direct3D11::*, Dxgi::Common::DXGI_FORMAT_NV12},
        Media::MediaFoundation::*,
        System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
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
}

impl Drop for Transform {
    fn drop(&mut self) {
        // SAFETY: the transform and its activation are live and only used on the owning thread.
        unsafe {
            let _ = self
                .inner
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.inner.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.inner.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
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
    _sample: IMFSample,
}

pub struct WmfHardwareDecoder {
    transform: Transform,
    events: Option<IMFMediaEventGenerator>,
    _manager: IMFDXGIDeviceManager,
    graphics: GraphicsDevice,
    input: u32,
    output: u32,
    credits: usize,
    tick: i64,
    duration: i64,
    pending: BTreeMap<i64, (VideoFrame, Instant)>,
    _runtime: MfRuntime,
}

impl WmfHardwareDecoder {
    pub fn new(mode: &DisplayConfigAck) -> Result<Self> {
        let runtime = MfRuntime::new()?;
        let mut gpus = adapters()?
            .into_iter()
            .map(|gpu| {
                // SAFETY: the live adapter writes a by-value descriptor.
                let desc = unsafe { gpu.GetDesc1()? };
                Ok((desc.VendorId != 0x8086, gpu))
            })
            .collect::<Result<Vec<_>>>()?;
        gpus.sort_by_key(|(other, _)| *other);
        let mut rejected = Vec::new();
        for (_, adapter) in gpus {
            let graphics = match GraphicsDevice::on_adapter(&adapter) {
                Ok(graphics) => graphics,
                Err(error) => {
                    rejected.push(error.to_string());
                    continue;
                }
            };
            for hardware in [true, false] {
                for activation in enumerate(&graphics, mode.applied_codec, hardware)? {
                    let name = decoder_name(&activation)?;
                    match open(activation, &graphics, mode) {
                        Ok((transform, events, manager, input, output)) => {
                            println!(
                                "hardware decoder {name} ({}, D3D11 device manager)",
                                if hardware { "hardware MFT" } else { "DXVA" }
                            );
                            return Ok(Self {
                                transform,
                                events,
                                _manager: manager,
                                graphics,
                                input,
                                output,
                                credits: 0,
                                tick: 0,
                                duration: 10_000_000 / i64::from(mode.applied_hz.max(1)),
                                pending: BTreeMap::new(),
                                _runtime: runtime,
                            });
                        }
                        Err(error) => rejected.push(format!("{name}: {error:#}")),
                    }
                }
            }
        }
        bail!(
            "no D3D11 hardware decoder for {:?}: {}",
            mode.applied_codec,
            rejected.join(" | ")
        );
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
        Ok(())
    }

    pub fn submit(&mut self, queued: &mut Option<VideoFrame>, discontinuity: bool) -> Result<()> {
        let Some(frame) = queued.as_ref() else {
            return Ok(());
        };
        if self.pending.len() >= 8 || (self.events.is_some() && self.credits == 0) {
            return Ok(());
        }
        let timestamp = self.tick * self.duration;
        let sample = sample(frame, timestamp, self.duration, discontinuity)?;
        let start = Instant::now();
        // SAFETY: sample and transform are live on the decoder thread. Media Foundation
        // retains a reference when it accepts the compressed sample.
        match unsafe { self.transform.inner.ProcessInput(self.input, &sample, 0) } {
            Ok(()) => {
                self.credits = self.credits.saturating_sub(1);
                self.tick += 1;
                self.pending
                    .insert(timestamp, (queued.take().unwrap(), start));
            }
            Err(error) if error.code() == MF_E_NOTACCEPTING => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Option<DecodedFrame>> {
        let Some(events) = self.events.clone() else {
            return if self.pending.is_empty() {
                Ok(None)
            } else if let Some(frame) = self.output_frame()? {
                Ok(self.associate(frame))
            } else {
                Ok(None)
            };
        };
        loop {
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
                self.credits += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                if let Some(frame) = self.output_frame()?.and_then(|frame| self.associate(frame)) {
                    return Ok(Some(frame));
                }
            }
        }
    }

    pub fn stalled(&self) -> bool {
        self.pending
            .values()
            .next()
            .is_some_and(|(_, start)| start.elapsed() > Duration::from_secs(1))
    }

    fn output_frame(&self) -> Result<Option<DecodedFrameRaw>> {
        // SAFETY: ProcessOutput writes only the supplied buffer and status. COM
        // samples/events are moved from the ManuallyDrop slots exactly once.
        unsafe {
            loop {
                let mut buffer = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.output,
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
                        set_nv12(&self.transform.inner, self.output)?;
                        if self.events.is_some() {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                    Ok(()) => {}
                }
                let Some(sample) = sample else {
                    return Ok(None);
                };
                let timestamp = sample.GetSampleTime()?;
                let buffer = sample
                    .GetBufferByIndex(0)?
                    .cast::<IMFDXGIBuffer>()
                    .context("decoder did not return GPU surfaces")?;
                let mut resource = ptr::null_mut();
                buffer.GetResource(&ID3D11Texture2D::IID, &mut resource)?;
                ensure!(!resource.is_null(), "decoder returned a null D3D11 texture");
                let texture = ID3D11Texture2D::from_raw(resource);
                let subresource = buffer.GetSubresourceIndex()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                ensure!(
                    desc.Format == DXGI_FORMAT_NV12,
                    "decoded GPU surface is not NV12"
                );
                return Ok(Some(DecodedFrameRaw {
                    texture,
                    subresource,
                    timestamp,
                    sample,
                }));
            }
        }
    }

    fn associate(&mut self, frame: DecodedFrameRaw) -> Option<DecodedFrame> {
        let (input, started) = self.pending.remove(&frame.timestamp)?;
        Some(DecodedFrame {
            texture: frame.texture,
            subresource: frame.subresource,
            input,
            decode_elapsed: started.elapsed(),
            _sample: frame.sample,
        })
    }
}

struct DecodedFrameRaw {
    texture: ID3D11Texture2D,
    subresource: u32,
    timestamp: i64,
    sample: IMFSample,
}

type Opened = (
    Transform,
    Option<IMFMediaEventGenerator>,
    IMFDXGIDeviceManager,
    u32,
    u32,
);

fn open(
    activation: IMFActivate,
    graphics: &GraphicsDevice,
    mode: &DisplayConfigAck,
) -> Result<Opened> {
    // SAFETY: MF is started on this thread. Device, buffers and attribute references
    // remain live during setup, and the owned transform and manager outlive streaming.
    unsafe {
        let transform = Transform {
            inner: activation.ActivateObject()?,
            activation,
        };
        let inner = &transform.inner;
        let attributes = inner.GetAttributes()?;
        ensure!(
            attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
            "MFT lacks D3D11 acceleration"
        );
        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.context("D3D11 manager unavailable")?;
        manager.ResetDevice(graphics.device(), token)?;
        let asynchronous = attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        let events = if asynchronous {
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            Some(inner.cast::<IMFMediaEventGenerator>()?)
        } else {
            None
        };
        inner.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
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
        inner.SetInputType(input_id, &media, 0)?;
        set_nv12(inner, output_id)?;
        inner.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        inner.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok((transform, events, manager, input_id, output_id))
    }
}

fn set_nv12(transform: &IMFTransform, stream: u32) -> Result<()> {
    // SAFETY: this live transform is accessed on the owner thread at a type change.
    unsafe {
        for index in 0.. {
            match transform.GetOutputAvailableType(stream, index) {
                Ok(ty) if ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 => {
                    transform.SetOutputType(stream, &ty, 0)?;
                    let info = transform.GetOutputStreamInfo(stream)?;
                    ensure!(
                        info.dwFlags
                            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                                as u32
                            != 0,
                        "decoder requires caller-provided output samples"
                    );
                    return Ok(());
                }
                Ok(_) => {}
                Err(err) => return Err(err).context("decoder has no NV12 output"),
            }
        }
    }
    unreachable!()
}

fn enumerate(
    graphics: &GraphicsDevice,
    codec: CodecId,
    hardware: bool,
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
        if hardware {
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
        let activations = (0..count as usize)
            .filter_map(|i| raw.add(i).read())
            .collect();
        CoTaskMemFree(Some(raw.cast()));
        Ok(activations)
    }
}

fn sample(
    frame: &VideoFrame,
    timestamp: i64,
    duration: i64,
    discontinuity: bool,
) -> Result<IMFSample> {
    let bytes = &frame.frame.annex_b;
    // SAFETY: the MF buffer is allocated to the compressed length. Lock exposes
    // writable memory for that length and is paired with Unlock before handing it off.
    unsafe {
        let len = bytes.len().try_into()?;
        let sample = MFCreateSample()?;
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut output = ptr::null_mut();
        buffer.Lock(&mut output, None, None)?;
        ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(timestamp)?;
        sample.SetSampleDuration(duration)?;
        if frame.frame.vflags.contains(VideoFlags::IS_KEYFRAME) {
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
