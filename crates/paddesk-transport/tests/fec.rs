use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use paddesk_protocol::{VideoFlags, VideoShardHeader, MAX_DATAGRAM_BYTES};
use paddesk_transport::fec::{VideoEvent, VideoPacketizer, VideoReassembler};

fn annex_b(len: usize) -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..len).map(|i| (i ^ (i >> 8)) as u8).collect();
    bytes[..4].copy_from_slice(&[0, 0, 0, 1]);
    bytes[len - 5..].fill(0);
    bytes
}

fn shuffle<T>(items: &mut [T], seed: &mut u64) {
    for i in (1..items.len()).rev() {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        items.swap(i, (*seed as usize) % (i + 1));
    }
}

#[test]
fn video_datagram_v1_golden_bytes() {
    let packets = VideoPacketizer::default()
        .packetize(
            0x0403_0201,
            0x0807_0605,
            VideoFlags::IS_KEYFRAME,
            &[0, 0, 0, 1, 0x65],
            0.0,
        )
        .unwrap();
    let golden = [
        0x01, // VideoShard discriminator
        1, 2, 3, 4, 5, 6, 7, 8, // frame ID, capture timestamp
        0x11, 0, 1, 0, 0, 0, 10, 0, // final keyframe group, single 10-byte data shard
        5, 0, 0, 0, // RS16 group prefix
        0, 0, 0, 1, 0x65, 0, // Annex-B and even-byte zero padding
    ];
    assert_eq!(packets, [Bytes::copy_from_slice(&golden)]);
    let reassembled = VideoReassembler::default()
        .push(Bytes::copy_from_slice(&golden), Instant::now())
        .unwrap();
    assert!(
        matches!(reassembled, Some(VideoEvent::Frame(frame)) if frame.annex_b[..] == [0, 0, 0, 1, 0x65])
    );
}

#[test]
fn randomized_loss_recovers_single_and_multiple_groups_bit_exactly() {
    let mut packetizer = VideoPacketizer::default();
    let mut seed = 0x8881a372u64;
    for size in [19_531, 120 * 1024 + 3] {
        let frame = annex_b(size);
        for drop_percent in [0, 5, 10] {
            for id in 0..20 {
                let packets = packetizer
                    .packetize(id, 123, VideoFlags::IS_KEYFRAME, &frame, 0.2)
                    .unwrap();
                let mut groups: BTreeMap<u8, Vec<Bytes>> = BTreeMap::new();
                for datagram in packets {
                    assert!(datagram.len() <= MAX_DATAGRAM_BYTES);
                    let header = VideoShardHeader::decode(&datagram[1..]).unwrap();
                    groups.entry(header.fec_group).or_default().push(datagram);
                }
                assert_eq!(groups.len() > 1, size > 40_000);
                let mut received = Vec::new();
                let mut dropped_data = 0;
                for mut group in groups.into_values() {
                    shuffle(&mut group, &mut seed);
                    let drop = (group.len() * drop_percent + 50) / 100;
                    for shard in group.drain(..drop) {
                        let header = VideoShardHeader::decode(&shard[1..]).unwrap();
                        dropped_data +=
                            usize::from(!header.vflags.contains(VideoFlags::IS_FEC_PARITY));
                    }
                    received.extend(group);
                }
                shuffle(&mut received, &mut seed);

                let mut reassembler = VideoReassembler::default();
                let now = Instant::now();
                let mut completed = None;
                for datagram in received {
                    if let Some(event) = reassembler.push(datagram, now).unwrap() {
                        assert!(completed.replace(event).is_none());
                    }
                }
                let Some(VideoEvent::Frame(restored)) = completed else {
                    panic!("frame {id} failed at {drop_percent}% loss")
                };
                assert_eq!(restored.frame_id, id);
                assert_eq!(restored.capture_ts_us, 123);
                assert_eq!(restored.vflags, VideoFlags::IS_KEYFRAME);
                assert_eq!(restored.annex_b.as_ref(), frame);
                assert!(usize::from(restored.fec_recovered) >= dropped_data);
            }
        }
    }
}

#[test]
fn expires_unrecoverable_loss_and_throttles_pli_until_idr() {
    let data = annex_b(4000);
    let mut packetizer = VideoPacketizer::default();
    let mut reassembler = VideoReassembler::new(Duration::from_millis(35));
    let base = Instant::now();
    for packet in packetizer
        .packetize(u32::MAX, 0, VideoFlags::IS_KEYFRAME, &data, 0.0)
        .unwrap()
    {
        let _ = reassembler.push(packet, base).unwrap();
    }
    let packets = packetizer
        .packetize(0, 1, VideoFlags::empty(), &data, 0.25)
        .unwrap();
    let event = reassembler.push(packets[0].clone(), base).unwrap();
    assert!(event.is_none());
    assert_eq!(
        reassembler.next_deadline(),
        Some(base + Duration::from_millis(35))
    );
    let expired = base + Duration::from_millis(35);
    let pli = Some(VideoEvent::PliRequired {
        last_good_frame_id: Some(u32::MAX),
    });
    assert_eq!(reassembler.poll(expired), pli);
    assert!(reassembler.awaiting_idr());

    for packet in packetizer
        .packetize(1, 2, VideoFlags::empty(), &data, 0.0)
        .unwrap()
    {
        assert!(reassembler
            .push(packet, expired + Duration::from_millis(99))
            .unwrap()
            .is_none());
    }
    assert_eq!(reassembler.poll(expired + Duration::from_millis(100)), pli);
    let mut recovered = None;
    for packet in packetizer
        .packetize(2, 3, VideoFlags::IS_KEYFRAME, &data, 0.0)
        .unwrap()
    {
        recovered = reassembler
            .push(packet, expired + Duration::from_millis(101))
            .unwrap();
    }
    let Some(VideoEvent::Frame(frame)) = recovered else {
        panic!("IDR did not recover the decoder")
    };
    assert_eq!(frame.frame_id, 2);
    assert_eq!(frame.annex_b.as_ref(), data);
    assert!(!reassembler.awaiting_idr());
    assert!(reassembler.poll(expired + Duration::from_secs(1)).is_none());
}

#[test]
fn third_active_frame_evicts_oldest_and_late_data_stays_dropped() {
    let mut packetizer = VideoPacketizer::default();
    let mut reassembler = VideoReassembler::default();
    let data = annex_b(4000);
    let now = Instant::now();
    let mut packets = (0..3).map(|id| {
        packetizer
            .packetize(id, id, VideoFlags::empty(), &data, 0.0)
            .unwrap()
    });
    let first = packets.next().unwrap();
    assert!(reassembler.push(first[0].clone(), now).unwrap().is_none());
    assert!(reassembler
        .push(packets.next().unwrap()[0].clone(), now)
        .unwrap()
        .is_none());
    assert_eq!(
        reassembler
            .push(packets.next().unwrap()[0].clone(), now)
            .unwrap(),
        Some(VideoEvent::PliRequired {
            last_good_frame_id: None
        }),
    );
    for shard in first {
        assert!(reassembler.push(shard, now).unwrap().is_none());
    }
}

#[test]
fn complete_newer_frame_waits_for_the_interleaved_predecessor() {
    let data = annex_b(4200);
    let mut packetizer = VideoPacketizer::default();
    let first = packetizer
        .packetize(10, 10, VideoFlags::IS_KEYFRAME, &data, 0.0)
        .unwrap();
    let next = packetizer
        .packetize(11, 11, VideoFlags::empty(), &data, 0.0)
        .unwrap();
    let now = Instant::now();
    let mut reassembler = VideoReassembler::default();
    assert!(reassembler.push(first[0].clone(), now).unwrap().is_none());
    for shard in next {
        assert!(reassembler.push(shard, now).unwrap().is_none());
    }
    let mut completed = None;
    for shard in first.into_iter().skip(1) {
        completed = reassembler.push(shard, now).unwrap();
    }
    assert!(matches!(completed, Some(VideoEvent::Frame(frame)) if frame.frame_id == 10));
    assert!(
        matches!(reassembler.poll(now), Some(VideoEvent::Frame(frame)) if frame.frame_id == 11 && frame.annex_b.as_ref() == data)
    );
}

#[test]
fn measures_simd_decode_latency_after_initialization() {
    let data = annex_b(35_100);
    let mut packetizer = VideoPacketizer::default();
    let packets = packetizer
        .packetize(0, 0, VideoFlags::IS_KEYFRAME, &data, 0.2)
        .unwrap();
    let header = VideoShardHeader::decode(&packets[0][1..]).unwrap();
    let data_shards = usize::from(header.data_cnt);
    let now = Instant::now();
    let mut reassembler = VideoReassembler::default();
    let mut samples = Vec::new();
    for id in 0u32..101 {
        let selected: Vec<_> = packets
            .iter()
            .skip(1)
            .take(data_shards)
            .map(|shard| {
                let mut shard = shard.to_vec();
                shard[1..5].copy_from_slice(&id.to_le_bytes());
                Bytes::from(shard)
            })
            .collect();
        for shard in &selected[..data_shards - 1] {
            assert!(reassembler.push(shard.clone(), now).unwrap().is_none());
        }
        let start = Instant::now();
        let event = reassembler
            .push(selected[data_shards - 1].clone(), now)
            .unwrap();
        if id != 0 {
            samples.push(start.elapsed());
        }
        let Some(VideoEvent::Frame(frame)) = event else {
            panic!("expected one-shard recovery")
        };
        assert_eq!(frame.fec_recovered, 1);
        assert_eq!(frame.annex_b.as_ref(), data);
    }
    samples.sort_unstable();
    eprintln!(
        "Warm single-group RS recovery p50 {:?}, p95 {:?}",
        samples[49], samples[94]
    );
    if !cfg!(debug_assertions) {
        assert!(
            samples[94] < Duration::from_micros(500),
            "release FEC recovery p95 was {:?}",
            samples[94]
        );
    }
}
