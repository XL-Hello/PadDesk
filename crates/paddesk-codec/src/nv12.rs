#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid NV12 dimensions, row pitch or buffer length")]
pub struct Nv12LayoutError;

/// Copy top-down NV12 with a common pitch for the Y and interleaved UV
/// planes into tightly packed NV12, excluding row padding.
pub fn pack_nv12(
    source: &[u8],
    pitch: usize,
    (width, height): (u32, u32),
    output: &mut Vec<u8>,
) -> Result<(), Nv12LayoutError> {
    let (width, height) = (width as usize, height as usize);
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || pitch < width
    {
        return Err(Nv12LayoutError);
    }
    let rows = height.checked_add(height / 2).ok_or(Nv12LayoutError)?;
    let extent = (rows - 1)
        .checked_mul(pitch)
        .and_then(|offset| offset.checked_add(width))
        .ok_or(Nv12LayoutError)?;
    if source.len() < extent {
        return Err(Nv12LayoutError);
    }
    output.clear();
    output.reserve(rows * width);
    for row in source[..extent].chunks(pitch) {
        output.extend_from_slice(&row[..width]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_both_planes_with_or_without_padding() {
        let mut result = Vec::new();
        let pixels = [1, 2, 3, 4, 5, 6];
        pack_nv12(&[1, 2, 90, 3, 4, 91, 5, 6], 3, (2, 2), &mut result).unwrap();
        assert_eq!(result, pixels);
        pack_nv12(&pixels, 2, (2, 2), &mut result).unwrap();
        assert_eq!(result, pixels);
    }

    #[test]
    fn padded_y_and_uv_rows_keep_exact_samples_and_chroma_order() {
        let padded = [
            16, 17, 18, 19, 0xee, 0xee, 0xee, 0xee, 20, 21, 22, 23, 0xee, 0xee, 0xee, 0xee, 24, 25,
            26, 27, 0xee, 0xee, 0xee, 0xee, 28, 29, 30, 31, 0xee, 0xee, 0xee, 0xee, 40, 140, 41,
            141, 0xee, 0xee, 0xee, 0xee, 42, 142, 43, 143, 0xee, 0xee, 0xee, 0xee,
        ];
        let mut packed = Vec::new();
        pack_nv12(&padded, 8, (4, 4), &mut packed).unwrap();
        let (y, uv) = packed.split_at(16);
        assert_eq!(
            y,
            [16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31]
        );
        assert_eq!(uv, [40, 140, 41, 141, 42, 142, 43, 143]);
    }

    #[test]
    fn rejects_invalid_layouts() {
        for (pitch, size) in [
            (1, (2, 2)),
            (4, (2, 2)),
            (2, (2, 0)),
            (3, (3, 2)),
            (2, (2, 3)),
            (usize::MAX, (2, 2)),
        ] {
            assert_eq!(
                pack_nv12(&[0; 6], pitch, size, &mut vec![]),
                Err(Nv12LayoutError)
            );
        }
    }
}
