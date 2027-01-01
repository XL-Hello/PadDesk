use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE};

use crate::CodecTier;

pub fn adapter_tier(desc: &DXGI_ADAPTER_DESC1) -> Option<CodecTier> {
    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
        return None;
    }
    // D3D11's ARCHITECTURE_INFO exposes tiled rendering, which does not
    // report UMA. Use dedicated memory for non-NVIDIA adapters.
    Some(
        if desc.VendorId == 0x10de || desc.DedicatedVideoMemory > 512 * 1024 * 1024 {
            CodecTier::DiscreteGpu
        } else {
            CodecTier::IntegratedGpu
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use CodecTier::*;

    #[test]
    fn classifies_adapter_memory_and_flags() {
        for (vendor, mib, flags, expected) in [
            (0x10de, 0, 0, Some(DiscreteGpu)),
            (0x1002, 8192, 0, Some(DiscreteGpu)),
            (0x1002, 512, 0, Some(IntegratedGpu)),
            (0x8086, 8192, 0, Some(DiscreteGpu)),
            (0x8086, 128, 0, Some(IntegratedGpu)),
            (0xf00d, 513, 0, Some(DiscreteGpu)),
            (0xf00d, 0, 0, Some(IntegratedGpu)),
            (0x10de, 8192, DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, None),
        ] {
            assert_eq!(
                adapter_tier(&DXGI_ADAPTER_DESC1 {
                    VendorId: vendor,
                    DedicatedVideoMemory: mib * 1024 * 1024,
                    Flags: flags,
                    ..Default::default()
                }),
                expected
            );
        }
    }
}
