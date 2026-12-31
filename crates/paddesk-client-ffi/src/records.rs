use paddesk_client_core::{CursorSnapshot, HudStats, VideoFrame};
use paddesk_protocol::{
    CodecId, ColorRange, DisplayConfigAck, DisplayConfigReq, LinkType, QualityPreset, TouchPoint,
    VideoFlags,
};

#[derive(uniffi::Record)]
pub struct FfiDiscoveredHost {
    pub host_id_hex: String,
    pub host_name: String,
    pub address: String,
    pub codecs: Vec<String>,
}

#[derive(uniffi::Record)]
pub struct FfiClientCapabilities {
    pub device_name: String,
    pub max_width: u16,
    pub max_height: u16,
    pub max_refresh_hz: u16,
    pub supported_codecs: Vec<String>,
}

#[derive(uniffi::Record)]
pub struct FfiTrustedHost {
    /// Full certificate-derived device ID used when revoking the pin.
    pub host_id_hex: String,
}

#[derive(uniffi::Record)]
pub struct FfiSessionInfo {
    pub host_id_hex: String,
    pub host_name: String,
    pub address: String,
    pub is_usb: bool,
}

#[derive(uniffi::Record)]
pub struct FfiDisplayReq {
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub prefer_hevc: bool,
    pub target_bitrate_kbps: u32,
    pub device_name: String,
}

impl FfiDisplayReq {
    pub(crate) fn mode(&self) -> DisplayConfigReq {
        DisplayConfigReq {
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            orientation: 0,
            codec: if self.prefer_hevc {
                CodecId::Hevc
            } else {
                CodecId::H264
            },
            quality_preset: QualityPreset::SharpOffice,
            target_bitrate_kbps: self.target_bitrate_kbps,
        }
    }
}

#[derive(uniffi::Record)]
pub struct FfiDisplayAck {
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub is_hevc: bool,
    pub full_range_color: bool,
    pub generation: u64,
}

impl From<&DisplayConfigAck> for FfiDisplayAck {
    fn from(ack: &DisplayConfigAck) -> Self {
        Self {
            width: ack.applied_w,
            height: ack.applied_h,
            refresh_hz: ack.applied_hz,
            is_hevc: ack.applied_codec == CodecId::Hevc,
            full_range_color: ack.color_range == ColorRange::Full,
            generation: 0,
        }
    }
}

#[derive(uniffi::Record)]
pub struct FfiVideoFrame {
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub recv_ts_us: u64,
    pub display_generation: u64,
    pub is_hevc: bool,
    pub is_keyframe: bool,
    pub is_static_sharp: bool,
    pub annex_b: Vec<u8>,
}

impl FfiVideoFrame {
    pub(crate) fn from_core(video: VideoFrame) -> Self {
        let frame = video.frame;
        Self {
            frame_id: frame.frame_id,
            capture_ts_us: frame.capture_ts_us,
            recv_ts_us: video.recv_ts_us,
            display_generation: video.display.generation,
            is_hevc: video.display.config.applied_codec == CodecId::Hevc,
            is_keyframe: frame.vflags.contains(VideoFlags::IS_KEYFRAME),
            is_static_sharp: frame.vflags.contains(VideoFlags::IS_STATIC_SHARP),
            annex_b: frame.annex_b.to_vec(),
        }
    }
}

#[derive(uniffi::Record)]
pub struct FfiCursorSnapshot {
    pub visible: bool,
    pub x_norm: u16,
    pub y_norm: u16,
    pub shape_id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_pixels: Option<Vec<u8>>,
}

impl FfiCursorSnapshot {
    pub(crate) fn from_core(snapshot: CursorSnapshot, last_shape_id: u64) -> Self {
        let movement = snapshot.movement;
        let shape = snapshot.shape.as_deref();
        Self {
            visible: movement.is_some_and(|m| m.visible != 0),
            x_norm: movement.map_or(0, |m| m.x_norm),
            y_norm: movement.map_or(0, |m| m.y_norm),
            shape_id: shape.map_or(0, |s| s.id),
            width: shape.map_or(0, |s| s.width),
            height: shape.map_or(0, |s| s.height),
            hotspot_x: shape.map_or(0, |s| s.hotspot.0),
            hotspot_y: shape.map_or(0, |s| s.hotspot.1),
            rgba_pixels: shape
                .filter(|s| s.id != last_shape_id)
                .map(|s| s.rgba.clone()),
        }
    }
}

#[derive(uniffi::Record)]
pub struct FfiHudStats {
    pub rx_fps_x10: u16,
    pub rtt_us: u32,
    pub loss_permille: u16,
    pub fec_recovered: u16,
    pub bitrate_kbps: u32,
    pub decode_avg_us: u32,
    pub present_avg_us: u32,
    pub link_label: String,
    pub codec_label: String,
}

impl From<HudStats> for FfiHudStats {
    fn from(stats: HudStats) -> Self {
        Self {
            rx_fps_x10: (stats.rx_fps * 10.0).round() as u16,
            rtt_us: (stats.rtt_ms * 1000.0).round() as u32,
            loss_permille: (stats.loss_percent * 10.0).round() as u16,
            fec_recovered: u16::try_from(stats.fec_recovered).unwrap_or(u16::MAX),
            bitrate_kbps: stats.bitrate_kbps,
            decode_avg_us: (stats.decode_ms * 1000.0).round() as u32,
            present_avg_us: (stats.present_ms * 1000.0).round() as u32,
            link_label: match stats.link {
                LinkType::Usb3 => "USB 3",
                LinkType::Usb2 => "USB 2",
                LinkType::Lan => "LAN",
            }
            .into(),
            codec_label: match stats.codec {
                CodecId::Hevc => "HEVC",
                CodecId::H264 => "H.264",
            }
            .into(),
        }
    }
}

#[derive(uniffi::Record)]
pub struct FfiTouchPoint {
    pub pointer_id: u8,
    pub action: u8,
    pub x_norm: u16,
    pub y_norm: u16,
    pub contact_w: u16,
    pub contact_h: u16,
}

impl From<FfiTouchPoint> for TouchPoint {
    fn from(point: FfiTouchPoint) -> Self {
        Self {
            pointer_id: point.pointer_id,
            action: point.action,
            x_norm: point.x_norm,
            y_norm: point.y_norm,
            contact_w: point.contact_w,
            contact_h: point.contact_h,
        }
    }
}
