use crate::wire::{array_at, exact, fixed_codec, invalid, output, prefix};
use crate::ProtocolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForceIdrReq {
    pub last_good_frame_id: u32,
}

fixed_codec!(ForceIdrReq, 4, { last_good_frame_id: u32 = 0 });

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ping {
    pub seq: u32,
    pub client_tx_us: u64,
}

fixed_codec!(Ping, 12, { seq: u32 = 0, client_tx_us: u64 = 4 });

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pong {
    pub seq: u32,
    pub client_tx_us: u64,
    pub host_rx_us: u64,
    pub host_tx_us: u64,
}

fixed_codec!(Pong, 28, {
    seq: u32 = 0,
    client_tx_us: u64 = 4,
    host_rx_us: u64 = 12,
    host_tx_us: u64 = 20,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryReport {
    pub rx_fps_x10: u16,
    pub loss_permille: u16,
    pub fec_recovered: u16,
    pub decode_avg_us: u32,
    pub render_avg_us: u32,
    pub jitter_us: u32,
    pub rtt_us: u32,
    pub queue_depth: u8,
    pub flags: u8,
    pub rx_kbps: u32,
}

fixed_codec!(TelemetryReport, 28, {
    rx_fps_x10: u16 = 0,
    loss_permille: u16 = 2,
    fec_recovered: u16 = 4,
    decode_avg_us: u32 = 6,
    render_avg_us: u32 = 10,
    jitter_us: u32 = 14,
    rtt_us: u32 = 18,
    queue_depth: u8 = 22,
    flags: u8 = 23,
    rx_kbps: u32 = 24,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorShapeUpdate<'a> {
    pub shape_id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub pixel_fmt: u8,
    pub pixel_bytes: &'a [u8],
}

impl<'a> CursorShapeUpdate<'a> {
    pub const HEADER_LEN: usize = 21;
    pub const RGBA32_LZ4: u8 = 0;

    pub fn encode_into(&self, buffer: &mut [u8]) -> Result<usize, ProtocolError> {
        Self::check_pixel_format(self.pixel_fmt)?;
        let data_len =
            u32::try_from(self.pixel_bytes.len()).map_err(|_| ProtocolError::LengthOverflow)?;
        let len = Self::HEADER_LEN
            .checked_add(self.pixel_bytes.len())
            .ok_or(ProtocolError::LengthOverflow)?;
        let bytes = output(buffer, len)?;
        bytes[0..8].copy_from_slice(&self.shape_id.to_le_bytes());
        bytes[8..10].copy_from_slice(&self.width.to_le_bytes());
        bytes[10..12].copy_from_slice(&self.height.to_le_bytes());
        bytes[12..14].copy_from_slice(&self.hotspot_x.to_le_bytes());
        bytes[14..16].copy_from_slice(&self.hotspot_y.to_le_bytes());
        bytes[16] = self.pixel_fmt;
        bytes[17..21].copy_from_slice(&data_len.to_le_bytes());
        bytes[Self::HEADER_LEN..].copy_from_slice(self.pixel_bytes);
        Ok(len)
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, ProtocolError> {
        let header = prefix(bytes, Self::HEADER_LEN)?;
        let data_len = u32::from_le_bytes(array_at(header, 17));
        let data_len = usize::try_from(data_len).map_err(|_| ProtocolError::LengthOverflow)?;
        let len = Self::HEADER_LEN
            .checked_add(data_len)
            .ok_or(ProtocolError::LengthOverflow)?;
        let bytes = exact(bytes, len)?;
        Self::check_pixel_format(header[16])?;
        Ok(Self {
            shape_id: u64::from_le_bytes(array_at(header, 0)),
            width: u16::from_le_bytes(array_at(header, 8)),
            height: u16::from_le_bytes(array_at(header, 10)),
            hotspot_x: u16::from_le_bytes(array_at(header, 12)),
            hotspot_y: u16::from_le_bytes(array_at(header, 14)),
            pixel_fmt: header[16],
            pixel_bytes: &bytes[Self::HEADER_LEN..],
        })
    }

    fn check_pixel_format(value: u8) -> Result<(), ProtocolError> {
        if value != Self::RGBA32_LZ4 {
            return Err(invalid("cursor pixel format", value));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorMove {
    pub seq: u16,
    pub shape_id_low32: u32,
    pub x_norm: u16,
    pub y_norm: u16,
    pub visible: u8,
    pub flags: u8,
}

impl CursorMove {
    /// Uses the forward half of the wrapping sequence space.
    /// Equal sequence numbers and an exact half-range gap are ambiguous.
    pub const fn is_newer_seq(seq: u16, previous: u16) -> bool {
        let distance = seq.wrapping_sub(previous);
        distance != 0 && distance < 0x8000
    }

    fn validate(&self) -> Result<(), ProtocolError> {
        if self.visible > 1 {
            return Err(invalid("cursor visibility", self.visible));
        }
        Ok(())
    }
}

fixed_codec!(CursorMove, 12, {
    seq: u16 = 0,
    shape_id_low32: u32 = 2,
    x_norm: u16 = 6,
    y_norm: u16 = 8,
    visible: u8 = 10,
    flags: u8 = 11,
}, validate = CursorMove::validate);

pub const MAX_TOUCH_CONTACTS: usize = 10;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchPoint {
    pub pointer_id: u8,
    pub action: u8,
    pub x_norm: u16,
    pub y_norm: u16,
    pub contact_w: u16,
    pub contact_h: u16,
}

impl TouchPoint {
    pub const DOWN: u8 = 0;
    pub const UPDATE: u8 = 1;
    pub const UP: u8 = 2;
    pub const CANCELED: u8 = 3;

    fn validate(&self) -> Result<(), ProtocolError> {
        if self.action > Self::CANCELED {
            return Err(invalid("touch action", self.action));
        }
        Ok(())
    }
}

fixed_codec!(TouchPoint, 10, {
    pointer_id: u8 = 0,
    action: u8 = 1,
    x_norm: u16 = 2,
    y_norm: u16 = 4,
    contact_w: u16 = 6,
    contact_h: u16 = 8,
}, validate = TouchPoint::validate);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchFrame {
    pub seq: u16,
    pub client_ts_us: u32,
    pub reserved: u8,
    count: u8,
    points: [TouchPoint; MAX_TOUCH_CONTACTS],
}

impl TouchFrame {
    pub const HEADER_LEN: usize = 8;
    pub const MAX_WIRE_LEN: usize = Self::HEADER_LEN + TouchPoint::WIRE_LEN * MAX_TOUCH_CONTACTS;

    pub fn new(seq: u16, client_ts_us: u32, points: &[TouchPoint]) -> Result<Self, ProtocolError> {
        let count = Self::check_count(points.len())?;
        let mut frame = Self {
            seq,
            client_ts_us,
            reserved: 0,
            count,
            points: [TouchPoint::default(); MAX_TOUCH_CONTACTS],
        };
        for point in points {
            point.validate()?;
        }
        frame.points[..points.len()].copy_from_slice(points);
        Ok(frame)
    }

    pub fn points(&self) -> &[TouchPoint] {
        &self.points[..usize::from(self.count)]
    }

    pub fn encode_into(&self, buffer: &mut [u8]) -> Result<usize, ProtocolError> {
        let len = Self::HEADER_LEN + self.points().len() * TouchPoint::WIRE_LEN;
        let bytes = output(buffer, len)?;
        bytes[0..2].copy_from_slice(&self.seq.to_le_bytes());
        bytes[2..6].copy_from_slice(&self.client_ts_us.to_le_bytes());
        bytes[6] = self.count;
        bytes[7] = self.reserved;
        let (wire_points, _) =
            bytes[Self::HEADER_LEN..].as_chunks_mut::<{ TouchPoint::WIRE_LEN }>();
        for (point, wire) in self.points().iter().zip(wire_points) {
            *wire = point.encode()?;
        }
        Ok(len)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let header = prefix(bytes, Self::HEADER_LEN)?;
        let count = Self::check_count(usize::from(header[6]))?;
        let len = Self::HEADER_LEN + usize::from(count) * TouchPoint::WIRE_LEN;
        let bytes = exact(bytes, len)?;
        let mut points = [TouchPoint::default(); MAX_TOUCH_CONTACTS];
        let (wire_points, _) = bytes[Self::HEADER_LEN..].as_chunks::<{ TouchPoint::WIRE_LEN }>();
        for (point, wire) in points.iter_mut().zip(wire_points) {
            *point = TouchPoint::decode(wire)?;
        }
        Ok(Self {
            seq: u16::from_le_bytes(array_at(header, 0)),
            client_ts_us: u32::from_le_bytes(array_at(header, 2)),
            count,
            reserved: header[7],
            points,
        })
    }

    fn check_count(count: usize) -> Result<u8, ProtocolError> {
        if count > MAX_TOUCH_CONTACTS {
            return Err(invalid("touch contact count", count as u64));
        }
        Ok(count as u8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub seq: u16,
    pub mode: u8,
    pub buttons: u8,
    pub x: i16,
    pub y: i16,
    pub wheel_v: i16,
    pub wheel_h: i16,
    pub client_ts_us: u32,
}

impl MouseEvent {
    pub const ABS: u8 = 0;
    pub const REL: u8 = 1;

    fn validate(&self) -> Result<(), ProtocolError> {
        if self.mode > Self::REL {
            return Err(invalid("mouse mode", self.mode));
        }
        Ok(())
    }
}

fixed_codec!(MouseEvent, 16, {
    seq: u16 = 0,
    mode: u8 = 2,
    buttons: u8 = 3,
    x: i16 = 4,
    y: i16 = 6,
    wheel_v: i16 = 8,
    wheel_h: i16 = 10,
    client_ts_us: u32 = 12,
}, validate = MouseEvent::validate);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub seq: u16,
    pub scancode: u16,
    pub flags: u8,
    pub reserved: u8,
    pub modifiers: u16,
}

impl KeyEvent {
    pub const DOWN: u8 = 0x01;
    pub const EXTENDED: u8 = 0x02;
}

fixed_codec!(KeyEvent, 8, {
    seq: u16 = 0,
    scancode: u16 = 2,
    flags: u8 = 4,
    reserved: u8 = 5,
    modifiers: u16 = 6,
});

/// Reserved Phase 2 payload. V1 specifies the size and leaves the field layout open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PenEvent {
    pub bytes: [u8; Self::WIRE_LEN],
}

impl PenEvent {
    pub const WIRE_LEN: usize = 24;

    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], ProtocolError> {
        Ok(self.bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let bytes = exact(bytes, Self::WIRE_LEN)?;
        Ok(Self {
            bytes: array_at(bytes, 0),
        })
    }
}
