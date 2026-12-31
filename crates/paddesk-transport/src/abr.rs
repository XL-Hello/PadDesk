use paddesk_protocol::TelemetryReport;

const MIN_KBPS: u32 = 6_000;
const RTT_RISE_US: u32 = 15_000;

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
    max_kbps: u32,
    last_rtt_us: Option<u32>,
    rtt_rise_us: u32,
    rtt_rises: u8,
    stable_reports: u8,
}

impl AbrController {
    /// Adapt down from the requested encoder bitrate and recover up to it.
    pub fn new(link: AbrLink, bitrate_kbps: u32) -> Self {
        Self {
            link,
            max_kbps: bitrate_kbps,
            settings: AbrSettings {
                bitrate_kbps,
                fec_parity_ratio: 0.0,
            },
            last_rtt_us: None,
            rtt_rise_us: 0,
            rtt_rises: 0,
            stable_reports: 0,
        }
    }

    pub fn settings(&self) -> AbrSettings {
        self.settings
    }

    /// Feed one telemetry report per 200 ms reporting interval.
    pub fn update(&mut self, report: &TelemetryReport) -> AbrSettings {
        let rtt_increase = self.track_rtt(report.rtt_us);
        if report.loss_permille > 20 || rtt_increase || report.queue_depth >= 2 {
            self.settings.bitrate_kbps = (u64::from(self.settings.bitrate_kbps) * 70 / 100) as u32;
            self.settings.bitrate_kbps =
                self.settings.bitrate_kbps.max(MIN_KBPS.min(self.max_kbps));
            self.settings.fec_parity_ratio = self.link.fec(0.20);
            self.stable_reports = 0;
        } else if report.loss_permille != 0 || report.fec_recovered != 0 {
            self.settings.fec_parity_ratio = self.link.fec(0.10);
            self.stable_reports = 0;
        } else if report.decode_avg_us < 8_000 {
            self.stable_reports += 1;
            if self.stable_reports == 5 {
                self.settings.bitrate_kbps = (u64::from(self.settings.bitrate_kbps) * 110 / 100)
                    .min(u64::from(self.max_kbps))
                    as u32;
                self.settings.fec_parity_ratio = self.link.fec(0.0);
                self.stable_reports = 0;
            }
        } else {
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
        let congested = self.rtt_rises >= 2 && self.rtt_rise_us > RTT_RISE_US;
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
