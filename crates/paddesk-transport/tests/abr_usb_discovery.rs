use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use paddesk_protocol::{TelemetryReport, UsbChannel, UsbVideoHeader, VideoFlags};
use paddesk_transport::abr::{AbrController, AbrLink};
use paddesk_transport::discovery::{
    Advertisement, BroadcastAdvertiser, BroadcastBrowser, MdnsAdvertiser, MdnsBrowser, MdnsEvent,
};
use paddesk_transport::identity::Identity;
use paddesk_transport::usb::{UsbMuxCodec, UsbMuxFrame, UsbScheduler};

fn telemetry() -> TelemetryReport {
    TelemetryReport {
        rx_fps_x10: 600,
        loss_permille: 0,
        fec_recovered: 0,
        decode_avg_us: 7000,
        render_avg_us: 3400,
        jitter_us: 500,
        rtt_us: 5000,
        queue_depth: 0,
        flags: 0,
        rx_kbps: 20_000,
    }
}

#[test]
fn abr_congestion_decreases_and_usb_never_enables_fec() {
    let mut lan = AbrController::new(AbrLink::Lan, 20_000);
    let mut report = telemetry();
    report.loss_permille = 21;
    assert_eq!(lan.update(&report).bitrate_kbps, 14_000);
    assert_eq!(lan.settings().fec_parity_ratio, 0.20);
    report.loss_permille = 0;
    report.rtt_us = 13_000;
    assert_eq!(lan.update(&report).bitrate_kbps, 14_000);
    report.rtt_us = 21_000;
    assert_eq!(lan.update(&report).bitrate_kbps, 9_800);
    report.queue_depth = 2;
    assert_eq!(lan.update(&report).bitrate_kbps, 6_860);
    assert_eq!(lan.update(&report).bitrate_kbps, 6_000);
    let mut usb = AbrController::new(AbrLink::Usb, 120_000);
    assert_eq!(usb.settings().bitrate_kbps, 120_000);
    assert_eq!(usb.update(&report).bitrate_kbps, 84_000);
    assert_eq!(usb.settings().fec_parity_ratio, 0.0);
}

#[test]
fn abr_holds_on_jitter_then_increases_after_five_good_reports() {
    let mut abr = AbrController::new(AbrLink::Lan, 40_000);
    let mut report = telemetry();
    report.loss_permille = 20;
    assert_eq!(abr.update(&report).bitrate_kbps, 40_000);
    assert_eq!(abr.settings().fec_parity_ratio, 0.10);
    report.loss_permille = 0;
    report.fec_recovered = 2;
    assert_eq!(abr.update(&report).bitrate_kbps, 40_000);
    report.loss_permille = 21;
    assert_eq!(abr.update(&report).bitrate_kbps, 28_000);
    for _ in 0..4 {
        assert_eq!(abr.update(&telemetry()).bitrate_kbps, 28_000);
    }
    assert_eq!(abr.update(&telemetry()).bitrate_kbps, 30_800);
    assert_eq!(abr.settings().fec_parity_ratio, 0.0);
    for _ in 0..15 {
        abr.update(&telemetry());
    }
    assert_eq!(abr.settings().bitrate_kbps, 40_000);
    let lan = AbrController::new(AbrLink::Lan, 120_000);
    assert_eq!(lan.settings().bitrate_kbps, 120_000);
}

fn video(frame_id: u32, vflags: VideoFlags) -> UsbMuxFrame {
    let annex_b = [0, 0, 1, 13, 0, 0];
    let header = UsbVideoHeader {
        frame_id,
        capture_ts_us: 30,
        vflags,
        reserved: 0,
    };
    let wire = UsbMuxCodec::video_headers(0, header, annex_b.len()).unwrap();
    let mut buffer = BytesMut::from(&wire[..5]);
    assert!(UsbMuxCodec::decode(&mut buffer).unwrap().is_none());
    buffer.extend_from_slice(&wire[5..]);
    assert!(UsbMuxCodec::decode(&mut buffer).unwrap().is_none());
    buffer.extend_from_slice(&annex_b);
    let frame = UsbMuxCodec::decode(&mut buffer).unwrap().unwrap();
    assert!(buffer.is_empty());
    assert_eq!(
        frame.video().unwrap().unwrap(),
        (header, Bytes::copy_from_slice(&annex_b))
    );
    assert_eq!(UsbMuxCodec::encode_header(&frame).unwrap(), wire[..8]);
    frame
}

#[test]
fn usb_mux_tail_and_scheduler_preserve_idr_and_realtime_priority() {
    let mut schedule = UsbScheduler::new(1);
    for (id, flags) in [
        (0, VideoFlags::IS_KEYFRAME),
        (1, VideoFlags::empty()),
        (2, VideoFlags::empty()),
    ] {
        schedule.push(video(id, flags)).unwrap();
    }
    for channel in [UsbChannel::Control, UsbChannel::Cursor, UsbChannel::Input] {
        let frame = UsbMuxFrame::new(channel, 0, Bytes::from_static(b"control")).unwrap();
        schedule.push(frame.clone()).unwrap();
        assert_eq!(schedule.push(frame.clone()), Err(frame));
    }
    for channel in [UsbChannel::Input, UsbChannel::Cursor, UsbChannel::Control] {
        assert_eq!(schedule.pop().unwrap().header.channel, channel);
    }
    for id in [0, 2] {
        assert_eq!(
            schedule.pop().unwrap().video().unwrap().unwrap().0.frame_id,
            id
        );
    }
    assert!(schedule.pop().is_none());
}

#[tokio::test]
async fn udp_fallback_advertises_protocol_id_and_connect_port() {
    let listener = BroadcastBrowser::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mut advertisement = Advertisement::new([7; 8], "本机");
    advertisement.port = 49999;
    let sender = BroadcastAdvertiser::bind(Ipv4Addr::LOCALHOST, &advertisement)
        .await
        .unwrap();
    let SocketAddr::V4(dest) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    sender.send_to(dest).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), listener.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.advertisement, advertisement);
    let address = result.quic_addresses().next().unwrap();
    assert_eq!(
        address.addr,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 49999).into()
    );
    assert_eq!(address.expected_id, Some([7; 8]));
}

#[tokio::test]
#[ignore = "requires a host network interface that permits mDNS multicast"]
async fn mdns_loopback_resolves_registered_txt_records() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::load_or_create(dir.path().join("mdns_test_identity.json")).unwrap();
    let advertisement = Advertisement::new(identity.discovery_id(), "本机 mDNS");
    let browser = MdnsBrowser::start().unwrap();
    let _advertiser = MdnsAdvertiser::start(&advertisement).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let MdnsEvent::Resolved { host, .. } = browser.next().await.unwrap() {
                if host.advertisement.id == advertisement.id {
                    assert_eq!(host.advertisement, advertisement);
                    assert!(!host.addresses.is_empty());
                    break;
                }
            }
        }
    })
    .await
    .expect("the local mDNS service did not resolve");
}
