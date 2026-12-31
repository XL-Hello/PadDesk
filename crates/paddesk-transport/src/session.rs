use bytes::Bytes;
use paddesk_protocol::{ControlMessage, CursorMove, LinkType, UsbVideoHeader};

use crate::{
    identity::DeviceId,
    quic::VideoSubmission,
    usb_session::{UsbMedia, UsbReceiver, UsbSender, UsbSession, UsbVideoSubmission},
    Datagram, ReceivedMessage, TransportError, TransportReceiver, TransportSender,
    TransportSession,
};

type Result<T> = std::result::Result<T, TransportError>;

pub enum PadDeskSession {
    Lan(TransportSession),
    Usb(UsbSession),
}

impl From<TransportSession> for PadDeskSession {
    fn from(session: TransportSession) -> Self {
        Self::Lan(session)
    }
}

impl PadDeskSession {
    pub fn sender(&self) -> SessionSender {
        match self {
            Self::Lan(session) => SessionSender::Lan(session.sender()),
            Self::Usb(session) => SessionSender::Usb(session.sender()),
        }
    }

    pub fn receiver(&self) -> SessionReceiver<'_> {
        match self {
            Self::Lan(session) => SessionReceiver::Lan(session.receiver()),
            Self::Usb(session) => SessionReceiver::Usb(session.receiver()),
        }
    }

    pub fn link(&self) -> LinkType {
        match self {
            Self::Lan(_) => LinkType::Lan,
            Self::Usb(session) => session.link(),
        }
    }

    pub fn peer_id(&self) -> Option<DeviceId> {
        match self {
            Self::Lan(session) => Some(session.peer_id()),
            Self::Usb(session) => session.peer_id(),
        }
    }

    pub fn lan(&self) -> Option<&TransportSession> {
        match self {
            Self::Lan(session) => Some(session),
            Self::Usb(_) => None,
        }
    }

    pub fn close(&self) {
        match self {
            Self::Lan(session) => session.close(),
            Self::Usb(session) => session.close(),
        }
    }

    pub async fn closed(&self) {
        match self {
            Self::Lan(session) => session.closed().await,
            Self::Usb(session) => session.closed().await,
        }
    }
}

impl Drop for PadDeskSession {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone)]
pub enum SessionSender {
    Lan(TransportSender),
    Usb(UsbSender),
}

impl SessionSender {
    pub async fn send_control(&self, message: &ControlMessage<'_>, flags: u8) -> Result<()> {
        match self {
            Self::Lan(sender) => sender.send_control(message, flags).await,
            Self::Usb(sender) => sender.send_control(message, flags).await,
        }
    }

    pub async fn send_input(&self, message: &ControlMessage<'_>, flags: u8) -> Result<()> {
        match self {
            Self::Lan(sender) => sender.send_input(message, flags).await,
            Self::Usb(sender) => sender.send_input(message, flags).await,
        }
    }

    pub async fn send_cursor(&self, message: &ControlMessage<'_>, flags: u8) -> Result<()> {
        match self {
            Self::Lan(sender) => sender.send_cursor(message, flags).await,
            Self::Usb(sender) => sender.send_cursor(message, flags).await,
        }
    }

    pub fn send_cursor_move(&self, movement: CursorMove) -> Result<()> {
        match self {
            Self::Lan(sender) => sender.send_cursor_move(movement),
            Self::Usb(sender) => sender.send_cursor_move(movement),
        }
    }

    pub fn send_lan_video(&self, datagrams: Vec<Bytes>) -> Result<VideoSubmission> {
        match self {
            Self::Lan(sender) => sender.send_video_frame(datagrams),
            Self::Usb(_) => Err(TransportError::WrongChannel),
        }
    }

    pub fn send_usb_video(
        &self,
        header: UsbVideoHeader,
        annex_b: Bytes,
    ) -> Result<UsbVideoSubmission> {
        match self {
            Self::Lan(_) => Err(TransportError::WrongChannel),
            Self::Usb(sender) => sender.send_video_frame(header, annex_b),
        }
    }

    pub fn max_video_datagram_bytes(&self) -> Option<usize> {
        match self {
            Self::Lan(sender) => sender.max_video_datagram_bytes(),
            Self::Usb(_) => None,
        }
    }
}

pub enum SessionReceiver<'a> {
    Lan(&'a TransportReceiver),
    Usb(&'a UsbReceiver),
}

impl SessionReceiver<'_> {
    pub async fn recv_control(&self) -> Result<Option<ReceivedMessage>> {
        match self {
            Self::Lan(receiver) => receiver.recv_control().await,
            Self::Usb(receiver) => receiver.recv_control().await,
        }
    }

    pub async fn recv_input(&self) -> Result<Option<ReceivedMessage>> {
        match self {
            Self::Lan(receiver) => receiver.recv_input().await,
            Self::Usb(receiver) => receiver.recv_input().await,
        }
    }

    pub async fn recv_cursor(&self) -> Result<Option<ReceivedMessage>> {
        match self {
            Self::Lan(receiver) => receiver.recv_cursor().await,
            Self::Usb(receiver) => receiver.recv_cursor().await,
        }
    }

    pub async fn recv_datagram(&self) -> Result<Datagram> {
        match self {
            Self::Lan(receiver) => receiver.recv_datagram().await,
            Self::Usb(receiver) => Ok(match receiver.recv_media().await? {
                UsbMedia::Video(frame) => Datagram::UsbVideo(frame),
                UsbMedia::Cursor(movement) => Datagram::CursorMove(movement),
            }),
        }
    }
}
