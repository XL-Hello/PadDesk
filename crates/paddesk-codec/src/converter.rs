use std::{mem::ManuallyDrop, sync::Arc};

use paddesk_capture::GraphicsDevice;
use windows::{
    core::Interface,
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
    },
};

use crate::CodecError;

const NV12_POOL_SIZE: usize = 3;

#[derive(Clone, Debug)]
pub struct Nv12Surface {
    pub(crate) texture: Arc<ID3D11Texture2D>,
    pub(crate) size: (u32, u32),
}

pub struct GpuColorConverter {
    video_device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    graphics: GraphicsDevice,
    slots: Vec<(Nv12Surface, ID3D11VideoProcessorOutputView)>,
    input: (u32, u32),
    output: (u32, u32),
}

impl GpuColorConverter {
    /// Converts full-range desktop BGRA to BT.709 limited-range NV12.
    pub fn new(
        graphics: GraphicsDevice,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
    ) -> Result<Self, CodecError> {
        Self::with_usage(
            graphics,
            input,
            output,
            fps,
            D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        )
    }

    pub(crate) fn with_usage(
        graphics: GraphicsDevice,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
        usage: D3D11_VIDEO_USAGE,
    ) -> Result<Self, CodecError> {
        if input.0 == 0
            || input.1 == 0
            || !valid_nv12_size(output)
            || fps == 0
            || input.0 > i32::MAX as u32
            || input.1 > i32::MAX as u32
        {
            return Err(CodecError::Configuration(
                "invalid video processor dimensions or frame rate",
            ));
        }
        let video_device: ID3D11VideoDevice = graphics.device().cast()?;
        let context: ID3D11VideoContext = graphics.context().cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let input_rect = bounds(input);
        let output_rect = bounds(output);
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: usage,
        };
        // d3d11.h packs YCbCr_Matrix in bit 2 (1 = BT.709) and
        // Nominal_Range in bits 4–5. RGB_Range=0 is full-range RGB.
        let rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: 1 << 2 | (D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255.0 as u32) << 4,
        };
        let yuv = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: 1 << 2 | (D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235.0 as u32) << 4,
        };
        // SAFETY: all views and contexts are on the shared device, the context
        // is locked by D3D11, and descriptors live through the calls.
        unsafe {
            let enumerator = video_device.CreateVideoProcessorEnumerator(&content)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&input_rect));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&output_rect));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&output_rect));
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb);
            context.VideoProcessorSetOutputColorSpace(&processor, &yuv);
            // When available, also describe range, SDR transfer and chroma siting
            // explicitly in the newer API rather than relying on driver defaults.
            if let Ok(context) = context.cast::<ID3D11VideoContext1>() {
                context.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                context.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            }
            let mut converter = Self {
                video_device,
                context,
                enumerator,
                processor,
                graphics,
                slots: Vec::new(),
                input,
                output,
            };
            for _ in 0..NV12_POOL_SIZE {
                let slot = converter.new_slot()?;
                converter.slots.push(slot);
            }
            Ok(converter)
        }
    }

    /// Returns `None` if the downstream encoder still holds all NV12 surfaces.
    pub fn convert(&mut self, source: &ID3D11Texture2D) -> Result<Option<Nv12Surface>, CodecError> {
        let Some((slot, output_view)) = self
            .slots
            .iter()
            .find(|(slot, _)| Arc::strong_count(&slot.texture) == 1)
        else {
            return Ok(None);
        };
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut input_view = None;
        // SAFETY: GetDesc writes to a live descriptor. The view and blit use
        // matching resources on the protected immediate context. The input view's
        // manually managed reference is released even if VideoProcessorBlt fails.
        unsafe {
            source.GetDesc(&mut source_desc);
            if source.GetDevice()? != *self.graphics.device()
                || source_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                || (source_desc.Width, source_desc.Height) != self.input
            {
                return Err(CodecError::Configuration(
                    "unexpected BGRA source device, format or dimensions",
                ));
            }
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(
                    input_view.ok_or(CodecError::Configuration("D3D11 input view missing"))?,
                )),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
        }
        Ok(Some(slot.clone()))
    }

    fn new_slot(&self) -> Result<(Nv12Surface, ID3D11VideoProcessorOutputView), CodecError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.output.0,
            Height: self.output.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut texture = None;
        let mut view = None;
        // SAFETY: both descriptors and output parameters stay valid during
        // creation; the processor enumerator belongs to the same live device.
        unsafe {
            self.graphics
                .device()
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or(CodecError::Configuration("D3D11 NV12 texture missing"))?;
            self.video_device.CreateVideoProcessorOutputView(
                &texture,
                &self.enumerator,
                &view_desc,
                Some(&mut view),
            )?;
            let view = view.ok_or(CodecError::Configuration("D3D11 output view missing"))?;
            Ok((
                Nv12Surface {
                    texture: Arc::new(texture),
                    size: self.output,
                },
                view,
            ))
        }
    }
}

pub(crate) fn valid_nv12_size((width, height): (u32, u32)) -> bool {
    [width, height]
        .iter()
        .all(|&n| n != 0 && n <= i32::MAX as u32 && n.is_multiple_of(2))
}

fn bounds((width, height): (u32, u32)) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    }
}
