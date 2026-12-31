use std::time::Duration;

use paddesk_protocol::{CodecId, LinkType, Pong, TelemetryReport};
use paddesk_transport::fec::ReassembledFrame;

#[derive(Clone, Copy, Debug)]
pub struct HudStats {
    pub rx_fps: f64,
    pub rtt_ms: f64,
    pub loss_percent: f64,
    pub fec_recovered: u64,
    pub dropped_datagrams: u64,
    pub bitrate_kbps: u32,
    pub decode_ms: f64,
    pub present_ms: f64,
    pub codec: CodecId,
    pub link: LinkType,
    pub clock_offset_us: Option<i64>,
}

impl HudStats {
    pub(super) fn new(codec: CodecId, link: LinkType) -> Self {
        Self {
            rx_fps: 0.,
            rtt_ms: 0.,
            loss_percent: 0.,
            fec_recovered: 0,
            dropped_datagrams: 0,
            bitrate_kbps: 0,
            decode_ms: 0.,
            present_ms: 0.,
            codec,
            link,
            clock_offset_us: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Stats {
    rx: u32,
    bytes: u64,
    lost: u32,
    dropped_datagrams: u64,
    total_fec: u64,
    fec: u16,
    last_frame: Option<u32>,
    decode: Average,
    present: Average,
    clock_offset: Option<i64>,
    best_rtt: u32,
    rtt: u32,
    jitter: u32,
}

#[derive(Default)]
struct Average {
    sum: u64,
    count: u64,
}

impl Average {
    fn add(&mut self, value: Duration) {
        self.sum += value.as_micros() as u64;
        self.count += 1;
    }
    fn take(&mut self) -> u32 {
        let previous = std::mem::take(self);
        (previous.sum / previous.count.max(1)) as u32
    }
}

impl Stats {
    pub fn receive(&mut self, frame: &ReassembledFrame, receive_us: u64) -> Option<u64> {
        self.rx += 1;
        self.bytes += frame.annex_b.len() as u64;
        self.fec = self.fec.saturating_add(frame.fec_recovered);
        self.total_fec += u64::from(frame.fec_recovered);
        if let Some(previous) = self.last_frame.replace(frame.frame_id) {
            let gap = frame.frame_id.wrapping_sub(previous);
            if gap < 0x8000_0000 {
                self.lost = self.lost.saturating_add(gap.saturating_sub(1));
            }
        }
        let host_now = (i128::from(receive_us) + i128::from(self.clock_offset?)) as u32;
        let delay = host_now.wrapping_sub(frame.capture_ts_us) as i32;
        Some(delay.max(0) as u64)
    }

    pub fn drop_datagram(&mut self) {
        self.dropped_datagrams = self.dropped_datagrams.saturating_add(1);
    }

    pub fn pong(&mut self, pong: Pong, now: u64) {
        let (Some(roundtrip), Some(host_time)) = (
            now.checked_sub(pong.client_tx_us),
            pong.host_tx_us.checked_sub(pong.host_rx_us),
        ) else {
            return;
        };
        let Some(rtt) = roundtrip
            .checked_sub(host_time)
            .and_then(|rtt| u32::try_from(rtt).ok())
        else {
            return;
        };
        let Ok(offset) = i64::try_from(
            (i128::from(pong.host_rx_us) - i128::from(pong.client_tx_us)
                + i128::from(pong.host_tx_us)
                - i128::from(now))
                / 2,
        ) else {
            return;
        };
        if self.clock_offset.is_some() {
            self.jitter =
                ((15 * u64::from(self.jitter) + u64::from(rtt.abs_diff(self.rtt))) / 16) as u32;
        }
        self.rtt = rtt;
        if self.clock_offset.is_none() || rtt <= self.best_rtt {
            self.best_rtt = rtt;
            self.clock_offset = Some(offset);
        }
    }

    pub fn render(&mut self, decode: Duration, present: Option<Duration>) {
        self.decode.add(decode);
        if let Some(present) = present {
            self.present.add(present);
        }
    }

    pub fn interval(
        &mut self,
        mut hud: HudStats,
        elapsed: Duration,
        queue: usize,
    ) -> (HudStats, TelemetryReport) {
        let secs = elapsed.as_secs_f64().max(0.001);
        hud.rx_fps = f64::from(self.rx) / secs;
        hud.loss_percent =
            100. * f64::from(self.lost) / (u64::from(self.rx) + u64::from(self.lost)).max(1) as f64;
        hud.bitrate_kbps = ((self.bytes as f64 * 0.008) / secs) as u32;
        hud.fec_recovered = self.total_fec;
        hud.dropped_datagrams = self.dropped_datagrams;
        hud.rtt_ms = f64::from(self.rtt) / 1000.;
        hud.clock_offset_us = self.clock_offset;
        let decode = self.decode.take();
        let present = self.present.take();
        hud.decode_ms = f64::from(decode) / 1000.;
        hud.present_ms = f64::from(present) / 1000.;
        let report = TelemetryReport {
            rx_fps_x10: (hud.rx_fps * 10.) as u16,
            loss_permille: (hud.loss_percent * 10.) as u16,
            fec_recovered: std::mem::take(&mut self.fec),
            decode_avg_us: decode,
            render_avg_us: present,
            jitter_us: self.jitter,
            rtt_us: self.rtt,
            queue_depth: queue as u8,
            flags: 0,
            rx_kbps: hud.bitrate_kbps,
        };
        self.rx = 0;
        self.bytes = 0;
        self.lost = 0;
        (hud, report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_reversed_and_out_of_range_clock_samples() {
        let mut stats = Stats::default();
        for (rx, tx) in [(100, 99), (1, 100), (u64::MAX, u64::MAX)] {
            stats.pong(
                Pong {
                    seq: 0,
                    client_tx_us: 0,
                    host_rx_us: rx,
                    host_tx_us: tx,
                },
                20,
            );
            assert_eq!(stats.clock_offset, None);
        }
    }

    #[test]
    fn aggregates_video_clock_and_render_samples() {
        let mut stats = Stats::default();
        stats.pong(
            Pong {
                seq: 0,
                client_tx_us: 10_000,
                host_rx_us: 12_000,
                host_tx_us: 12_100,
            },
            11_100,
        );
        for id in [100, 102] {
            let frame = ReassembledFrame {
                frame_id: id,
                capture_ts_us: 12300,
                vflags: paddesk_protocol::VideoFlags::empty(),
                annex_b: vec![0; 1250].into(),
                fec_recovered: 1,
            };
            assert_eq!(stats.receive(&frame, 11_000), Some(200));
        }
        stats.render(Duration::from_millis(4), Some(Duration::from_millis(1)));
        let (hud, report) = stats.interval(
            HudStats::new(CodecId::Hevc, LinkType::Lan),
            Duration::from_millis(200),
            1,
        );
        assert_eq!(hud.rx_fps, 10.);
        assert_eq!(hud.rtt_ms, 1.);
        assert_eq!(report.rx_kbps, 100);
        assert_eq!(report.loss_permille, 333);
        assert_eq!(report.fec_recovered, 2);
        assert_eq!(report.decode_avg_us, 4000);
        assert_eq!(report.render_avg_us, 1000);
    }
}
