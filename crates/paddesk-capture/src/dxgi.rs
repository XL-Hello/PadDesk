use std::{
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};

use windows::{
    core::{Error as WinError, Interface},
    Win32::{
        Foundation::{LUID, RECT},
        Graphics::{Direct3D::D3D_DRIVER_TYPE_UNKNOWN, Direct3D11::*, Dxgi::*},
        System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    },
};

use crate::{CursorShape, CursorUpdate, InvalidPointerShape, PointerFormat};

const POOL_SIZE: usize = 3;
const STATIC_AFTER: Duration = Duration::from_millis(180);

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error(transparent)]
    Windows(#[from] WinError),
    #[error(transparent)]
    Pointer(#[from] InvalidPointerShape),
    #[error("{0}")]
    Configuration(&'static str),
}

type Result<T> = std::result::Result<T, CaptureError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl From<RECT> for RectI32 {
    fn from(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OutputTarget {
    pub adapter_luid: LUID,
    pub gdi_device_name: String,
}

#[derive(Debug, Clone)]
pub struct GraphicsDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    adapter_luid: LUID,
}

impl GraphicsDevice {
    pub fn on_adapter(adapter: &IDXGIAdapter1) -> Result<Self> {
        let mut device = None;
        // SAFETY: adapter is a live DXGI adapter and the output option is writable.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
        }
        Self::from_device(device.ok_or(CaptureError::Configuration("D3D11 device missing"))?)
    }

    /// Uses the supplied device's immediate context and enables its D3D11 lock.
    pub fn from_device(device: ID3D11Device) -> Result<Self> {
        // SAFETY: all queried interfaces belong to this live device. The immediate
        // context is multithread-protected before it is published to consumers.
        unsafe {
            let required = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            let flags = device.GetCreationFlags();
            if flags & required.0 != required.0 || flags & D3D11_CREATE_DEVICE_SINGLETHREADED.0 != 0
            {
                return Err(CaptureError::Configuration(
                    "D3D11 requires BGRA, video and multithread support",
                ));
            }
            let context = device.GetImmediateContext()?;
            let multithread = context.cast::<ID3D11Multithread>()?;
            let _ = multithread.SetMultithreadProtected(true);
            let adapter_luid = device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetDesc()?
                .AdapterLuid;
            Ok(Self {
                device,
                context,
                adapter_luid,
            })
        }
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }
    pub fn adapter_luid(&self) -> LUID {
        self.adapter_luid
    }
}

pub fn adapters() -> Result<Vec<IDXGIAdapter1>> {
    // SAFETY: the factory and each enumerated adapter are owned COM interfaces.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut adapters = Vec::new();
        for index in 0.. {
            match factory.EnumAdapters1(index) {
                Ok(adapter) => adapters.push(adapter),
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(adapters)
    }
}

fn find_output(
    device_name: Option<&str>,
    adapter_luid: Option<LUID>,
) -> Result<(IDXGIAdapter1, IDXGIOutput)> {
    // SAFETY: enumeration and description calls use live, locally owned interfaces.
    unsafe {
        let mut fallback = None;
        for adapter in adapters()? {
            let luid = adapter.GetDesc1()?.AdapterLuid;
            if adapter_luid.is_some_and(|wanted| wanted != luid) {
                continue;
            }
            for index in 0.. {
                let output = match adapter.EnumOutputs(index) {
                    Ok(output) => output,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => return Err(err.into()),
                };
                let desc = output.GetDesc()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                if let Some(device_name) = device_name {
                    let end = desc
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.DeviceName.len());
                    if String::from_utf16_lossy(&desc.DeviceName[..end])
                        .eq_ignore_ascii_case(device_name)
                    {
                        return Ok((adapter, output));
                    }
                } else {
                    if desc.DesktopCoordinates.left == 0 && desc.DesktopCoordinates.top == 0 {
                        return Ok((adapter, output));
                    }
                    if fallback.is_none() {
                        fallback = Some((adapter.clone(), output));
                    }
                }
            }
        }
        fallback.ok_or(CaptureError::Configuration(
            "requested DXGI desktop output unavailable",
        ))
    }
}

/// A lease on a reusable capture surface. Hold it until all reads have been
/// submitted to the shared immediate context. Keep the lease with any retained
/// COM reference to the underlying texture.
#[derive(Debug, Clone)]
pub struct CapturedTexture(Arc<ID3D11Texture2D>);

impl CapturedTexture {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.0
    }
}

#[derive(Debug)]
pub enum CaptureEvent {
    Frame {
        texture: CapturedTexture,
        dirty_rects: Vec<RectI32>,
        capture_ts_us: u64,
        cursor: Option<CursorUpdate>,
    },
    CursorOnly(CursorUpdate),
    StaticSharpTrigger {
        texture: CapturedTexture,
        capture_ts_us: u64,
    },
    Idle,
    /// The bounded pool is still leased by downstream callers.
    FrameDropped {
        cursor: Option<CursorUpdate>,
    },
    AccessLost,
}

pub struct DesktopCapture {
    graphics: GraphicsDevice,
    target: Option<OutputTarget>,
    duplication: Option<IDXGIOutputDuplication>,
    bounds: RectI32,
    desc: DXGI_OUTDUPL_DESC,
    pool: Vec<Arc<ID3D11Texture2D>>,
    last: Option<CapturedTexture>,
    last_change: Instant,
    sharp_sent: bool,
    cursor_shape: Option<Arc<CursorShape>>,
    qpc_hz: i64,
}

impl DesktopCapture {
    pub fn new(target: Option<OutputTarget>) -> Result<Self> {
        let (adapter, output) = find_output(
            target
                .as_ref()
                .map(|target| target.gdi_device_name.as_str()),
            target.as_ref().map(|target| target.adapter_luid),
        )?;
        Self::open(GraphicsDevice::on_adapter(&adapter)?, target, output)
    }

    /// Opens the DXGI output matching a display configuration source name.
    /// Indirect displays may expose different adapter LUIDs to CCD and DXGI.
    pub fn for_display_name(device_name: &str) -> Result<Self> {
        let (adapter, output) = find_output(Some(device_name), None)?;
        let graphics = GraphicsDevice::on_adapter(&adapter)?;
        let target = OutputTarget {
            adapter_luid: graphics.adapter_luid(),
            gdi_device_name: device_name.into(),
        };
        Self::open(graphics, Some(target), output)
    }

    pub fn on_device(graphics: GraphicsDevice, target: Option<OutputTarget>) -> Result<Self> {
        if target
            .as_ref()
            .is_some_and(|target| target.adapter_luid != graphics.adapter_luid())
        {
            return Err(CaptureError::Configuration(
                "requested DXGI desktop output unavailable",
            ));
        }
        let (_, output) = find_output(
            target
                .as_ref()
                .map(|target| target.gdi_device_name.as_str()),
            Some(graphics.adapter_luid()),
        )?;
        Self::open(graphics, target, output)
    }

    fn open(
        graphics: GraphicsDevice,
        target: Option<OutputTarget>,
        output: IDXGIOutput,
    ) -> Result<Self> {
        let (duplication, bounds, desc) = duplicate(&graphics, &output)?;
        let mut qpc_hz = 0;
        // SAFETY: qpc_hz is a writable 64-bit stack value.
        unsafe { QueryPerformanceFrequency(&mut qpc_hz)? };
        Ok(Self {
            graphics,
            target,
            duplication: Some(duplication),
            bounds,
            desc,
            pool: Vec::new(),
            last: None,
            last_change: Instant::now(),
            sharp_sent: false,
            cursor_shape: None,
            qpc_hz,
        })
    }

    pub fn graphics(&self) -> &GraphicsDevice {
        &self.graphics
    }
    pub fn bounds(&self) -> RectI32 {
        self.bounds
    }

    /// Native surface description, including its orientation relative to the desktop.
    pub fn description(&self) -> DXGI_OUTDUPL_DESC {
        self.desc
    }
    pub fn cursor_shape(&self) -> Option<&CursorShape> {
        self.cursor_shape.as_deref()
    }

    /// Reopens the same target on the shared adapter. After success the caller
    /// should renegotiate changed dimensions and request a fresh IDR.
    pub fn recreate(&mut self) -> Result<()> {
        self.invalidate_duplication();
        let (_, output) = find_output(
            self.target
                .as_ref()
                .map(|target| target.gdi_device_name.as_str()),
            Some(self.graphics.adapter_luid()),
        )?;
        let (duplication, bounds, desc) = duplicate(&self.graphics, &output)?;
        self.duplication = Some(duplication);
        self.bounds = bounds;
        self.desc = desc;
        self.last_change = Instant::now();
        Ok(())
    }

    fn invalidate_duplication(&mut self) {
        self.duplication = None;
        self.last = None;
        self.pool.clear();
        self.cursor_shape = None;
        self.sharp_sent = false;
    }

    pub fn acquire_next_frame(&mut self, timeout_ms: u32) -> Result<CaptureEvent> {
        let Some(duplication) = self.duplication.clone() else {
            return Ok(CaptureEvent::AccessLost);
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: both out parameters are writable and &mut self serializes acquisition.
        let acquired =
            unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) };
        match acquired {
            Ok(()) => {}
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => return self.idle(),
            Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => {
                self.invalidate_duplication();
                return Ok(CaptureEvent::AccessLost);
            }
            Err(err) => return Err(err.into()),
        }
        let acquired_frame = FrameGuard(Some(duplication.clone()));
        let event = self.read_frame(&duplication, &info, resource);
        let released = acquired_frame.release();
        let lost = |err: &CaptureError| matches!(err, CaptureError::Windows(err) if err.code() == DXGI_ERROR_ACCESS_LOST);
        if event.as_ref().is_err_and(lost) || released.as_ref().is_err_and(lost) {
            self.invalidate_duplication();
            return Ok(CaptureEvent::AccessLost);
        }
        released?;
        event
    }

    fn read_frame(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
    ) -> Result<CaptureEvent> {
        let cursor = self.read_cursor(duplication, info)?;
        if info.AccumulatedFrames == 0 {
            return Ok(cursor.map_or(CaptureEvent::Idle, CaptureEvent::CursorOnly));
        }
        self.last_change = Instant::now();
        self.sharp_sent = false;
        let source: ID3D11Texture2D = resource
            .ok_or(CaptureError::Configuration(
                "DXGI returned no frame resource",
            ))?
            .cast()?;
        let Some(target) = self.pool_slot(&source)? else {
            // The consumer will need a whole-frame refresh for the next update.
            self.last = None;
            return Ok(CaptureEvent::FrameDropped { cursor });
        };
        let dirty_rects = if self.last.is_some() {
            dirty_rectangles(duplication, info.TotalMetadataBufferSize)?
        } else {
            vec![RectI32 {
                left: 0,
                top: 0,
                right: self.desc.ModeDesc.Width as i32,
                bottom: self.desc.ModeDesc.Height as i32,
            }]
        };
        // SAFETY: source is held by the DXGI frame guard during CopyResource.
        // Both surfaces belong to the locked immediate context and match in format/size.
        unsafe {
            self.graphics
                .context()
                .CopyResource(target.texture(), &source)
        };
        self.last = Some(target.clone());
        Ok(CaptureEvent::Frame {
            texture: target,
            dirty_rects,
            capture_ts_us: self.qpc_us(info.LastPresentTime)?,
            cursor,
        })
    }

    fn pool_slot(&mut self, source: &ID3D11Texture2D) -> Result<Option<CapturedTexture>> {
        if let Some(slot) = self.pool.iter().find(|slot| Arc::strong_count(slot) == 1) {
            return Ok(Some(CapturedTexture(slot.clone())));
        }
        if self.pool.len() == POOL_SIZE {
            return Ok(None);
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut texture = None;
        // SAFETY: the source is acquired on this device, and the descriptions and
        // texture out-parameter are valid through the synchronous calls.
        unsafe {
            source.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.CPUAccessFlags = 0;
            // Shader-only surfaces cannot be used as video processor inputs.
            desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32;
            desc.MiscFlags = 0;
            self.graphics
                .device()
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
        }
        let slot =
            Arc::new(texture.ok_or(CaptureError::Configuration("D3D11 capture texture missing"))?);
        self.pool.push(slot.clone());
        Ok(Some(CapturedTexture(slot)))
    }

    fn idle(&mut self) -> Result<CaptureEvent> {
        if !self.sharp_sent && self.last_change.elapsed() >= STATIC_AFTER {
            if let Some(texture) = self.last.clone() {
                let capture_ts_us = self.qpc_us(0)?;
                self.sharp_sent = true;
                return Ok(CaptureEvent::StaticSharpTrigger {
                    texture,
                    capture_ts_us,
                });
            }
        }
        Ok(CaptureEvent::Idle)
    }

    fn qpc_us(&self, mut ticks: i64) -> Result<u64> {
        if ticks == 0 {
            // SAFETY: ticks is a writable 64-bit stack value.
            unsafe { QueryPerformanceCounter(&mut ticks)? };
        }
        Ok(((i128::from(ticks) * 1_000_000) / i128::from(self.qpc_hz)) as u64)
    }

    fn read_cursor(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<Option<CursorUpdate>> {
        if info.LastMouseUpdateTime == 0 {
            return Ok(None);
        }
        let mut changed_shape = None;
        if info.PointerShapeBufferSize != 0 {
            let mut bytes = vec![0; info.PointerShapeBufferSize as usize];
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let mut used = 0;
            // SAFETY: the frame is acquired, and all out pointers and the byte
            // buffer are writable for the specified capacity.
            unsafe {
                duplication.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    bytes.as_mut_ptr().cast(),
                    &mut used,
                    &mut shape_info,
                )?;
            }
            let format = match DXGI_OUTDUPL_POINTER_SHAPE_TYPE(shape_info.Type as i32) {
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME => PointerFormat::Monochrome,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR => PointerFormat::Color,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR => PointerFormat::MaskedColor,
                _ => return Err(InvalidPointerShape.into()),
            };
            let shape = CursorShape::from_dxgi(
                format,
                shape_info.Width,
                shape_info.Height,
                shape_info.Pitch,
                (shape_info.HotSpot.x, shape_info.HotSpot.y),
                bytes.get(..used as usize).ok_or(InvalidPointerShape)?,
            )?;
            if self
                .cursor_shape
                .as_ref()
                .is_none_or(|last| last.id != shape.id)
            {
                let shape = Arc::new(shape);
                changed_shape = Some(shape.clone());
                self.cursor_shape = Some(shape);
            }
        }
        let pointer = info.PointerPosition;
        Ok(Some(CursorUpdate {
            x_norm: normalize(pointer.Position.x, self.bounds.right - self.bounds.left),
            y_norm: normalize(pointer.Position.y, self.bounds.bottom - self.bounds.top),
            visible: pointer.Visible.as_bool(),
            shape_id: self.cursor_shape.as_ref().map(|shape| shape.id),
            shape: changed_shape,
        }))
    }
}

fn normalize(local: i32, size: i32) -> u16 {
    let span = i64::from(size.saturating_sub(1).max(1));
    ((i64::from(local).clamp(0, span) * 65535 + span / 2) / span) as u16
}

fn duplicate(
    graphics: &GraphicsDevice,
    output: &IDXGIOutput,
) -> Result<(IDXGIOutputDuplication, RectI32, DXGI_OUTDUPL_DESC)> {
    // SAFETY: the output was located on the same adapter and both COM objects
    // stay live throughout these synchronous calls.
    unsafe {
        let bounds = output.GetDesc()?.DesktopCoordinates.into();
        let duplication = output
            .cast::<IDXGIOutput1>()?
            .DuplicateOutput(graphics.device())?;
        let desc = duplication.GetDesc();
        Ok((duplication, bounds, desc))
    }
}

fn dirty_rectangles(duplication: &IDXGIOutputDuplication, bytes: u32) -> Result<Vec<RectI32>> {
    if bytes == 0 {
        return Ok(Vec::new());
    }
    let mut dirty = vec![RECT::default(); (bytes as usize).div_ceil(size_of::<RECT>())];
    let mut moved = vec![
        DXGI_OUTDUPL_MOVE_RECT::default();
        (bytes as usize).div_ceil(size_of::<DXGI_OUTDUPL_MOVE_RECT>())
    ];
    let mut dirty_bytes = 0;
    let mut move_bytes = 0;
    // SAFETY: both arrays are correctly aligned and each holds at least bytes
    // bytes. The duplication frame remains acquired until both queries finish.
    unsafe {
        duplication.GetFrameDirtyRects(bytes, dirty.as_mut_ptr(), &mut dirty_bytes)?;
        duplication.GetFrameMoveRects(bytes, moved.as_mut_ptr(), &mut move_bytes)?;
    }
    // A full surface copy already applies moves; their destinations still
    // represent changed pixels for any downstream damage optimization.
    Ok(moved
        .into_iter()
        .take(move_bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>())
        .map(|rect| RectI32::from(rect.DestinationRect))
        .chain(
            dirty
                .into_iter()
                .take(dirty_bytes as usize / size_of::<RECT>())
                .map(RectI32::from),
        )
        .collect())
}

struct FrameGuard(Option<IDXGIOutputDuplication>);

impl FrameGuard {
    fn release(mut self) -> Result<()> {
        if let Some(duplication) = self.0.take() {
            // SAFETY: this guard uniquely represents one successful acquisition.
            unsafe { duplication.ReleaseFrame()? };
        }
        Ok(())
    }
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        if let Some(duplication) = self.0.take() {
            // SAFETY: this guard uniquely represents one successful acquisition.
            let _ = unsafe { duplication.ReleaseFrame() };
        }
    }
}
