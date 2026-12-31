use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use paddesk_protocol::{
    ControlHeader, ControlMessage, CursorMove, MessageType, PairChallenge, PairConfirm, PairMethod,
    VideoFlags, CONTROL_HEADER_LEN, MAX_DATAGRAM_BYTES,
};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use rustls::pki_types::CertificateDer;
use tokio::sync::{oneshot, watch, Mutex, OnceCell};

use crate::fec::{validate_shard, FecError, VIDEO_TAG};
use crate::identity::{
    self, DeviceId, DiscoveryId, Fingerprint, Identity, IdentityError, ProofSender, TofuVerifier,
    TrustStore, SERVER_NAME,
};
use crate::Transport;

const ALPN: &[u8] = b"paddesk/1";
const CURSOR_MOVE_TAG: u8 = 0x02;
// Leave space in a QUIC packet for a small control STREAM frame, such as Pong.
const VIDEO_PACKET_HEADROOM: usize = 96;
const PIN_LIFETIME: Duration = Duration::from_secs(60);
const PIN_EXPORTER_LABEL: &[u8] = b"EXPORTER-PadDesk-v1-Pairing";

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error(transparent)]
    Usb(#[from] crate::usb::UsbError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Tls(#[from] rustls::Error),
    #[error(transparent)]
    QuicCrypto(#[from] quinn::crypto::rustls::NoInitialCipherSuite),
    #[error(transparent)]
    Connect(#[from] quinn::ConnectError),
    #[error(transparent)]
    Connection(#[from] quinn::ConnectionError),
    #[error(transparent)]
    Read(#[from] quinn::ReadError),
    #[error(transparent)]
    Write(#[from] quinn::WriteError),
    #[error(transparent)]
    Datagram(#[from] quinn::SendDatagramError),
    #[error(transparent)]
    Protocol(#[from] paddesk_protocol::ProtocolError),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error(transparent)]
    Fec(#[from] FecError),
    #[error("listener is closed or this endpoint is client-only")]
    ListenerClosed,
    #[error("the peer certificate is missing")]
    MissingCertificate,
    #[error("message is not allowed in this direction or on this channel")]
    WrongChannel,
    #[error("message exceeds the channel size limit")]
    MessageTooLarge,
    #[error("stream ended inside a message")]
    UnexpectedEof,
    #[error("stream closed")]
    StreamClosed,
    #[error("session requires pairing")]
    PairingRequired,
    #[error("pairing could not be completed")]
    PairingRejected,
    #[error("invalid datagram discriminator or length")]
    InvalidDatagram,
    #[error("the queued video frame was superseded")]
    VideoDropped,
}

impl TransportError {
    pub fn is_quic_timeout(&self) -> bool {
        matches!(self, Self::Connection(quinn::ConnectionError::TimedOut))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct QuicAddress {
    pub addr: SocketAddr,
    /// Supply the advertised ID when connecting from discovery.
    pub expected_id: Option<DiscoveryId>,
}

pub struct QuicTransport {
    endpoint: Endpoint,
    identity: Arc<Identity>,
    trust: TrustStore,
}

impl QuicTransport {
    pub fn client(
        bind: SocketAddr,
        identity: Arc<Identity>,
        trust: TrustStore,
    ) -> Result<Self, TransportError> {
        Ok(Self {
            endpoint: Endpoint::client(bind)?,
            identity,
            trust,
        })
    }

    pub fn listen(
        bind: SocketAddr,
        identity: Arc<Identity>,
        trust: TrustStore,
    ) -> Result<Self, TransportError> {
        Self::listen_as(bind, identity, trust, Role::Host)
    }

    pub fn listen_standby(
        bind: SocketAddr,
        identity: Arc<Identity>,
        trust: TrustStore,
    ) -> Result<Self, TransportError> {
        Self::listen_as(bind, identity, trust, Role::Client)
    }

    fn listen_as(
        bind: SocketAddr,
        identity: Arc<Identity>,
        trust: TrustStore,
        role: Role,
    ) -> Result<Self, TransportError> {
        let provider = crypto_provider();
        let verifier = Arc::new(TofuVerifier {
            trust: trust.clone(),
            expected_id: None,
            provider: provider.clone(),
        });
        let (cert, key) = identity.credentials();
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(cert, key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.send_tls13_tickets = 0;
        let mut server =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        server.transport_config(transport_config(role));
        Ok(Self {
            endpoint: Endpoint::server(server, bind)?,
            identity,
            trust,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Starts the next incoming handshake independently of the main accept loop.
    pub async fn incoming(&self) -> Result<quinn::Incoming, TransportError> {
        self.endpoint
            .accept()
            .await
            .ok_or(TransportError::ListenerClosed)
    }

    pub async fn accept_incoming(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<TransportSession, TransportError> {
        self.accept_as(incoming, Role::Host).await
    }

    /// Accept a dialing host at a standby display client.
    pub async fn accept_host(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<TransportSession, TransportError> {
        self.accept_as(incoming, Role::Client).await
    }

    async fn accept_as(
        &self,
        incoming: quinn::Incoming,
        role: Role,
    ) -> Result<TransportSession, TransportError> {
        TransportSession::new(
            incoming.await?,
            role,
            self.identity.device_id(),
            self.trust.clone(),
        )
    }

    /// Dial a standby display client while retaining the application's host role.
    pub async fn connect_to_client(
        &self,
        address: QuicAddress,
    ) -> Result<TransportSession, TransportError> {
        self.connect_as(address, Role::Host).await
    }

    async fn connect_as(
        &self,
        address: QuicAddress,
        role: Role,
    ) -> Result<TransportSession, TransportError> {
        let provider = crypto_provider();
        let verifier = Arc::new(TofuVerifier {
            trust: self.trust.clone(),
            expected_id: address.expected_id,
            provider: provider.clone(),
        });
        let (cert, key) = self.identity.credentials();
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(cert, key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.resumption = rustls::client::Resumption::disabled();
        let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        config.transport_config(transport_config(role));
        let connection = self
            .endpoint
            .connect_with(config, address.addr, SERVER_NAME)?
            .await?;
        TransportSession::new(
            connection,
            role,
            self.identity.device_id(),
            self.trust.clone(),
        )
    }
}

impl Transport for QuicTransport {
    type Address = QuicAddress;
    type Error = TransportError;

    async fn connect(&self, address: QuicAddress) -> Result<TransportSession, TransportError> {
        self.connect_as(address, Role::Client).await
    }

    async fn accept(&self) -> Result<TransportSession, TransportError> {
        self.accept_incoming(self.incoming().await?).await
    }
}

#[allow(
    deprecated,
    reason = "Use the same Quinn ring backend on Windows and Android"
)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport_config(role: Role) -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams(u32::from(role == Role::Host).into())
        .max_concurrent_uni_streams(1u32.into())
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(quinn::VarInt::from_u32(8000).into()))
        .initial_rtt(Duration::from_millis(15))
        .datagram_receive_buffer_size(Some(1024 * 1024))
        // Quinn accounts for per-datagram metadata. Keep a small packet-scale
        // FIFO so cursor position cannot sit behind a queued video *frame*.
        .datagram_send_buffer_size(3 * (MAX_DATAGRAM_BYTES + 64));
    Arc::new(config)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Host,
    Client,
}

#[derive(Clone, Copy)]
pub(crate) enum Lane {
    Control,
    Cursor,
    Input,
}

impl Lane {
    pub(crate) fn max_payload(self) -> usize {
        match self {
            Self::Control => 1024 * 1024,
            Self::Cursor => 2 * 1024 * 1024,
            Self::Input => 128,
        }
    }

    pub(crate) fn allows(self, kind: MessageType) -> bool {
        use MessageType::*;
        match self {
            Self::Control => matches!(
                kind,
                ClientHello
                    | ServerHello
                    | PairChallenge
                    | PairConfirm
                    | DisplayConfigReq
                    | DisplayConfigAck
                    | DisplayVideoBoundary
                    | SessionControl
                    | Ping
                    | Pong
                    | TelemetryReport
                    | ClipboardSync
            ),
            Self::Cursor => kind == CursorShapeUpdate,
            Self::Input => matches!(kind, TouchFrame | MouseEvent | KeyEvent | ForceIdrReq),
        }
    }
}

/// The display client initiates the bidirectional Control stream. Each side
/// opens its own unidirectional stream for cursor or input. The QUIC wire
/// stream IDs depend on which side established the connection.
pub struct TransportSession {
    state: Arc<SessionState>,
    sender: TransportSender,
    receiver: TransportReceiver,
    trust: TrustStore,
    challenge_started: AtomicBool,
}

struct SessionState {
    connection: Connection,
    role: Role,
    local_id: DeviceId,
    peer_fingerprint: Fingerprint,
    authorized: AtomicBool,
    control: OnceCell<(Mutex<StreamWriter>, Mutex<StreamReader>)>,
}

impl TransportSession {
    fn new(
        connection: Connection,
        role: Role,
        local_id: DeviceId,
        trust: TrustStore,
    ) -> Result<Self, TransportError> {
        let chain = connection
            .peer_identity()
            .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
            .ok_or(TransportError::MissingCertificate)?;
        let peer_fingerprint =
            identity::fingerprint(chain.first().ok_or(TransportError::MissingCertificate)?);
        let authorized = trust.check(peer_fingerprint)?;
        let state = Arc::new(SessionState {
            connection,
            role,
            local_id,
            peer_fingerprint,
            authorized: authorized.into(),
            control: OnceCell::new(),
        });
        let sender = TransportSender::new(state.clone());
        let receiver = TransportReceiver {
            state: state.clone(),
            realtime: Mutex::new(None),
            cursor_sequence: Mutex::new(None),
        };
        Ok(Self {
            state,
            sender,
            receiver,
            trust,
            challenge_started: false.into(),
        })
    }

    pub fn sender(&self) -> TransportSender {
        self.sender.clone()
    }

    pub fn receiver(&self) -> &TransportReceiver {
        &self.receiver
    }

    pub fn split(self) -> (TransportSender, TransportReceiver) {
        (self.sender, self.receiver)
    }

    pub fn peer_id(&self) -> DeviceId {
        identity::device_id(self.state.peer_fingerprint)
    }

    pub fn peer_address(&self) -> SocketAddr {
        self.state.connection.remote_address()
    }

    pub fn is_trusted(&self) -> bool {
        self.state.authorized.load(Ordering::Acquire)
    }

    /// Opt in to certificate pinning without a PIN for local PoC sessions.
    pub fn trust_loopback_peer(&self) -> Result<(), TransportError> {
        if !self.state.connection.remote_address().ip().is_loopback() {
            return Err(TransportError::PairingRejected);
        }
        self.trust
            .pin(self.peer_id(), self.state.peer_fingerprint)?;
        self.state.authorized.store(true, Ordering::Release);
        Ok(())
    }

    pub fn close(&self) {
        self.state.connection.close(0u32.into(), b"session closed");
    }

    pub async fn closed(&self) {
        self.state.connection.closed().await;
    }

    pub fn start_pairing(&self) -> Result<PendingPin, TransportError> {
        self.start_challenge(PairMethod::PinCode)
    }

    pub fn start_host_approval(&self) -> Result<PendingPin, TransportError> {
        self.start_challenge(PairMethod::HostApprove)
    }

    fn start_challenge(&self, method: PairMethod) -> Result<PendingPin, TransportError> {
        if self.state.role != Role::Host || self.challenge_started.swap(true, Ordering::AcqRel) {
            return Err(TransportError::PairingRejected);
        }
        let mut nonce = [0; 16];
        identity::random_bytes(&mut nonce)?;
        let exporter = self.exporter(&nonce)?;
        let pin = match method {
            PairMethod::PinCode => identity::random_pin()?,
            PairMethod::HostApprove => approval_code(&exporter),
        };
        Ok(PendingPin {
            nonce,
            method,
            pin,
            exporter,
            created: Instant::now(),
        })
    }

    pub fn host_approval_code(&self, challenge: &PairChallenge) -> Result<String, TransportError> {
        if self.state.role != Role::Client || challenge.method != PairMethod::HostApprove {
            return Err(TransportError::PairingRejected);
        }
        Ok(approval_code(&self.exporter(&challenge.nonce)?))
    }

    pub fn approve_host(&self, challenge: &PairChallenge) -> Result<PairConfirm, TransportError> {
        let code = self.host_approval_code(challenge)?;
        self.proof(&code, &challenge.nonce, ProofSender::Client)
    }

    pub fn finish_host_approval(
        &self,
        challenge: &PairChallenge,
        reply: &PairConfirm,
    ) -> Result<(), TransportError> {
        let code = self.host_approval_code(challenge)?;
        self.verify(&code, &challenge.nonce, ProofSender::Host, reply)
    }

    /// Client proof for a PIN entered by the local user.
    pub fn answer_pairing(
        &self,
        challenge: &PairChallenge,
        pin: &str,
    ) -> Result<PairConfirm, TransportError> {
        if self.state.role != Role::Client || challenge.method != PairMethod::PinCode {
            return Err(TransportError::PairingRejected);
        }
        self.proof(pin, &challenge.nonce, ProofSender::Client)
    }

    /// Verify a single client attempt, persist the peer pin and return the
    /// host's proof to send on Control before the first authorized message.
    pub fn accept_pairing(
        &self,
        challenge: PendingPin,
        reply: &PairConfirm,
    ) -> Result<PairConfirm, TransportError> {
        if self.state.role != Role::Host
            || challenge.created.elapsed() >= PIN_LIFETIME
            || challenge.exporter != self.exporter(&challenge.nonce)?
        {
            return Err(TransportError::PairingRejected);
        }
        if let Err(error) =
            self.verify(&challenge.pin, &challenge.nonce, ProofSender::Client, reply)
        {
            self.state
                .connection
                .close(1u32.into(), b"pairing rejected");
            return Err(error);
        }
        self.proof(&challenge.pin, &challenge.nonce, ProofSender::Host)
    }

    pub fn finish_pairing(
        &self,
        challenge: &PairChallenge,
        pin: &str,
        reply: &PairConfirm,
    ) -> Result<(), TransportError> {
        if self.state.role != Role::Client || challenge.method != PairMethod::PinCode {
            return Err(TransportError::PairingRejected);
        }
        self.verify(pin, &challenge.nonce, ProofSender::Host, reply)
    }

    fn exporter(&self, nonce: &[u8; 16]) -> Result<[u8; 32], TransportError> {
        let mut exporter = [0; 32];
        self.state
            .connection
            .export_keying_material(&mut exporter, PIN_EXPORTER_LABEL, nonce)
            .map_err(|_| TransportError::PairingRejected)?;
        Ok(exporter)
    }

    fn proof(
        &self,
        pin: &str,
        nonce: &[u8; 16],
        sender: ProofSender,
    ) -> Result<PairConfirm, TransportError> {
        let pin_hmac = identity::pin_proof(pin, nonce, &self.exporter(nonce)?, sender)?;
        Ok(PairConfirm {
            accepted: true,
            pin_hmac,
        })
    }

    fn verify(
        &self,
        pin: &str,
        nonce: &[u8; 16],
        sender: ProofSender,
        reply: &PairConfirm,
    ) -> Result<(), TransportError> {
        if !reply.accepted
            || !identity::verify_pin_proof(
                pin,
                nonce,
                &self.exporter(nonce)?,
                sender,
                &reply.pin_hmac,
            )?
        {
            return Err(TransportError::PairingRejected);
        }
        self.trust
            .pin(self.peer_id(), self.state.peer_fingerprint)?;
        self.state.authorized.store(true, Ordering::Release);
        Ok(())
    }
}

fn approval_code(exporter: &[u8; 32]) -> String {
    let value = u64::from_le_bytes(exporter[..8].try_into().unwrap());
    format!("{:06}", value % 1_000_000)
}

pub struct PendingPin {
    method: PairMethod,
    pin: String,
    nonce: [u8; 16],
    exporter: [u8; 32],
    created: Instant,
}

impl PendingPin {
    pub fn pin(&self) -> &str {
        &self.pin
    }

    pub fn message(&self) -> PairChallenge {
        PairChallenge {
            nonce: self.nonce,
            method: self.method,
        }
    }
}

impl SessionState {
    async fn control(&self) -> Result<&(Mutex<StreamWriter>, Mutex<StreamReader>), TransportError> {
        self.control
            .get_or_try_init(|| async {
                let (send, recv) = match self.role {
                    Role::Host => self.connection.accept_bi().await?,
                    Role::Client => self.connection.open_bi().await?,
                };
                Ok((
                    Mutex::new(StreamWriter::new(send)),
                    Mutex::new(StreamReader::new(recv)),
                ))
            })
            .await
    }

    fn require_pairing_completed(&self) -> Result<(), TransportError> {
        if self.authorized.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(TransportError::PairingRequired)
        }
    }

    fn check_control(
        &self,
        message: &ControlMessage<'_>,
        outgoing: bool,
    ) -> Result<(), TransportError> {
        let host_sends = (self.role == Role::Host) == outgoing;
        let id = if outgoing {
            self.local_id
        } else {
            identity::device_id(self.peer_fingerprint)
        };
        match message {
            ControlMessage::ClientHello(hello) if !host_sends && hello.device_id == id => Ok(()),
            ControlMessage::ServerHello(hello) if host_sends && hello.host_id == id => Ok(()),
            ControlMessage::PairChallenge(_) if host_sends => Ok(()),
            ControlMessage::PairConfirm(_) => Ok(()),
            ControlMessage::ClientHello(_)
            | ControlMessage::ServerHello(_)
            | ControlMessage::PairChallenge(_) => Err(TransportError::WrongChannel),
            _ => self.require_pairing_completed(),
        }
    }
}

#[derive(Clone)]
pub struct TransportSender {
    state: Arc<SessionState>,
    realtime: Arc<Mutex<Option<StreamWriter>>>,
    video: Option<VideoQueue>,
}

impl TransportSender {
    fn new(state: Arc<SessionState>) -> Self {
        let video = (state.role == Role::Host).then(|| {
            let (frames, queue) = watch::channel(None);
            let (cursor, movements) = watch::channel(None);
            tokio::spawn(send_video(state.connection.clone(), queue, movements));
            VideoQueue { frames, cursor }
        });
        Self {
            state,
            realtime: Arc::new(Mutex::new(None)),
            video,
        }
    }

    pub async fn send_control(
        &self,
        message: &ControlMessage<'_>,
        flags: u8,
    ) -> Result<(), TransportError> {
        self.state.check_control(message, true)?;
        let frame = encode_message(Lane::Control, message, flags)?;
        self.state.control().await?.0.lock().await.send(frame).await
    }

    pub async fn send_cursor(
        &self,
        message: &ControlMessage<'_>,
        flags: u8,
    ) -> Result<(), TransportError> {
        self.send_realtime(Role::Host, Lane::Cursor, message, flags)
            .await
    }

    pub async fn send_input(
        &self,
        message: &ControlMessage<'_>,
        flags: u8,
    ) -> Result<(), TransportError> {
        self.send_realtime(Role::Client, Lane::Input, message, flags)
            .await
    }

    async fn send_realtime(
        &self,
        role: Role,
        lane: Lane,
        message: &ControlMessage<'_>,
        flags: u8,
    ) -> Result<(), TransportError> {
        self.state.require_pairing_completed()?;
        if self.state.role != role {
            return Err(TransportError::WrongChannel);
        }
        let frame = encode_message(lane, message, flags)?;
        let mut writer = self.realtime.lock().await;
        if writer.is_none() {
            let stream = self.state.connection.open_uni().await?;
            let priority = if role == Role::Client { 2 } else { 1 };
            stream
                .set_priority(priority)
                .map_err(|_| TransportError::StreamClosed)?;
            *writer = Some(StreamWriter::new(stream));
        }
        writer.as_mut().expect("stream opened").send(frame).await
    }

    pub fn send_cursor_move(&self, movement: CursorMove) -> Result<(), TransportError> {
        self.state.require_pairing_completed()?;
        if self.state.role != Role::Host {
            return Err(TransportError::WrongChannel);
        }
        if let Some(reason) = self.state.connection.close_reason() {
            return Err(reason.into());
        }
        let queue = self.video.as_ref().ok_or(TransportError::WrongChannel)?;
        queue
            .cursor
            .send(Some(encode_cursor_move(movement)?))
            .map_err(|_| TransportError::StreamClosed)?;
        Ok(())
    }

    pub fn max_video_datagram_bytes(&self) -> Option<usize> {
        self.state.connection.max_datagram_size().map(|size| {
            size.saturating_sub(VIDEO_PACKET_HEADROOM)
                .min(MAX_DATAGRAM_BYTES)
        })
    }

    /// Submit a packetized frame without waiting for network I/O. One frame
    /// may be in progress and one pending. Replacing a pending frame drops it;
    /// a pending keyframe takes precedence over a dependent frame.
    pub fn send_video_frame(
        &self,
        datagrams: Vec<Bytes>,
    ) -> Result<VideoSubmission, TransportError> {
        self.state.require_pairing_completed()?;
        let queue = self.video.as_ref().ok_or(TransportError::WrongChannel)?;
        if let Some(reason) = self.state.connection.close_reason() {
            return Err(reason.into());
        }
        let limit = self
            .max_video_datagram_bytes()
            .ok_or(quinn::SendDatagramError::UnsupportedByPeer)?;
        let first = datagrams.first().ok_or(TransportError::InvalidDatagram)?;
        let header = validate_shard(first)?;
        let keyframe = header.vflags.contains(VideoFlags::IS_KEYFRAME);
        for datagram in &datagrams {
            let shard = validate_shard(datagram)?;
            if shard.frame_id != header.frame_id
                || shard.vflags.contains(VideoFlags::IS_KEYFRAME) != keyframe
            {
                return Err(TransportError::InvalidDatagram);
            }
            if datagram.len() > limit {
                return Err(quinn::SendDatagramError::TooLarge.into());
            }
        }
        let (complete, result) = oneshot::channel();
        let mut batch = Some(Arc::new(VideoBatch {
            keyframe,
            work: StdMutex::new(Some(VideoWork {
                datagrams,
                complete,
            })),
        }));
        if !queue.frames.send_if_modified(|slot| {
            if !keyframe
                && slot.as_ref().is_some_and(|old| {
                    old.keyframe && old.work.lock().expect("video work lock").is_some()
                })
            {
                return false;
            }
            *slot = batch.take();
            true
        }) {
            return Err(TransportError::VideoDropped);
        }
        Ok(VideoSubmission {
            result,
            connection: self.state.connection.clone(),
        })
    }
}

pub struct VideoSubmission {
    result: oneshot::Receiver<Result<(), quinn::SendDatagramError>>,
    connection: Connection,
}

impl VideoSubmission {
    /// Completion means QUIC accepted the shards for sending.
    pub async fn wait(self) -> Result<(), TransportError> {
        tokio::select! {
            biased;
            result = self.result => Ok(result.map_err(|_| TransportError::VideoDropped)??),
            reason = self.connection.closed() => Err(reason.into()),
        }
    }
}

fn encode_cursor_move(movement: CursorMove) -> Result<Bytes, TransportError> {
    let mut bytes = [0; 13];
    bytes[0] = CURSOR_MOVE_TAG;
    bytes[1..].copy_from_slice(&movement.encode()?);
    Ok(Bytes::copy_from_slice(&bytes))
}

#[cfg(test)]
#[test]
fn cursor_datagram_v1_golden_bytes() {
    let packet = encode_cursor_move(CursorMove {
        seq: 0x0201,
        shape_id_low32: 0x0605_0403,
        x_norm: 0x0807,
        y_norm: 0x0a09,
        visible: 1,
        flags: 0,
    })
    .unwrap();
    assert_eq!(&packet[..], &[0x02, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 1, 0]);
}

#[derive(Clone)]
struct VideoQueue {
    frames: watch::Sender<Option<Arc<VideoBatch>>>,
    cursor: watch::Sender<Option<Bytes>>,
}

struct VideoBatch {
    keyframe: bool,
    work: StdMutex<Option<VideoWork>>,
}

struct VideoWork {
    datagrams: Vec<Bytes>,
    complete: oneshot::Sender<Result<(), quinn::SendDatagramError>>,
}

async fn send_video(
    connection: Connection,
    mut queue: watch::Receiver<Option<Arc<VideoBatch>>>,
    mut cursor: watch::Receiver<Option<Bytes>>,
) {
    loop {
        tokio::select! {
            biased;
            _ = connection.closed() => return,
            change = cursor.changed() => {
                if change.is_err() || send_latest_cursor(&connection, &mut cursor).await.is_err() {
                    return;
                }
                continue;
            }
            change = queue.changed() => if change.is_err() { return; },
        }
        loop {
            let next = {
                let slot = queue.borrow_and_update();
                slot.as_ref().and_then(|batch| {
                    let work = batch.work.lock().expect("video work lock").take()?;
                    Some((batch.keyframe, work))
                })
            };
            let Some((keyframe, work)) = next else { break };
            let mut result = Ok(());
            let mut superseded = false;
            for datagram in work.datagrams {
                // A newer frame can replace the remainder of an active delta.
                // Keyframes finish while the watch slot keeps the newest pending frame.
                if !keyframe && queue.has_changed().unwrap_or(false) {
                    superseded = true;
                    break;
                }
                result = loop {
                    if cursor.has_changed().unwrap_or(false) {
                        let movement = send_latest_cursor(&connection, &mut cursor).await;
                        if movement.is_err() {
                            break movement;
                        }
                    }
                    tokio::select! {
                        biased;
                        change = cursor.changed() => {
                            if change.is_err() { return; }
                            let movement = send_latest_cursor(&connection, &mut cursor).await;
                            if movement.is_err() { break movement; }
                        }
                        sent = connection.send_datagram_wait(datagram.clone()) => break sent,
                    }
                };
                // Yield to reliable control work even when QUIC drains the FIFO
                // fast enough for every datagram send to complete immediately.
                tokio::task::yield_now().await;
                if result.is_err() {
                    break;
                }
            }
            if !superseded {
                let _ = work.complete.send(result);
            }
            if !queue.has_changed().unwrap_or(false) {
                break;
            }
        }
    }
}

async fn send_latest_cursor(
    connection: &Connection,
    cursor: &mut watch::Receiver<Option<Bytes>>,
) -> Result<(), quinn::SendDatagramError> {
    let pending = cursor.borrow_and_update().clone();
    if let Some(bytes) = pending {
        connection.send_datagram_wait(bytes).await?;
    }
    Ok(())
}

pub struct TransportReceiver {
    state: Arc<SessionState>,
    realtime: Mutex<Option<StreamReader>>,
    cursor_sequence: Mutex<Option<u16>>,
}

impl TransportReceiver {
    pub async fn recv_control(&self) -> Result<Option<ReceivedMessage>, TransportError> {
        let frame = self
            .state
            .control()
            .await?
            .1
            .lock()
            .await
            .read(Lane::Control)
            .await?;
        if let Some(ref message) = frame {
            self.state.check_control(&message.decode()?, false)?;
        }
        Ok(frame)
    }

    pub async fn recv_cursor(&self) -> Result<Option<ReceivedMessage>, TransportError> {
        self.recv_realtime(Role::Client, Lane::Cursor).await
    }

    pub async fn recv_input(&self) -> Result<Option<ReceivedMessage>, TransportError> {
        self.recv_realtime(Role::Host, Lane::Input).await
    }

    async fn recv_realtime(
        &self,
        role: Role,
        lane: Lane,
    ) -> Result<Option<ReceivedMessage>, TransportError> {
        self.state.require_pairing_completed()?;
        if self.state.role != role {
            return Err(TransportError::WrongChannel);
        }
        let mut reader = self.realtime.lock().await;
        if reader.is_none() {
            *reader = Some(StreamReader::new(self.state.connection.accept_uni().await?));
        }
        let frame = reader.as_mut().expect("stream accepted").read(lane).await?;
        if let Some(ref message) = frame {
            message.decode()?;
        }
        Ok(frame)
    }

    /// Tagged datagrams preserve the video wire header and distinguish it from
    /// the 12-byte CursorMove even when their lengths or first bytes coincide.
    pub async fn recv_datagram(&self) -> Result<Datagram, TransportError> {
        self.state.require_pairing_completed()?;
        if self.state.role != Role::Client {
            return Err(TransportError::WrongChannel);
        }
        let mut cursor_sequence = self.cursor_sequence.lock().await;
        loop {
            let bytes = self.state.connection.read_datagram().await?;
            match bytes.first().copied() {
                Some(VIDEO_TAG) => {
                    return Ok(Datagram::VideoShard(bytes));
                }
                Some(CURSOR_MOVE_TAG) => {
                    let movement = CursorMove::decode(&bytes[1..])
                        .map_err(|_| TransportError::InvalidDatagram)?;
                    if cursor_sequence
                        .is_none_or(|previous| CursorMove::is_newer_seq(movement.seq, previous))
                    {
                        *cursor_sequence = Some(movement.seq);
                        return Ok(Datagram::CursorMove(movement));
                    }
                }
                _ => return Err(TransportError::InvalidDatagram),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Datagram {
    VideoShard(Bytes),
    UsbVideo(crate::fec::ReassembledFrame),
    CursorMove(CursorMove),
}

#[derive(Debug)]
pub struct ReceivedMessage {
    pub header: ControlHeader,
    pub payload: Bytes,
}

impl ReceivedMessage {
    pub fn decode(&self) -> Result<ControlMessage<'_>, TransportError> {
        Ok(ControlMessage::decode_payload(
            self.header.msg_type.try_into()?,
            &self.payload,
        )?)
    }
}

pub(crate) fn encode_message(
    lane: Lane,
    message: &ControlMessage<'_>,
    flags: u8,
) -> Result<Bytes, TransportError> {
    if !lane.allows(message.message_type()) {
        return Err(TransportError::WrongChannel);
    }
    let max = CONTROL_HEADER_LEN + lane.max_payload();
    let initial_capacity = match message {
        ControlMessage::CursorShapeUpdate(shape) => {
            CONTROL_HEADER_LEN
                + paddesk_protocol::CursorShapeUpdate::HEADER_LEN
                + shape.pixel_bytes.len().min(max)
        }
        _ => max.min(256),
    };
    if initial_capacity > max {
        return Err(TransportError::MessageTooLarge);
    }
    let mut frame = vec![0; initial_capacity];
    loop {
        match message.encode_frame(flags, &mut frame) {
            Ok(len) => {
                frame.truncate(len);
                return Ok(Bytes::from(frame));
            }
            Err(
                paddesk_protocol::ProtocolError::BufferTooSmall { .. }
                | paddesk_protocol::ProtocolError::Postcard(postcard::Error::SerializeBufferFull),
            ) => {
                if frame.len() == max {
                    return Err(TransportError::MessageTooLarge);
                }
                frame.resize((frame.len() * 2).min(max), 0);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

struct StreamWriter {
    stream: SendStream,
    pending: Bytes,
}

impl StreamWriter {
    fn new(stream: SendStream) -> Self {
        Self {
            stream,
            pending: Bytes::new(),
        }
    }

    async fn send(&mut self, frame: Bytes) -> Result<(), TransportError> {
        self.flush_pending().await?;
        self.pending = frame;
        self.flush_pending().await
    }

    // Quinn write is cancellation-safe; retain any unwritten suffix to keep
    // the framing valid if the caller cancels between writes.
    async fn flush_pending(&mut self) -> Result<(), TransportError> {
        while !self.pending.is_empty() {
            let written = self.stream.write(&self.pending).await?;
            self.pending.advance(written);
        }
        Ok(())
    }
}

struct StreamReader {
    stream: RecvStream,
    buffer: BytesMut,
}

impl StreamReader {
    fn new(stream: RecvStream) -> Self {
        Self {
            stream,
            buffer: BytesMut::new(),
        }
    }

    async fn read(&mut self, lane: Lane) -> Result<Option<ReceivedMessage>, TransportError> {
        if !self.fill(CONTROL_HEADER_LEN).await? {
            return Ok(None);
        }
        let header = ControlHeader::decode(&self.buffer)?;
        if !lane.allows(header.msg_type.try_into()?) {
            return Err(TransportError::WrongChannel);
        }
        let payload_len = header.payload_len as usize;
        if payload_len > lane.max_payload() {
            return Err(TransportError::MessageTooLarge);
        }
        let frame_len = CONTROL_HEADER_LEN + payload_len;
        self.fill(frame_len).await?;
        self.buffer.advance(CONTROL_HEADER_LEN);
        let payload = self.buffer.split().freeze();
        Ok(Some(ReceivedMessage { header, payload }))
    }

    async fn fill(&mut self, len: usize) -> Result<bool, TransportError> {
        while self.buffer.len() < len {
            match self
                .stream
                .read_chunk(len - self.buffer.len(), true)
                .await?
            {
                Some(chunk) => self.buffer.extend_from_slice(&chunk.bytes),
                None if self.buffer.is_empty() => return Ok(false),
                None => return Err(TransportError::UnexpectedEof),
            }
        }
        Ok(true)
    }
}
