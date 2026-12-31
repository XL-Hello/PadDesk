use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use paddesk_protocol::{VideoFlags, VideoShardHeader, MAX_DATAGRAM_BYTES, VIDEO_SHARD_HEADER_LEN};
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

pub const VIDEO_TAG: u8 = 0x01;
/// RS16 shards have even lengths. A tagged datagram uses one byte before the header.
pub const MAX_SHARD_BYTES: usize = (MAX_DATAGRAM_BYTES - 1 - VIDEO_SHARD_HEADER_LEN) & !1;
const LENGTH_BYTES: usize = 4;
const DATA_PER_GROUP: usize = 32;
const MAX_GROUPS: usize = 256;
const SHARD_FLAGS: VideoFlags = VideoFlags::IS_FEC_PARITY.union(VideoFlags::END_OF_FRAME);
const PLI_INTERVAL: Duration = Duration::from_millis(100);
pub const DEFAULT_FRAME_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug, thiserror::Error)]
pub enum FecError {
    #[error("invalid video shard or inconsistent FEC group")]
    InvalidShard,
    #[error("the video frame must fit in 1 to 256 FEC groups")]
    FrameSize,
    #[error("invalid datagram limit or parity ratio (expected a fraction from 0 to 1)")]
    Config,
    #[error(transparent)]
    Protocol(#[from] paddesk_protocol::ProtocolError),
    #[error(transparent)]
    Codec(#[from] reed_solomon_simd::Error),
}

/// Each RS group starts with a little-endian u32 Annex-B byte count *inside* the
/// data protected by RS. All shards in that group have equal, even lengths.
/// Group-local zero padding is removed using the recovered length field.
#[derive(Default)]
pub struct VideoPacketizer {
    encoder: Option<ReedSolomonEncoder>,
}

impl VideoPacketizer {
    pub fn packetize(
        &mut self,
        frame_id: u32,
        capture_ts_us: u32,
        vflags: VideoFlags,
        annex_b_bytes: &[u8],
        fec_parity_ratio: f32,
    ) -> Result<Vec<Bytes>, FecError> {
        self.packetize_with_limit(
            frame_id,
            capture_ts_us,
            vflags,
            annex_b_bytes,
            fec_parity_ratio,
            MAX_DATAGRAM_BYTES,
        )
    }

    /// Use the current QUIC path limit when it is smaller than 1200 bytes.
    pub fn packetize_with_limit(
        &mut self,
        frame_id: u32,
        capture_ts_us: u32,
        vflags: VideoFlags,
        annex_b_bytes: &[u8],
        fec_parity_ratio: f32,
        datagram_limit: usize,
    ) -> Result<Vec<Bytes>, FecError> {
        if !(0.0..=1.0).contains(&fec_parity_ratio)
            || datagram_limit < 1 + VIDEO_SHARD_HEADER_LEN + LENGTH_BYTES + 2
        {
            return Err(FecError::Config);
        }
        let max_shard = ((datagram_limit.min(MAX_DATAGRAM_BYTES) - 1 - VIDEO_SHARD_HEADER_LEN)
            & !1)
            .min(MAX_SHARD_BYTES);
        let group_capacity = DATA_PER_GROUP * max_shard - LENGTH_BYTES;
        let groups = annex_b_bytes.chunks(group_capacity);
        if !(1..=MAX_GROUPS).contains(&groups.len()) {
            return Err(FecError::FrameSize);
        }
        let last_group = groups.len() - 1;
        let mut datagrams = Vec::new();
        for (group, annex_b) in groups.enumerate() {
            let len = LENGTH_BYTES + annex_b.len();
            let data = len.div_ceil(max_shard);
            let shard_len = (len.div_ceil(data) + 1) & !1;
            let parity = (data as f32 * fec_parity_ratio).ceil() as usize;
            let mut payload = BytesMut::with_capacity(data * shard_len);
            payload.put_u32_le(annex_b.len() as u32);
            payload.extend_from_slice(annex_b);
            payload.resize(data * shard_len, 0);

            let mut header = VideoShardHeader {
                frame_id,
                capture_ts_us,
                vflags: vflags - SHARD_FLAGS,
                fec_group: group as u8,
                data_cnt: data as u8,
                parity_cnt: parity as u8,
                shard_idx: 0,
                payload_len: shard_len as u16,
            };
            header
                .vflags
                .set(VideoFlags::END_OF_FRAME, group == last_group);
            for shard in payload.chunks_exact(shard_len) {
                datagrams.push(encode_shard(header, shard)?);
                header.shard_idx += 1;
            }
            if parity == 0 {
                continue;
            }
            let encoder = match self.encoder.as_mut() {
                Some(encoder) => {
                    encoder.reset(data, parity, shard_len)?;
                    encoder
                }
                None => self
                    .encoder
                    .insert(ReedSolomonEncoder::new(data, parity, shard_len)?),
            };
            for shard in payload.chunks_exact(shard_len) {
                encoder.add_original_shard(shard)?;
            }
            header.vflags.insert(VideoFlags::IS_FEC_PARITY);
            for shard in encoder.encode()?.recovery_iter() {
                datagrams.push(encode_shard(header, shard)?);
                header.shard_idx += 1;
            }
        }
        Ok(datagrams)
    }
}

fn encode_shard(header: VideoShardHeader, payload: &[u8]) -> Result<Bytes, FecError> {
    let mut datagram = BytesMut::with_capacity(1 + VIDEO_SHARD_HEADER_LEN + payload.len());
    datagram.put_u8(VIDEO_TAG);
    datagram.extend_from_slice(&header.encode()?);
    datagram.extend_from_slice(payload);
    Ok(datagram.freeze())
}

pub(crate) fn validate_shard(datagram: &[u8]) -> Result<VideoShardHeader, FecError> {
    if datagram.first() != Some(&VIDEO_TAG) || datagram.len() > MAX_DATAGRAM_BYTES {
        return Err(FecError::InvalidShard);
    }
    let (header, payload) = VideoShardHeader::split_datagram(&datagram[1..])?;
    if payload.is_empty()
        || !payload.len().is_multiple_of(2)
        || usize::from(header.parity_cnt) > DATA_PER_GROUP
        || header.vflags.contains(VideoFlags::IS_FEC_PARITY)
            != (header.shard_idx >= u16::from(header.data_cnt))
    {
        return Err(FecError::InvalidShard);
    }
    Ok(header)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub vflags: VideoFlags,
    pub annex_b: Bytes,
    pub fec_recovered: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum VideoEvent {
    Frame(ReassembledFrame),
    PliRequired { last_good_frame_id: Option<u32> },
}

pub struct VideoReassembler {
    frames: Vec<Frame>,
    decoder: Option<ReedSolomonDecoder>,
    frame_timeout: Duration,
    retired: Option<u32>,
    last_good: Option<u32>,
    awaiting_idr: bool,
    last_pli: Option<Instant>,
}

impl Default for VideoReassembler {
    fn default() -> Self {
        Self::new(DEFAULT_FRAME_TIMEOUT)
    }
}

impl VideoReassembler {
    pub fn new(frame_timeout: Duration) -> Self {
        Self {
            frames: Vec::with_capacity(2),
            decoder: None,
            frame_timeout,
            retired: None,
            last_good: None,
            awaiting_idr: false,
            last_pli: None,
        }
    }

    pub fn awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// Drain after a delivered frame and call on a timer to detect stalled frames.
    pub fn poll(&mut self, now: Instant) -> Option<VideoEvent> {
        self.expire(now);
        self.pop_ready().or_else(|| self.pli(now))
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let expiry = self.frames.first().map(|frame| {
            if self.ready_index().is_some() {
                frame.started
            } else {
                frame.started + self.frame_timeout
            }
        });
        let retry = self
            .last_pli
            .filter(|_| self.awaiting_idr)
            .map(|time| time + PLI_INTERVAL);
        expiry.into_iter().chain(retry).min()
    }

    /// Drop a damaged frame and request a fresh IDR using the same PLI
    /// throttle as ordinary datagram loss.
    pub fn drop_datagram(&mut self, datagram: Option<&[u8]>, now: Instant) -> Option<VideoEvent> {
        let id = datagram
            .filter(|bytes| bytes.first() == Some(&VIDEO_TAG))
            .and_then(|bytes| bytes.get(1..5))
            .map(|id| u32::from_le_bytes(id.try_into().expect("four frame ID bytes")));
        if let Some(id) = id {
            if self.retired.is_some_and(|retired| !newer(id, retired)) {
                return None;
            }
            if self.frames.iter().any(|frame| frame.id == id)
                || self
                    .last_good
                    .is_some_and(|last| id == last.wrapping_add(1))
            {
                self.retire(id);
            }
        }
        self.awaiting_idr = true;
        self.pli(now)
    }

    pub fn push(&mut self, datagram: Bytes, now: Instant) -> Result<Option<VideoEvent>, FecError> {
        let header = validate_shard(&datagram)?;
        self.expire(now);
        let id = header.frame_id;
        if self.retired.is_some_and(|retired| !newer(id, retired)) {
            return Ok(self.poll(now));
        }

        let mut completed = None;
        if self.frames.len() == 2 && self.frames.iter().all(|frame| frame.id != id) {
            completed = self.pop_ready();
            if self.retired.is_some_and(|retired| !newer(id, retired)) {
                return Ok(completed.or_else(|| self.pli(now)));
            }
        }
        let index = if let Some(index) = self.frames.iter().position(|frame| frame.id == id) {
            index
        } else {
            let index = self
                .frames
                .iter()
                .position(|frame| newer(frame.id, id))
                .unwrap_or(self.frames.len());
            if self.frames.len() == 2 {
                self.awaiting_idr = true;
                if index == 0 {
                    self.retire(id);
                    return Ok(self.pli(now));
                }
                self.retire(self.frames[0].id);
                self.frames.insert(index - 1, Frame::new(header, now));
                index - 1
            } else {
                self.frames.insert(index, Frame::new(header, now));
                index
            }
        };

        let frame = &mut self.frames[index];
        frame.insert(
            header,
            datagram.slice(1 + VIDEO_SHARD_HEADER_LEN..),
            &mut self.decoder,
        )?;
        Ok(completed.or_else(|| self.poll(now)))
    }

    fn ready_index(&self) -> Option<usize> {
        let first = self.frames.first()?;
        if first.complete()
            && !self.awaiting_idr
            && self
                .last_good
                .is_none_or(|last| first.id == last.wrapping_add(1))
        {
            return Some(0);
        }
        // An IDR can supersede a stalled predecessor since it is independently decodable.
        self.frames
            .iter()
            .position(|frame| frame.flags.contains(VideoFlags::IS_KEYFRAME) && frame.complete())
    }

    fn pop_ready(&mut self) -> Option<VideoEvent> {
        let index = self.ready_index()?;
        let frame = self.frames.remove(index).finish();
        self.retire(frame.frame_id);
        self.awaiting_idr = false;
        self.last_good = Some(frame.frame_id);
        Some(VideoEvent::Frame(frame))
    }

    fn expire(&mut self, now: Instant) {
        while let Some(first) = self.frames.first() {
            if self.ready_index().is_some()
                || (!(self.awaiting_idr && first.complete())
                    && now.saturating_duration_since(first.started) < self.frame_timeout)
            {
                break;
            }
            self.retire(first.id);
            self.awaiting_idr = true;
        }
    }

    fn retire(&mut self, id: u32) {
        self.retired = Some(id);
        self.frames.retain(|frame| newer(frame.id, id));
    }

    fn pli(&mut self, now: Instant) -> Option<VideoEvent> {
        if self.awaiting_idr
            && self
                .last_pli
                .is_none_or(|last| now.saturating_duration_since(last) >= PLI_INTERVAL)
        {
            self.last_pli = Some(now);
            return Some(VideoEvent::PliRequired {
                last_good_frame_id: self.last_good,
            });
        }
        None
    }
}

fn newer(id: u32, previous: u32) -> bool {
    let distance = id.wrapping_sub(previous);
    distance != 0 && distance < (1 << 31)
}

struct Frame {
    id: u32,
    capture_ts_us: u32,
    flags: VideoFlags,
    started: Instant,
    last_group: Option<usize>,
    groups: Vec<Option<Group>>,
}

impl Frame {
    fn new(header: VideoShardHeader, started: Instant) -> Self {
        Self {
            id: header.frame_id,
            capture_ts_us: header.capture_ts_us,
            flags: header.vflags - SHARD_FLAGS,
            started,
            last_group: None,
            groups: Vec::new(),
        }
    }

    fn insert(
        &mut self,
        header: VideoShardHeader,
        shard: Bytes,
        decoder: &mut Option<ReedSolomonDecoder>,
    ) -> Result<(), FecError> {
        let index = usize::from(header.fec_group);
        let end = header.vflags.contains(VideoFlags::END_OF_FRAME);
        if self.capture_ts_us != header.capture_ts_us
            || self.flags != header.vflags - SHARD_FLAGS
            || self
                .last_group
                .is_some_and(|last| index > last || (index == last) != end)
            || (end && self.groups.len() > index + 1)
        {
            return Err(FecError::InvalidShard);
        }
        if self.groups.len() <= index {
            self.groups.resize_with(index + 1, || None);
        }
        let group = self.groups[index].get_or_insert_with(|| Group::new(header));
        if group.end != end {
            return Err(FecError::InvalidShard);
        }
        group.insert(header, shard, decoder)?;
        if end {
            self.last_group = Some(index);
        }
        Ok(())
    }

    fn complete(&self) -> bool {
        self.last_group.is_some()
            && self
                .groups
                .iter()
                .all(|group| group.as_ref().is_some_and(|group| group.annex_b.is_some()))
    }

    fn finish(self) -> ReassembledFrame {
        let mut fec_recovered = 0;
        let mut groups = self.groups.into_iter();
        let first = groups
            .next()
            .flatten()
            .expect("a completed frame has at least one group");
        fec_recovered += first.recovered;
        let first_data = first.annex_b.expect("group completed");
        let annex_b = if groups.len() == 0 {
            first_data
        } else {
            let remaining_len: usize = groups
                .as_slice()
                .iter()
                .flatten()
                .map(|group| group.annex_b.as_ref().expect("group completed").len())
                .sum();
            let mut annex_b = BytesMut::with_capacity(first_data.len() + remaining_len);
            annex_b.extend_from_slice(&first_data);
            for group in groups.flatten() {
                fec_recovered += group.recovered;
                annex_b.extend_from_slice(&group.annex_b.expect("group completed"));
            }
            annex_b.freeze()
        };
        ReassembledFrame {
            frame_id: self.id,
            capture_ts_us: self.capture_ts_us,
            vflags: self.flags,
            annex_b,
            fec_recovered,
        }
    }
}

struct Group {
    data: usize,
    parity: usize,
    shard_len: usize,
    end: bool,
    count: usize,
    shards: Vec<Option<Bytes>>,
    annex_b: Option<Bytes>,
    recovered: u16,
}

impl Group {
    fn new(header: VideoShardHeader) -> Self {
        let data = usize::from(header.data_cnt);
        let parity = usize::from(header.parity_cnt);
        Self {
            data,
            parity,
            shard_len: usize::from(header.payload_len),
            end: header.vflags.contains(VideoFlags::END_OF_FRAME),
            count: 0,
            shards: vec![None; data + parity],
            annex_b: None,
            recovered: 0,
        }
    }

    fn insert(
        &mut self,
        header: VideoShardHeader,
        payload: Bytes,
        decoder: &mut Option<ReedSolomonDecoder>,
    ) -> Result<(), FecError> {
        if usize::from(header.data_cnt) != self.data
            || usize::from(header.parity_cnt) != self.parity
            || payload.len() != self.shard_len
        {
            return Err(FecError::InvalidShard);
        }
        if self.annex_b.is_some() {
            return Ok(());
        }
        let shard = &mut self.shards[usize::from(header.shard_idx)];
        if shard.is_some() {
            return Ok(());
        }
        *shard = Some(payload);
        self.count += 1;
        if self.count < self.data {
            return Ok(());
        }
        let result = self.reconstruct(decoder);
        if result.is_err() {
            // This group cannot be used. Discard its poisoned shard set.
            self.shards.fill(None);
            self.count = 0;
        }
        result
    }

    fn reconstruct(&mut self, decoder: &mut Option<ReedSolomonDecoder>) -> Result<(), FecError> {
        let (data, recovery) = self.shards.split_at(self.data);
        let missing = data.iter().filter(|shard| shard.is_none()).count();
        let mut padded = BytesMut::with_capacity(self.data * self.shard_len);
        if missing == 0 {
            for shard in data.iter().flatten() {
                padded.extend_from_slice(shard);
            }
        } else {
            let decoder = match decoder.as_mut() {
                Some(decoder) => {
                    decoder.reset(self.data, self.parity, self.shard_len)?;
                    decoder
                }
                None => decoder.insert(ReedSolomonDecoder::new(
                    self.data,
                    self.parity,
                    self.shard_len,
                )?),
            };
            for (index, shard) in data
                .iter()
                .enumerate()
                .filter_map(|(i, shard)| Some((i, shard.as_ref()?)))
            {
                decoder.add_original_shard(index, shard)?;
            }
            for (index, shard) in recovery
                .iter()
                .enumerate()
                .filter_map(|(i, shard)| Some((i, shard.as_ref()?)))
            {
                decoder.add_recovery_shard(index, shard)?;
            }
            let restored = decoder.decode()?;
            for (index, shard) in data.iter().enumerate() {
                padded.extend_from_slice(match shard {
                    Some(shard) => shard,
                    None => restored
                        .restored_original(index)
                        .ok_or(FecError::InvalidShard)?,
                });
            }
        }
        let length_bytes = padded.get(..LENGTH_BYTES).ok_or(FecError::InvalidShard)?;
        let len = u32::from_le_bytes(length_bytes.try_into().expect("four length bytes")) as usize;
        if len == 0 || len > padded.len() - LENGTH_BYTES {
            return Err(FecError::InvalidShard);
        }
        self.annex_b = Some(padded.freeze().slice(LENGTH_BYTES..LENGTH_BYTES + len));
        self.recovered = missing as u16;
        self.shards.clear();
        Ok(())
    }
}
