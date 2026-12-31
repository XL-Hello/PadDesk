use crate::CodecId;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AnnexBError {
    #[error("encoder output is not a valid Annex-B access unit")]
    InvalidAccessUnit,
    #[error("IDR is missing required parameter sets and the cache is incomplete")]
    MissingParameterSets,
}

#[derive(Debug, Clone, Copy)]
pub struct AccessUnitInfo {
    pub idr: bool,
    /// Contains all required parameter sets before the first video NAL unit.
    pub parameter_sets_before_video: bool,
}

fn start_codes(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes
        .windows(3)
        .enumerate()
        .filter_map(|(i, marker)| (marker == [0, 0, 1]).then_some(i))
}

/// Returns NAL payloads including their unit header and excluding start codes.
pub fn annex_b_units(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut markers = start_codes(bytes).peekable();
    std::iter::from_fn(move || {
        let start = markers.next()? + 3;
        let end = markers.peek().copied().unwrap_or(bytes.len());
        let mut unit = &bytes[start..end];
        while let Some(rest) = unit.strip_suffix(&[0]) {
            unit = rest;
        }
        Some(unit)
    })
}

fn units(codec: CodecId, encoded: &[u8]) -> Result<Vec<(u8, &[u8])>, AnnexBError> {
    let first = start_codes(encoded)
        .next()
        .ok_or(AnnexBError::InvalidAccessUnit)?;
    if encoded[..first].iter().any(|&b| b != 0) {
        return Err(AnnexBError::InvalidAccessUnit);
    }
    annex_b_units(encoded)
        .map(|unit| {
            let kind = match codec {
                CodecId::H264 if !unit.is_empty() && unit[0] & 0x80 == 0 => unit[0] & 31,
                CodecId::Hevc if unit.len() >= 2 && unit[0] & 0x80 == 0 && unit[1] & 7 != 0 => {
                    (unit[0] >> 1) & 63
                }
                _ => return Err(AnnexBError::InvalidAccessUnit),
            };
            Ok((kind, unit))
        })
        .collect()
}

fn parameter_kinds(codec: CodecId) -> &'static [u8] {
    match codec {
        CodecId::H264 => &[7, 8],
        CodecId::Hevc => &[32, 33, 34],
    }
}

fn is_video(codec: CodecId, kind: u8) -> bool {
    match codec {
        CodecId::H264 => (1..=5).contains(&kind),
        CodecId::Hevc => kind <= 31,
    }
}

fn inspect(codec: CodecId, units: &[(u8, &[u8])]) -> AccessUnitInfo {
    let parameter_sets_before_video = parameter_kinds(codec).iter().all(|required| {
        units
            .iter()
            .take_while(|&&(kind, _)| !is_video(codec, kind))
            .any(|(kind, _)| kind == required)
    });
    let idr = units.iter().any(|&(kind, _)| match codec {
        CodecId::H264 => kind == 5,
        CodecId::Hevc => kind == 19 || kind == 20,
    });
    AccessUnitInfo {
        idr,
        parameter_sets_before_video,
    }
}

pub fn inspect_annex_b(codec: CodecId, encoded: &[u8]) -> Result<AccessUnitInfo, AnnexBError> {
    Ok(inspect(codec, &units(codec, encoded)?))
}

pub struct ParameterSets {
    codec: CodecId,
    cache: [Vec<u8>; 3],
}

impl ParameterSets {
    pub fn new(codec: CodecId) -> Self {
        Self {
            codec,
            cache: Default::default(),
        }
    }

    /// Seeds the cache from the Annex-B sequence header of a negotiated media type.
    pub fn seed(&mut self, sequence_header: &[u8]) -> Result<(), AnnexBError> {
        self.cache_units(&units(self.codec, sequence_header)?);
        Ok(())
    }

    fn cache_units(&mut self, units: &[(u8, &[u8])]) {
        for &(kind, unit) in units {
            if let Some(index) = parameter_kinds(self.codec).iter().position(|&k| k == kind) {
                self.cache[index].clear();
                self.cache[index].extend_from_slice(unit);
            }
        }
    }

    /// Keeps the original bytes when headers are already present and repairs
    /// IDRs using the most recently received parameter set of each required type.
    pub fn ensure_idr_headers(
        &mut self,
        encoded: Vec<u8>,
    ) -> Result<(Vec<u8>, AccessUnitInfo), AnnexBError> {
        let units = units(self.codec, &encoded)?;
        self.cache_units(&units);
        let info = inspect(self.codec, &units);
        if !info.idr || info.parameter_sets_before_video {
            return Ok((encoded, info));
        }
        let kinds = parameter_kinds(self.codec);
        let headers = &self.cache[..kinds.len()];
        if headers.iter().any(Vec::is_empty) {
            return Err(AnnexBError::MissingParameterSets);
        }
        let leading_aud = match self.codec {
            CodecId::Hevc => 35,
            CodecId::H264 => 9,
        };
        let mut augmented =
            Vec::with_capacity(encoded.len() + headers.iter().map(|h| h.len() + 4).sum::<usize>());
        let mut body = &units[..];
        if let Some(((kind, unit), remainder)) = units.split_first() {
            if *kind == leading_aud {
                append(&mut augmented, unit);
                body = remainder;
            }
        }
        for header in headers {
            append(&mut augmented, header);
        }
        for &(kind, unit) in body {
            if !kinds.contains(&kind) {
                append(&mut augmented, unit);
            }
        }
        Ok((
            augmented,
            AccessUnitInfo {
                idr: true,
                parameter_sets_before_video: true,
            },
        ))
    }
}

fn append(output: &mut Vec<u8>, unit: &[u8]) {
    output.extend_from_slice(&[0, 0, 0, 1]);
    output.extend_from_slice(unit);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_mixed_start_codes_and_cached_headers() {
        let mut cache = ParameterSets::new(CodecId::H264);
        let headers = vec![0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2];
        cache.seed(&headers).unwrap();
        assert_eq!(
            annex_b_units(&headers).collect::<Vec<_>>(),
            [&[0x67, 1][..], &[0x68, 2]]
        );
        let (idr, info) = cache.ensure_idr_headers(vec![0, 0, 1, 0x65, 3]).unwrap();
        assert!(info.idr && info.parameter_sets_before_video);
        assert_eq!(
            idr,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3]
        );
    }

    #[test]
    fn hevc_repairs_partial_headers_and_preserves_aud() {
        let mut cache = ParameterSets::new(CodecId::Hevc);
        cache
            .seed(&[0, 0, 1, 64, 1, 0, 0, 1, 66, 1, 0, 0, 1, 68, 1, 8])
            .unwrap();
        let (idr, info) = cache
            .ensure_idr_headers(vec![0, 0, 1, 70, 1, 0, 0, 1, 68, 1, 9, 0, 0, 1, 40, 1])
            .unwrap();
        assert!(info.idr && info.parameter_sets_before_video);
        assert_eq!(
            annex_b_units(&idr).collect::<Vec<_>>(),
            [&[70, 1][..], &[64, 1], &[66, 1], &[68, 1, 9], &[40, 1]],
        );
        assert!(
            inspect_annex_b(CodecId::Hevc, &[0, 0, 1, 38, 1])
                .unwrap()
                .idr
        );
        assert!(
            !inspect_annex_b(CodecId::Hevc, &[0, 0, 1, 42, 1])
                .unwrap()
                .idr
        );
    }

    #[test]
    fn incomplete_idr_and_malformed_annex_b_fail() {
        let mut cache = ParameterSets::new(CodecId::H264);
        assert_eq!(
            cache.ensure_idr_headers(vec![0, 0, 1, 0x65]).unwrap_err(),
            AnnexBError::MissingParameterSets
        );
        assert_eq!(
            inspect_annex_b(CodecId::H264, &[0, 0, 1]).unwrap_err(),
            AnnexBError::InvalidAccessUnit
        );
        assert_eq!(
            inspect_annex_b(CodecId::H264, &[1, 0, 0, 1, 0x65]).unwrap_err(),
            AnnexBError::InvalidAccessUnit
        );
    }
}
