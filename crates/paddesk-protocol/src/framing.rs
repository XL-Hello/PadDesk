use crate::wire::{array_at, exact, invalid, prefix, split_payload};
use crate::{
    MessageType, ProtocolError, CONTROL_HEADER_LEN, MAX_DATAGRAM_BYTES, PROTOCOL_MAGIC,
    USB_MUX_HEADER_LEN, USB_VIDEO_HEADER_LEN, VIDEO_SHARD_HEADER_LEN,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlHeader {
    pub msg_type: u8,
    pub flags: u8,
    pub reserved: u16,
    pub payload_len: u32,
}

impl ControlHeader {
    pub fn encode(&self) -> Result<[u8; CONTROL_HEADER_LEN], ProtocolError> {
        MessageType::try_from(self.msg_type)?;
        let mut bytes = [0; CONTROL_HEADER_LEN];
        bytes[0] = self.msg_type;
        bytes[1] = self.flags;
        bytes[2..4].copy_from_slice(&self.reserved.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.payload_len.to_le_bytes());
        Ok(bytes)
    }

    /// Reads the header prefix. Use [Self::split_frame] to also validate the payload span.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let bytes = prefix(bytes, CONTROL_HEADER_LEN)?;
        MessageType::try_from(bytes[0])?;
        Ok(Self {
            msg_type: bytes[0],
            flags: bytes[1],
            reserved: u16::from_le_bytes(array_at(bytes, 2)),
            payload_len: u32::from_le_bytes(array_at(bytes, 4)),
        })
    }

    /// Returns the header, borrowed payload, and unconsumed stream bytes.
    pub fn split_frame(bytes: &[u8]) -> Result<(Self, &[u8], &[u8]), ProtocolError> {
        let header = Self::decode(bytes)?;
        let (payload, remaining) = split_payload(bytes, CONTROL_HEADER_LEN, header.payload_len)?;
        Ok((header, payload, remaining))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UsbChannel {
    Control = 0,
    Cursor = 1,
    Input = 2,
    Video = 3,
}

impl TryFrom<u8> for UsbChannel {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Control),
            1 => Ok(Self::Cursor),
            2 => Ok(Self::Input),
            3 => Ok(Self::Video),
            _ => Err(invalid("USB channel", value)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbMuxHeader {
    pub magic: u16,
    pub channel: UsbChannel,
    pub flags: u8,
    pub payload_len: u32,
}

impl UsbMuxHeader {
    pub fn encode(&self) -> Result<[u8; USB_MUX_HEADER_LEN], ProtocolError> {
        check_magic(self.magic)?;
        let mut bytes = [0; USB_MUX_HEADER_LEN];
        bytes[0..2].copy_from_slice(&self.magic.to_le_bytes());
        bytes[2] = self.channel as u8;
        bytes[3] = self.flags;
        bytes[4..8].copy_from_slice(&self.payload_len.to_le_bytes());
        Ok(bytes)
    }

    /// Reads the header prefix. Use [Self::split_frame] to also validate the payload span.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let bytes = prefix(bytes, USB_MUX_HEADER_LEN)?;
        let magic = u16::from_le_bytes(array_at(bytes, 0));
        check_magic(magic)?;
        Ok(Self {
            magic,
            channel: UsbChannel::try_from(bytes[2])?,
            flags: bytes[3],
            payload_len: u32::from_le_bytes(array_at(bytes, 4)),
        })
    }

    /// Returns the header, borrowed payload, and unconsumed stream bytes.
    pub fn split_frame(bytes: &[u8]) -> Result<(Self, &[u8], &[u8]), ProtocolError> {
        let header = Self::decode(bytes)?;
        let (payload, remaining) = split_payload(bytes, USB_MUX_HEADER_LEN, header.payload_len)?;
        Ok((header, payload, remaining))
    }
}

fn check_magic(magic: u16) -> Result<(), ProtocolError> {
    if magic != PROTOCOL_MAGIC {
        return Err(ProtocolError::InvalidMagic(magic));
    }
    Ok(())
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct VideoFlags: u8 {
        const IS_KEYFRAME = 0x01;
        const IS_STATIC_SHARP = 0x02;
        const CODEC_HEVC = 0x04;
        const IS_FEC_PARITY = 0x08;
        const END_OF_FRAME = 0x10;
    }
}

fn decode_video_flags(bits: u8) -> Result<VideoFlags, ProtocolError> {
    VideoFlags::from_bits(bits).ok_or_else(|| invalid("video flags", bits))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbVideoHeader {
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub vflags: VideoFlags,
    pub reserved: u8,
}

impl UsbVideoHeader {
    pub fn encode(&self) -> Result<[u8; USB_VIDEO_HEADER_LEN], ProtocolError> {
        decode_video_flags(self.vflags.bits())?;
        let mut bytes = [0; USB_VIDEO_HEADER_LEN];
        bytes[0..4].copy_from_slice(&self.frame_id.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.capture_ts_us.to_le_bytes());
        bytes[8] = self.vflags.bits();
        bytes[9] = self.reserved;
        Ok(bytes)
    }

    /// Reads the header prefix of a USB video payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(Self::split_payload(bytes)?.0)
    }

    /// Returns the header and borrows the Annex-B data from the mux payload.
    pub fn split_payload(bytes: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        let header = prefix(bytes, USB_VIDEO_HEADER_LEN)?;
        Ok((
            Self {
                frame_id: u32::from_le_bytes(array_at(header, 0)),
                capture_ts_us: u32::from_le_bytes(array_at(header, 4)),
                vflags: decode_video_flags(header[8])?,
                reserved: header[9],
            },
            &bytes[USB_VIDEO_HEADER_LEN..],
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub vflags: VideoFlags,
    pub fec_group: u8,
    pub data_cnt: u8,
    pub parity_cnt: u8,
    pub shard_idx: u16,
    pub payload_len: u16,
}

impl VideoShardHeader {
    pub fn encode(&self) -> Result<[u8; VIDEO_SHARD_HEADER_LEN], ProtocolError> {
        self.validate()?;
        let mut bytes = [0; VIDEO_SHARD_HEADER_LEN];
        bytes[0..4].copy_from_slice(&self.frame_id.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.capture_ts_us.to_le_bytes());
        bytes[8] = self.vflags.bits();
        bytes[9] = self.fec_group;
        bytes[10] = self.data_cnt;
        bytes[11] = self.parity_cnt;
        bytes[12..14].copy_from_slice(&self.shard_idx.to_le_bytes());
        bytes[14..16].copy_from_slice(&self.payload_len.to_le_bytes());
        Ok(bytes)
    }

    /// Reads the header prefix. Use [Self::split_datagram] for a complete datagram.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let bytes = prefix(bytes, VIDEO_SHARD_HEADER_LEN)?;
        let header = Self {
            frame_id: u32::from_le_bytes(array_at(bytes, 0)),
            capture_ts_us: u32::from_le_bytes(array_at(bytes, 4)),
            vflags: VideoFlags::from_bits_retain(bytes[8]),
            fec_group: bytes[9],
            data_cnt: bytes[10],
            parity_cnt: bytes[11],
            shard_idx: u16::from_le_bytes(array_at(bytes, 12)),
            payload_len: u16::from_le_bytes(array_at(bytes, 14)),
        };
        header.validate()?;
        Ok(header)
    }

    /// Validates one whole datagram and borrows its shard payload.
    pub fn split_datagram(bytes: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        let header = Self::decode(bytes)?;
        let len = VIDEO_SHARD_HEADER_LEN + usize::from(header.payload_len);
        let bytes = exact(bytes, len)?;
        Ok((header, &bytes[VIDEO_SHARD_HEADER_LEN..]))
    }

    fn validate(&self) -> Result<(), ProtocolError> {
        decode_video_flags(self.vflags.bits())?;
        if usize::from(self.payload_len) > MAX_DATAGRAM_BYTES - VIDEO_SHARD_HEADER_LEN {
            return Err(invalid("shard payload length", self.payload_len));
        }
        if !(1..=32).contains(&self.data_cnt) {
            return Err(invalid("FEC data count", self.data_cnt));
        }
        if self.shard_idx >= u16::from(self.data_cnt) + u16::from(self.parity_cnt) {
            return Err(invalid("shard index", self.shard_idx));
        }
        Ok(())
    }
}
