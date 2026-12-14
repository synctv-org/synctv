use std::collections::{BTreeMap, HashMap};

use bytes::{Bytes, BytesMut};

use super::define::{AF_FLAG_RANDOM_ACCESS_INDICATOR, TS_PACKET_SIZE, epat_pid, epsi_stream_type};

const MAX_PES_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const PTS_33_MOD: i64 = 1_i64 << 33;
const PTS_33_PERIOD: u64 = 1_u64 << 33;
const PTS_33_HALF: i64 = 1_i64 << 32;
const PTS_33_MASK: i64 = PTS_33_MOD - 1;

/// Monotonic 33-bit MPEG-TS PTS/DTS wrap-around extender (`2^33` @ 90 kHz ~= 26.5 hours).
#[derive(Debug, Default, Clone)]
pub struct Pts33Extender {
    highest: Option<i64>,
}

impl Pts33Extender {
    pub fn new() -> Self {
        Self { highest: None }
    }

    pub fn extend(&mut self, raw_33: u64) -> i64 {
        let raw = i64::try_from(raw_33 % PTS_33_PERIOD).expect("33 bits fit an i64");
        let Some(highest) = self.highest else {
            self.highest = Some(raw);
            return raw;
        };
        let diff = (raw - (highest & PTS_33_MASK)).rem_euclid(PTS_33_MOD);
        let signed_diff = if diff >= PTS_33_HALF {
            diff - PTS_33_MOD
        } else {
            diff
        };
        let extended = highest + signed_diff;
        if extended > highest {
            self.highest = Some(extended);
        }
        extended
    }
}

#[derive(Debug, Clone)]
pub struct DemuxedEsPacket {
    pub pid: u16,
    pub stream_type: u8,
    pub pts_90k: Option<i64>,
    pub dts_90k: Option<i64>,
    pub is_random_access: bool,
    pub payload: Bytes,
}

#[derive(Default, Clone)]
struct PsiSectionBuffer {
    buf: BytesMut,
    active: bool,
}

struct PesStreamState {
    stream_type: u8,
    buf: BytesMut,
    in_packet: bool,
    is_random_access: bool,
    expected_total_len: Option<usize>,
}

impl PesStreamState {
    fn new(stream_type: u8) -> Self {
        Self {
            stream_type,
            buf: BytesMut::new(),
            in_packet: false,
            is_random_access: false,
            expected_total_len: None,
        }
    }

    fn reset_packet(&mut self) {
        self.buf.clear();
        self.in_packet = false;
        self.is_random_access = false;
        self.expected_total_len = None;
    }
}

/// Stateless-per-stream MPEG-TS demultiplexer supporting dynamic PAT/PMT, bounded & unbounded
/// (`PES_packet_length == 0`) PES reassembly, and 33-bit timestamp wrap-around extension.
pub struct TsDemuxer {
    leftover: BytesMut,
    pat_psi: PsiSectionBuffer,
    pmt_psi: HashMap<u16, PsiSectionBuffer>,
    es_streams: BTreeMap<u16, PesStreamState>,
    pts_extender: Pts33Extender,
}

impl Default for TsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsDemuxer {
    pub fn new() -> Self {
        Self {
            leftover: BytesMut::new(),
            pat_psi: PsiSectionBuffer::default(),
            pmt_psi: HashMap::new(),
            es_streams: BTreeMap::new(),
            pts_extender: Pts33Extender::new(),
        }
    }

    /// Feeds an arbitrary-sized byte slice (standard SRT payloads are `N * 188B`) and appends
    /// completed elementary stream packets to `out`.
    pub fn push(&mut self, chunk: &[u8], out: &mut Vec<DemuxedEsPacket>) {
        if chunk.is_empty() {
            return;
        }

        if self.leftover.is_empty() {
            let mut pos = 0;
            while pos + TS_PACKET_SIZE <= chunk.len() && chunk[pos] == 0x47 {
                self.demux_packet(&chunk[pos..pos + TS_PACKET_SIZE], out);
                pos += TS_PACKET_SIZE;
            }
            if pos == chunk.len() {
                return;
            }
            self.leftover.extend_from_slice(&chunk[pos..]);
        } else {
            self.leftover.extend_from_slice(chunk);
        }

        let mut pos = 0;
        let len = self.leftover.len();
        while pos + TS_PACKET_SIZE <= len {
            if self.leftover[pos] != 0x47 {
                pos += 1;
                continue;
            }
            if pos + TS_PACKET_SIZE < len && self.leftover[pos + TS_PACKET_SIZE] != 0x47 {
                pos += 1;
                continue;
            }
            let mut pkt = [0u8; TS_PACKET_SIZE];
            pkt.copy_from_slice(&self.leftover[pos..pos + TS_PACKET_SIZE]);
            self.demux_packet(&pkt, out);
            pos += TS_PACKET_SIZE;
        }
        if pos > 0 {
            let _ = self.leftover.split_to(pos);
        }
    }

    /// Flushes any trailing buffered unbounded (`PES_packet_length == 0`) PES frames at end-of-stream.
    pub fn flush(&mut self, out: &mut Vec<DemuxedEsPacket>) {
        for (&pid, state) in &mut self.es_streams {
            if state.in_packet && !state.buf.is_empty() {
                let ready_len = match state.expected_total_len {
                    None => Some(state.buf.len()),
                    Some(total) if state.buf.len() >= total => Some(total),
                    Some(_) => None,
                };
                if let Some(take_len) = ready_len {
                    let raw_pes = state.buf.split_to(take_len).freeze();
                    if let Some(pkt) = Self::parse_pes_packet(
                        pid,
                        state.stream_type,
                        state.is_random_access,
                        &raw_pes,
                        &mut self.pts_extender,
                    ) {
                        out.push(pkt);
                    }
                }
            }
            state.reset_packet();
        }
        self.leftover.clear();
    }

    fn demux_packet(&mut self, pkt: &[u8], out: &mut Vec<DemuxedEsPacket>) {
        debug_assert_eq!(pkt.len(), TS_PACKET_SIZE);
        if pkt[0] != 0x47 || (pkt[1] & 0x80) != 0 {
            return;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = (u16::from(pkt[1] & 0x1F) << 8) | u16::from(pkt[2]);
        if pid == 0x1FFF {
            return;
        }
        // Scrambled TS packets cannot be parsed at the container layer
        if (pkt[3] & 0xC0) != 0 {
            return;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 {
            return;
        }

        let mut payload_offset = 4usize;
        let mut is_rai = false;
        if (afc & 0x02) != 0 {
            let af_len = pkt[4] as usize;
            payload_offset = 5 + af_len;
            if payload_offset > TS_PACKET_SIZE {
                return;
            }
            if af_len >= 1 {
                is_rai = (pkt[5] & AF_FLAG_RANDOM_ACCESS_INDICATOR) != 0;
            }
        }
        if (afc & 0x01) == 0 || payload_offset >= TS_PACKET_SIZE {
            return;
        }
        let ts_payload = &pkt[payload_offset..TS_PACKET_SIZE];

        if pid == epat_pid::PAT_TID_PAS {
            let mut new_pmt_pids = Vec::new();
            feed_psi(&mut self.pat_psi, pusi, ts_payload, |sec| {
                parse_pat_section(sec, &mut new_pmt_pids);
            });
            for pmt_pid in new_pmt_pids {
                self.pmt_psi.entry(pmt_pid).or_default();
            }
            return;
        }

        if let Some(psi) = self.pmt_psi.get_mut(&pid) {
            let mut discovered = Vec::new();
            feed_psi(psi, pusi, ts_payload, |sec| {
                parse_pmt_section(sec, &mut discovered);
            });
            for (es_pid, stream_type) in discovered {
                match self.es_streams.get_mut(&es_pid) {
                    Some(existing) if existing.stream_type == stream_type => {}
                    Some(existing) => {
                        *existing = PesStreamState::new(stream_type);
                    }
                    None => {
                        self.es_streams
                            .insert(es_pid, PesStreamState::new(stream_type));
                    }
                }
            }
            return;
        }

        let Some(state) = self.es_streams.get_mut(&pid) else {
            return;
        };

        if pusi {
            if state.in_packet && !state.buf.is_empty() {
                let raw_pes = state.buf.split().freeze();
                if let Some(es_pkt) = Self::parse_pes_packet(
                    pid,
                    state.stream_type,
                    state.is_random_access,
                    &raw_pes,
                    &mut self.pts_extender,
                ) {
                    out.push(es_pkt);
                }
            }
            state.reset_packet();
            state.in_packet = true;
            state.is_random_access = is_rai;
            state.buf.extend_from_slice(ts_payload);
        } else {
            if !state.in_packet {
                return;
            }
            state.is_random_access |= is_rai;
            if state.buf.len() + ts_payload.len() > MAX_PES_BUFFER_BYTES {
                state.reset_packet();
                return;
            }
            state.buf.extend_from_slice(ts_payload);
        }

        if state.expected_total_len.is_none() && state.buf.len() >= 6 {
            if state.buf[0..3] != [0x00, 0x00, 0x01] {
                state.reset_packet();
                return;
            }
            let pes_len = u16::from_be_bytes([state.buf[4], state.buf[5]]) as usize;
            if pes_len > 0 {
                state.expected_total_len = Some(6 + pes_len);
            }
        }

        if let Some(total_len) = state.expected_total_len
            && state.buf.len() >= total_len
        {
            let raw_pes = state.buf.split_to(total_len).freeze();
            let rai = state.is_random_access;
            let stream_type = state.stream_type;
            state.reset_packet();
            if let Some(es_pkt) =
                Self::parse_pes_packet(pid, stream_type, rai, &raw_pes, &mut self.pts_extender)
            {
                out.push(es_pkt);
            }
        }
    }

    fn parse_pes_packet(
        pid: u16,
        stream_type: u8,
        is_random_access: bool,
        pes: &Bytes,
        pts_extender: &mut Pts33Extender,
    ) -> Option<DemuxedEsPacket> {
        if pes.len() < 9 || pes[0..3] != [0x00, 0x00, 0x01] {
            return None;
        }
        let stream_id = pes[3];
        if matches!(
            stream_id,
            0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF
        ) {
            return None;
        }
        if (pes[6] & 0xC0) != 0x80 {
            return None;
        }

        let pts_dts_flags = (pes[7] >> 6) & 0x03;
        let header_data_len = pes[8] as usize;
        let es_offset = 9 + header_data_len;
        if es_offset > pes.len() {
            return None;
        }

        let (pts_90k, dts_90k) = match pts_dts_flags {
            0b10 if header_data_len >= 5 && pes.len() >= 14 => {
                let pts = pts_extender.extend(parse_pts_dts_33(&pes[9..14]));
                (Some(pts), Some(pts))
            }
            0b11 if header_data_len >= 10 && pes.len() >= 19 => {
                let raw_pts = parse_pts_dts_33(&pes[9..14]);
                let raw_dts = parse_pts_dts_33(&pes[14..19]);
                let dts = pts_extender.extend(raw_dts);
                let pts = pts_extender.extend(raw_pts);
                (Some(pts), Some(dts))
            }
            _ => (None, None),
        };

        let payload = pes.slice(es_offset..);
        if payload.is_empty() {
            return None;
        }

        Some(DemuxedEsPacket {
            pid,
            stream_type,
            pts_90k,
            dts_90k,
            is_random_access,
            payload,
        })
    }
}

#[inline]
fn parse_pts_dts_33(b: &[u8]) -> u64 {
    ((u64::from((b[0] >> 1) & 0x07)) << 30)
        | (u64::from(b[1]) << 22)
        | ((u64::from(b[2] >> 1)) << 15)
        | (u64::from(b[3]) << 7)
        | u64::from(b[4] >> 1)
}

fn feed_psi(
    psi: &mut PsiSectionBuffer,
    pusi: bool,
    ts_payload: &[u8],
    mut on_section: impl FnMut(&[u8]),
) {
    if pusi {
        if ts_payload.is_empty() {
            return;
        }
        let pointer = ts_payload[0] as usize;
        if 1 + pointer > ts_payload.len() {
            psi.buf.clear();
            psi.active = false;
            return;
        }
        if psi.active && pointer > 0 {
            psi.buf.extend_from_slice(&ts_payload[1..=pointer]);
            drain_psi_sections(psi, &mut on_section);
        }
        psi.buf.clear();
        let rest = &ts_payload[1 + pointer..];
        if rest.is_empty() || rest[0] == 0xFF {
            psi.active = false;
            return;
        }
        psi.active = true;
        psi.buf.extend_from_slice(rest);
        drain_psi_sections(psi, &mut on_section);
    } else if psi.active {
        psi.buf.extend_from_slice(ts_payload);
        drain_psi_sections(psi, &mut on_section);
    }
}

fn drain_psi_sections(psi: &mut PsiSectionBuffer, on_section: &mut impl FnMut(&[u8])) {
    while !psi.buf.is_empty() {
        if psi.buf[0] == 0xFF {
            psi.buf.clear();
            psi.active = false;
            break;
        }
        if psi.buf.len() < 3 {
            break;
        }
        let section_len = (usize::from(psi.buf[1] & 0x0F) << 8) | usize::from(psi.buf[2]);
        if section_len > 1021 {
            psi.buf.clear();
            psi.active = false;
            break;
        }
        let total = 3 + section_len;
        if psi.buf.len() < total {
            break;
        }
        let sec = psi.buf.split_to(total);
        on_section(&sec);
    }
}

fn parse_pat_section(sec: &[u8], out_pmt_pids: &mut Vec<u16>) {
    if sec.len() < 12 || u16::from(sec[0]) != epat_pid::PAT_TID_PAS {
        return;
    }
    // current_next_indicator == 1
    if (sec[5] & 0x01) == 0 {
        return;
    }
    let entries = &sec[8..sec.len() - 4];
    for chunk in entries.as_chunks::<4>().0 {
        let program_number = u16::from_be_bytes([chunk[0], chunk[1]]);
        let pid = u16::from_be_bytes([chunk[2] & 0x1F, chunk[3]]);
        if program_number != 0 {
            out_pmt_pids.push(pid);
        }
    }
}

fn parse_pmt_section(sec: &[u8], out_streams: &mut Vec<(u16, u8)>) {
    if sec.len() < 16 || u16::from(sec[0]) != epat_pid::PAT_TID_PMS {
        return;
    }
    if (sec[5] & 0x01) == 0 {
        return;
    }
    let program_info_len = usize::from(u16::from_be_bytes([sec[10] & 0x0F, sec[11]]));
    let end = sec.len() - 4;
    let mut pos = 12 + program_info_len;
    while pos + 5 <= end {
        let mut stream_type = sec[pos];
        let es_pid = u16::from_be_bytes([sec[pos + 1] & 0x1F, sec[pos + 2]]);
        let es_info_len = usize::from(u16::from_be_bytes([sec[pos + 3] & 0x0F, sec[pos + 4]]));
        if pos + 5 + es_info_len > end {
            break;
        }
        if stream_type == epsi_stream_type::PSI_STREAM_PRIVATE_DATA && es_info_len >= 6 {
            let desc = &sec[pos + 5..pos + 5 + es_info_len];
            stream_type = detect_private_stream_type(desc).unwrap_or(stream_type);
        }
        out_streams.push((es_pid, stream_type));
        pos += 5 + es_info_len;
    }
}

fn detect_private_stream_type(mut desc: &[u8]) -> Option<u8> {
    while desc.len() >= 2 {
        let tag = desc[0];
        let len = desc[1] as usize;
        if 2 + len > desc.len() {
            break;
        }
        let body = &desc[2..2 + len];
        if tag == 0x05 && len >= 4 {
            match &body[..4] {
                b"Opus" => return Some(epsi_stream_type::PSI_STREAM_AUDIO_OPUS),
                b"HEVC" => return Some(epsi_stream_type::PSI_STREAM_HEVC),
                _ => {}
            }
        }
        desc = &desc[2 + len..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpegts::{
        define::{MPEG_FLAG_H264_H265_WITH_AUD, MPEG_FLAG_IDR_FRAME},
        ts::TsMuxer,
    };

    #[test]
    fn pts_33_extender_handles_wrap_and_b_frame_reorder() {
        let mut ext = Pts33Extender::new();
        let near_wrap = (1_u64 << 33) - 3_600;
        assert_eq!(
            ext.extend(near_wrap),
            i64::try_from(near_wrap).expect("the value fits an i64")
        );

        // Next frame wraps across 2^33 (+3600 ticks past wrap = raw 1800), while its DTS is before wrap
        let wrapped_pts_raw = 1_800_u64;
        let pre_wrap_dts_raw = (1_u64 << 33) - 1_800;

        let dts = ext.extend(pre_wrap_dts_raw);
        let pts = ext.extend(wrapped_pts_raw);
        assert_eq!(dts, ((1_i64 << 33) - 1_800));
        assert_eq!(pts, (1_i64 << 33) + 1_800);

        // B-frame whose PTS is slightly before wrap after highest already crossed 2^33
        let b_pts = ext.extend((1_u64 << 33) - 900);
        assert_eq!(b_pts, (1_i64 << 33) - 900);
    }

    #[test]
    fn h264_and_multi_adts_large_unbounded_pes_roundtrip() {
        let mut muxer = TsMuxer::new();
        let video_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
            .expect("the muxer takes the stream");
        let audio_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
            .expect("the muxer takes the stream");

        // > 70 KB IDR frame -> triggers PES_packet_length == 0 unbounded video PES
        let mut large_h264_idr = BytesMut::with_capacity(72_000);
        large_h264_idr.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65]);
        for i in 0..71_995usize {
            large_h264_idr.extend_from_slice(&[u8::try_from(i % 251).expect("below 256").max(1)]);
        }

        // Concatenated multi-ADTS audio payload (bounded PES)
        let mut multi_adts = BytesMut::new();
        multi_adts.extend_from_slice(&[0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x5F, 0xFC, 1, 2, 3]);
        multi_adts.extend_from_slice(&[0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC, 4, 5, 6, 7]);

        // B/P frame with distinct PTS != DTS (bounded PES <= 64KB)
        let mut p_frame = BytesMut::new();
        p_frame.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, 0x11]);

        // Trailing > 66 KB video frame -> PES_packet_length == 0, flushed at EOS via flush()
        let mut trailing_large_frame = BytesMut::with_capacity(66_500);
        trailing_large_frame.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41]);
        for i in 0..66_495usize {
            trailing_large_frame
                .extend_from_slice(&[u8::try_from(i % 241).expect("below 256").max(1)]);
        }

        muxer
            .write(
                video_pid,
                90_000,
                90_000,
                MPEG_FLAG_IDR_FRAME,
                large_h264_idr.clone(),
            )
            .expect("the muxer writes the frame");
        muxer
            .write(audio_pid, 91_800, 91_800, 0, multi_adts.clone())
            .expect("the muxer writes the frame");
        muxer
            .write(
                video_pid,
                99_000,
                93_600,
                MPEG_FLAG_H264_H265_WITH_AUD,
                p_frame.clone(),
            )
            .expect("the muxer writes the frame");
        muxer
            .write(
                video_pid,
                97_200,
                97_200,
                MPEG_FLAG_H264_H265_WITH_AUD,
                trailing_large_frame.clone(),
            )
            .expect("the muxer writes the frame");

        let ts_bytes = muxer.get_data().freeze();
        assert_eq!(ts_bytes.len() % TS_PACKET_SIZE, 0);

        // Feed in non-188B streaming chunks to exercise leftover sync buffer
        let mut demuxer = TsDemuxer::new();
        let mut out = Vec::new();
        for chunk in ts_bytes.chunks(503) {
            demuxer.push(chunk, &mut out);
        }
        // Before flush: large_h264_idr (flushed by p_frame PUSI), multi_adts (bounded), and p_frame (bounded) are emitted;
        // trailing_large_frame (length == 0) waits for next PUSI or flush()!
        assert_eq!(out.len(), 3);
        demuxer.flush(&mut out);
        assert_eq!(out.len(), 4);

        // Audio bounded packet emitted immediately once complete
        let audio_pkt = out
            .iter()
            .find(|p| p.pid == audio_pid)
            .expect("the audio packet was demuxed");
        assert_eq!(audio_pkt.stream_type, epsi_stream_type::PSI_STREAM_AAC);
        assert_eq!(audio_pkt.pts_90k, Some(91_800));
        assert_eq!(audio_pkt.dts_90k, Some(91_800));
        assert_eq!(audio_pkt.payload.as_ref(), multi_adts.as_ref());

        let video_pkts: Vec<_> = out.iter().filter(|p| p.pid == video_pid).collect();
        assert_eq!(video_pkts.len(), 3);

        // First video IDR has 6-byte H.264 AUD prepended by PesMuxer + exact 72KB payload
        assert_eq!(video_pkts[0].stream_type, epsi_stream_type::PSI_STREAM_H264);
        assert!(video_pkts[0].is_random_access);
        assert_eq!(video_pkts[0].pts_90k, Some(90_000));
        assert_eq!(video_pkts[0].dts_90k, Some(90_000));
        assert_eq!(&video_pkts[0].payload[..6], &[0, 0, 0, 1, 0x09, 0xF0]);
        assert_eq!(&video_pkts[0].payload[6..], large_h264_idr.as_ref());

        // Second video frame (WITH_AUD flag set -> exact payload preserved, PTS != DTS)
        assert!(!video_pkts[1].is_random_access);
        assert_eq!(video_pkts[1].pts_90k, Some(99_000));
        assert_eq!(video_pkts[1].dts_90k, Some(93_600));
        assert_eq!(video_pkts[1].payload.as_ref(), p_frame.as_ref());

        // Third video frame (unbounded > 66KB flushed at EOS)
        assert!(!video_pkts[2].is_random_access);
        assert_eq!(video_pkts[2].pts_90k, Some(97_200));
        assert_eq!(video_pkts[2].dts_90k, Some(97_200));
        assert_eq!(
            video_pkts[2].payload.as_ref(),
            trailing_large_frame.as_ref()
        );
    }

    #[test]
    fn h265_large_frame_aud_and_idr_pat_pmt_prepend() {
        let mut muxer = TsMuxer::new();
        let video_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_HEVC, BytesMut::new())
            .expect("the muxer takes the stream");

        // Non-IDR frame first (triggers initial PAT+PMT at dts=0)
        let mut trail = BytesMut::new();
        trail.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xAA, 0xBB]);
        muxer
            .write(video_pid, 0, 0, 0, trail.clone())
            .expect("the muxer writes the frame");
        let first_burst = muxer.get_data();
        assert_eq!(first_burst.len() % TS_PACKET_SIZE, 0);

        // IDR keyframe well within PAT_PERIOD (dts = 3600 < 36000) MUST still force fresh PAT + PMT!
        let mut large_hevc_idr = BytesMut::with_capacity(68_000);
        large_hevc_idr.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01]);
        for i in 0..67_994usize {
            large_hevc_idr.extend_from_slice(&[u8::try_from(i % 239).expect("below 256").max(1)]);
        }
        muxer
            .write(
                video_pid,
                (1_i64 << 33) - 1_800,
                (1_i64 << 33) - 1_800,
                MPEG_FLAG_IDR_FRAME,
                large_hevc_idr.clone(),
            )
            .expect("the muxer writes the frame");

        let idr_burst = muxer.get_data();
        // Verify first two TS packets of idr_burst are PAT (PID 0x0000) and PMT (PID 0x0100)
        assert_eq!(idr_burst[0], 0x47);
        let pid0 = (u16::from(idr_burst[1] & 0x1F) << 8) | u16::from(idr_burst[2]);
        assert_eq!(pid0, 0x0000);
        let pid1 = (u16::from(idr_burst[188 + 1] & 0x1F) << 8) | u16::from(idr_burst[188 + 2]);
        assert_eq!(pid1, 0x0100);

        // Write one frame across 2^33 wrap
        muxer
            .write(
                video_pid,
                (1_i64 << 33) + 1_800,
                (1_i64 << 33) + 1_800,
                0,
                trail.clone(),
            )
            .expect("the muxer writes the frame");
        let wrap_burst = muxer.get_data();

        // Late-joining demuxer starting directly at idr_burst locks onto PAT+PMT immediately!
        let mut late_demux = TsDemuxer::new();
        let mut out = Vec::new();
        late_demux.push(&idr_burst, &mut out);
        late_demux.push(&wrap_burst, &mut out);
        late_demux.flush(&mut out);

        assert_eq!(out.len(), 2);
        assert_eq!(out[0].stream_type, epsi_stream_type::PSI_STREAM_HEVC);
        assert!(out[0].is_random_access);
        // 7-byte HEVC AUD prepended automatically
        assert_eq!(
            &out[0].payload[..7],
            &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50]
        );
        assert_eq!(&out[0].payload[7..], large_hevc_idr.as_ref());
        // 33-bit wrap extended monotonically from (2^33 - 1800) -> (2^33 + 1800)
        assert_eq!(out[0].pts_90k, Some((1_i64 << 33) - 1_800));
        assert_eq!(out[1].pts_90k, Some((1_i64 << 33) + 1_800));
    }
}
