use serde::{Deserialize, Serialize};

use crate::wire::{exact, invalid, output};
use crate::{ControlHeader, ProtocolError, CONTROL_HEADER_LEN};

mod realtime;
pub use realtime::*;

// Postcard v1 encodes these enum variants by declaration index. Keep the wire order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    Android,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecCap {
    Hevc8Bit,
    Hevc10Bit,
    H264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkType {
    Usb3,
    Usb2,
    Lan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthState {
    Trusted,
    PairRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairMethod {
    PinCode,
    HostApprove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecId {
    Hevc,
    H264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    SharpOffice,
    UltraLowLatency,
    Balanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorRange {
    Full,
    Limited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReclaimPolicy {
    ReclaimNow,
    GracePeriod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionAction {
    Pause,
    Resume,
    Disconnect(ReclaimPolicy),
    SwitchToUsb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardMime {
    TextUtf8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub proto_ver: u16,
    pub device_id: [u8; 16],
    pub device_name: String,
    pub platform: Platform,
    pub screen_w: u16,
    pub screen_h: u16,
    pub max_refresh_hz: u16,
    pub dpi: u16,
    pub decoders: Vec<CodecCap>,
    pub link_hint: LinkType,
}

/// ClientHello header flags used to establish mutual authorization.
pub const HELLO_PEER_PINNED: u8 = 0x01;
pub const HELLO_TRUST_LOOPBACK: u8 = 0x02;
/// Client can switch display modes on the existing connection.
pub const HELLO_LIVE_DISPLAY: u8 = 0x04;
/// Client is waiting for the host to choose the display mode.
pub const HELLO_STANDBY: u8 = 0x08;
/// Host selects the mode; the client skips DisplayConfigReq.
pub const SERVER_SELECTS_DISPLAY: u8 = 0x04;
/// Indicates that the host observes input without injecting it into Windows.
pub const SERVER_DRY_RUN_INPUT: u8 = 0x01;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    pub proto_ver: u16,
    pub host_id: [u8; 16],
    pub host_name: String,
    pub auth_state: AuthState,
    pub encoders: Vec<CodecCap>,
    pub vdd_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairChallenge {
    pub nonce: [u8; 16],
    pub method: PairMethod,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairConfirm {
    pub accepted: bool,
    pub pin_hmac: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfigReq {
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub orientation: u8,
    pub codec: CodecId,
    pub quality_preset: QualityPreset,
    pub target_bitrate_kbps: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfigAck {
    pub ok: bool,
    pub applied_w: u16,
    pub applied_h: u16,
    pub applied_hz: u16,
    pub applied_codec: CodecId,
    pub color_range: ColorRange,
    pub error_msg: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionControl {
    pub action: SessionAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardSync {
    pub seq: u32,
    pub mime: ClipboardMime,
    pub content: String,
}

fn encode_postcard(value: &impl Serialize, buffer: &mut [u8]) -> Result<usize, ProtocolError> {
    Ok(postcard::to_slice(value, buffer)?.len())
}

fn decode_postcard<'a, T: Deserialize<'a>>(payload: &'a [u8]) -> Result<T, ProtocolError> {
    let (value, trailing) = postcard::take_from_bytes(payload)?;
    exact(payload, payload.len() - trailing.len())?;
    Ok(value)
}

// One table keeps type IDs and payload dispatch in sync.
macro_rules! messages {
    ($($name:ident = $tag:literal : $ty:ty, $grammar:ident);+ $(;)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum MessageType {
            $($name = $tag),+
        }

        impl TryFrom<u8> for MessageType {
            type Error = ProtocolError;

            fn try_from(value: u8) -> Result<Self, Self::Error> {
                match value {
                    $($tag => Ok(Self::$name),)+
                    _ => Err(invalid("message type", value)),
                }
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum ControlMessage<'a> {
            $($name($ty)),+
        }

        impl<'a> ControlMessage<'a> {
            pub fn message_type(&self) -> MessageType {
                match self {
                    $(Self::$name(_) => MessageType::$name),+
                }
            }

            /// Writes the payload into caller-provided storage and returns the bytes used.
            pub fn encode_payload(&self, buffer: &mut [u8]) -> Result<usize, ProtocolError> {
                match self {
                    $(Self::$name(value) => messages!(@encode $grammar, value, buffer)),+
                }
            }

            /// Validates an entire payload. Cursor shape data borrows from the input.
            pub fn decode_payload(kind: MessageType, payload: &'a [u8]) -> Result<Self, ProtocolError> {
                match kind {
                    $(MessageType::$name => Ok(Self::$name(messages!(@decode $grammar, $ty, payload)?))),+
                }
            }
        }
    };
    (@encode postcard, $value:ident, $buffer:ident) => { encode_postcard($value, $buffer) };
    (@encode sliced, $value:ident, $buffer:ident) => { $value.encode_into($buffer) };
    (@encode fixed, $value:ident, $buffer:ident) => {{
        let bytes = $value.encode()?;
        output($buffer, bytes.len())?.copy_from_slice(&bytes);
        Ok(bytes.len())
    }};
    (@decode postcard, $ty:ty, $payload:ident) => { decode_postcard($payload) };
    (@decode $other:ident, $ty:ty, $payload:ident) => { <$ty>::decode($payload) };
}

messages! {
    ClientHello = 0x01: ClientHello, postcard;
    ServerHello = 0x02: ServerHello, postcard;
    PairChallenge = 0x03: PairChallenge, postcard;
    PairConfirm = 0x04: PairConfirm, postcard;
    DisplayConfigReq = 0x10: DisplayConfigReq, postcard;
    DisplayConfigAck = 0x11: DisplayConfigAck, postcard;
    ForceIdrReq = 0x12: ForceIdrReq, fixed;
    SessionControl = 0x13: SessionControl, postcard;
    // Sent immediately before a successful live ACK. Earlier frame IDs
    // belong to the old pipeline, even if their datagrams arrive after the ACK.
    DisplayVideoBoundary = 0x14: u32, postcard;
    Ping = 0x20: Ping, fixed;
    Pong = 0x21: Pong, fixed;
    TelemetryReport = 0x22: TelemetryReport, fixed;
    CursorShapeUpdate = 0x30: CursorShapeUpdate<'a>, sliced;
    CursorMove = 0x31: CursorMove, fixed;
    TouchFrame = 0x40: TouchFrame, sliced;
    MouseEvent = 0x41: MouseEvent, fixed;
    KeyEvent = 0x42: KeyEvent, fixed;
    PenEvent = 0x43: PenEvent, fixed;
    ClipboardSync = 0x50: ClipboardSync, postcard;
}

impl<'a> ControlMessage<'a> {
    /// Writes the common header and payload and returns the frame length.
    pub fn encode_frame(&self, flags: u8, buffer: &mut [u8]) -> Result<usize, ProtocolError> {
        output(buffer, CONTROL_HEADER_LEN)?;
        let (header_bytes, payload) = buffer.split_at_mut(CONTROL_HEADER_LEN);
        let payload_len = self.encode_payload(payload)?;
        let header = ControlHeader {
            msg_type: self.message_type() as u8,
            flags,
            reserved: 0,
            payload_len: u32::try_from(payload_len).map_err(|_| ProtocolError::LengthOverflow)?,
        };
        header_bytes.copy_from_slice(&header.encode()?);
        Ok(CONTROL_HEADER_LEN + payload_len)
    }

    /// Decodes one frame and returns the unconsumed stream bytes.
    pub fn decode_frame(bytes: &'a [u8]) -> Result<(ControlHeader, Self, &'a [u8]), ProtocolError> {
        let (header, payload, remaining) = ControlHeader::split_frame(bytes)?;
        let message = Self::decode_payload(MessageType::try_from(header.msg_type)?, payload)?;
        Ok((header, message, remaining))
    }
}
