use paddesk_protocol::TelemetryReport;

const MIN_KBPS: u32 = 6_000;
const LAN_RTT_RISE_US: u32 = 15_000;
const USB_RTT_RISE_US: u32 = 30_000;
/// High-resolution (e.g. 2880x1800) hardware decoders with 2 frames in flight
/// routinely report 8–18 ms pipeline latency; only block bitrate recovery when
/// decode latency genuinely threatens frame pacing.
const RECOVERY_DECODE_LIMIT_US: u32 = 25_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbrLink {
    Lan,
    Usb,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbrSettings {
    pub bitrate_kbps: u32,
    pub fec_parity_ratio: f32,
}

pub struct AbrController {
    link: AbrLink,
    settings: AbrSettings,
    min_kbps: u32,
    max_kbps: u32,
    rtt_rise_threshold_us: u32,
    rtt_rises_required: u8,
    backoff_percent: u64,
    recover_percent: u64,
    recover_reports_required: u8,
    last_rtt_us: Option<u32>,
    rtt_rise_us: u32,
    rtt_rises: u8,
    stable_reports: u8,
    last_reason: &'static str,
}

/// Resolution-aware minimum bitrate floor so high-DPI displays (e.g. 2880x1800)
/// are not crushed into unreadable blockiness during transient congestion.
pub fn recommended_min_bitrate_kbps(width: u16, height: u16, fps: u16) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    if pixels >= 2560 * 1440 {
        if fps >= 90 {
            24_000
        } else {
            20_000
        }
    } else if pixels >= 2048 * 1200 {
        if fps >= 90 {
            16_000
        } else {
            14_000
        }
    } else {
        8_000
    }
}

impl AbrController {
    /// Adapt down from the requested encoder bitrate and recover up to it.
    pub fn new(link: AbrLink, bitrate_kbps: u32) -> Self {
        Self {
            link,
            min_kbps: MIN_KBPS.min(bitrate_kbps),
            max_kbps: bitrate_kbps,
            settings: AbrSettings {
                bitrate_kbps,
                fec_parity_ratio: 0.0,
            },
            rtt_rise_threshold_us: LAN_RTT_RISE_US,
            rtt_rises_required: 2,
            backoff_percent: 70,
            recover_percent: 110,
            recover_reports_required: 5,
            last_rtt_us: None,
            rtt_rise_us: 0,
            rtt_rises: 0,
            stable_reports: 0,
            last_reason: "init",
        }
    }

    /// Create a mode-aware ABR controller tuned for the negotiated resolution,
    /// refresh rate, and link characteristics.
    pub fn for_mode(link: AbrLink, bitrate_kbps: u32, width: u16, height: u16, fps: u16) -> Self {
        let floor = recommended_min_bitrate_kbps(width, height, fps).min(bitrate_kbps);
        let (
            rtt_rise_threshold_us,
            rtt_rises_required,
            backoff_percent,
            recover_percent,
            recover_reports_required,
        ) = match link {
            AbrLink::Lan => (25_000, 3, 75, 110, 5),
            // USB is a lossless ordered local tunnel; filter single-IDR bursts
            // and recover smoothly so high-DPI text stays crisp.
            AbrLink::Usb => (USB_RTT_RISE_US, 3, 85, 115, 3),
        };
        Self {
            link,
            min_kbps: floor,
            max_kbps: bitrate_kbps,
            settings: AbrSettings {
                bitrate_kbps,
                fec_parity_ratio: 0.0,
            },
            rtt_rise_threshold_us,
            rtt_rises_required,
            backoff_percent,
            recover_percent,
            recover_reports_required,
            last_rtt_us: None,
            rtt_rise_us: 0,
            rtt_rises: 0,
            stable_reports: 0,
            last_reason: "init",
        }
    }

    pub fn settings(&self) -> AbrSettings {
        self.settings
    }

    pub fn min_kbps(&self) -> u32 {
        self.min_kbps
    }

    pub fn max_kbps(&self) -> u32 {
        self.max_kbps
    }

    pub fn last_reason(&self) -> &'static str {
        self.last_reason
    }

    /// Feed one telemetry report per 200 ms reporting interval.
    pub fn update(&mut self, report: &TelemetryReport) -> AbrSettings {
        self.update_with_tx(report, u32::MAX)
    }

    /// Ignore RTT rises on idle links, where Wi-Fi power saving can raise ping latency.
    pub fn update_with_tx(
        &mut self,
        report: &TelemetryReport,
        tx_bitrate_kbps: u32,
    ) -> AbrSettings {
        self.update_with_activity(report, tx_bitrate_kbps, false)
    }

    pub fn update_with_activity(
        &mut self,
        report: &TelemetryReport,
        tx_bitrate_kbps: u32,
        tx_in_flight: bool,
    ) -> AbrSettings {
        let idle = !tx_in_flight
            && tx_bitrate_kbps < 500
            && report.rx_kbps < 500
            && report.loss_permille == 0
            && report.queue_depth == 0;
        let rtt_increase = if idle {
            self.last_rtt_us = Some(report.rtt_us);
            self.rtt_rise_us = 0;
            self.rtt_rises = 0;
            false
        } else {
            self.track_rtt(report.rtt_us)
        };
        if report.loss_permille > 20 || rtt_increase || report.queue_depth >= 2 {
            self.last_reason = if report.loss_permille > 20 {
                "loss>2%"
            } else if report.queue_depth >= 2 {
                "queue>=2"
            } else {
                "rtt_rise"
            };
            self.settings.bitrate_kbps =
                (u64::from(self.settings.bitrate_kbps) * self.backoff_percent / 100) as u32;
            self.settings.bitrate_kbps = self.settings.bitrate_kbps.max(self.min_kbps);
            self.settings.fec_parity_ratio = self.link.fec(0.20);
            self.stable_reports = 0;
        } else if report.loss_permille != 0 || report.fec_recovered != 0 {
            self.last_reason = "minor_loss_fec";
            self.settings.fec_parity_ratio = self.link.fec(0.10);
            self.stable_reports = 0;
        } else if report.decode_avg_us < RECOVERY_DECODE_LIMIT_US {
            self.stable_reports += 1;
            if self.stable_reports >= self.recover_reports_required {
                self.last_reason = "recover";
                self.settings.bitrate_kbps =
                    (u64::from(self.settings.bitrate_kbps) * self.recover_percent / 100)
                        .min(u64::from(self.max_kbps)) as u32;
                self.settings.fec_parity_ratio = self.link.fec(0.0);
                self.stable_reports = 0;
            }
        } else {
            self.last_reason = "decode_high_hold";
            self.stable_reports = 0;
        }
        self.settings
    }

    fn track_rtt(&mut self, rtt_us: u32) -> bool {
        if let Some(last) = self.last_rtt_us.filter(|last| rtt_us > *last) {
            self.rtt_rise_us = self.rtt_rise_us.saturating_add(rtt_us - last);
            self.rtt_rises = self.rtt_rises.saturating_add(1);
        } else {
            self.rtt_rise_us = 0;
            self.rtt_rises = 0;
        }
        self.last_rtt_us = Some(rtt_us);
        let congested = self.rtt_rises >= self.rtt_rises_required
            && self.rtt_rise_us > self.rtt_rise_threshold_us;
        if congested {
            self.rtt_rise_us = 0;
            self.rtt_rises = 0;
        }
        congested
    }
}

impl AbrLink {
    fn fec(self, ratio: f32) -> f32 {
        match self {
            Self::Lan => ratio,
            Self::Usb => 0.0,
        }
    }
}
