use std::{ptr, sync::Arc};

use windows::Win32::{
    Graphics::{Direct3D11::*, Dxgi::Common::DXGI_FORMAT_NV12},
    Media::MediaFoundation::*,
};

use super::{wrap_surface, CodecError, GraphicsDevice, Nv12Surface, Result, MAX_IN_FLIGHT};
use crate::pack_nv12;

/// The only encoder path that maps full video frames. A staging slot is
/// unbound before it can be reused, and each upload slot has a sample lease.
pub(super) struct Nv12Transfer {
    staging: [ID3D11Texture2D; MAX_IN_FLIGHT],
    next: usize,
    bytes: Vec<u8>,
    upload: Option<(GraphicsDevice, [Nv12Surface; MAX_IN_FLIGHT])>,
}

impl Nv12Transfer {
    pub(super) fn new(
        source: &GraphicsDevice,
        target: Option<GraphicsDevice>,
        size: (u32, u32),
    ) -> Result<Self> {
        let staging = [texture(source, size, true)?, texture(source, size, true)?];
        let upload = if let Some(target) = target {
            let slots = [
                Nv12Surface {
                    texture: Arc::new(texture(&target, size, false)?),
                    size,
                },
                Nv12Surface {
                    texture: Arc::new(texture(&target, size, false)?),
                    size,
                },
            ];
            Some((target, slots))
        } else {
            None
        };
        Ok(Self {
            staging,
            next: 0,
            bytes: Vec::new(),
            upload,
        })
    }

    pub(super) fn sample(
        &mut self,
        source: &GraphicsDevice,
        surface: &Nv12Surface,
        pts: i64,
        duration: i64,
    ) -> Result<Option<IMFSample>> {
        let upload = if let Some((device, slots)) = &self.upload {
            let Some(slot) = slots
                .iter()
                .find(|slot| Arc::strong_count(&slot.texture) == 1)
            else {
                return Ok(None);
            };
            Some((device, slot))
        } else {
            None
        };
        readback(source, surface, &self.staging[self.next], &mut self.bytes)?;
        self.next = (self.next + 1) % self.staging.len();
        if let Some((target, slot)) = upload {
            // SAFETY: the slot belongs to this protected context, and bytes
            // contain both tightly packed planes for this NV12 texture.
            unsafe {
                target.context().UpdateSubresource(
                    slot.texture.as_ref(),
                    0,
                    None,
                    self.bytes.as_ptr().cast(),
                    slot.size.0,
                    0,
                );
                target.device().GetDeviceRemovedReason()?;
            }
            return wrap_surface(slot, pts, duration).map(Some);
        }
        memory_sample(&self.bytes, pts, duration).map(Some)
    }
}

pub(super) fn texture(
    graphics: &GraphicsDevice,
    size: (u32, u32),
    staging: bool,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        CPUAccessFlags: if staging {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        ..Default::default()
    };
    // SAFETY: the descriptor and writable output slot live through the call.
    let mut texture = None;
    unsafe {
        graphics
            .device()
            .CreateTexture2D(&desc, None, Some(&mut texture))?
    };
    texture.ok_or(CodecError::Configuration("NV12 transfer texture missing"))
}

pub(super) fn readback(
    source: &GraphicsDevice,
    surface: &Nv12Surface,
    staging: &ID3D11Texture2D,
    bytes: &mut Vec<u8>,
) -> Result<()> {
    let context = source.context();
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: both textures have matching dimensions/format and belong to
    // this protected context. Map exposes both NV12 planes until Unmap.
    unsafe {
        context.CopyResource(staging, surface.texture.as_ref());
        context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let guard = MappedTexture(context, staging);
        let height = surface.size.1 as usize;
        let pitch = mapped.RowPitch as usize;
        let len = pitch
            .checked_mul(height + height / 2)
            .filter(|&len| len <= isize::MAX as usize && !mapped.pData.is_null())
            .ok_or(crate::Nv12LayoutError)?;
        let data = std::slice::from_raw_parts(mapped.pData.cast(), len);
        pack_nv12(data, pitch, surface.size, bytes)?;
        drop(guard);
    }
    Ok(())
}

struct MappedTexture<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        // SAFETY: the guard owns the matching Map on subresource zero.
        unsafe { self.0.Unmap(self.1, 0) };
    }
}

fn memory_sample(bytes: &[u8], pts: i64, duration: i64) -> Result<IMFSample> {
    let len = u32::try_from(bytes.len()).map_err(|_| crate::Nv12LayoutError)?;
    // SAFETY: the buffer is allocated to len bytes, and successful Lock
    // grants exclusive write access until the paired Unlock.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut data = ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        let guard = super::BitstreamLock(&buffer);
        if data.is_null() {
            return Err(CodecError::Configuration("NV12 sample buffer missing"));
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        drop(guard);
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}
