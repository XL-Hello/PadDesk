use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use paddesk_protocol::{
    AuthState, ClientHello, ControlMessage, CursorMove, CursorShapeUpdate, ForceIdrReq, KeyEvent,
    LinkType, MouseEvent, Ping, Platform, ServerHello, TouchFrame, TouchPoint, VideoFlags,
    PROTOCOL_VERSION,
};
use paddesk_transport::fec::{VideoEvent, VideoPacketizer, VideoReassembler};
use paddesk_transport::identity::{Identity, TrustStore};
use paddesk_transport::quic::{QuicAddress, QuicTransport};
use paddesk_transport::{Datagram, Transport, TransportError, TransportSession};

struct Endpoints {
    _directory: tempfile::TempDir,
    host: QuicTransport,
    client: QuicTransport,
    host_identity: Arc<Identity>,
    client_identity: Arc<Identity>,
    host_trust: TrustStore,
    client_trust: TrustStore,
}

impl Endpoints {
    fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let host_identity_path = directory.path().join("host_identity.json");
        let host_identity = Arc::new(Identity::load_or_create(&host_identity_path).unwrap());
        assert_eq!(
            host_identity.fingerprint(),
            Identity::load_or_create(&host_identity_path)
                .unwrap()
                .fingerprint()
        );
        let client_identity = Arc::new(
            Identity::load_or_create(directory.path().join("client_identity.json")).unwrap(),
        );
        let host_trust = TrustStore::new(directory.path().join("host_trusted_devices.json"));
        let client_trust = TrustStore::new(directory.path().join("client_trusted_devices.json"));
        let bind = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into();
        Self {
            _directory: directory,
            host: QuicTransport::listen(bind, host_identity.clone(), host_trust.clone()).unwrap(),
            client: QuicTransport::client(bind, client_identity.clone(), client_trust.clone())
                .unwrap(),
            host_identity,
            client_identity,
            host_trust,
            client_trust,
        }
    }

    async fn connect(&self) -> (TransportSession, TransportSession) {
        let address = QuicAddress {
            addr: self.host.local_addr().unwrap(),
            expected_id: Some(self.host_identity.discovery_id()),
        };
        let (host, client) = tokio::join!(self.host.accept(), self.client.connect(address));
        (host.unwrap(), client.unwrap())
    }
}

fn client_hello(identity: &Identity) -> ControlMessage<'static> {
    ControlMessage::ClientHello(ClientHello {
        proto_ver: PROTOCOL_VERSION,
        device_id: identity.device_id(),
        device_name: "loopback client".into(),
        platform: Platform::Windows,
        screen_w: 1920,
        screen_h: 1080,
        max_refresh_hz: 60,
        dpi: 96,
        decoders: Vec::new(),
        link_hint: LinkType::Lan,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loopback_pairs_reconnects_and_transfers_100_frames() {
    tokio::time::timeout(Duration::from_secs(15), loopback())
        .await
        .expect("loopback timed out");
}

async fn loopback() {
    let endpoints = Endpoints::start();
    let (host, client) = endpoints.connect().await;
    assert!(!host.is_trusted() && !client.is_trusted());
    let host_send = host.sender();
    let client_send = client.sender();
    let ping = ControlMessage::Ping(Ping {
        seq: 42,
        client_tx_us: 11,
    });
    assert!(matches!(
        client_send.send_control(&ping, 0).await,
        Err(TransportError::PairingRequired)
    ));
    assert!(matches!(
        client_send
            .send_input(
                &ControlMessage::ForceIdrReq(ForceIdrReq {
                    last_good_frame_id: 0
                }),
                0
            )
            .await,
        Err(TransportError::PairingRequired)
    ));

    let hello = client_hello(&endpoints.client_identity);
    client_send.send_control(&hello, 0xa3).await.unwrap();
    let received = host.receiver().recv_control().await.unwrap().unwrap();
    assert_eq!(received.header.flags, 0xa3);
    assert_eq!(received.decode().unwrap(), hello);
    let hello = ControlMessage::ServerHello(ServerHello {
        proto_ver: PROTOCOL_VERSION,
        host_id: endpoints.host_identity.device_id(),
        host_name: "loopback host".into(),
        auth_state: AuthState::PairRequired,
        encoders: Vec::new(),
        vdd_available: false,
    });
    host_send.send_control(&hello, 0).await.unwrap();
    assert_eq!(
        client
            .receiver()
            .recv_control()
            .await
            .unwrap()
            .unwrap()
            .decode()
            .unwrap(),
        hello
    );

    let pending = host.start_pairing().unwrap();
    assert!(host.start_pairing().is_err());
    let pin = pending.pin().to_owned();
    host_send
        .send_control(&ControlMessage::PairChallenge(pending.message()), 0)
        .await
        .unwrap();
    let ControlMessage::PairChallenge(challenge) = client
        .receiver()
        .recv_control()
        .await
        .unwrap()
        .unwrap()
        .decode()
        .unwrap()
    else {
        panic!("expected challenge")
    };
    let proof = client.answer_pairing(&challenge, &pin).unwrap();
    client_send
        .send_control(&ControlMessage::PairConfirm(proof), 0)
        .await
        .unwrap();
    let ControlMessage::PairConfirm(proof) = host
        .receiver()
        .recv_control()
        .await
        .unwrap()
        .unwrap()
        .decode()
        .unwrap()
    else {
        panic!("expected client PIN proof")
    };
    let proof = host.accept_pairing(pending, &proof).unwrap();
    host_send
        .send_control(&ControlMessage::PairConfirm(proof), 0)
        .await
        .unwrap();
    let ControlMessage::PairConfirm(proof) = client
        .receiver()
        .recv_control()
        .await
        .unwrap()
        .unwrap()
        .decode()
        .unwrap()
    else {
        panic!("expected host PIN proof")
    };
    client.finish_pairing(&challenge, &pin, &proof).unwrap();
    assert!(host.is_trusted() && client.is_trusted());
    assert_eq!(endpoints.client_trust.lookup(host.peer_id()).unwrap(), None);
    assert_eq!(
        endpoints.client_trust.lookup(client.peer_id()).unwrap(),
        Some(endpoints.host_identity.fingerprint())
    );
    assert_eq!(
        endpoints.host_trust.lookup(host.peer_id()).unwrap(),
        Some(endpoints.client_identity.fingerprint())
    );

    client_send.send_control(&ping, 0).await.unwrap();
    assert_eq!(
        host.receiver()
            .recv_control()
            .await
            .unwrap()
            .unwrap()
            .decode()
            .unwrap(),
        ping
    );
    let cursor = ControlMessage::CursorShapeUpdate(CursorShapeUpdate {
        shape_id: 0xbeef,
        width: 16,
        height: 16,
        hotspot_x: 2,
        hotspot_y: 3,
        pixel_fmt: CursorShapeUpdate::RGBA32_LZ4,
        pixel_bytes: b"shape",
    });
    host_send.send_cursor(&cursor, 0).await.unwrap();
    assert_eq!(
        client
            .receiver()
            .recv_cursor()
            .await
            .unwrap()
            .unwrap()
            .decode()
            .unwrap(),
        cursor
    );

    let input = [
        ControlMessage::TouchFrame(TouchFrame::new(1, 3, &[TouchPoint::default()]).unwrap()),
        ControlMessage::MouseEvent(MouseEvent {
            seq: 2,
            mode: MouseEvent::REL,
            buttons: 0,
            x: -20,
            y: 5,
            wheel_v: 0,
            wheel_h: 0,
            client_ts_us: 4,
        }),
        ControlMessage::KeyEvent(KeyEvent {
            seq: 3,
            scancode: 0x1e,
            flags: KeyEvent::DOWN,
            reserved: 0,
            modifiers: 0,
        }),
        ControlMessage::ForceIdrReq(ForceIdrReq {
            last_good_frame_id: 12,
        }),
    ];
    for message in input {
        client_send.send_input(&message, 0).await.unwrap();
        assert_eq!(
            host.receiver()
                .recv_input()
                .await
                .unwrap()
                .unwrap()
                .decode()
                .unwrap(),
            message
        );
    }

    let movement = CursorMove {
        seq: u16::MAX,
        shape_id_low32: 0xbeef,
        x_norm: 34567,
        y_norm: 45678,
        visible: 1,
        flags: 0,
    };
    host_send.send_cursor_move(movement).unwrap();
    assert_eq!(
        client.receiver().recv_datagram().await.unwrap(),
        Datagram::CursorMove(movement)
    );
    host_send.send_cursor_move(movement).unwrap();
    let wrapped = CursorMove { seq: 0, ..movement };
    host_send.send_cursor_move(wrapped).unwrap();
    assert_eq!(
        client.receiver().recv_datagram().await.unwrap(),
        Datagram::CursorMove(wrapped)
    );

    const FRAMES: usize = 100;
    const FRAME_SIZE: usize = 120 * 1024;
    let original: Vec<Vec<u8>> = (0..FRAMES)
        .map(|id| {
            let mut bytes: Vec<u8> = (0..FRAME_SIZE)
                .map(|i| (i ^ (i >> 16) ^ (id * 23)) as u8)
                .collect();
            bytes[..4].copy_from_slice(&[0, 0, 0, 1]);
            bytes[FRAME_SIZE - 4..].fill(0);
            bytes
        })
        .collect();

    let mut packetizer = VideoPacketizer::default();
    let max_datagram = host_send.max_video_datagram_bytes().unwrap();
    let burst: Vec<_> = original
        .iter()
        .enumerate()
        .map(|(id, data)| {
            let flags = if id == 0 {
                VideoFlags::IS_KEYFRAME
            } else {
                VideoFlags::empty()
            };
            packetizer
                .packetize_with_limit(id as u32, id as u32 * 1000, flags, data, 0.05, max_datagram)
                .unwrap()
        })
        .collect();

    let start = Instant::now();
    let send = async {
        for datagrams in burst {
            host_send
                .send_video_frame(datagrams)
                .unwrap()
                .wait()
                .await
                .unwrap();
        }
    };
    let recv = async {
        let mut reassembler = VideoReassembler::default();
        let mut received = 0;
        while received < FRAMES {
            let Datagram::VideoShard(shard) = client.receiver().recv_datagram().await.unwrap()
            else {
                continue;
            };
            match reassembler.push(shard, Instant::now()).unwrap() {
                Some(VideoEvent::Frame(frame)) => {
                    assert_eq!(frame.frame_id as usize, received);
                    assert_eq!(frame.capture_ts_us as usize, received * 1000);
                    assert_eq!(frame.annex_b.as_ref(), original[received]);
                    received += 1;
                }
                Some(VideoEvent::PliRequired { last_good_frame_id }) => {
                    panic!("loopback lost video after frame {last_good_frame_id:?}")
                }
                None => {}
            }
        }
    };
    tokio::join!(send, recv);
    let mbps = (FRAMES * FRAME_SIZE * 8) as f64 / start.elapsed().as_secs_f64() / 1_000_000.0;
    eprintln!("100 bit-exact QUIC frames at {mbps:.2} Mbps of Annex-B payload");
    assert!(
        mbps >= 100.0,
        "loopback video throughput was {mbps:.2} Mbps"
    );

    host.close();
    client.close();
    let (reconnected_host, reconnected_client) = endpoints.connect().await;
    assert!(reconnected_host.is_trusted() && reconnected_client.is_trusted());
    reconnected_client
        .sender()
        .send_control(&ping, 0)
        .await
        .unwrap();
    assert_eq!(
        reconnected_host
            .receiver()
            .recv_control()
            .await
            .unwrap()
            .unwrap()
            .decode()
            .unwrap(),
        ping
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mismatched_discovery_id_and_wrong_pin_fail_closed() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let endpoints = Endpoints::start();
        let mut wrong_id = endpoints.host_identity.discovery_id();
        wrong_id[0] ^= 0x10;
        let address = QuicAddress {
            addr: endpoints.host.local_addr().unwrap(),
            expected_id: Some(wrong_id),
        };
        let (host, client) =
            tokio::join!(endpoints.host.accept(), endpoints.client.connect(address));
        assert!(host.is_err());
        assert!(client.is_err());

        let (host, client) = endpoints.connect().await;
        let pending = host.start_pairing().unwrap();
        let wrong_pin = if pending.pin() == "123456" {
            "654321"
        } else {
            "123456"
        };
        let proof = client
            .answer_pairing(&pending.message(), wrong_pin)
            .unwrap();
        assert!(matches!(
            host.accept_pairing(pending, &proof),
            Err(TransportError::PairingRejected)
        ));
        assert!(!host.is_trusted() && !client.is_trusted());
        assert_eq!(endpoints.host_trust.lookup(host.peer_id()).unwrap(), None);
        assert_eq!(
            endpoints.client_trust.lookup(client.peer_id()).unwrap(),
            None
        );

        // A pin with the same 16-byte device ID and a different full hash
        // must still fail TLS even though discovery matches.
        let mut wrong_fingerprint = endpoints.host_identity.fingerprint();
        wrong_fingerprint[31] ^= 1;
        endpoints
            .client_trust
            .pin(client.peer_id(), wrong_fingerprint)
            .unwrap();
        let address = QuicAddress {
            expected_id: Some(endpoints.host_identity.discovery_id()),
            ..address
        };
        let (host, client) =
            tokio::join!(endpoints.host.accept(), endpoints.client.connect(address));
        assert!(host.is_err());
        assert!(client.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn large_idr_allows_cursor_control_and_input_before_completion() {
    let endpoints = Endpoints::start();
    let (host, client) = endpoints.connect().await;
    host.trust_loopback_peer().unwrap();
    client.trust_loopback_peer().unwrap();
    let host_tx = host.sender();
    let client_tx = client.sender();
    let packets = VideoPacketizer::default()
        .packetize_with_limit(
            0,
            0,
            VideoFlags::IS_KEYFRAME,
            &vec![0x65; 2 * 1024 * 1024],
            0.05,
            host_tx.max_video_datagram_bytes().unwrap(),
        )
        .unwrap();
    let shard_count = packets.len();
    let submission = host_tx.send_video_frame(packets).unwrap();
    let movement = CursorMove {
        seq: 1,
        shape_id_low32: 1,
        x_norm: 2,
        y_norm: 3,
        visible: 1,
        flags: 0,
    };

    tokio::time::timeout(Duration::from_secs(3), async {
        // Start the realtime traffic once receipt confirms the large IDR is in flight.
        assert!(matches!(
            client.receiver().recv_datagram().await.unwrap(),
            Datagram::VideoShard(_)
        ));
        host_tx.send_cursor_move(movement).unwrap();
        let cursor = async {
            for _ in 1..shard_count {
                if client.receiver().recv_datagram().await.unwrap()
                    == Datagram::CursorMove(movement)
                {
                    return;
                }
            }
            panic!("cursor was queued behind the full IDR");
        };
        let control = async {
            let ping = ControlMessage::Ping(Ping {
                seq: 5,
                client_tx_us: 9,
            });
            client_tx.send_control(&ping, 0).await.unwrap();
            assert_eq!(
                host.receiver()
                    .recv_control()
                    .await
                    .unwrap()
                    .unwrap()
                    .decode()
                    .unwrap(),
                ping
            );
            let pong = ControlMessage::Pong(paddesk_protocol::Pong {
                seq: 5,
                client_tx_us: 9,
                host_rx_us: 10,
                host_tx_us: 11,
            });
            host_tx.send_control(&pong, 0).await.unwrap();
            assert_eq!(
                client
                    .receiver()
                    .recv_control()
                    .await
                    .unwrap()
                    .unwrap()
                    .decode()
                    .unwrap(),
                pong
            );
        };
        let input = async {
            let key = ControlMessage::KeyEvent(KeyEvent {
                seq: 3,
                scancode: 0x1e,
                flags: KeyEvent::DOWN,
                reserved: 0,
                modifiers: 0,
            });
            client_tx.send_input(&key, 0).await.unwrap();
            assert_eq!(
                host.receiver()
                    .recv_input()
                    .await
                    .unwrap()
                    .unwrap()
                    .decode()
                    .unwrap(),
                key
            );
        };
        tokio::time::timeout(Duration::from_millis(250), async {
            tokio::join!(cursor, control, input);
        })
        .await
        .expect("realtime lanes stalled behind the IDR");
        submission.wait().await.unwrap();
    })
    .await
    .unwrap();
}
