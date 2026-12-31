use super::*;

#[test]
fn control_and_usb_mux_headers_are_little_endian() {
    let control = ControlHeader {
        msg_type: MessageType::Ping as u8,
        flags: 0x81,
        reserved: 0x4321,
        payload_len: 0x8765_4321,
    };
    let usb = UsbMuxHeader {
        magic: PROTOCOL_MAGIC,
        channel: UsbChannel::Video,
        flags: 0x81,
        payload_len: 0x8765_4321,
    };
    let control_wire = [0x20, 0x81, 0x21, 0x43, 0x21, 0x43, 0x65, 0x87];
    let usb_wire = [0x44, 0x50, 3, 0x81, 0x21, 0x43, 0x65, 0x87];
    assert_eq!(control.encode().unwrap(), control_wire);
    assert_eq!(ControlHeader::decode(&control_wire).unwrap(), control);
    assert_eq!(usb.encode().unwrap(), usb_wire);
    assert_eq!(UsbMuxHeader::decode(&usb_wire).unwrap(), usb);
    for len in 0..8 {
        assert!(ControlHeader::decode(&control_wire[..len]).is_err());
        assert!(UsbMuxHeader::decode(&usb_wire[..len]).is_err());
    }
    assert!(ControlHeader::split_frame(&control_wire).is_err());
    assert!(UsbMuxHeader::split_frame(&usb_wire).is_err());
    assert!(ControlHeader::decode(&[0xff, 0, 0, 0, 0, 0, 0, 0]).is_err());
    assert_eq!(
        UsbMuxHeader::decode(&[0x50, 0x44, 0, 0, 0, 0, 0, 0]),
        Err(ProtocolError::InvalidMagic(0x4450))
    );
    assert!(UsbMuxHeader::decode(&[0x44, 0x50, 4, 0, 0, 0, 0, 0]).is_err());
    for channel in [
        UsbChannel::Control,
        UsbChannel::Cursor,
        UsbChannel::Input,
        UsbChannel::Video,
    ] {
        let header = UsbMuxHeader {
            channel,
            payload_len: 2,
            ..usb
        };
        let bytes = [header.encode().unwrap().as_slice(), &[10, 20, 30]].concat();
        let (decoded, payload, remaining) = UsbMuxHeader::split_frame(&bytes).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(payload, [10, 20]);
        assert_eq!(remaining, [30]);
        assert_eq!(payload.as_ptr(), bytes[8..].as_ptr());
    }
}

#[test]
fn video_headers_have_exact_layout_and_borrow_payloads() {
    let header = VideoShardHeader {
        frame_id: 0x0403_0201,
        capture_ts_us: 0x0807_0605,
        vflags: VideoFlags::all(),
        fec_group: 11,
        data_cnt: 10,
        parity_cnt: 255,
        shard_idx: 256,
        payload_len: 1184,
    };
    let wire = [1, 2, 3, 4, 5, 6, 7, 8, 31, 11, 10, 255, 0, 1, 0xa0, 4];
    assert_eq!(header.encode().unwrap(), wire);
    assert_eq!(VideoShardHeader::decode(&wire).unwrap(), header);
    let mut datagram = [0x42; MAX_DATAGRAM_BYTES + 1];
    datagram[..16].copy_from_slice(&wire);
    let (decoded, payload) = VideoShardHeader::split_datagram(&datagram[..1200]).unwrap();
    assert_eq!(decoded, header);
    assert_eq!(payload, &[0x42; 1184]);
    assert_eq!(payload.as_ptr(), datagram[16..].as_ptr());
    assert!(VideoShardHeader::split_datagram(&datagram[..1199]).is_err());
    assert!(VideoShardHeader::split_datagram(&datagram).is_err());
    for len in 0..16 {
        assert!(VideoShardHeader::decode(&wire[..len]).is_err());
    }
    for (offset, value) in [(8, 0x80), (10, 0), (10, 33), (12, 9), (14, 0xa1)] {
        let mut invalid = wire;
        invalid[offset] = value;
        assert!(VideoShardHeader::decode(&invalid).is_err());
    }
    assert!(VideoShardHeader {
        payload_len: 1185,
        ..header
    }
    .encode()
    .is_err());
    assert!(VideoShardHeader {
        data_cnt: 0,
        ..header
    }
    .encode()
    .is_err());
    assert!(VideoShardHeader {
        shard_idx: 265,
        ..header
    }
    .encode()
    .is_err());

    let usb = UsbVideoHeader {
        frame_id: header.frame_id,
        capture_ts_us: header.capture_ts_us,
        vflags: VideoFlags::IS_KEYFRAME | VideoFlags::CODEC_HEVC,
        reserved: 10,
    };
    let usb_wire = [1, 2, 3, 4, 5, 6, 7, 8, 5, 10];
    assert_eq!(usb.encode().unwrap(), usb_wire);
    assert_eq!(UsbVideoHeader::decode(&usb_wire).unwrap(), usb);
    let mut usb_payload = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x65];
    usb_payload[..10].copy_from_slice(&usb_wire);
    let (decoded, annex_b) = UsbVideoHeader::split_payload(&usb_payload).unwrap();
    assert_eq!(decoded, usb);
    assert_eq!(annex_b, [0, 0, 1, 0x65]);
    assert_eq!(annex_b.as_ptr(), usb_payload[10..].as_ptr());
    for len in 0..10 {
        assert!(UsbVideoHeader::decode(&usb_wire[..len]).is_err());
    }
    usb_payload[8] = 0x80;
    assert!(UsbVideoHeader::decode(&usb_payload).is_err());
}

fn check_message(message: ControlMessage<'_>, tag: u8, expected: &[u8]) {
    let mut buffer = [0xff; 256];
    assert_eq!(message.message_type() as u8, tag);
    let len = message.encode_frame(0x80, &mut buffer).unwrap();
    assert_eq!(len, 8 + expected.len());
    assert_eq!(&buffer[..4], &[tag, 0x80, 0, 0]);
    assert_eq!(&buffer[4..8], &(expected.len() as u32).to_le_bytes());
    assert_eq!(&buffer[8..len], expected);
    let (header, decoded, remaining) = ControlMessage::decode_frame(&buffer[..len + 1]).unwrap();
    assert_eq!(header.payload_len as usize, expected.len());
    assert_eq!(decoded, message);
    assert_eq!(remaining, [0xff]);
    for end in 0..len {
        assert!(
            ControlMessage::decode_frame(&buffer[..end]).is_err(),
            "tag {tag:#04x}, length {end}"
        );
    }
    for end in 0..expected.len() {
        assert!(ControlMessage::decode_payload(message.message_type(), &expected[..end]).is_err());
    }
    let oversized = [expected, &[0]].concat();
    assert!(ControlMessage::decode_payload(message.message_type(), &oversized).is_err());
    assert!(message.encode_frame(0, &mut buffer[..len - 1]).is_err());
}

#[test]
fn postcard_messages_match_wire_and_round_trip() {
    check_message(
        ControlMessage::ClientHello(ClientHello {
            proto_ver: PROTOCOL_VERSION,
            device_id: [0xa5; 16],
            device_name: "Pad".into(),
            platform: Platform::Android,
            screen_w: 2880,
            screen_h: 1800,
            max_refresh_hz: 144,
            dpi: 300,
            decoders: vec![CodecCap::Hevc8Bit, CodecCap::Hevc10Bit, CodecCap::H264],
            link_hint: LinkType::Lan,
        }),
        0x01,
        &[
            &[1][..],
            &[0xa5; 16],
            &[
                3, b'P', b'a', b'd', 0, 0xc0, 0x16, 0x88, 0x0e, 0x90, 1, 0xac, 2, 3, 0, 1, 2, 2,
            ],
        ]
        .concat(),
    );
    check_message(
        ControlMessage::ServerHello(ServerHello {
            proto_ver: PROTOCOL_VERSION,
            host_id: [0x5a; 16],
            host_name: "PC".into(),
            auth_state: AuthState::PairRequired,
            encoders: vec![CodecCap::H264],
            vdd_available: true,
        }),
        0x02,
        &[&[1][..], &[0x5a; 16], &[2, b'P', b'C', 1, 1, 2, 1]].concat(),
    );
    check_message(
        ControlMessage::PairChallenge(PairChallenge {
            nonce: [0xab; 16],
            method: PairMethod::HostApprove,
        }),
        0x03,
        &[&[0xab; 16][..], &[1]].concat(),
    );
    check_message(
        ControlMessage::PairConfirm(PairConfirm {
            accepted: true,
            pin_hmac: [0xe7; 32],
        }),
        0x04,
        &[&[1][..], &[0xe7; 32]].concat(),
    );
    check_message(
        ControlMessage::DisplayConfigReq(DisplayConfigReq {
            width: 128,
            height: 64,
            refresh_hz: 60,
            orientation: 3,
            codec: CodecId::Hevc,
            quality_preset: QualityPreset::Balanced,
            target_bitrate_kbps: 16_384,
        }),
        0x10,
        &[0x80, 1, 64, 60, 3, 0, 2, 0x80, 0x80, 1],
    );
    check_message(
        ControlMessage::DisplayConfigAck(DisplayConfigAck {
            ok: false,
            applied_w: 0,
            applied_h: 0,
            applied_hz: 0,
            applied_codec: CodecId::H264,
            color_range: ColorRange::Limited,
            error_msg: Some("err".into()),
        }),
        0x11,
        &[0, 0, 0, 0, 1, 1, 1, 3, b'e', b'r', b'r'],
    );
    for (action, wire) in [
        (SessionAction::Pause, &[0][..]),
        (SessionAction::Resume, &[1]),
        (
            SessionAction::Disconnect(ReclaimPolicy::ReclaimNow),
            &[2, 0],
        ),
        (
            SessionAction::Disconnect(ReclaimPolicy::GracePeriod),
            &[2, 1],
        ),
        (SessionAction::SwitchToUsb, &[3]),
    ] {
        check_message(
            ControlMessage::SessionControl(SessionControl { action }),
            0x13,
            wire,
        );
    }
    check_message(
        ControlMessage::ClipboardSync(ClipboardSync {
            seq: 257,
            mime: ClipboardMime::TextUtf8,
            content: "中".into(),
        }),
        0x50,
        &[0x81, 2, 0, 3, 0xe4, 0xb8, 0xad],
    );
    assert!(ControlMessage::decode_payload(MessageType::SessionControl, &[4]).is_err());
    assert!(ControlMessage::decode_payload(MessageType::ClipboardSync, &[0, 0, 1, 0xff]).is_err());
    assert!(ControlMessage::decode_payload(
        MessageType::ClipboardSync,
        &[0, 0, 0xff, 0xff, 0xff, 0xff, 15]
    )
    .is_err());
}

#[test]
fn fixed_messages_match_wire_and_round_trip() {
    check_message(
        ControlMessage::ForceIdrReq(ForceIdrReq {
            last_good_frame_id: 0x0403_0201,
        }),
        0x12,
        &[1, 2, 3, 4],
    );
    check_message(
        ControlMessage::Ping(Ping {
            seq: 0x0403_0201,
            client_tx_us: 0x0c0b_0a09_0807_0605,
        }),
        0x20,
        &(1..=12).collect::<Vec<_>>(),
    );
    check_message(
        ControlMessage::Pong(Pong {
            seq: 0x0403_0201,
            client_tx_us: 0x0c0b_0a09_0807_0605,
            host_rx_us: 0x1413_1211_100f_0e0d,
            host_tx_us: 0x1c1b_1a19_1817_1615,
        }),
        0x21,
        &(1..=28).collect::<Vec<_>>(),
    );
    check_message(
        ControlMessage::TelemetryReport(TelemetryReport {
            rx_fps_x10: 0x0201,
            loss_permille: 0x0403,
            fec_recovered: 0x0605,
            decode_avg_us: 0x0a09_0807,
            render_avg_us: 0x0e0d_0c0b,
            jitter_us: 0x1211_100f,
            rtt_us: 0x1615_1413,
            queue_depth: 23,
            flags: 24,
            rx_kbps: 0x1c1b_1a19,
        }),
        0x22,
        &(1..=28).collect::<Vec<_>>(),
    );
    check_message(
        ControlMessage::CursorMove(CursorMove {
            seq: 0x0201,
            shape_id_low32: 0x0605_0403,
            x_norm: 0x0807,
            y_norm: 0x0a09,
            visible: 1,
            flags: 12,
        }),
        0x31,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 1, 12],
    );
    check_message(
        ControlMessage::MouseEvent(MouseEvent {
            seq: 0x0201,
            mode: MouseEvent::REL,
            buttons: 0x28,
            x: -2,
            y: i16::MIN,
            wheel_v: -120,
            wheel_h: 120,
            client_ts_us: 0x100f_0e0d,
        }),
        0x41,
        &[
            1, 2, 1, 0x28, 0xfe, 0xff, 0, 0x80, 0x88, 0xff, 120, 0, 13, 14, 15, 16,
        ],
    );
    check_message(
        ControlMessage::KeyEvent(KeyEvent {
            seq: 0x0201,
            scancode: 0x0403,
            flags: KeyEvent::DOWN | KeyEvent::EXTENDED,
            reserved: 6,
            modifiers: 0x0807,
        }),
        0x42,
        &[1, 2, 3, 4, 3, 6, 7, 8],
    );
    let pen = core::array::from_fn(|index| index as u8);
    check_message(
        ControlMessage::PenEvent(PenEvent { bytes: pen }),
        0x43,
        &pen,
    );

    let mut invalid_cursor = [0; CursorMove::WIRE_LEN];
    invalid_cursor[10] = 2;
    assert!(CursorMove::decode(&invalid_cursor).is_err());
    let mut invalid_mouse = [0; MouseEvent::WIRE_LEN];
    invalid_mouse[2] = 2;
    assert!(MouseEvent::decode(&invalid_mouse).is_err());
}

#[test]
fn touch_frame_uses_only_active_contact_slots_on_wire() {
    let point = TouchPoint {
        pointer_id: 9,
        action: TouchPoint::CANCELED,
        x_norm: 0x0c0b,
        y_norm: 0x0e0d,
        contact_w: 0x100f,
        contact_h: 0x1211,
    };
    let frame = TouchFrame::new(0x0201, 0x0605_0403, &[point]).unwrap();
    assert_eq!(frame.points(), &[point]);
    let header = [1, 2, 3, 4, 5, 6, 1, 0];
    let point_wire = [9, 3, 11, 12, 13, 14, 15, 16, 17, 18];
    let wire = [header.as_slice(), &point_wire].concat();
    check_message(ControlMessage::TouchFrame(frame), 0x40, &wire);

    let empty = TouchFrame::new(0, 0, &[]).unwrap();
    check_message(ControlMessage::TouchFrame(empty), 0x40, &[0; 8]);
    let points = core::array::from_fn::<_, MAX_TOUCH_CONTACTS, _>(|i| TouchPoint {
        pointer_id: i as u8,
        ..point
    });
    let all = TouchFrame::new(0, 0, &points).unwrap();
    let mut buffer = [0; TouchFrame::MAX_WIRE_LEN];
    assert_eq!(all.encode_into(&mut buffer).unwrap(), 108);
    assert_eq!(TouchFrame::decode(&buffer).unwrap(), all);
    assert!(TouchFrame::new(0, 0, &[point; 11]).is_err());
    buffer[6] = 11;
    assert!(TouchFrame::decode(&buffer).is_err());
    buffer[6] = 10;
    buffer[9] = 0xff;
    assert!(TouchFrame::decode(&buffer).is_err());
}

#[test]
fn cursor_shape_wire_borrows_its_length_checked_pixel_data() {
    let shape = CursorShapeUpdate {
        shape_id: 0x0807_0605_0403_0201,
        width: 0x0a09,
        height: 0x0c0b,
        hotspot_x: 0x0e0d,
        hotspot_y: 0x100f,
        pixel_fmt: CursorShapeUpdate::RGBA32_LZ4,
        pixel_bytes: &[22, 23, 24],
    };
    let wire = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0, 3, 0, 0, 0, 22, 23, 24,
    ];
    check_message(ControlMessage::CursorShapeUpdate(shape), 0x30, &wire);
    let decoded = CursorShapeUpdate::decode(&wire).unwrap();
    assert_eq!(decoded.pixel_bytes.as_ptr(), wire[21..].as_ptr());
    let mut invalid = wire;
    invalid[16] = 1;
    assert!(CursorShapeUpdate::decode(&invalid).is_err());
    invalid = wire;
    invalid[17..21].fill(0xff);
    assert!(CursorShapeUpdate::decode(&invalid).is_err());
}

#[test]
fn cursor_sequence_orders_wraparound_and_rejects_ambiguous_gaps() {
    assert!(CursorMove::is_newer_seq(10, 9));
    assert!(CursorMove::is_newer_seq(0, u16::MAX));
    assert!(CursorMove::is_newer_seq(1, u16::MAX - 1));
    assert!(CursorMove::is_newer_seq(0x7fff, 0));
    assert!(!CursorMove::is_newer_seq(9, 10));
    assert!(!CursorMove::is_newer_seq(u16::MAX, 0));
    assert!(!CursorMove::is_newer_seq(0, 0));
    assert!(!CursorMove::is_newer_seq(0x8000, 0));
    assert!(!CursorMove::is_newer_seq(0, 0x8000));
}
