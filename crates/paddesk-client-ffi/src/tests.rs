use std::{future, sync::mpsc, thread};

use paddesk_client_core::{CursorShape, CursorSnapshot};
use paddesk_protocol::{
    AuthState, CodecCap, CodecId, ColorRange, ControlMessage, CursorMove, DisplayConfigAck,
    LinkType, ServerHello, UsbVideoHeader, VideoFlags, PROTOCOL_VERSION,
};
use paddesk_transport::{
    identity::{Identity, TrustStore},
    quic::QuicTransport,
    usb_session::{UsbRole, UsbSession},
    Transport,
};
use tokio::{io::duplex, sync::oneshot};

use super::*;

#[test]
fn client_creation_creates_state_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let state = scratch.path().join("client");
    let client = PadDeskClient::new(state.to_str().unwrap().to_owned()).unwrap();
    assert!(state.is_dir());
    assert!(client
        .runtime
        .block_on(async { tokio::spawn(async { true }).await.unwrap() }));
    assert!(matches!(
        PadDeskClient::new(String::new()),
        Err(FfiError::InvalidArgument { .. })
    ));
}

#[test]
fn standby_approval_provider_runs_once_and_persists_a_revocable_pin() {
    struct Approval(mpsc::Sender<(String, String)>);

    impl HostApprovalProvider for Approval {
        fn approve_host(&self, host_name: String, verification_code: String) -> bool {
            self.0.send((host_name, verification_code)).unwrap();
            true
        }
    }

    use paddesk_protocol::{HELLO_PEER_PINNED, HELLO_STANDBY, SERVER_SELECTS_DISPLAY};

    let scratch = tempfile::tempdir().unwrap();
    let client =
        PadDeskClient::new(scratch.path().join("client").to_str().unwrap().into()).unwrap();
    let identity = Arc::new(Identity::load_or_create(scratch.path().join("host.toml")).unwrap());
    let trust = TrustStore::new(scratch.path().join("host-trust.toml"));
    let (approved, approvals) = mpsc::channel();
    for attempt in 0..2 {
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (reply, result) = mpsc::channel();
        let waiter = {
            let client = client.clone();
            let approved = approved.clone();
            thread::spawn(move || {
                reply
                    .send(client.start_standby(
                        port,
                        FfiClientCapabilities {
                            device_name: "Approval test client".into(),
                            max_width: 2880,
                            max_height: 1800,
                            max_refresh_hz: 120,
                            supported_codecs: vec!["h264".into()],
                        },
                        Box::new(Approval(approved)),
                    ))
                    .unwrap();
            })
        };
        client.runtime.block_on(async {
            time::timeout(Duration::from_secs(5), async {
                let transport = QuicTransport::client(
                    ([127, 0, 0, 1], 0).into(),
                    identity.clone(),
                    trust.clone(),
                )
                .unwrap();
                let target = QuicAddress {
                    addr: ([127, 0, 0, 1], port).into(),
                    expected_id: None,
                };
                let session = loop {
                    if let Ok(Ok(session)) = time::timeout(
                        Duration::from_millis(250),
                        transport.connect_to_client(target),
                    )
                    .await
                    {
                        break session;
                    }
                    time::sleep(Duration::from_millis(25)).await;
                };
                let hello = session.receiver().recv_control().await.unwrap().unwrap();
                assert_ne!(hello.header.flags & HELLO_STANDBY, 0);
                assert_eq!(hello.header.flags & HELLO_PEER_PINNED != 0, attempt != 0);
                let ControlMessage::ClientHello(hello) = hello.decode().unwrap() else {
                    panic!("expected client capabilities");
                };
                assert_eq!(
                    (hello.screen_w, hello.screen_h, hello.max_refresh_hz),
                    (2880, 1800, 120)
                );
                assert_eq!(hello.decoders, vec![CodecCap::H264]);
                let sender = session.sender();
                sender
                    .send_control(
                        &ControlMessage::ServerHello(ServerHello {
                            proto_ver: PROTOCOL_VERSION,
                            host_id: identity.device_id(),
                            host_name: "Approval test host".into(),
                            auth_state: if attempt == 0 {
                                AuthState::PairRequired
                            } else {
                                AuthState::Trusted
                            },
                            encoders: vec![CodecCap::H264],
                            vdd_available: false,
                        }),
                        SERVER_SELECTS_DISPLAY,
                    )
                    .await
                    .unwrap();
                if attempt == 0 {
                    let challenge = session.start_host_approval().unwrap();
                    sender
                        .send_control(&ControlMessage::PairChallenge(challenge.message()), 0)
                        .await
                        .unwrap();
                    let reply = session.receiver().recv_control().await.unwrap().unwrap();
                    let ControlMessage::PairConfirm(proof) = reply.decode().unwrap() else {
                        panic!("expected approval proof");
                    };
                    let (name, code) = approvals.try_recv().unwrap();
                    assert_eq!(name, "Approval test host");
                    assert_eq!(code, challenge.pin());
                    let confirm = session.accept_pairing(challenge, &proof).unwrap();
                    sender
                        .send_control(&ControlMessage::PairConfirm(confirm), 0)
                        .await
                        .unwrap();
                } else {
                    assert!(session.is_trusted());
                }
                sender
                    .send_control(
                        &ControlMessage::DisplayConfigAck(DisplayConfigAck {
                            ok: true,
                            applied_w: 640,
                            applied_h: 400,
                            applied_hz: 60,
                            applied_codec: CodecId::H264,
                            color_range: ColorRange::Limited,
                            error_msg: None,
                        }),
                        0,
                    )
                    .await
                    .unwrap();
                let session_client = result
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .unwrap();
                assert_eq!(session_client.current_display().width, 640);
                assert_eq!(session_client.current_display().generation, 0);
                session_client.client.close();
                session.closed().await;
            })
            .await
            .unwrap();
        });
        waiter.join().unwrap();
    }
    assert!(approvals.try_recv().is_err());
    let pins = client.list_trusted_hosts().unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].host_id_hex, hex::encode(identity.device_id()));
    assert!(client
        .revoke_trusted_host(pins[0].host_id_hex.clone())
        .unwrap());
    assert!(client.list_trusted_hosts().unwrap().is_empty());
}

#[test]
fn touch_point_preserves_protocol_fields() {
    let point = TouchPoint::from(FfiTouchPoint {
        pointer_id: 5,
        action: TouchPoint::UPDATE,
        x_norm: u16::MAX,
        y_norm: 32768,
        contact_w: 14,
        contact_h: 27,
    });
    let frame = TouchFrame::new(11, 1234, &[point]).unwrap();
    assert_eq!(
        frame.points(),
        &[TouchPoint {
            pointer_id: 5,
            action: TouchPoint::UPDATE,
            x_norm: u16::MAX,
            y_norm: 32768,
            contact_w: 14,
            contact_h: 27,
        }]
    );
}

#[test]
fn cursor_delta_copies_pixels_only_when_shape_changes() {
    let shape = Arc::new(CursorShape {
        id: 0x1_0000_0007,
        width: 2,
        height: 2,
        hotspot: (0, 1),
        rgba: vec![255; 16],
    });
    let movement = CursorMove {
        seq: 1,
        shape_id_low32: 7,
        x_norm: 300,
        y_norm: 400,
        visible: 1,
        flags: 0,
    };
    let unseen = FfiCursorSnapshot::from_core(
        CursorSnapshot {
            movement: Some(movement),
            shape: Some(Arc::clone(&shape)),
        },
        7,
    );
    assert_eq!(unseen.rgba_pixels.as_deref(), Some(shape.rgba.as_slice()));
    assert_eq!(
        (
            unseen.width,
            unseen.height,
            unseen.hotspot_x,
            unseen.hotspot_y
        ),
        (2, 2, 0, 1)
    );
    let moved = FfiCursorSnapshot::from_core(
        CursorSnapshot {
            movement: Some(CursorMove {
                x_norm: 800,
                ..movement
            }),
            shape: Some(shape),
        },
        unseen.shape_id,
    );
    assert!(moved.visible);
    assert_eq!(moved.x_norm, 800);
    assert_eq!(moved.shape_id, unseen.shape_id);
    assert_eq!(moved.rgba_pixels, None);
    let unknown = FfiCursorSnapshot::from_core(CursorSnapshot::default(), unseen.shape_id);
    assert!(!unknown.visible);
    assert_eq!(unknown.rgba_pixels, None);
}

#[test]
fn cancel_usb_listen_wakes_waiter_and_allows_relisten() {
    let scratch = tempfile::tempdir().unwrap();
    let client = PadDeskClient::new(scratch.path().to_str().unwrap().to_owned()).unwrap();
    client.cancel_usb_listen();
    let (started, ready) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let waiter = {
        let client = Arc::clone(&client);
        thread::spawn(move || {
            let result = client.runtime.block_on(client.usb.wait(
                FfiError::UsbListenInProgress,
                FfiError::UsbListenCanceled,
                async {
                    started.send(()).unwrap();
                    future::pending::<Result<(), FfiError>>().await
                },
            ));
            finished.send(result).unwrap();
        })
    };
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        client.runtime.block_on(client.usb.wait(
            FfiError::UsbListenInProgress,
            FfiError::UsbListenCanceled,
            async { Ok(()) }
        )),
        Err(FfiError::UsbListenInProgress)
    ));
    client.cancel_usb_listen();
    assert!(matches!(
        result.recv_timeout(Duration::from_secs(5)).unwrap(),
        Err(FfiError::UsbListenCanceled)
    ));
    waiter.join().unwrap();
    client.cancel_usb_listen();
    assert!(client
        .runtime
        .block_on(client.usb.wait(
            FfiError::UsbListenInProgress,
            FfiError::UsbListenCanceled,
            async { Ok(()) }
        ))
        .is_ok());
}

#[test]
fn cancelling_lan_connect_while_pin_callback_is_open_closes_the_connection() {
    struct BlockingPin {
        entered: mpsc::Sender<String>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl PairingPinProvider for BlockingPin {
        fn request_pin(&self, host_name: String) -> Option<String> {
            self.entered.send(host_name).unwrap();
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            None
        }
    }

    let scratch = tempfile::tempdir().unwrap();
    let client =
        PadDeskClient::new(scratch.path().join("client").to_str().unwrap().into()).unwrap();
    let identity = Arc::new(Identity::load_or_create(scratch.path().join("host.toml")).unwrap());
    let host_id = hex::encode(identity.discovery_id());
    let (address, host) = client.runtime.block_on(async {
        let transport = QuicTransport::listen(
            "127.0.0.1:0".parse().unwrap(),
            identity.clone(),
            TrustStore::new(scratch.path().join("trusted.toml")),
        )
        .unwrap();
        let address = transport.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let session = transport.accept().await.unwrap();
            session.receiver().recv_control().await.unwrap().unwrap();
            let challenge = session.start_pairing().unwrap();
            let sender = session.sender();
            sender
                .send_control(
                    &ControlMessage::ServerHello(ServerHello {
                        proto_ver: PROTOCOL_VERSION,
                        host_id: identity.device_id(),
                        host_name: "PIN test host".into(),
                        auth_state: AuthState::PairRequired,
                        encoders: vec![CodecCap::H264],
                        vdd_available: false,
                    }),
                    0,
                )
                .await
                .unwrap();
            sender
                .send_control(&ControlMessage::PairChallenge(challenge.message()), 0)
                .await
                .unwrap();
            session.closed().await;
        });
        (address.to_string(), host)
    });

    let (entered, pin_requested) = mpsc::channel();
    let (release_pin, release) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    client.cancel_lan_connect();
    let connect = {
        let client = Arc::clone(&client);
        let address = address.clone();
        thread::spawn(move || {
            let provider = BlockingPin {
                entered,
                release: Mutex::new(release),
            };
            let attempt = client.connect_lan(
                address,
                Some(host_id),
                None,
                Some(Box::new(provider)),
                test_display_req(),
            );
            finished.send(attempt).unwrap();
        })
    };
    assert_eq!(
        pin_requested.recv_timeout(Duration::from_secs(5)).unwrap(),
        "PIN test host"
    );
    assert!(matches!(
        client.connect_lan(address, None, None, None, test_display_req()),
        Err(FfiError::LanConnectInProgress)
    ));
    client.cancel_lan_connect();
    assert!(matches!(
        result.recv_timeout(Duration::from_secs(2)).unwrap(),
        Err(FfiError::Cancelled)
    ));
    client.runtime.block_on(async {
        time::timeout(Duration::from_secs(2), host)
            .await
            .unwrap()
            .unwrap()
    });
    release_pin.send(()).unwrap();
    connect.join().unwrap();
    assert!(client
        .runtime
        .block_on(
            client
                .lan
                .wait(FfiError::LanConnectInProgress, FfiError::Cancelled, async {
                    Ok(())
                })
        )
        .is_ok());
}

#[test]
fn video_read_distinguishes_timeout_frame_and_closed_session() {
    let scratch = tempfile::tempdir().unwrap();
    let client = PadDeskClient::new(scratch.path().to_str().unwrap().to_owned()).unwrap();
    let (send_frame, wait_to_send) = oneshot::channel();
    let (close, wait_to_close) = oneshot::channel();
    let annex_b: &[u8] = &[0, 0, 0, 1, 0x65];
    let (core, host_task) = client.runtime.block_on(async {
        let (client_stream, host_stream) = duplex(4096);
        let host_task = tokio::spawn(async move {
            let host = UsbSession::new(host_stream, UsbRole::Host, LinkType::Usb2);
            let sender = host.sender();
            let hello = host.receiver().recv_control().await.unwrap().unwrap();
            assert!(matches!(
                hello.decode().unwrap(),
                ControlMessage::ClientHello(_)
            ));
            sender
                .send_control(
                    &ControlMessage::ServerHello(ServerHello {
                        proto_ver: PROTOCOL_VERSION,
                        host_id: [1; 16],
                        host_name: "test host".into(),
                        auth_state: AuthState::Trusted,
                        encoders: vec![CodecCap::H264],
                        vdd_available: false,
                    }),
                    0,
                )
                .await
                .unwrap();
            let req = host.receiver().recv_control().await.unwrap().unwrap();
            assert!(matches!(
                req.decode().unwrap(),
                ControlMessage::DisplayConfigReq(_)
            ));
            sender
                .send_control(
                    &ControlMessage::DisplayConfigAck(DisplayConfigAck {
                        ok: true,
                        applied_w: 640,
                        applied_h: 480,
                        applied_hz: 60,
                        applied_codec: CodecId::H264,
                        color_range: ColorRange::Limited,
                        error_msg: None,
                    }),
                    0,
                )
                .await
                .unwrap();
            wait_to_send.await.unwrap();
            sender
                .send_video_frame(
                    UsbVideoHeader {
                        frame_id: 42,
                        capture_ts_us: 123,
                        vflags: VideoFlags::IS_KEYFRAME | VideoFlags::IS_STATIC_SHARP,
                        reserved: 0,
                    },
                    annex_b.into(),
                )
                .unwrap()
                .wait()
                .await
                .unwrap();
            wait_to_close.await.unwrap();
            host.close();
            host.closed().await;
        });
        let req = test_display_req();
        let config = paddesk_client_core::UsbClientConfig {
            state_dir: client.state_dir.clone(),
            mode: req.mode(),
            device_name: req.device_name,
            platform: Platform::Android,
        };
        let core = time::timeout(
            Duration::from_secs(5),
            paddesk_client_core::serve_usb_tunnel(client_stream, config),
        )
        .await
        .unwrap()
        .unwrap();
        (core, host_task)
    });
    let session = client.session(core);
    drop(client);
    let info = session.session_info();
    assert_eq!(info.host_id_hex, "0101010101010101");
    assert_eq!(info.host_name, "test host");
    assert!(info.address.is_empty());
    assert!(info.is_usb);
    assert!(session.next_video_frame(0).unwrap().is_none());
    assert!(session.next_video_frame(5).unwrap().is_none());
    send_frame.send(()).unwrap();
    let frame = session.next_video_frame(5000).unwrap().unwrap();
    assert_eq!((frame.frame_id, frame.capture_ts_us), (42, 123));
    assert_eq!(frame.annex_b, annex_b);
    assert!(frame.is_keyframe && frame.is_static_sharp && !frame.is_hevc);
    close.send(()).unwrap();
    assert!(matches!(
        session.next_video_frame(5000),
        Err(FfiError::SessionClosed)
    ));
    session.runtime.block_on(host_task).unwrap();
    assert!(matches!(
        session.next_video_frame(0),
        Err(FfiError::SessionClosed)
    ));
}

fn test_display_req() -> FfiDisplayReq {
    FfiDisplayReq {
        width: 640,
        height: 480,
        refresh_hz: 60,
        prefer_hevc: false,
        target_bitrate_kbps: 4000,
        device_name: "test client".into(),
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
#[test]
fn usb_listen_reports_unsupported_platform() {
    let scratch = tempfile::tempdir().unwrap();
    let client = PadDeskClient::new(scratch.path().to_str().unwrap().to_owned()).unwrap();
    assert!(matches!(
        client.listen_usb_abstract("paddesk_usb".into(), test_display_req()),
        Err(FfiError::Unsupported)
    ));
}
