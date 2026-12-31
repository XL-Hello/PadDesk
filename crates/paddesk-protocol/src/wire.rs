use crate::ProtocolError;

pub(crate) fn prefix(bytes: &[u8], len: usize) -> Result<&[u8], ProtocolError> {
    bytes.get(..len).ok_or(ProtocolError::Truncated {
        expected: len,
        actual: bytes.len(),
    })
}

pub(crate) fn exact(bytes: &[u8], len: usize) -> Result<&[u8], ProtocolError> {
    let data = prefix(bytes, len)?;
    if bytes.len() > len {
        return Err(ProtocolError::TrailingBytes {
            expected: len,
            actual: bytes.len(),
        });
    }
    Ok(data)
}

pub(crate) fn output(buffer: &mut [u8], len: usize) -> Result<&mut [u8], ProtocolError> {
    let actual = buffer.len();
    buffer.get_mut(..len).ok_or(ProtocolError::BufferTooSmall {
        expected: len,
        actual,
    })
}

pub(crate) fn split_payload(
    bytes: &[u8],
    header_len: usize,
    payload_len: u32,
) -> Result<(&[u8], &[u8]), ProtocolError> {
    let payload_len = usize::try_from(payload_len).map_err(|_| ProtocolError::LengthOverflow)?;
    let frame_len = header_len
        .checked_add(payload_len)
        .ok_or(ProtocolError::LengthOverflow)?;
    let frame = prefix(bytes, frame_len)?;
    Ok((&frame[header_len..], &bytes[frame_len..]))
}

pub(crate) fn invalid(field: &'static str, value: impl Into<u64>) -> ProtocolError {
    ProtocolError::InvalidValue {
        field,
        value: value.into(),
    }
}

pub(crate) fn array_at<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    // Internal callers validate the containing header or payload length first.
    bytes[offset..offset + N]
        .try_into()
        .expect("fixed wire span")
}

// Offsets are listed at each call site in wire order. All integer types,
// including u8 and signed i16, use their standard little-endian byte methods.
macro_rules! fixed_codec {
    ($name:ident, $len:expr, { $($field:ident : $ty:ty = $offset:literal),+ $(,)? }
        $(, validate = $validate:path)? ) => {
        impl $name {
            pub const WIRE_LEN: usize = $len;

            pub fn encode(&self) -> Result<[u8; $len], crate::ProtocolError> {
                $($validate(self)?;)?
                let mut bytes = [0; $len];
                $(
                    let value = self.$field.to_le_bytes();
                    bytes[$offset..$offset + value.len()].copy_from_slice(&value);
                )+
                Ok(bytes)
            }

            pub fn decode(bytes: &[u8]) -> Result<Self, crate::ProtocolError> {
                let bytes = $crate::wire::exact(bytes, $len)?;
                let message = Self {
                    $($field: <$ty>::from_le_bytes($crate::wire::array_at(bytes, $offset))),+
                };
                $($validate(&message)?;)?
                Ok(message)
            }
        }
    };
}

pub(crate) use fixed_codec;
