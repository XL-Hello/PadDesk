use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct CursorUpdate {
    /// Output-local position of the bitmap origin, normalized along each axis.
    pub x_norm: u16,
    pub y_norm: u16,
    pub visible: bool,
    pub shape_id: Option<u64>,
    /// Present only when the shape changes. Retain it for new client sessions.
    pub shape: Option<Arc<CursorShape>>,
}

#[derive(Debug)]
pub struct CursorShape {
    pub width: u32,
    pub height: u32,
    pub hotspot: (i32, i32),
    pub rgba: Vec<u8>,
    /// One byte per pixel when XOR is needed. The compositor should XOR the
    /// indicated pixels' RGB with the desktop instead of alpha-blending them.
    pub xor_mask: Option<Vec<u8>>,
    pub id: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum PointerFormat {
    Monochrome,
    Color,
    MaskedColor,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid DXGI pointer shape")]
pub struct InvalidPointerShape;

impl CursorShape {
    pub fn from_dxgi(
        format: PointerFormat,
        width: u32,
        raw_height: u32,
        pitch: u32,
        hotspot: (i32, i32),
        bytes: &[u8],
    ) -> Result<Self, InvalidPointerShape> {
        let pitch = pitch as usize;
        let cols = width as usize;
        let mono = matches!(format, PointerFormat::Monochrome);
        let height = if mono {
            if !raw_height.is_multiple_of(2) {
                return Err(InvalidPointerShape);
            }
            raw_height / 2
        } else {
            raw_height
        };
        let min_pitch = if mono {
            cols.div_ceil(8)
        } else {
            cols.checked_mul(4).ok_or(InvalidPointerShape)?
        };
        let size = pitch
            .checked_mul(raw_height as usize)
            .ok_or(InvalidPointerShape)?;
        if width == 0 || height == 0 || pitch < min_pitch || bytes.len() < size {
            return Err(InvalidPointerShape);
        }
        let pixels = cols
            .checked_mul(height as usize)
            .ok_or(InvalidPointerShape)?;
        let mut rgba = Vec::with_capacity(pixels.checked_mul(4).ok_or(InvalidPointerShape)?);
        let use_mask = !matches!(format, PointerFormat::Color);
        let mut xor_mask = Vec::with_capacity(if use_mask { pixels } else { 0 });

        for y in 0..height as usize {
            let row = &bytes[y * pitch..][..pitch];
            for x in 0..cols {
                let (rgba_pixel, xor) = match format {
                    PointerFormat::Monochrome => {
                        let bit = 0x80 >> (x % 8);
                        let and = row[x / 8] & bit != 0;
                        let xor_row = (height as usize + y) * pitch;
                        let xor = bytes[xor_row + x / 8] & bit != 0;
                        let color = if xor { 255 } else { 0 };
                        ([color, color, color, if and { 0 } else { 255 }], and && xor)
                    }
                    PointerFormat::Color => {
                        let offset = x * 4;
                        (
                            [
                                row[offset + 2],
                                row[offset + 1],
                                row[offset],
                                row[offset + 3],
                            ],
                            false,
                        )
                    }
                    PointerFormat::MaskedColor => {
                        let offset = x * 4;
                        let b = row[offset];
                        let g = row[offset + 1];
                        let r = row[offset + 2];
                        let alpha = row[offset + 3];
                        if alpha != 0 && alpha != 255 {
                            return Err(InvalidPointerShape);
                        }
                        if alpha == 255 {
                            // In DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, alpha=0xFF means
                            // `dst = dst XOR rgb`; RGB=(0,0,0) leaves the desktop unchanged
                            // (transparent background around e.g. I-Beam cursors).
                            if r == 0 && g == 0 && b == 0 {
                                ([0, 0, 0, 0], false)
                            } else {
                                ([r, g, b, 0], true)
                            }
                        } else {
                            ([r, g, b, 255], false)
                        }
                    }
                };
                // The wire compositor only supports alpha. Approximate XOR with
                // opaque black/white pixels so a pure-XOR pointer stays visible.
                let rgba_pixel = if xor {
                    let shade = if (x + y) % 2 == 0 { 0 } else { 255 };
                    [shade, shade, shade, 255]
                } else {
                    rgba_pixel
                };
                rgba.extend_from_slice(&rgba_pixel);
                if use_mask {
                    xor_mask.push(u8::from(xor));
                }
            }
        }

        let xor_mask = xor_mask.iter().any(|&x| x != 0).then_some(xor_mask);
        // Include hotspot and XOR operations because identical RGB channels
        // can render differently.
        let mut hash = xxhash_rust::xxh64::Xxh64::new(0);
        hash.update(&width.to_le_bytes());
        hash.update(&height.to_le_bytes());
        hash.update(&hotspot.0.to_le_bytes());
        hash.update(&hotspot.1.to_le_bytes());
        hash.update(&rgba);
        if let Some(mask) = &xor_mask {
            hash.update(mask);
        }
        Ok(Self {
            width,
            height,
            hotspot,
            rgba,
            xor_mask,
            id: hash.digest(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_masks_handle_all_four_operations_and_pitch() {
        let shape = CursorShape::from_dxgi(
            PointerFormat::Monochrome,
            4,
            2,
            2,
            (1, 0),
            &[0x30, 0xff, 0x50, 0xff],
        )
        .unwrap();
        assert_eq!((shape.width, shape.height, shape.hotspot), (4, 1, (1, 0)));
        assert_eq!(
            shape.rgba,
            [0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255,]
        );
        assert_eq!(shape.xor_mask.unwrap(), [0, 0, 0, 1]);
    }

    #[test]
    fn masked_color_keeps_replacement_and_xor_pixels_distinct() {
        let data = [1, 2, 3, 0, 4, 5, 6, 255, 9, 9, 9, 9];
        let shape =
            CursorShape::from_dxgi(PointerFormat::MaskedColor, 2, 1, 12, (0, 0), &data).unwrap();
        assert_eq!(shape.rgba, [3, 2, 1, 255, 255, 255, 255, 255]);
        assert_eq!(shape.xor_mask.unwrap(), [0, 1]);
        let changed =
            CursorShape::from_dxgi(PointerFormat::MaskedColor, 2, 1, 12, (1, 0), &data).unwrap();
        assert_ne!(shape.id, changed.id);
    }

    #[test]
    fn masked_color_treats_zero_rgb_xor_pixels_as_transparent() {
        // Pixel 0: BGRA (0, 0, 0, 255) -> transparent background (dst XOR 0 == dst).
        // Pixel 1: BGRA (255, 255, 255, 255) -> visible XOR stroke (e.g. I-Beam).
        let data = [0, 0, 0, 255, 255, 255, 255, 255];
        let shape =
            CursorShape::from_dxgi(PointerFormat::MaskedColor, 2, 1, 8, (0, 0), &data).unwrap();
        assert_eq!(shape.rgba, [0, 0, 0, 0, 255, 255, 255, 255]);
        assert_eq!(shape.xor_mask.unwrap(), [0, 1]);
    }

    #[test]
    fn invalid_shapes_are_rejected() {
        assert!(
            CursorShape::from_dxgi(PointerFormat::Monochrome, 1, 3, 1, (0, 0), &[0; 3]).is_err()
        );
        assert!(CursorShape::from_dxgi(PointerFormat::Color, 2, 1, 8, (0, 0), &[0; 7]).is_err());
        assert!(
            CursorShape::from_dxgi(PointerFormat::MaskedColor, 1, 1, 4, (0, 0), &[0, 0, 0, 1])
                .is_err()
        );
    }
}
