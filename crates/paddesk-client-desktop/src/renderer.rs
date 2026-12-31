use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use paddesk_capture::GraphicsDevice;
use paddesk_client_core::{CursorShape, CursorSnapshot};
use paddesk_protocol::{ColorRange, DisplayConfigAck};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    core::{w, Interface},
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D11::*,
            DirectWrite::*,
            Dxgi::{Common::*, *},
        },
    },
};
use winit::window::Window;

use crate::decoder::DecodedFrame;

struct Target {
    output: ID3D11VideoProcessorOutputView,
    overlay: ID2D1RenderTarget,
    cursor: Option<(u64, ID2D1Bitmap)>,
    hud: Option<(ID2D1SolidColorBrush, ID2D1SolidColorBrush)>,
}

pub struct Renderer {
    chain: IDXGISwapChain1,
    device: ID3D11VideoDevice,
    video: ID3D11VideoContext,
    factory: ID2D1Factory,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_size: (u32, u32),
    output_size: (u32, u32),
    target: Option<Target>,
    text: Option<IDWriteTextFormat>,
}

impl Renderer {
    pub fn new(
        window: &Window,
        graphics: &GraphicsDevice,
        mode: &DisplayConfigAck,
        hud: bool,
    ) -> Result<Self> {
        let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
            anyhow::bail!("viewer requires a Win32 window");
        };
        let hwnd = HWND(handle.hwnd.get() as *mut core::ffi::c_void);
        let size = window.inner_size();
        let output_size = (size.width.max(1), size.height.max(1));
        let input_size = (u32::from(mode.applied_w), u32::from(mode.applied_h));
        let settings = DXGI_SWAP_CHAIN_DESC1 {
            Width: output_size.0,
            Height: output_size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let description = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: mode.applied_hz.into(),
                Denominator: 1,
            },
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: mode.applied_hz.into(),
                Denominator: 1,
            },
            InputWidth: input_size.0,
            InputHeight: input_size.1,
            OutputWidth: output_size.0,
            OutputHeight: output_size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: HWND is backed by the viewer's live window. All interfaces use
        // the decoder's live device, and the descriptor pointers live through the calls.
        unsafe {
            let factory = graphics
                .device()
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetParent::<IDXGIFactory2>()?;
            let chain = factory.CreateSwapChainForHwnd(
                graphics.device(),
                hwnd,
                &settings,
                None,
                None::<&IDXGIOutput>,
            )?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let device = graphics.device().cast::<ID3D11VideoDevice>()?;
            let video = graphics.context().cast::<ID3D11VideoContext>()?;
            let enumerator = device.CreateVideoProcessorEnumerator(&description)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            let factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            let color = if mode.color_range == ColorRange::Full {
                0x24
            } else {
                0x14
            };
            video.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: color },
            );
            video.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x24 },
            );
            if let Ok(video) = video.cast::<ID3D11VideoContext1>() {
                let range = if mode.color_range == ColorRange::Full {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                };
                video.VideoProcessorSetStreamColorSpace1(&processor, 0, range);
                video.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }
            let text = if hud {
                let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                Some(factory.CreateTextFormat(
                    w!("Segoe UI"),
                    None::<&IDWriteFontCollection>,
                    DWRITE_FONT_WEIGHT_MEDIUM,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    14.,
                    w!("en-US"),
                )?)
            } else {
                None
            };
            Ok(Self {
                chain,
                device,
                video,
                factory,
                enumerator,
                processor,
                input_size,
                output_size,
                target: None,
                text,
            })
        }
    }

    pub fn draw(
        &mut self,
        window: &Window,
        frame: &DecodedFrame,
        cursor: &CursorSnapshot,
        hud: &[u16],
    ) -> Result<Option<Duration>> {
        let started = Instant::now();
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(None);
        }
        let size = (size.width, size.height);
        if self.output_size != size {
            self.target = None;
            // SAFETY: dropping Target released backbuffer references before resize.
            unsafe {
                self.chain.ResizeBuffers(
                    0,
                    size.0,
                    size.1,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
            }
            self.output_size = size;
        }
        if self.target.is_none() {
            self.target = Some(self.create_target()?);
        }
        let target = self.target.as_mut().unwrap();
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: frame.subresource,
                },
            },
            ..Default::default()
        };
        let source = rect(self.input_size);
        let destination = rect(size);
        let mut view = None;
        // SAFETY: decoder retains the sample's NV12 resource and slice. Views
        // refer to textures on the same device as the protected immediate context.
        unsafe {
            self.device.CreateVideoProcessorInputView(
                &frame.texture,
                &self.enumerator,
                &input_desc,
                Some(&mut view),
            )?;
            self.video
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&source));
            self.video.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&destination),
            );
            self.video
                .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&destination));
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(
                    view.context("decoder texture view missing")?,
                )),
                ..Default::default()
            };
            let result = self.video.VideoProcessorBlt(
                &self.processor,
                &target.output,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
        }
        if let (Some(position), Some(shape)) = (cursor.movement, &cursor.shape) {
            if position.visible != 0 {
                target.draw_cursor(shape, position.x_norm, position.y_norm, size)?;
            }
        }
        if let (Some(text), Some((foreground, background))) = (&self.text, &target.hud) {
            let rect = D2D_RECT_F {
                left: 10.,
                top: 10.,
                right: 690.,
                bottom: 36.,
            };
            let layout = D2D_RECT_F {
                left: 18.,
                top: 14.,
                ..rect
            };
            // SAFETY: the UTF-16 string, layout and brush references remain live during
            // the draw. Direct2D is used only by the window thread.
            unsafe {
                target.overlay.BeginDraw();
                target.overlay.FillRectangle(&rect, background);
                target.overlay.DrawText(
                    hud,
                    text,
                    &layout,
                    foreground,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                target.overlay.EndDraw(None, None)?;
            }
        }
        // SAFETY: chain and window remain live and the back buffer contains the finished image.
        unsafe {
            self.chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(Some(started.elapsed()))
    }

    pub fn release_swap_chain(self) -> Result<()> {
        let context = self.video.cast::<ID3D11DeviceContext>()?;
        drop(self);
        // SAFETY: this is the renderer's live immediate context on its owning
        // thread. The renderer's views and swap chain were released before flushing.
        unsafe {
            context.ClearState();
            context.Flush();
        }
        Ok(())
    }

    fn create_target(&self) -> Result<Target> {
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_HARDWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.,
            dpiY: 96.,
            ..Default::default()
        };
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut output = None;
        // SAFETY: the backbuffer belongs to this swap chain and remains live
        // through creation of its video output and 2D overlay views.
        unsafe {
            let texture = self.chain.GetBuffer::<ID3D11Texture2D>(0)?;
            self.device.CreateVideoProcessorOutputView(
                &texture,
                &self.enumerator,
                &view_desc,
                Some(&mut output),
            )?;
            let overlay = self
                .factory
                .CreateDxgiSurfaceRenderTarget(&texture.cast::<IDXGISurface>()?, &properties)?;
            let hud = if self.text.is_some() {
                let foreground = overlay.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 1.,
                        g: 1.,
                        b: 1.,
                        a: 1.,
                    },
                    None,
                )?;
                let background = overlay.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.,
                        g: 0.,
                        b: 0.,
                        a: 0.72,
                    },
                    None,
                )?;
                Some((foreground, background))
            } else {
                None
            };
            Ok(Target {
                output: output.context("swap chain output view missing")?,
                overlay,
                cursor: None,
                hud,
            })
        }
    }
}

impl Target {
    fn draw_cursor(&mut self, shape: &CursorShape, x: u16, y: u16, size: (u32, u32)) -> Result<()> {
        if self.cursor.as_ref().is_none_or(|(id, _)| *id != shape.id) {
            ensure!(
                shape.rgba.len() == usize::from(shape.width) * usize::from(shape.height) * 4,
                "invalid cursor bitmap"
            );
            let mut pixels = shape.rgba.clone();
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                let alpha = u16::from(pixel[3]);
                for color in &mut pixel[..3] {
                    *color = ((u16::from(*color) * alpha + 127) / 255) as u8;
                }
            }
            let properties = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.,
                dpiY: 96.,
            };
            // SAFETY: the byte slice covers the bitmap dimensions and pitch, and
            // Direct2D copies these pixels synchronously on the window thread.
            let bitmap = unsafe {
                self.overlay.CreateBitmap(
                    D2D_SIZE_U {
                        width: shape.width.into(),
                        height: shape.height.into(),
                    },
                    Some(pixels.as_ptr().cast()),
                    u32::from(shape.width) * 4,
                    &properties,
                )?
            };
            self.cursor = Some((shape.id, bitmap));
        }
        // The cursor datagram carries DXGI's top-left bitmap position.
        let x = f32::from(x) * size.0.saturating_sub(1) as f32 / 65535.;
        let y = f32::from(y) * size.1.saturating_sub(1) as f32 / 65535.;
        let destination = D2D_RECT_F {
            left: x,
            top: y,
            right: x + f32::from(shape.width),
            bottom: y + f32::from(shape.height),
        };
        let bitmap = &self.cursor.as_ref().unwrap().1;
        // SAFETY: render target and bitmap are live on the window thread.
        // BeginDraw and EndDraw enclose exactly this overlay draw.
        unsafe {
            self.overlay.BeginDraw();
            self.overlay.DrawBitmap(
                bitmap,
                Some(&destination),
                1.,
                D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
            );
            self.overlay.EndDraw(None, None)?;
        }
        Ok(())
    }
}

fn rect((width, height): (u32, u32)) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    }
}
