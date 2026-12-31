use std::collections::VecDeque;
use std::future::Future;
use std::io;

use bytes::{Buf, Bytes, BytesMut};
use paddesk_protocol::{
    UsbChannel, UsbMuxHeader, UsbVideoHeader, VideoFlags, PROTOCOL_MAGIC, USB_MUX_HEADER_LEN,
    USB_VIDEO_HEADER_LEN,
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Phase 1 backend contract for the ordered ADB Bulk byte tunnel.
pub trait UsbTransport: Send + Sync {
    type Device: Send;
    type Tunnel: AsyncRead + AsyncWrite + Unpin + Send;

    fn open(&self, device: Self::Device) -> impl Future<Output = io::Result<Self::Tunnel>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    #[error(transparent)]
    Protocol(#[from] paddesk_protocol::ProtocolError),
    #[error("USB mux frame size exceeds its channel limit")]
    FrameTooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbMuxFrame {
    pub header: UsbMuxHeader,
    pub payload: Bytes,
}

impl UsbMuxFrame {
    pub fn new(channel: UsbChannel, flags: u8, payload: Bytes) -> Result<Self, UsbError> {
        Ok(Self {
            header: mux_header(channel, flags, payload.len())?,
            payload,
        })
    }

    pub fn video(&self) -> Result<Option<(UsbVideoHeader, Bytes)>, UsbError> {
        if self.header.channel != UsbChannel::Video {
            return Ok(None);
        }
        let header = UsbVideoHeader::decode(&self.payload)?;
        Ok(Some((header, self.payload.slice(USB_VIDEO_HEADER_LEN..))))
    }
}

pub struct UsbMuxCodec;

impl UsbMuxCodec {
    /// Returns None until an entire mux frame has arrived. The output owns a
    /// slice of the input buffer so complete video frames need no payload copy.
    pub fn decode(input: &mut BytesMut) -> Result<Option<UsbMuxFrame>, UsbError> {
        if input.len() < USB_MUX_HEADER_LEN {
            return Ok(None);
        }
        let header = UsbMuxHeader::decode(input)?;
        let len = header.payload_len as usize;
        mux_header(header.channel, header.flags, len)?;
        if input.len() - USB_MUX_HEADER_LEN < len {
            return Ok(None);
        }
        if header.channel == UsbChannel::Video {
            UsbVideoHeader::decode(&input[USB_MUX_HEADER_LEN..USB_MUX_HEADER_LEN + len])?;
        }
        input.advance(USB_MUX_HEADER_LEN);
        Ok(Some(UsbMuxFrame {
            header,
            payload: input.split_to(len).freeze(),
        }))
    }

    /// Serialize just the mux header. Write the payload as a separate slice.
    pub fn encode_header(frame: &UsbMuxFrame) -> Result<[u8; USB_MUX_HEADER_LEN], UsbError> {
        let header = mux_header(
            frame.header.channel,
            frame.header.flags,
            frame.payload.len(),
        )?;
        if header.payload_len != frame.header.payload_len {
            return Err(paddesk_protocol::ProtocolError::LengthOverflow.into());
        }
        frame.video()?;
        Ok(frame.header.encode()?)
    }

    /// Write these headers followed by the original Annex-B slice.
    pub fn video_headers(
        flags: u8,
        video: UsbVideoHeader,
        annex_b_len: usize,
    ) -> Result<[u8; USB_MUX_HEADER_LEN + USB_VIDEO_HEADER_LEN], UsbError> {
        let len = USB_VIDEO_HEADER_LEN
            .checked_add(annex_b_len)
            .ok_or(UsbError::FrameTooLarge)?;
        let mux = mux_header(UsbChannel::Video, flags, len)?;
        let mut headers = [0; USB_MUX_HEADER_LEN + USB_VIDEO_HEADER_LEN];
        headers[..USB_MUX_HEADER_LEN].copy_from_slice(&mux.encode()?);
        headers[USB_MUX_HEADER_LEN..].copy_from_slice(&video.encode()?);
        Ok(headers)
    }
}

fn mux_header(channel: UsbChannel, flags: u8, len: usize) -> Result<UsbMuxHeader, UsbError> {
    let max = match channel {
        UsbChannel::Video => 16 * 1024 * 1024,
        UsbChannel::Input => 128 + paddesk_protocol::CONTROL_HEADER_LEN,
        UsbChannel::Control | UsbChannel::Cursor => 2 * 1024 * 1024,
    };
    if len > max {
        return Err(UsbError::FrameTooLarge);
    }
    Ok(UsbMuxHeader {
        magic: PROTOCOL_MAGIC,
        channel,
        flags,
        payload_len: len as u32,
    })
}

/// Scheduler for the future tunnel writer. Poll high priority lanes before
/// starting each mux frame. An in-progress mux frame must stay contiguous on
/// the tunnel, including when the USB backend splits it across bulk writes.
pub struct UsbScheduler {
    input: VecDeque<UsbMuxFrame>,
    cursor: VecDeque<UsbMuxFrame>,
    control: VecDeque<UsbMuxFrame>,
    keyframe: Option<UsbMuxFrame>,
    latest_delta: Option<UsbMuxFrame>,
    reliable_capacity: usize,
}

impl UsbScheduler {
    pub fn new(reliable_capacity: usize) -> Self {
        Self {
            input: VecDeque::new(),
            cursor: VecDeque::new(),
            control: VecDeque::new(),
            keyframe: None,
            latest_delta: None,
            reliable_capacity,
        }
    }

    /// Returns the frame if its reliable lane is full or its video header is invalid.
    pub fn push(&mut self, frame: UsbMuxFrame) -> Result<(), UsbMuxFrame> {
        let lane = match frame.header.channel {
            UsbChannel::Input => &mut self.input,
            UsbChannel::Cursor => &mut self.cursor,
            UsbChannel::Control => &mut self.control,
            UsbChannel::Video => {
                let Ok((header, _)) = UsbVideoHeader::split_payload(&frame.payload) else {
                    return Err(frame);
                };
                if header.vflags.contains(VideoFlags::IS_KEYFRAME) {
                    self.keyframe = Some(frame);
                    self.latest_delta = None;
                } else {
                    self.latest_delta = Some(frame);
                }
                return Ok(());
            }
        };
        if lane.len() == self.reliable_capacity {
            return Err(frame);
        }
        lane.push_back(frame);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<UsbMuxFrame> {
        self.input
            .pop_front()
            .or_else(|| self.cursor.pop_front())
            .or_else(|| self.control.pop_front())
            .or_else(|| self.keyframe.take())
            .or_else(|| self.latest_delta.take())
    }
}
