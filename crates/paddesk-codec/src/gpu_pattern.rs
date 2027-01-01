use std::error::Error;

use paddesk_capture::GraphicsDevice;
use windows::{
    core::Interface,
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
    },
};

pub(crate) struct GpuPattern {
    pub(crate) texture: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    context: ID3D11DeviceContext1,
    width: i32,
    height: i32,
}

impl GpuPattern {
    pub(crate) fn new(graphics: &GraphicsDevice, size: (u32, u32)) -> Result<Self, Box<dyn Error>> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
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
        // SAFETY: descriptor and destination slots are initialized and live
        // for both calls. The render view belongs to this texture's device.
        unsafe {
            graphics
                .device()
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or("GPU pattern surface missing")?;
            graphics
                .device()
                .CreateRenderTargetView(&texture, None, Some(&mut target))?;
            Ok(Self {
                texture,
                target: target.ok_or("GPU pattern target missing")?,
                context: graphics.context().cast()?,
                width: size.0 as i32,
                height: size.1 as i32,
            })
        }
    }

    pub(crate) fn render(&self, frame: usize) {
        let block_width = (self.width / 4).max(1);
        let block_height = (self.height / 4).max(1);
        let x = (frame as i32 * 29) % (self.width - block_width).max(1);
        let y = (frame as i32 * 31) % (self.height - block_height).max(1);
        let blocks = [
            (
                [0.12, 0.65, 0.23, 1.0],
                RECT {
                    left: x,
                    top: 0,
                    right: x + block_width,
                    bottom: self.height,
                },
            ),
            (
                [0.82, 0.26, 0.11, 1.0],
                RECT {
                    left: 0,
                    top: y,
                    right: self.width,
                    bottom: y + block_height,
                },
            ),
            (
                [0.94, 0.94, 0.94, 1.0],
                RECT {
                    left: x,
                    top: y,
                    right: x + block_width,
                    bottom: y + block_height,
                },
            ),
        ];
        // SAFETY: the render target and rects are valid. These GPU clears
        // and the following VideoProcessorBlt share the protected context.
        unsafe {
            self.context
                .ClearRenderTargetView(&self.target, &[0.06, 0.08, 0.22, 1.0]);
            for (color, rect) in blocks {
                self.context.ClearView(&self.target, &color, Some(&[rect]));
            }
        }
    }
}
