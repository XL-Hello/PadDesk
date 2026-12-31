//! PadDesk v1 wire types and codecs shared by the host and clients.

#![forbid(unsafe_code)]

mod wire;

mod framing;
mod messages;

pub use framing::*;
pub use messages::*;

/// USB mux magic as an integer. Its little-endian wire bytes are `44 50`.
pub const PROTOCOL_MAGIC: u16 = 0x5044;
pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_DATAGRAM_BYTES: usize = 1200;
pub const VIDEO_SHARD_HEADER_LEN: usize = 16;
pub const USB_MUX_HEADER_LEN: usize = 8;
pub const USB_VIDEO_HEADER_LEN: usize = 10;
pub const CONTROL_HEADER_LEN: usize = 8;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("truncated input: need {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },
    #[error("unexpected trailing bytes: expected {expected} bytes, got {actual}")]
    TrailingBytes { expected: usize, actual: usize },
    #[error("output buffer too small: need {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },
    #[error("length exceeds the wire format limit")]
    LengthOverflow,
    #[error("invalid USB mux magic {0:#06x}")]
    InvalidMagic(u16),
    #[error("invalid {field} value: {value}")]
    InvalidValue { field: &'static str, value: u64 },
    #[error("postcard codec error: {0}")]
    Postcard(#[from] postcard::Error),
}

#[cfg(test)]
mod tests;
