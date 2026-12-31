use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use paddesk_protocol::{
    ControlHeader, ControlMessage, CursorMove, LinkType, UsbChannel, UsbVideoHeader, VideoFlags,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch, Mutex, Notify},
};

use crate::{
    fec::ReassembledFrame,
    identity::DeviceId,
    quic::{encode_message, Lane},
    usb::{UsbError, UsbMuxCodec, UsbMuxFrame},
    ReceivedMessage, TransportError,
};

/// ServerHello flags advertise the negotiated USB physical speed to the client.
pub const SERVER_USB3: u8 = 0x02;

const VIDEO_CHUNK: usize = 16 * 1024;
const MAX_VIDEO: usize = 16 * 1024 * 1024 - paddesk_protocol::USB_VIDEO_HEADER_LEN;
// Zero flags also support an unfragmented video mux frame. Fragments repeat
// the video header and can be interleaved with complete realtime messages.
const MORE: u8 = 1;
const CONTINUATION: u8 = 2;
// The hello flag advertises support for one receiver-confirmed video fragment
// at a time. An empty Control mux frame with this flag returns that credit.
const VIDEO_CREDIT: u8 = 0x80;
const VIDEO_CREDIT_TIMEOUT: Duration = Duration::from_secs(5);

type Result<T> = std::result::Result<T, TransportError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbRole {
    Host,
    Client,
}

pub struct UsbSession {
    sender: UsbSender,
    receiver: UsbReceiver,
    peer: Arc<OnceLock<DeviceId>>,
    stopped: watch::Receiver<bool>,
    link: LinkType,
}

impl UsbSession {
    /// The stream must come from an authorized, local USB tunnel.
    pub fn new(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        role: UsbRole,
        link: LinkType,
    ) -> Self {
        let link = if link == LinkType::Usb3 {
            link
        } else {
            LinkType::Usb2
        };
        let (stop, mut closing) = watch::channel(false);
        let (done, stopped) = watch::channel(false);
        let (input, inputs) = mpsc::channel(128);
        let (cursor, cursors) = mpsc::channel(8);
        let (control, controls) = mpsc::channel(16);
        let (tx, output) = Lanes::new();
        let (credit, credits) = mpsc::channel(1);
        let (ack, acks) = mpsc::channel(1);

        let send_media = Arc::new(Media::<VideoWork>::default());
        let recv_media = Arc::new(Media::default());
        let peer = Arc::new(OnceLock::new());
        let sender = UsbSender {
            tx,
            send_media: send_media.clone(),
            stop,
            stopped: stopped.clone(),
            role,
        };
        let receiver = UsbReceiver {
            incoming: Mutex::new(controls),
            input: Mutex::new(inputs),
            cursor: Mutex::new(cursors),
            media: recv_media.clone(),
            stopped: stopped.clone(),
        };
        let peer_id = peer.clone();
        tokio::spawn(async move {
            let (read, write) = tokio::io::split(stream);
            let readers = Inbound {
                input,
                cursor,
                control,
                media: recv_media,
                peer: peer_id,
                role,
                credit,
                ack,
                peer_credit: AtomicBool::new(false),
            };
            let result = tokio::select! {
                biased;
                _ = closing.changed() => Ok(()),
                result = readers.read(read) => result,
                result = write_tunnel(write, output, &send_media, credits, acks) => result,
            };
            if let Err(error) = result {
                tracing::debug!(%error, "USB mux stopped");
            }
            done.send_replace(true);
        });
        Self {
            sender,
            receiver,
            peer,
            stopped,
            link,
        }
    }

    pub fn sender(&self) -> UsbSender {
        self.sender.clone()
    }
    pub fn receiver(&self) -> &UsbReceiver {
        &self.receiver
    }
    pub fn peer_id(&self) -> Option<DeviceId> {
        self.peer.get().copied()
    }
    pub fn link(&self) -> LinkType {
        self.link
    }
    pub fn close(&self) {
        self.sender.stop.send_replace(true);
    }
    pub async fn closed(&self) {
        stopped(self.stopped.clone()).await;
    }
}

impl Drop for UsbSession {
    fn drop(&mut self) {
        self.close();
    }
}

async fn stopped(mut state: watch::Receiver<bool>) {
    let _ = state.wait_for(|closed| *closed).await;
}

type Outbound = (UsbMuxFrame, oneshot::Sender<()>);

struct Lanes<T> {
    input: T,
    cursor: T,
    control: T,
}

type Writers = Lanes<mpsc::Sender<Outbound>>;
type Readers = Lanes<mpsc::Receiver<Outbound>>;

impl Writers {
    fn new() -> (Self, Readers) {
        let (input, inputs) = mpsc::channel(128);
        let (cursor, cursors) = mpsc::channel(8);
        let (control, controls) = mpsc::channel(16);
        (
            Self {
                input,
                cursor,
                control,
            },
            Lanes {
                input: inputs,
                cursor: cursors,
                control: controls,
            },
        )
    }
}

impl Clone for Writers {
    fn clone(&self) -> Self {
        Self {
            input: self.input.clone(),
            cursor: self.cursor.clone(),
            control: self.control.clone(),
        }
    }
}

#[derive(Clone)]
pub struct UsbSender {
    tx: Writers,
    send_media: Arc<Media<VideoWork>>,
    stop: watch::Sender<bool>,
    stopped: watch::Receiver<bool>,
    role: UsbRole,
}

impl UsbSender {
    pub async fn send_control(&self, message: &ControlMessage<'_>, flags: u8) -> Result<()> {
        let flags = match message {
            ControlMessage::ClientHello(_) | ControlMessage::ServerHello(_) => flags | VIDEO_CREDIT,
            _ => flags,
        };
        self.send(
            UsbChannel::Control,
            Lane::Control,
            message,
            flags,
            &self.tx.control,
        )
        .await
    }

    pub async fn send_input(&self, message: &ControlMessage<'_>, flags: u8) -> Result<()> {
        self.expect_role(UsbRole::Client)?;
        self.send(
            UsbChannel::Input,
            Lane::Input,
            message,
            flags,
            &self.tx.input,
        )
        .await
    }

    pub async fn send_cursor(&self, message: &ControlMessage<'_>, flags: u8) -> Result<()> {
        self.expect_role(UsbRole::Host)?;
        self.send(
            UsbChannel::Cursor,
            Lane::Cursor,
            message,
            flags,
            &self.tx.cursor,
        )
        .await
    }

    async fn send(
        &self,
        channel: UsbChannel,
        lane: Lane,
        message: &ControlMessage<'_>,
        flags: u8,
        tx: &mpsc::Sender<Outbound>,
    ) -> Result<()> {
        let mux = UsbMuxFrame::new(channel, 0, encode_message(lane, message, flags)?)?;
        let (done, written) = oneshot::channel();
        tx.send((mux, done))
            .await
            .map_err(|_| TransportError::StreamClosed)?;
        written.await.map_err(|_| TransportError::StreamClosed)
    }

    pub fn send_cursor_move(&self, movement: CursorMove) -> Result<()> {
        self.expect_role(UsbRole::Host)?;
        self.send_media.move_cursor(movement);
        Ok(())
    }

    pub fn send_video_frame(
        &self,
        header: UsbVideoHeader,
        annex_b: Bytes,
    ) -> Result<UsbVideoSubmission> {
        self.expect_role(UsbRole::Host)?;
        if annex_b.len() > MAX_VIDEO {
            return Err(UsbError::FrameTooLarge.into());
        }
        let (complete, written) = oneshot::channel();
        self.send_media.push(
            header.vflags,
            VideoWork {
                header,
                annex_b,
                offset: 0,
                complete,
            },
        );
        Ok(UsbVideoSubmission {
            written,
            stopped: self.stopped.clone(),
        })
    }

    fn expect_role(&self, role: UsbRole) -> Result<()> {
        if self.role != role {
            return Err(TransportError::WrongChannel);
        }
        if *self.stop.borrow() || *self.stopped.borrow() {
            return Err(TransportError::StreamClosed);
        }
        Ok(())
    }
}

pub struct UsbVideoSubmission {
    written: oneshot::Receiver<()>,
    stopped: watch::Receiver<bool>,
}

impl UsbVideoSubmission {
    pub async fn wait(self) -> Result<()> {
        tokio::select! {
            biased;
            _ = stopped(self.stopped) => Err(TransportError::StreamClosed),
            result = self.written => result.map_err(|_| TransportError::VideoDropped),
        }
    }
}

struct Media<T> {
    pending: StdMutex<Pending<T>>,
    wake: Notify,
}

struct Pending<T> {
    key: Option<T>,
    delta: Option<T>,
    movement: Option<CursorMove>,
}

impl<T> Default for Media<T> {
    fn default() -> Self {
        Self {
            pending: StdMutex::new(Pending {
                key: None,
                delta: None,
                movement: None,
            }),
            wake: Notify::new(),
        }
    }
}

impl<T> Media<T> {
    fn push(&self, flags: VideoFlags, frame: T) {
        let mut pending = self.pending.lock().unwrap();
        if flags.contains(VideoFlags::IS_KEYFRAME) {
            pending.key = Some(frame);
            pending.delta = None;
        } else {
            pending.delta = Some(frame);
        }
        self.wake.notify_one();
    }

    fn move_cursor(&self, movement: CursorMove) {
        self.pending.lock().unwrap().movement = Some(movement);
        self.wake.notify_one();
    }
}

struct VideoWork {
    header: UsbVideoHeader,
    annex_b: Bytes,
    offset: usize,
    complete: oneshot::Sender<()>,
}

async fn write_tunnel(
    mut write: impl AsyncWrite + Unpin,
    mut lanes: Readers,
    media: &Media<VideoWork>,
    mut credits: mpsc::Receiver<()>,
    mut acks: mpsc::Receiver<()>,
) -> Result<()> {
    let mut active: Option<VideoWork> = None;
    let mut credit_deadline = None;
    loop {
        if acks.try_recv().is_ok() {
            write_video_credit(&mut write).await?;
        }
        if credit_deadline.is_some() && credits.try_recv().is_ok() {
            credit_deadline = None;
            if active
                .as_ref()
                .is_some_and(|video| video.offset == video.annex_b.len())
            {
                let _ = active.take().unwrap().complete.send(());
            }
        }
        let reliable = tokio::select! {
            biased;
            item = lanes.input.recv() => item,
            item = lanes.cursor.recv() => item,
            item = lanes.control.recv() => item,
            _ = std::future::ready(()) => None,
        };
        if let Some((frame, done)) = reliable {
            write_frame(&mut write, frame).await?;
            let _ = done.send(());
            continue;
        }
        let wake = media.wake.notified();
        let movement = {
            let mut pending = media.pending.lock().unwrap();
            if active.is_none() {
                active = pending.key.take().or_else(|| pending.delta.take());
            }
            pending.movement.take()
        };
        if let Some(movement) = movement {
            let payload = movement.encode()?;
            let frame = UsbMuxFrame::new(UsbChannel::Cursor, 1, Bytes::copy_from_slice(&payload))?;
            write_frame(&mut write, frame).await?;
        } else if let Some(video) = active.as_mut().filter(|_| credit_deadline.is_none()) {
            let end = (video.offset + VIDEO_CHUNK).min(video.annex_b.len());
            let flags = (if video.offset != 0 { CONTINUATION } else { 0 })
                | (if end < video.annex_b.len() { MORE } else { 0 });
            let header = UsbMuxCodec::video_headers(flags, video.header, end - video.offset)?;
            write.write_all(&header).await?;
            write.write_all(&video.annex_b[video.offset..end]).await?;
            write.flush().await?;
            video.offset = end;
            credit_deadline = Some(tokio::time::Instant::now() + VIDEO_CREDIT_TIMEOUT);
        } else {
            tokio::select! {
                biased;
                item = lanes.input.recv() => finish_write(&mut write, item).await?,
                item = lanes.cursor.recv() => finish_write(&mut write, item).await?,
                item = lanes.control.recv() => finish_write(&mut write, item).await?,
                Some(()) = acks.recv() => write_video_credit(&mut write).await?,
                Some(()) = credits.recv(), if credit_deadline.is_some() => {
                    credit_deadline = None;
                    if active.as_ref().is_some_and(|video| video.offset == video.annex_b.len()) {
                        let _ = active.take().unwrap().complete.send(());
                    }
                }
                _ = async { tokio::time::sleep_until(credit_deadline.unwrap()).await }, if credit_deadline.is_some() => {
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "USB video fragment credit timed out").into());
                }
                _ = wake => {}
            }
        }
    }
}

async fn write_video_credit(write: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
    write_frame(
        write,
        UsbMuxFrame::new(UsbChannel::Control, VIDEO_CREDIT, Bytes::new())?,
    )
    .await
}

async fn finish_write(write: &mut (impl AsyncWrite + Unpin), item: Option<Outbound>) -> Result<()> {
    let (frame, done) = item.ok_or(TransportError::StreamClosed)?;
    write_frame(write, frame).await?;
    let _ = done.send(());
    Ok(())
}

async fn write_frame(write: &mut (impl AsyncWrite + Unpin), frame: UsbMuxFrame) -> Result<()> {
    write
        .write_all(&UsbMuxCodec::encode_header(&frame)?)
        .await?;
    write.write_all(&frame.payload).await?;
    write.flush().await?;
    Ok(())
}

struct Inbound {
    input: mpsc::Sender<ReceivedMessage>,
    cursor: mpsc::Sender<ReceivedMessage>,
    control: mpsc::Sender<ReceivedMessage>,
    media: Arc<Media<ReassembledFrame>>,
    peer: Arc<OnceLock<DeviceId>>,
    role: UsbRole,
    credit: mpsc::Sender<()>,
    ack: mpsc::Sender<()>,
    peer_credit: AtomicBool,
}

impl Inbound {
    async fn read(self, mut read: impl AsyncRead + Unpin) -> Result<()> {
        let mut buffer = BytesMut::with_capacity(VIDEO_CHUNK * 2);
        let mut video = None;
        while read.read_buf(&mut buffer).await? != 0 {
            while let Some(frame) = UsbMuxCodec::decode(&mut buffer)? {
                match (frame.header.channel, frame.header.flags, self.role) {
                    (UsbChannel::Video, flags, UsbRole::Client) => {
                        let (header, bytes) = frame.video()?.ok_or(TransportError::WrongChannel)?;
                        if let Some(frame) = assemble_video(&mut video, flags, header, bytes)? {
                            self.media.push(frame.vflags, frame);
                        }
                        if self.peer_credit.load(Ordering::Relaxed) {
                            self.ack
                                .try_send(())
                                .map_err(|_| TransportError::WrongChannel)?;
                        }
                    }
                    (UsbChannel::Control, VIDEO_CREDIT, UsbRole::Host)
                        if frame.payload.is_empty() && self.peer_credit.load(Ordering::Relaxed) =>
                    {
                        self.credit
                            .try_send(())
                            .map_err(|_| TransportError::WrongChannel)?;
                    }
                    (UsbChannel::Cursor, 1, UsbRole::Client) => {
                        self.media.move_cursor(CursorMove::decode(&frame.payload)?);
                    }
                    (UsbChannel::Control, 0, _) => {
                        self.message(frame.payload, Lane::Control, &self.control)?
                    }
                    (UsbChannel::Cursor, 0, UsbRole::Client) => {
                        self.message(frame.payload, Lane::Cursor, &self.cursor)?
                    }
                    (UsbChannel::Input, 0, UsbRole::Host) => {
                        self.message(frame.payload, Lane::Input, &self.input)?
                    }
                    _ => return Err(TransportError::WrongChannel),
                }
            }
        }
        Ok(())
    }

    fn message(
        &self,
        payload: Bytes,
        lane: Lane,
        output: &mpsc::Sender<ReceivedMessage>,
    ) -> Result<()> {
        let (header, bytes, rest) = ControlHeader::split_frame(&payload)?;
        if !rest.is_empty()
            || bytes.len() > lane.max_payload()
            || !lane.allows(header.msg_type.try_into()?)
        {
            return Err(TransportError::WrongChannel);
        }
        let message = ReceivedMessage {
            header,
            payload: payload.slice(paddesk_protocol::CONTROL_HEADER_LEN..),
        };
        let hello = match (message.decode()?, self.role) {
            (ControlMessage::ClientHello(hello), UsbRole::Host) => Some(hello.device_id),
            (ControlMessage::ServerHello(hello), UsbRole::Client) => Some(hello.host_id),
            (ControlMessage::ClientHello(_) | ControlMessage::ServerHello(_), _) => {
                return Err(TransportError::WrongChannel)
            }
            _ if self.peer.get().is_none() => return Err(TransportError::WrongChannel),
            _ => None,
        };
        if let Some(id) = hello {
            let credit = header.flags & VIDEO_CREDIT != 0;
            if self.role == UsbRole::Host && !credit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "USB client requires an update for receiver-confirmed video fragments",
                )
                .into());
            }
            self.peer_credit.store(credit, Ordering::Relaxed);
            self.peer
                .set(id)
                .map_err(|_| TransportError::WrongChannel)?;
        }
        output
            .try_send(message)
            .map_err(|_| TransportError::StreamClosed)
    }
}

fn assemble_video(
    partial: &mut Option<(UsbVideoHeader, BytesMut)>,
    flags: u8,
    header: UsbVideoHeader,
    bytes: Bytes,
) -> Result<Option<ReassembledFrame>> {
    if flags & !(MORE | CONTINUATION) != 0
        || (flags != 0 && (bytes.is_empty() || bytes.len() > VIDEO_CHUNK))
        || header.vflags.contains(VideoFlags::IS_FEC_PARITY)
    {
        return Err(TransportError::InvalidDatagram);
    }
    let annex_b = if flags & CONTINUATION != 0 {
        let (previous, received) = partial.as_mut().ok_or(TransportError::InvalidDatagram)?;
        if *previous != header || received.len() + bytes.len() > MAX_VIDEO {
            return Err(TransportError::InvalidDatagram);
        }
        received.extend_from_slice(&bytes);
        if flags & MORE != 0 {
            return Ok(None);
        }
        partial.take().unwrap().1.freeze()
    } else {
        if partial.is_some() {
            return Err(TransportError::InvalidDatagram);
        }
        if flags & MORE != 0 {
            *partial = Some((header, BytesMut::from(bytes.as_ref())));
            return Ok(None);
        }
        bytes
    };
    Ok(Some(ReassembledFrame {
        frame_id: header.frame_id,
        capture_ts_us: header.capture_ts_us,
        vflags: header.vflags,
        annex_b,
        fec_recovered: 0,
    }))
}

pub struct UsbReceiver {
    incoming: Mutex<mpsc::Receiver<ReceivedMessage>>,
    input: Mutex<mpsc::Receiver<ReceivedMessage>>,
    cursor: Mutex<mpsc::Receiver<ReceivedMessage>>,
    media: Arc<Media<ReassembledFrame>>,
    stopped: watch::Receiver<bool>,
}

impl UsbReceiver {
    pub async fn recv_control(&self) -> Result<Option<ReceivedMessage>> {
        Ok(self.incoming.lock().await.recv().await)
    }
    pub async fn recv_input(&self) -> Result<Option<ReceivedMessage>> {
        Ok(self.input.lock().await.recv().await)
    }
    pub async fn recv_cursor(&self) -> Result<Option<ReceivedMessage>> {
        Ok(self.cursor.lock().await.recv().await)
    }

    pub async fn recv_media(&self) -> Result<UsbMedia> {
        loop {
            let wake = self.media.wake.notified();
            {
                let mut pending = self.media.pending.lock().unwrap();
                if let Some(movement) = pending.movement.take() {
                    return Ok(UsbMedia::Cursor(movement));
                }
                if let Some(frame) = pending.key.take().or_else(|| pending.delta.take()) {
                    return Ok(UsbMedia::Video(frame));
                }
            }
            tokio::select! {
                _ = wake => {},
                _ = stopped(self.stopped.clone()) => return Err(TransportError::StreamClosed),
            }
        }
    }
}

pub enum UsbMedia {
    Video(ReassembledFrame),
    Cursor(CursorMove),
}

/// Listen in Linux/Android's abstract Unix socket namespace.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn bind_usb_abstract(name: &str) -> std::io::Result<tokio::net::UnixListener> {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener};

    let socket = UnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?)?;
    socket.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use paddesk_protocol::{
        ClientHello, KeyEvent, Ping, Platform, PROTOCOL_VERSION, USB_MUX_HEADER_LEN,
        USB_VIDEO_HEADER_LEN,
    };
    use std::future::Future;

    #[tokio::test]
    async fn realtime_preempts_fragmented_video_and_pending_video_coalesces() {
        timeout_test(async {
            // This sink has enough local capacity for the entire frame.
            // Delay receiver credit to simulate a slow ADB/Android consumer.
            let (host, mut cable) = tokio::io::duplex(VIDEO_CHUNK * 8);
            let host = UsbSession::new(host, UsbRole::Host, LinkType::Usb3);
            let sender = host.sender();
            let submit = |frame_id, key, size| {
                sender
                    .send_video_frame(
                        UsbVideoHeader {
                            frame_id,
                            capture_ts_us: 0,
                            vflags: if key {
                                VideoFlags::IS_KEYFRAME
                            } else {
                                VideoFlags::empty()
                            },
                            reserved: 0,
                        },
                        vec![frame_id as u8; size].into(),
                    )
                    .unwrap()
            };
            let active = submit(1, true, VIDEO_CHUNK * 2);
            let header = read_mux_header(&mut cable).await;
            assert_eq!((header.channel, header.flags), (UsbChannel::Video, MORE));
            assert_eq!(
                header.payload_len as usize,
                USB_VIDEO_HEADER_LEN + VIDEO_CHUNK
            );
            // Reverse-direction input still flows with a video fragment outstanding.
            let hello = ControlMessage::ClientHello(ClientHello {
                proto_ver: PROTOCOL_VERSION,
                device_id: [1; 16],
                device_name: "duplex test".into(),
                platform: Platform::Android,
                screen_w: 640,
                screen_h: 400,
                max_refresh_hz: 60,
                dpi: 96,
                decoders: Vec::new(),
                link_hint: LinkType::Usb3,
            });
            let hello = UsbMuxFrame::new(
                UsbChannel::Control,
                0,
                encode_message(Lane::Control, &hello, VIDEO_CREDIT).unwrap(),
            )
            .unwrap();
            write_frame(&mut cable, hello).await.unwrap();
            host.receiver().recv_control().await.unwrap().unwrap();
            let key = KeyEvent {
                seq: 1,
                scancode: 30,
                flags: KeyEvent::DOWN,
                reserved: 0,
                modifiers: 0,
            };
            let input = UsbMuxFrame::new(
                UsbChannel::Input,
                0,
                encode_message(Lane::Input, &ControlMessage::KeyEvent(key), 0).unwrap(),
            )
            .unwrap();
            write_frame(&mut cable, input).await.unwrap();
            let message = host.receiver().recv_input().await.unwrap().unwrap();
            assert!(
                matches!(message.decode().unwrap(), ControlMessage::KeyEvent(event) if event == key)
            );

            let obsolete_key = submit(2, true, 10);
            let key = submit(3, true, 10);
            let old_delta = submit(4, false, 10);
            let latest = submit(5, false, 10);
            assert!(matches!(
                obsolete_key.wait().await,
                Err(TransportError::VideoDropped)
            ));
            assert!(matches!(
                old_delta.wait().await,
                Err(TransportError::VideoDropped)
            ));
            let ping = ControlMessage::Ping(Ping {
                seq: 1,
                client_tx_us: 2,
            });
            let control = sender.send_control(&ping, 0);
            tokio::pin!(control);
            // Queue control and movement before acknowledging the first fragment.
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(control.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            let movement = CursorMove {
                seq: 7,
                shape_id_low32: 2,
                x_norm: 400,
                y_norm: 550,
                visible: 1,
                flags: 0,
            };
            sender.send_cursor_move(movement).unwrap();
            let first = read_payload(&mut cable, header.payload_len).await;
            assert_eq!(UsbVideoHeader::decode(&first).unwrap().frame_id, 1);
            let (header, _) = read_mux(&mut cable).await;
            assert_eq!(header.channel, UsbChannel::Control);
            control.await.unwrap();
            let (header, bytes) = read_mux(&mut cable).await;
            assert_eq!(header.channel, UsbChannel::Cursor);
            assert_eq!(CursorMove::decode(&bytes).unwrap(), movement);
            let mut byte = [0];
            assert!(
                tokio::time::timeout(Duration::from_millis(30), cable.read_exact(&mut byte),)
                    .await
                    .is_err(),
                "video advanced before receiver credit"
            );
            write_video_credit(&mut cable).await.unwrap();
            let (header, bytes) = read_mux(&mut cable).await;
            assert_eq!(header.flags, CONTINUATION);
            assert_eq!(UsbVideoHeader::decode(&bytes).unwrap().frame_id, 1);
            write_video_credit(&mut cable).await.unwrap();
            active.wait().await.unwrap();
            let (_, bytes) = read_mux(&mut cable).await;
            assert_eq!(UsbVideoHeader::decode(&bytes).unwrap().frame_id, 3);
            write_video_credit(&mut cable).await.unwrap();
            key.wait().await.unwrap();
            let (_, bytes) = read_mux(&mut cable).await;
            assert_eq!(UsbVideoHeader::decode(&bytes).unwrap().frame_id, 5);
            write_video_credit(&mut cable).await.unwrap();
            latest.wait().await.unwrap();
        })
        .await;
    }

    async fn timeout_test(future: impl std::future::Future<Output = ()>) {
        tokio::time::timeout(std::time::Duration::from_secs(4), future)
            .await
            .unwrap();
    }

    async fn read_mux_header(
        cable: &mut (impl AsyncRead + Unpin),
    ) -> paddesk_protocol::UsbMuxHeader {
        let mut bytes = [0; USB_MUX_HEADER_LEN];
        cable.read_exact(&mut bytes).await.unwrap();
        paddesk_protocol::UsbMuxHeader::decode(&bytes).unwrap()
    }

    async fn read_payload(cable: &mut (impl AsyncRead + Unpin), len: u32) -> Vec<u8> {
        let mut payload = vec![0; len as usize];
        cable.read_exact(&mut payload).await.unwrap();
        payload
    }

    async fn read_mux(
        cable: &mut (impl AsyncRead + Unpin),
    ) -> (paddesk_protocol::UsbMuxHeader, Vec<u8>) {
        let header = read_mux_header(cable).await;
        let payload = read_payload(cable, header.payload_len).await;
        (header, payload)
    }
}
