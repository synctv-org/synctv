//! RTP packetization of the H.264, H.265, and AV1 frames an FLV stream carries
//! (RFC 6184, RFC 7798, and the AV1 RTP payload format), for the viewers that
//! receive a stream over WebRTC.
//!
//! Derived from the `WebRtcRtpPacketizer` of xiu by HarlanC.

use bytes::{BufMut as _, Bytes, BytesMut};
use rtc::{
    rtp::{codec::av1::Av1Payloader, header::Header, packet::Packet, packetizer::Payloader},
    shared::marshal::Marshal,
};

use crate::{
    av1,
    streamhub::define::{PacketData, VideoCodecType},
};

/// The largest payload sent in one RTP packet. With the SRTP authentication tag and
/// the IP, UDP and RTP headers a packet stays below 1200 bytes, the size WebRTC
/// networks are provisioned for.
const MAX_RTP_PAYLOAD: usize = 1188;
const H264_FU_A: u8 = 28;
const H265_FU: u8 = 49;
const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;

const H264_NAL_TYPE_MASK: u8 = 0x1f;
const H264_NAL_IDR: u8 = 5;
const H264_NAL_SPS: u8 = 7;
const H264_NAL_PPS: u8 = 8;
const H264_NAL_AUD: u8 = 9;
const H264_NAL_FILLER: u8 = 12;

const H265_NAL_IDR_W_RADL: u8 = 19;
const H265_NAL_IDR_N_LP: u8 = 20;
const H265_NAL_CRA: u8 = 21;
const H265_NAL_VPS: u8 = 32;
const H265_NAL_SPS: u8 = 33;
const H265_NAL_PPS: u8 = 34;
const H265_NAL_AUD: u8 = 35;
const H265_NAL_FILLER: u8 = 38;

/// A video codec an FLV stream can carry over WebRTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
    AV1,
}

impl From<VideoCodec> for VideoCodecType {
    fn from(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::H264 => Self::H264,
            VideoCodec::H265 => Self::H265,
            VideoCodec::AV1 => Self::AV1,
        }
    }
}

impl From<VideoCodecType> for VideoCodec {
    fn from(codec: VideoCodecType) -> Self {
        match codec {
            VideoCodecType::H264 => Self::H264,
            VideoCodecType::H265 => Self::H265,
            VideoCodecType::AV1 => Self::AV1,
        }
    }
}

/// What the sequence header of an FLV video track states.
struct VideoConfig {
    codec: VideoCodec,
    /// Byte count of the NAL unit length field of coded frames.
    nalu_length: usize,
    /// The parameter sets, sent before every keyframe that states none in band. For
    /// AV1, the sequence header OBU.
    parameter_sets: Vec<Bytes>,
}

/// Turns coded frames of one FLV video track into RTP packets.
#[derive(Default)]
pub struct VideoPacketizer {
    config: Option<VideoConfig>,
    sequence: u16,
    payloader: Av1Payloader,
}

impl VideoPacketizer {
    /// Reads a sequence header: the payload of an FLV video tag after its header
    /// bytes. Returns whether the header states the parameter sets a decoder needs.
    pub fn read_sequence_header(&mut self, codec: VideoCodec, payload: &[u8]) -> bool {
        let (nalu_length, parameter_sets) = match codec {
            VideoCodec::H264 => {
                let Some(parsed) = read_avc_config(payload) else {
                    return false;
                };
                parsed
            }
            VideoCodec::H265 => {
                let Some(parsed) = read_hvc_config(payload) else {
                    return false;
                };
                parsed
            }
            VideoCodec::AV1 => {
                // The record of AV1 carries the sequence header among its config OBUs.
                let Some(sequence_header) = av1::parse_av1c(payload)
                    .map(|(sequence_header, ..)| sequence_header)
                    .filter(|sequence_header| !sequence_header.is_empty())
                else {
                    return false;
                };
                (0, vec![sequence_header])
            }
        };
        self.config = Some(VideoConfig {
            codec,
            nalu_length,
            parameter_sets,
        });
        true
    }

    /// Packetizes a coded frame of AV1: a temporal unit, its OBUs each with a size
    /// field, the form the enhanced FLV tag carries them in. A key frame that states
    /// no sequence header gets the one of the record before it.
    fn packetize_av1(
        &mut self,
        payload: &[u8],
        keyframe: bool,
        timestamp: u32,
    ) -> Option<(Vec<PacketData>, bool)> {
        let config = self.config.as_ref()?;
        let obus = av1::split_obus(payload);
        let keyframe = keyframe || av1::is_keyframe(&obus);
        let states_sequence_header = obus.iter().any(|obu| {
            av1::parse_obu(obu).is_some_and(|(kind, ..)| kind == av1::OBU_SEQUENCE_HEADER)
        });
        let mut unit = Vec::with_capacity(payload.len());
        if keyframe && !states_sequence_header {
            for obu in &config.parameter_sets {
                unit.extend_from_slice(obu);
            }
        }
        unit.extend_from_slice(payload);

        let payloads = self
            .payloader
            .payload(MAX_RTP_PAYLOAD, &Bytes::copy_from_slice(&unit))
            .ok()?;
        let last = payloads.len().checked_sub(1)?;
        let packets = payloads
            .into_iter()
            .enumerate()
            .map(|(index, payload)| self.rtp_packet(payload, timestamp, index == last, keyframe))
            .collect();
        Some((packets, keyframe))
    }

    /// Packetizes a coded frame: the payload of an FLV video tag after its header
    /// bytes. `keyframe` is the frame type the tag states; the result states whether
    /// the frame is one a decoder can start from, whichever of the two says so.
    ///
    /// Returns `None` until the sequence header has been read.
    pub fn packetize(
        &mut self,
        payload: &[u8],
        keyframe: bool,
        timestamp: u32,
    ) -> Option<(Vec<PacketData>, bool)> {
        if self
            .config
            .as_ref()
            .is_some_and(|config| config.codec == VideoCodec::AV1)
        {
            return self.packetize_av1(payload, keyframe, timestamp);
        }
        let config = self.config.as_ref()?;
        let mut access_unit = Vec::new();
        let mut random_access = false;
        let mut states_parameter_sets = false;
        for nalu in length_prefixed_nalus(payload, config.nalu_length) {
            let Some(nal_type) = nal_type(config.codec, nalu) else {
                continue;
            };
            // The transport stream muxer starts every access unit with its own
            // access unit delimiter. One from the encoder, and filler data, is dropped.
            let kind = match (config.codec, nal_type) {
                (VideoCodec::H264, H264_NAL_AUD | H264_NAL_FILLER)
                | (VideoCodec::H265, H265_NAL_AUD | H265_NAL_FILLER) => continue,
                (VideoCodec::H264, H264_NAL_IDR)
                | (VideoCodec::H265, H265_NAL_IDR_W_RADL | H265_NAL_IDR_N_LP | H265_NAL_CRA) => {
                    NalKind::RandomAccess
                }
                (VideoCodec::H264, H264_NAL_SPS | H264_NAL_PPS)
                | (VideoCodec::H265, H265_NAL_VPS | H265_NAL_SPS | H265_NAL_PPS) => {
                    NalKind::ParameterSet
                }
                _ => NalKind::Slice,
            };
            random_access |= kind == NalKind::RandomAccess;
            states_parameter_sets |= kind == NalKind::ParameterSet;
            access_unit.push(Bytes::copy_from_slice(nalu));
        }
        let keyframe = keyframe || random_access;
        if keyframe && !states_parameter_sets {
            let mut with_parameter_sets = config.parameter_sets.clone();
            with_parameter_sets.append(&mut access_unit);
            access_unit = with_parameter_sets;
        }
        let packets = self.emit_access_unit(&access_unit, timestamp, config.codec, keyframe);
        Some((packets, keyframe))
    }

    fn emit_access_unit(
        &mut self,
        access_unit: &[Bytes],
        timestamp: u32,
        codec: VideoCodec,
        key_frame: bool,
    ) -> Vec<PacketData> {
        let Some(last) = access_unit.len().checked_sub(1) else {
            return Vec::new();
        };
        let mut packets = Vec::new();
        for (index, nalu) in access_unit.iter().enumerate() {
            let last_of_frame = index == last;
            if nalu.len() <= MAX_RTP_PAYLOAD {
                packets.push(self.rtp_packet(nalu.clone(), timestamp, last_of_frame, key_frame));
            } else {
                match codec {
                    VideoCodec::H264 => {
                        self.fragment_h264(nalu, timestamp, last_of_frame, key_frame, &mut packets);
                    }
                    VideoCodec::H265 => {
                        self.fragment_h265(nalu, timestamp, last_of_frame, key_frame, &mut packets);
                    }
                    VideoCodec::AV1 => {}
                }
            }
        }
        packets
    }

    /// RFC 6184 section 5.8: FU-A packets.
    fn fragment_h264(
        &mut self,
        nalu: &[u8],
        timestamp: u32,
        last_of_frame: bool,
        key_frame: bool,
        packets: &mut Vec<PacketData>,
    ) {
        let indicator = (nalu[0] & 0xe0) | H264_FU_A;
        let nal_type = nalu[0] & H264_NAL_TYPE_MASK;
        let mut offset = 1;
        while offset < nalu.len() {
            let end = nalu.len().min(offset + MAX_RTP_PAYLOAD - 2);
            let mut header = nal_type;
            if offset == 1 {
                header |= FU_START;
            }
            let is_end = end == nalu.len();
            if is_end {
                header |= FU_END;
            }
            let mut payload = BytesMut::with_capacity(2 + end - offset);
            payload.put_u8(indicator);
            payload.put_u8(header);
            payload.extend_from_slice(&nalu[offset..end]);
            packets.push(self.rtp_packet(
                payload.freeze(),
                timestamp,
                last_of_frame && is_end,
                key_frame,
            ));
            offset = end;
        }
    }

    /// RFC 7798 section 4.4.2: FU packets.
    fn fragment_h265(
        &mut self,
        nalu: &[u8],
        timestamp: u32,
        last_of_frame: bool,
        key_frame: bool,
        packets: &mut Vec<PacketData>,
    ) {
        let indicator = (nalu[0] & 0x81) | (H265_FU << 1);
        let nal_type = (nalu[0] >> 1) & 0x3f;
        let mut offset = 2;
        while offset < nalu.len() {
            let end = nalu.len().min(offset + MAX_RTP_PAYLOAD - 3);
            let mut header = nal_type;
            if offset == 2 {
                header |= FU_START;
            }
            let is_end = end == nalu.len();
            if is_end {
                header |= FU_END;
            }
            let mut payload = BytesMut::with_capacity(3 + end - offset);
            payload.put_u8(indicator);
            payload.put_u8(nalu[1]);
            payload.put_u8(header);
            payload.extend_from_slice(&nalu[offset..end]);
            packets.push(self.rtp_packet(
                payload.freeze(),
                timestamp,
                last_of_frame && is_end,
                key_frame,
            ));
            offset = end;
        }
    }

    fn rtp_packet(
        &mut self,
        payload: Bytes,
        timestamp: u32,
        marker: bool,
        key_frame: bool,
    ) -> PacketData {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let packet = Packet {
            header: Header {
                version: 2,
                marker,
                sequence_number: sequence,
                timestamp,
                ..Default::default()
            },
            payload,
        };
        // A header without extensions always marshals into its own size.
        let data = packet
            .marshal()
            .map_or_else(|_| Bytes::new(), bytes::BytesMut::freeze);
        // The frame is stated with the packet that ends it.
        PacketData::Video {
            timestamp,
            data,
            keyframe: key_frame && marker,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NalKind {
    RandomAccess,
    ParameterSet,
    Slice,
}

/// The NAL unit type of a NAL unit of H.264 (RFC 6184 section 5.8) or of H.265
/// (RFC 7798 section 4.4.2), or `None` for a unit too short to state one.
fn nal_type(codec: VideoCodec, nalu: &[u8]) -> Option<u8> {
    match codec {
        VideoCodec::H264 => nalu.first().map(|first| first & H264_NAL_TYPE_MASK),
        VideoCodec::H265 => nalu
            .first()
            .zip(nalu.get(1))
            .map(|(first, _)| (first >> 1) & 0x3f),
        // The frames of AV1 are OBUs, which `packetize` hands to `packetize_av1`.
        VideoCodec::AV1 => None,
    }
}

/// The NAL units of a frame, each prefixed by a `length_size` byte big-endian length.
/// NAL units read before a malformed length are kept.
fn length_prefixed_nalus(data: &[u8], length_size: usize) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut offset = 0;
    while data.len().saturating_sub(offset) >= length_size {
        let length = data[offset..offset + length_size]
            .iter()
            .fold(0_usize, |length, byte| (length << 8) | usize::from(*byte));
        offset += length_size;
        match data.get(offset..offset.saturating_add(length)) {
            Some(nalu) if !nalu.is_empty() => {
                nalus.push(nalu);
                offset += length;
            }
            _ => break,
        }
    }
    nalus
}

fn take<'a>(data: &'a [u8], offset: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = offset.checked_add(len)?;
    let slice = data.get(*offset..end)?;
    *offset = end;
    Some(slice)
}

fn take_u8(data: &[u8], offset: &mut usize) -> Option<u8> {
    take(data, offset, 1).map(|bytes| bytes[0])
}

fn take_u16(data: &[u8], offset: &mut usize) -> Option<u16> {
    take(data, offset, 2).map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn take_nalus(
    data: &[u8],
    offset: &mut usize,
    count: usize,
    into: &mut Vec<Bytes>,
    check: impl Fn(&[u8]) -> bool,
) -> Option<()> {
    for _ in 0..count {
        let length = usize::from(take_u16(data, offset)?);
        let nalu = take(data, offset, length)?;
        if !check(nalu) {
            return None;
        }
        into.push(Bytes::copy_from_slice(nalu));
    }
    Some(())
}

/// The NAL unit lengths and parameter sets an AVCDecoderConfigurationRecord states
/// (ISO/IEC 14496-15 section 5.3.3.1).
fn read_avc_config(payload: &[u8]) -> Option<(usize, Vec<Bytes>)> {
    let mut offset = 0;
    let _profile = take(payload, &mut offset, 4)?;
    let nalu_length = usize::from(take_u8(payload, &mut offset)? & 0x03) + 1;
    let sps_count = usize::from(take_u8(payload, &mut offset)? & 0x1f);
    let mut parameter_sets = Vec::new();
    take_nalus(
        payload,
        &mut offset,
        sps_count,
        &mut parameter_sets,
        |nalu| {
            nalu.first()
                .is_some_and(|first| first & H264_NAL_TYPE_MASK == H264_NAL_SPS)
        },
    )?;
    let pps_count = usize::from(take_u8(payload, &mut offset)?);
    take_nalus(
        payload,
        &mut offset,
        pps_count,
        &mut parameter_sets,
        |nalu| {
            nalu.first()
                .is_some_and(|first| first & H264_NAL_TYPE_MASK == H264_NAL_PPS)
        },
    )?;
    (sps_count > 0 && pps_count > 0).then_some((nalu_length, parameter_sets))
}

/// The NAL unit lengths and parameter sets an HEVCDecoderConfigurationRecord states
/// (ISO/IEC 14496-15 section 8.3.3.1).
fn read_hvc_config(payload: &[u8]) -> Option<(usize, Vec<Bytes>)> {
    let mut offset = 0;
    let _profile = take(payload, &mut offset, 21)?;
    let nalu_length = usize::from(take_u8(payload, &mut offset)? & 0x03) + 1;
    let array_count = usize::from(take_u8(payload, &mut offset)?);
    let mut parameter_sets = Vec::new();
    for _ in 0..array_count {
        let array_type = take_u8(payload, &mut offset)? & 0x3f;
        let nal_count = usize::from(take_u16(payload, &mut offset)?);
        let is_parameter_set = matches!(array_type, H265_NAL_VPS | H265_NAL_SPS | H265_NAL_PPS);
        let start = parameter_sets.len();
        take_nalus(payload, &mut offset, nal_count, &mut parameter_sets, |_| {
            true
        })?;
        // A VPS is optional, an SPS and a PPS are not. Parameter sets of other arrays are dropped.
        if !is_parameter_set {
            parameter_sets.truncate(start);
        }
    }
    let has_sps = parameter_sets
        .iter()
        .any(|nalu| (nalu[0] >> 1) & 0x3f == H265_NAL_SPS);
    let has_pps = parameter_sets
        .iter()
        .any(|nalu| (nalu[0] >> 1) & 0x3f == H265_NAL_PPS);
    (has_sps && has_pps).then_some((nalu_length, parameter_sets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::rtp::{codec::av1::Av1Depacketizer, packet::Packet, packetizer::Depacketizer};
    use rtc::shared::marshal::Unmarshal;
    use std::io::Cursor;

    const SPS: [u8; 4] = [0x67, 0x42, 0x00, 0x1f];
    const PPS: [u8; 2] = [0x68, 0xce];
    const IDR: [u8; 6] = [0x65, 1, 2, 3, 4, 5];

    fn avc_config() -> Vec<u8> {
        let mut config = vec![1, 0x42, 0x00, 0x1f, 0xff, 0xe1];
        config.extend_from_slice(&u16::try_from(SPS.len()).unwrap().to_be_bytes());
        config.extend_from_slice(&SPS);
        config.push(1);
        config.extend_from_slice(&u16::try_from(PPS.len()).unwrap().to_be_bytes());
        config.extend_from_slice(&PPS);
        config
    }

    fn frame(nalus: &[&[u8]]) -> Vec<u8> {
        let mut frame = Vec::new();
        for nalu in nalus {
            frame.extend_from_slice(&u32::try_from(nalu.len()).unwrap().to_be_bytes());
            frame.extend_from_slice(nalu);
        }
        frame
    }

    fn unmarshal(packets: &[PacketData]) -> Vec<Packet> {
        packets
            .iter()
            .map(|packet| {
                let PacketData::Video { data, .. } = packet else {
                    panic!("expected a video packet");
                };
                Packet::unmarshal(&mut Cursor::new(&data[..])).expect("packet unmarshals")
            })
            .collect()
    }

    #[test]
    fn keyframe_carries_the_parameter_sets_of_the_sequence_header() {
        let mut packetizer = VideoPacketizer::default();
        assert!(packetizer.packetize(&frame(&[&IDR]), true, 0).is_none());
        assert!(packetizer.read_sequence_header(VideoCodec::H264, &avc_config()));

        let (packets, keyframe) = packetizer
            .packetize(&frame(&[&IDR]), true, 90_000)
            .expect("the frame is packetized");
        assert!(keyframe);
        let packets = unmarshal(&packets);
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].payload, &SPS[..]);
        assert_eq!(packets[1].payload, &PPS[..]);
        assert_eq!(packets[2].payload, &IDR[..]);
        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(packet.header.sequence_number, u16::try_from(index).unwrap());
            assert_eq!(packet.header.timestamp, 90_000);
            assert_eq!(packet.header.marker, index == 2);
            assert_eq!(packet.header.version, 2);
        }

        // A frame that states its parameter sets in band gets no second copy.
        let (packets, _) = packetizer
            .packetize(&frame(&[&SPS, &PPS, &IDR]), true, 180_000)
            .expect("the frame is packetized");
        assert_eq!(unmarshal(&packets).len(), 3);
        let (packets, _) = packetizer
            .packetize(&frame(&[&IDR]), true, 270_000)
            .expect("the frame is packetized");
        assert_eq!(unmarshal(&packets).len(), 3);
    }

    #[test]
    fn large_nal_units_are_fragmented() {
        let mut packetizer = VideoPacketizer::default();
        assert!(packetizer.read_sequence_header(VideoCodec::H264, &avc_config()));
        let nalu: Vec<u8> = std::iter::once(0x41)
            .chain((0..MAX_RTP_PAYLOAD * 2 + 10).map(|_| 0x5a))
            .collect();
        let (packets, keyframe) = packetizer
            .packetize(&frame(&[&nalu]), false, 7)
            .expect("the frame is packetized");
        assert!(!keyframe);
        let packets = unmarshal(&packets);
        assert_eq!(packets.len(), 3);
        for packet in &packets {
            assert!(packet.payload.len() <= MAX_RTP_PAYLOAD);
            assert_eq!(packet.payload[0] & H264_NAL_TYPE_MASK, H264_FU_A);
            assert_eq!(packet.payload[0] & 0xe0, 0x40);
            assert_eq!(packet.payload[1] & H264_NAL_TYPE_MASK, 1);
            assert_eq!(packet.header.timestamp, 7);
        }
        assert_eq!(packets[0].payload[1] & FU_START, FU_START);
        assert_eq!(packets[1].payload[1] & (FU_START | FU_END), 0);
        assert_eq!(packets[2].payload[1] & FU_END, FU_END);
        let reassembled: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.payload[2..].iter().copied())
            .collect();
        assert_eq!(reassembled, nalu[1..]);
        assert!(packets[2].header.marker);
    }

    #[test]
    fn delimiter_and_filler_are_dropped_and_a_malformed_length_ends_the_frame() {
        let mut packetizer = VideoPacketizer::default();
        assert!(packetizer.read_sequence_header(VideoCodec::H264, &avc_config()));
        let aud = [0x09, 0xf0];
        let mut frame = frame(&[&aud, &[0x41, 1, 2, 3]]);
        // A length that runs past the end of the frame.
        frame.extend_from_slice(&[0, 0, 0, 99, 0x41, 9]);
        let (packets, keyframe) = packetizer
            .packetize(&frame, false, 0)
            .expect("the frame is packetized");
        assert!(!keyframe);
        let packets = unmarshal(&packets);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, &[0x41, 1, 2, 3][..]);
    }

    #[test]
    fn hevc_parameter_sets_precede_keyframes() {
        let vps = [0x40, 0x01, 0x0c];
        let sps = [0x42, 0x01, 0x01, 0x60];
        let pps = [0x44, 0x01, 0xc0];
        let mut config = vec![1; 22];
        config[21] = 0x03; // four byte NAL unit lengths
        config.push(3); // three arrays
        for nalu in [&vps[..], &sps[..], &pps[..]] {
            config.push(nalu[0] >> 1);
            config.extend_from_slice(&1_u16.to_be_bytes());
            config.extend_from_slice(&u16::try_from(nalu.len()).unwrap().to_be_bytes());
            config.extend_from_slice(nalu);
        }
        let mut packetizer = VideoPacketizer::default();
        assert!(packetizer.read_sequence_header(VideoCodec::H265, &config));
        let idr = [0x26, 0x01, 0xaa, 0xbb];
        let (packets, keyframe) = packetizer
            .packetize(&frame(&[&idr]), false, 3)
            .expect("the frame is packetized");
        assert!(keyframe, "an IDR NAL unit is a random access point");
        let packets = unmarshal(&packets);
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[0].payload, &vps[..]);
        assert_eq!(packets[1].payload, &sps[..]);
        assert_eq!(packets[2].payload, &pps[..]);
        assert_eq!(packets[3].payload, &idr[..]);

        let large: Vec<u8> = [0x02, 0x01]
            .into_iter()
            .chain((0..MAX_RTP_PAYLOAD * 2).map(|_| 0x33))
            .collect();
        let (packets, keyframe) = packetizer
            .packetize(&frame(&[&large]), false, 4)
            .expect("the frame is packetized");
        assert!(
            !keyframe,
            "a trailing NAL unit of type 1 is not a random access point"
        );
        let packets = unmarshal(&packets);
        assert_eq!(packets.len(), 3);
        for packet in &packets {
            // Neither the start nor the end of the NAL unit.
            assert_eq!(packet.payload[0] & 0x81, 0);
            assert_eq!(packet.payload[0] >> 1, H265_FU);
            assert_eq!(packet.payload[1], 0x01);
            assert_eq!(packet.payload[2] & 0x3f, 1);
        }
        let reassembled: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.payload[3..].iter().copied())
            .collect();
        assert_eq!(reassembled, large[2..]);
    }

    #[test]
    fn a_sequence_header_without_parameter_sets_is_rejected() {
        let mut packetizer = VideoPacketizer::default();
        assert!(!packetizer.read_sequence_header(VideoCodec::H264, &[1, 0x42, 0, 0x1f, 0xff, 0]));
        assert!(packetizer.packetize(&frame(&[&IDR]), true, 0).is_none());
        assert!(!packetizer.read_sequence_header(VideoCodec::H265, &[1; 10]));
        assert!(packetizer.packetize(&frame(&[&IDR]), true, 0).is_none());
        // The record of AV1 states the sequence header among its config OBUs.
        assert!(!packetizer.read_sequence_header(VideoCodec::AV1, &[0x81, 0x08, 0x0c, 0x00]));
        assert!(
            packetizer
                .packetize(&[0x12, 0x00, 0x32, 0x01, 0x20], true, 0)
                .is_none()
        );
    }

    /// The OBUs of video packets, as the depacketizer of a viewer reads them.
    fn obus_of(packets: &[PacketData]) -> Vec<Bytes> {
        let mut depacketizer = Av1Depacketizer::default();
        let mut unit = Vec::new();
        for packet in unmarshal(packets) {
            unit.extend_from_slice(
                &depacketizer
                    .depacketize(&packet.payload)
                    .expect("the payload of a packet of a temporal unit"),
            );
        }
        av1::split_obus(&unit)
    }

    fn obu_kinds(obus: &[Bytes]) -> Vec<u8> {
        obus.iter()
            .map(|obu| av1::parse_obu(obu).expect("an OBU").0)
            .collect()
    }

    #[test]
    fn av1_frames_go_out_as_temporal_units_a_viewer_reads_back() {
        use crate::av1::fixtures::{frame_obu, sequence_header_obu, temporal_unit};

        let sequence_header = sequence_header_obu();
        let (record, ..) = av1::build_av1c(&sequence_header).expect("a sequence header");
        let mut packetizer = VideoPacketizer::default();
        assert!(packetizer.read_sequence_header(VideoCodec::AV1, &record));

        // A key frame that states its sequence header.
        let obus = [sequence_header.clone(), frame_obu(true, 40)];
        let (packets, keyframe) = packetizer
            .packetize(&temporal_unit(&obus), true, 90)
            .expect("the frame is packetized");
        assert!(keyframe);
        assert_eq!(obus_of(&packets), obus);
        assert!(
            packets
                .iter()
                .all(|packet| matches!(packet, PacketData::Video { timestamp: 90, .. }))
        );

        // A key frame that states none gets the one of the record before it.
        let (packets, keyframe) = packetizer
            .packetize(&temporal_unit(&[frame_obu(true, 40)]), true, 180)
            .expect("the frame is packetized");
        assert!(keyframe);
        assert_eq!(
            obu_kinds(&obus_of(&packets)),
            [av1::OBU_SEQUENCE_HEADER, av1::OBU_FRAME]
        );

        // A frame larger than a packet is fragmented, and reads back whole.
        let large = frame_obu(false, MAX_RTP_PAYLOAD * 2);
        let (data, keyframe) = packetizer
            .packetize(&temporal_unit(std::slice::from_ref(&large)), false, 270)
            .expect("the frame is packetized");
        assert!(!keyframe);
        let packets = unmarshal(&data);
        assert!(packets.len() >= 3, "{} packets", packets.len());
        assert!(
            packets[..packets.len() - 1]
                .iter()
                .all(|packet| !packet.header.marker)
                && packets[packets.len() - 1].header.marker,
            "the last packet of a temporal unit is marked"
        );
        assert_eq!(obus_of(&data), [large]);
    }
}
