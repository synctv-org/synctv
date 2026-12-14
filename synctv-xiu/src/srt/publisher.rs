//! Turns what an SRT publisher sends into the frames the stream hub carries.
//!
//! An SRT publisher sends an MPEG-TS. The transport stream is demultiplexed
//! into H.264, H.265 and AAC access units, which become the FLV tag bodies
//! every subscriber of the hub reads: the sequence headers, the frames, and an
//! `onMetaData` that states what the stream says about itself.

use bytes::{BufMut, Bytes, BytesMut};
use indexmap::IndexMap;

use crate::{
    bytesio::bytes_reader::BytesReader,
    flv::amf0::{Amf0ValueType, amf0_writer::Amf0Writer},
    flv::define::{
        self, AvcCodecId, aac_packet_type, avc_packet_type, frame_type, h264_nal_type,
        hevc_nal_type,
    },
    h264::sps::{SpsParser, unescape_rbsp},
    mpegts::{
        define::epsi_stream_type,
        demuxer::{DemuxedEsPacket, TsDemuxer},
    },
    streamhub::define::FrameData,
};

/// Ticks of the MPEG clock per second.
const MPEG_TICKS_PER_SECOND: i64 = 90_000;
const MILLISECONDS_PER_SECOND: i64 = 1_000;
const MICROSECONDS_PER_SECOND: i64 = 1_000_000;
/// Sound samples one AAC frame carries.
const AAC_SAMPLES_PER_FRAME: u32 = 1_024;
/// After this many packets without a video frame, the stream is taken to
/// carry sound only.
const SOUND_ONLY_PACKETS: u8 = 32;
/// After this many packets behind a picture anyone can start decoding at,
/// the stream states itself without waiting for its sound.
const PACKETS_AFTER_KEYFRAME: u8 = 8;

const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// The parameter sets of an H.264 track.
#[derive(Default)]
struct AvcTrack {
    sps: Vec<Bytes>,
    pps: Vec<Bytes>,
}

/// The parameter sets of an H.265 track.
#[derive(Default)]
struct HevcTrack {
    vps: Vec<Bytes>,
    sps: Vec<Bytes>,
    pps: Vec<Bytes>,
}

enum VideoTrack {
    Avc(AvcTrack),
    Hevc(HevcTrack),
}

/// The format an AAC stream states in the header of each of its frames.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AdtsFormat {
    /// The audio object type, one above the profile of the header.
    object_type: u8,
    sampling_frequency_index: u8,
    channel_config: u8,
}

struct AacTrack {
    format: AdtsFormat,
    /// Where the frame after the last one plays, on the timeline of the stream.
    next_position: i64,
}

/// The timeline of a stream, in microseconds from where it starts. A stream
/// that states timestamps starts at the first of them, one that states none
/// at its first payload.
#[derive(Default)]
struct Timeline {
    /// Where the clock of the stream stood, in microseconds, when it started.
    origin_us: Option<i64>,
    /// The time of the payload that was there when the stream started. The
    /// times of payloads count microseconds without wrapping.
    origin_payload_us: Option<u64>,
}

impl Timeline {
    /// Notes the time of the first payload of the stream.
    fn first_payload(&mut self, time_us: u64) {
        self.origin_payload_us.get_or_insert(time_us);
    }

    /// Where a payload of the stream sits on its timeline.
    fn payload_position(&self, time_us: u64) -> i64 {
        let origin = self.origin_payload_us.unwrap_or(time_us);
        i64::try_from(time_us.saturating_sub(origin)).unwrap_or(i64::MAX)
    }

    /// Where a timestamp of the stream, in ticks of the MPEG clock, sits on
    /// its timeline. It arrives in a payload at `time_us`.
    fn timestamp_position(&mut self, ticks: i64, time_us: u64) -> i64 {
        let micros = i128::from(ticks) * i128::from(MICROSECONDS_PER_SECOND)
            / i128::from(MPEG_TICKS_PER_SECOND);
        let Ok(micros) = i64::try_from(micros) else {
            return 0;
        };
        if self.origin_us.is_none() {
            self.origin_us = Some(micros);
            self.origin_payload_us = Some(time_us);
        }
        micros - self.origin_us.unwrap_or(micros)
    }

    /// The milliseconds of a position on the timeline, for a tag.
    fn millis(position: i64) -> u32 {
        u32::try_from(position.max(0) / MILLISECONDS_PER_SECOND).unwrap_or(u32::MAX)
    }
}

/// What the stream says about its video, once its sequence header arrived.
#[derive(Clone, Copy)]
struct VideoDescription {
    codec_id: u8,
    width: u32,
    height: u32,
}

/// Demultiplexes the MPEG-TS of an SRT publisher into the frames of the hub.
#[derive(Default)]
pub(crate) struct SrtPublisher {
    demuxer: TsDemuxer,
    elementary_streams: Vec<DemuxedEsPacket>,
    timeline: Timeline,
    video: Option<VideoTrack>,
    aac: Option<AacTrack>,
    video_description: Option<VideoDescription>,
    audio_description: Option<AdtsFormat>,
    /// Whether the metadata of the stream went out.
    described: bool,
    /// Whether a picture anyone can start decoding at went out, and after
    /// how many packets of the stream.
    keyframe_seen: bool,
    keyframe_packet: u8,
    packets: u8,
    unsupported_stream_type: Option<u8>,
}

impl SrtPublisher {
    /// Feeds one payload of the publisher, which the stream places at
    /// `time_us` microseconds, and appends the frames it carried.
    pub(crate) fn push(&mut self, time_us: u64, chunk: &[u8], frames: &mut Vec<FrameData>) {
        self.timeline.first_payload(time_us);
        self.demuxer.push(chunk, &mut self.elementary_streams);
        self.drain_elementary_streams(time_us, frames);
    }

    /// Appends the frames the last payloads still held back.
    pub(crate) fn flush(&mut self, time_us: u64, frames: &mut Vec<FrameData>) {
        self.demuxer.flush(&mut self.elementary_streams);
        self.drain_elementary_streams(time_us, frames);
    }

    fn drain_elementary_streams(&mut self, time_us: u64, frames: &mut Vec<FrameData>) {
        for stream in std::mem::take(&mut self.elementary_streams) {
            self.on_elementary_stream(&stream, time_us, frames);
        }
    }

    fn on_elementary_stream(
        &mut self,
        stream: &DemuxedEsPacket,
        time_us: u64,
        frames: &mut Vec<FrameData>,
    ) {
        self.packets = self.packets.saturating_add(1);
        match stream.stream_type {
            epsi_stream_type::PSI_STREAM_H264 => self.on_avc(stream, time_us, frames),
            epsi_stream_type::PSI_STREAM_HEVC => self.on_hevc(stream, time_us, frames),
            epsi_stream_type::PSI_STREAM_AAC | epsi_stream_type::PSI_STREAM_MPEG4_AAC => {
                self.on_aac(stream, time_us, frames);
            }
            stream_type => {
                if self.unsupported_stream_type != Some(stream_type) {
                    self.unsupported_stream_type = Some(stream_type);
                    tracing::info!("SRT: a stream of MPEG-TS type {stream_type} is passed over");
                }
            }
        }
        self.describe_when_ready(time_us, frames);
    }

    /// States the stream once it said enough about itself: a picture anyone
    /// can start decoding at went out, and the sound stated its format or a
    /// few packets followed without any. A stream that shows no picture
    /// states its sound on its own.
    fn describe_when_ready(&mut self, time_us: u64, frames: &mut Vec<FrameData>) {
        if self.described {
            return;
        }
        let after_keyframe = self.packets.saturating_sub(self.keyframe_packet);
        let picture_described = self.keyframe_seen
            && (self.audio_description.is_some() || after_keyframe >= PACKETS_AFTER_KEYFRAME);
        let sound_alone = !self.keyframe_seen && self.packets >= SOUND_ONLY_PACKETS;
        if picture_described || sound_alone {
            let now = self.timeline.payload_position(time_us);
            self.describe(Timeline::millis(now), frames);
        }
    }

    /// The decoding time of a packet in milliseconds, and how far its
    /// presentation follows it.
    fn times(&mut self, stream: &DemuxedEsPacket, time_us: u64) -> (u32, u32) {
        let (decoding, presentation) = self.positions(stream, time_us);
        let decoding_ms = Timeline::millis(decoding);
        let presentation_ms = Timeline::millis(presentation);
        (decoding_ms, presentation_ms.saturating_sub(decoding_ms))
    }

    /// Where a packet decodes and shows on the timeline of the stream, in
    /// microseconds. A packet that states no time sits where its payload is.
    fn positions(&mut self, stream: &DemuxedEsPacket, time_us: u64) -> (i64, i64) {
        if let Some(decoding) = stream.dts_90k.or(stream.pts_90k) {
            let decoding = self.timeline.timestamp_position(decoding, time_us);
            let presentation = stream.pts_90k.map_or(decoding, |ticks| {
                self.timeline.timestamp_position(ticks, time_us)
            });
            (decoding, presentation)
        } else {
            let position = self.timeline.payload_position(time_us);
            (position, position)
        }
    }

    fn on_avc(&mut self, stream: &DemuxedEsPacket, time_us: u64, frames: &mut Vec<FrameData>) {
        let (timestamp, composition) = self.times(stream, time_us);
        if !matches!(self.video, Some(VideoTrack::Avc(_))) {
            self.video = Some(VideoTrack::Avc(AvcTrack::default()));
        }
        let Some(VideoTrack::Avc(track)) = &mut self.video else {
            return;
        };

        let mut sps = Vec::new();
        let mut pps = Vec::new();
        let mut units = Vec::new();
        let mut keyframe = false;
        for unit in annexb_nalus(&stream.payload) {
            let Some(&head) = unit.first() else {
                continue;
            };
            match head & 0x1F {
                h264_nal_type::H264_NAL_SPS => sps.push(unit),
                h264_nal_type::H264_NAL_PPS => pps.push(unit),
                h264_nal_type::H264_NAL_AUD | h264_nal_type::H264_NAL_FILLER => {}
                h264_nal_type::H264_NAL_IDR => {
                    keyframe = true;
                    units.push(unit);
                }
                _ => units.push(unit),
            }
        }

        // Encoders state the parameter sets again in front of every picture
        // anyone can start decoding at. They go out when they change.
        let mut header = None;
        let mut dimensions = None;
        if (!sps.is_empty() && sps != track.sps) || (!pps.is_empty() && pps != track.pps) {
            if !sps.is_empty() {
                track.sps = sps;
            }
            if !pps.is_empty() {
                track.pps = pps;
            }
            header = avc_sequence_header(&track.sps, &track.pps);
            if header.is_some() && self.video_description.is_none() {
                dimensions = avc_dimensions(&track.sps);
            }
        }
        let access_unit = (!units.is_empty())
            .then(|| length_prefixed(&units))
            .flatten();

        if let Some((width, height)) = dimensions {
            self.video_description = Some(VideoDescription {
                codec_id: AvcCodecId::H264 as u8,
                width,
                height,
            });
        }
        self.emit_video(
            keyframe,
            timestamp,
            header,
            access_unit.map(|data| {
                video_tag_body(
                    AvcCodecId::H264 as u8,
                    keyframe,
                    avc_packet_type::AVC_NALU,
                    composition,
                    &data,
                )
            }),
            frames,
        );
    }

    fn on_hevc(&mut self, stream: &DemuxedEsPacket, time_us: u64, frames: &mut Vec<FrameData>) {
        let (timestamp, composition) = self.times(stream, time_us);
        if !matches!(self.video, Some(VideoTrack::Hevc(_))) {
            self.video = Some(VideoTrack::Hevc(HevcTrack::default()));
        }
        let Some(VideoTrack::Hevc(track)) = &mut self.video else {
            return;
        };

        let mut vps = Vec::new();
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        let mut units = Vec::new();
        let mut keyframe = false;
        for unit in annexb_nalus(&stream.payload) {
            let Some(&head) = unit.first() else {
                continue;
            };
            // H.265 states the type of a NAL unit in six bits that start at
            // the second one.
            match (head >> 1) & 0x3F {
                hevc_nal_type::HEVC_NAL_VPS => vps.push(unit),
                hevc_nal_type::HEVC_NAL_SPS => sps.push(unit),
                hevc_nal_type::HEVC_NAL_PPS => pps.push(unit),
                hevc_nal_type::HEVC_NAL_AUD | hevc_nal_type::HEVC_NAL_FILLER => {}
                // A picture anyone can start decoding at.
                16..=21 => {
                    keyframe = true;
                    units.push(unit);
                }
                _ => units.push(unit),
            }
        }

        let mut header = None;
        let mut description = None;
        if (!vps.is_empty() && vps != track.vps)
            || (!sps.is_empty() && sps != track.sps)
            || (!pps.is_empty() && pps != track.pps)
        {
            if !vps.is_empty() {
                track.vps = vps;
            }
            if !sps.is_empty() {
                track.sps = sps;
            }
            if !pps.is_empty() {
                track.pps = pps;
            }
            if let Some((sequence_header, format)) =
                hevc_sequence_header(&track.vps, &track.sps, &track.pps)
            {
                header = Some(sequence_header);
                if format.width > 0 && format.height > 0 {
                    description = Some(VideoDescription {
                        codec_id: AvcCodecId::HEVC as u8,
                        width: format.width,
                        height: format.height,
                    });
                }
            }
        }
        let access_unit = (!units.is_empty())
            .then(|| length_prefixed(&units))
            .flatten();

        if description.is_some() {
            self.video_description = description;
        }
        self.emit_video(
            keyframe,
            timestamp,
            header,
            access_unit.map(|data| {
                video_tag_body(
                    AvcCodecId::HEVC as u8,
                    keyframe,
                    avc_packet_type::AVC_NALU,
                    composition,
                    &data,
                )
            }),
            frames,
        );
    }

    /// Sends the sequence header of a picture anyone can start decoding at,
    /// with the metadata of the stream in front of it, then the picture.
    fn emit_video(
        &mut self,
        keyframe: bool,
        timestamp: u32,
        header: Option<Bytes>,
        access_unit: Option<Bytes>,
        frames: &mut Vec<FrameData>,
    ) {
        if keyframe {
            self.keyframe_seen = true;
            self.keyframe_packet = self.packets;
            // The sound usually states its format first. Then the stream is
            // stated in front of the picture; otherwise a few packets later.
            if self.audio_description.is_some() {
                self.describe(timestamp, frames);
            }
        }
        if let Some(header) = header {
            frames.push(FrameData::Video {
                timestamp,
                data: header,
            });
        }
        if let Some(access_unit) = access_unit {
            frames.push(FrameData::Video {
                timestamp,
                data: access_unit,
            });
        }
    }

    /// A payload states one time for all the frames in it. The frames after
    /// the first follow the one before by the sound each of them carries, so
    /// that the clock of the sound stays whole when a payload loses its time.
    fn on_aac(&mut self, stream: &DemuxedEsPacket, time_us: u64, frames: &mut Vec<FrameData>) {
        let mut position = match stream.dts_90k.or(stream.pts_90k) {
            Some(ticks) => self.timeline.timestamp_position(ticks, time_us),
            None => self.aac.as_ref().map_or_else(
                || self.timeline.payload_position(time_us),
                |track| track.next_position,
            ),
        };

        let mut rest = stream.payload.as_ref();
        while let Some(frame) = adts_frame(rest) {
            rest = frame.rest;
            if self
                .aac
                .as_ref()
                .is_none_or(|track| track.format != frame.format)
            {
                let Some(header) = aac_sequence_header(frame.format) else {
                    return;
                };
                self.aac = Some(AacTrack {
                    format: frame.format,
                    next_position: position,
                });
                self.audio_description = Some(frame.format);
                frames.push(FrameData::Audio {
                    timestamp: Timeline::millis(position),
                    data: header,
                });
            }
            frames.push(FrameData::Audio {
                timestamp: Timeline::millis(position),
                data: audio_tag_body(frame.format, aac_packet_type::AAC_RAW, frame.samples),
            });
            let Some(sample_rate) = AAC_SAMPLE_RATES
                .get(usize::from(frame.format.sampling_frequency_index))
                .copied()
                .filter(|rate| *rate > 0)
            else {
                return;
            };
            position +=
                i64::from(AAC_SAMPLES_PER_FRAME) * MICROSECONDS_PER_SECOND / i64::from(sample_rate);
            if let Some(track) = &mut self.aac {
                track.next_position = position;
            }
        }
    }

    /// States what the stream says about itself, once, before the frame at
    /// `timestamp`.
    fn describe(&mut self, timestamp: u32, frames: &mut Vec<FrameData>) {
        if self.described {
            return;
        }
        let video = self.video_description;
        let audio = self.audio_description;
        if video.is_none() && audio.is_none() {
            return;
        }
        self.described = true;

        let mut properties = IndexMap::new();
        if let Some(video) = video {
            properties.insert(
                "width".to_string(),
                Amf0ValueType::Number(f64::from(video.width)),
            );
            properties.insert(
                "height".to_string(),
                Amf0ValueType::Number(f64::from(video.height)),
            );
            properties.insert(
                "videocodecid".to_string(),
                Amf0ValueType::Number(f64::from(video.codec_id)),
            );
        }
        if let Some(audio) = audio {
            let sample_rate = AAC_SAMPLE_RATES
                .get(usize::from(audio.sampling_frequency_index))
                .copied()
                .unwrap_or_default();
            properties.insert(
                "audiosamplerate".to_string(),
                Amf0ValueType::Number(f64::from(sample_rate)),
            );
            properties.insert(
                "stereo".to_string(),
                Amf0ValueType::Boolean(audio.channel_config >= 2),
            );
            properties.insert(
                "audiocodecid".to_string(),
                Amf0ValueType::Number(f64::from(define::SoundFormat::AAC as u8)),
            );
        }

        let mut writer = Amf0Writer::new();
        let name = "@setDataFrame".to_string();
        if writer.write_string(&name).is_err()
            || writer.write_string(&"onMetaData".to_string()).is_err()
            || writer.write_eacm_array(&properties).is_err()
        {
            return;
        }
        frames.push(FrameData::MetaData {
            timestamp,
            data: writer.extract_current_bytes().freeze(),
        });
    }
}

/// The body of a video tag: the kind of frame, its codec, how far its
/// presentation follows its decoding, and the data of the codec.
fn video_tag_body(
    codec_id: u8,
    keyframe: bool,
    packet_type: u8,
    composition_ms: u32,
    payload: &[u8],
) -> Bytes {
    let frame_kind = if keyframe {
        frame_type::KEY_FRAME
    } else {
        frame_type::INTER_FRAME
    };
    let mut body = BytesMut::with_capacity(5 + payload.len());
    body.put_u8((frame_kind << 4) | codec_id);
    body.put_u8(packet_type);
    body.extend_from_slice(&(composition_ms & 0xFF_FFFF).to_be_bytes()[1..]);
    body.extend_from_slice(payload);
    body.freeze()
}

/// The body of an audio tag of the AAC sound an ADTS header describes.
fn audio_tag_body(format: AdtsFormat, packet_type: u8, payload: &[u8]) -> Bytes {
    // 0 stands for 5.5 kHz, and 3 for 44 kHz, the highest rate FLV names.
    let sound_rate = match format.sampling_frequency_index {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    };
    let flags = ((define::SoundFormat::AAC as u8) << 4)
        | (sound_rate << 2)
        | (1 << 1)
        | u8::from(format.channel_config >= 2);
    let mut body = BytesMut::with_capacity(2 + payload.len());
    body.put_u8(flags);
    body.put_u8(packet_type);
    body.extend_from_slice(payload);
    body.freeze()
}

/// The NAL units with a four-byte length in front of each, as FLV carries
/// them.
fn length_prefixed(units: &[Bytes]) -> Option<Bytes> {
    let total = units
        .iter()
        .try_fold(0_usize, |sum, unit| sum.checked_add(4 + unit.len()))?;
    let mut payload = BytesMut::with_capacity(total);
    for unit in units {
        payload.put_u32(u32::try_from(unit.len()).ok()?);
        payload.extend_from_slice(unit);
    }
    Some(payload.freeze())
}

/// The decoder configuration record of H.264 from its sequence and picture
/// parameter sets, in a sequence header tag.
fn avc_sequence_header(sps: &[Bytes], pps: &[Bytes]) -> Option<Bytes> {
    let first = sps.first()?;
    if first.len() < 4 || pps.is_empty() {
        return None;
    }
    let mut record = BytesMut::with_capacity(8 + sps.iter().map(Bytes::len).sum::<usize>());
    record.extend_from_slice(&[1, first[1], first[2], first[3], 0xFF]);
    record.put_u8(0xE0 | u8::try_from(sps.len()).ok()?);
    for set in sps {
        record.put_u16(u16::try_from(set.len()).ok()?);
        record.extend_from_slice(set);
    }
    record.put_u8(u8::try_from(pps.len()).ok()?);
    for set in pps {
        record.put_u16(u16::try_from(set.len()).ok()?);
        record.extend_from_slice(set);
    }
    Some(video_tag_body(
        AvcCodecId::H264 as u8,
        true,
        avc_packet_type::AVC_SEQHDR,
        0,
        &record,
    ))
}

/// What an H.265 sequence parameter set states about its pictures.
#[derive(Clone, Copy, Debug, Default)]
struct HevcFormat {
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    width: u32,
    height: u32,
}

/// The width and height an H.264 sequence parameter set states.
fn avc_dimensions(sps: &[Bytes]) -> Option<(u32, u32)> {
    let set = sps.first()?;
    let mut parser = SpsParser::new(BytesReader::new(BytesMut::from(set.get(1..)?)));
    parser.parse().ok()
}

/// The decoder configuration record of H.265 from its video, sequence and
/// picture parameter sets, in a sequence header tag.
fn hevc_sequence_header(
    vps: &[Bytes],
    sps: &[Bytes],
    pps: &[Bytes],
) -> Option<(Bytes, HevcFormat)> {
    let set = sps.first()?;
    let format = HevcFormat::read(set);
    let mut record = BytesMut::with_capacity(
        23 + vps
            .iter()
            .chain(sps)
            .chain(pps)
            .map(Bytes::len)
            .sum::<usize>(),
    );
    record.put_u8(1);
    record.extend_from_slice(&hevc_profile_tier_level(
        vps.first().map(|bytes| &bytes[..]),
        set,
    ));
    record.extend_from_slice(&[
        0xF0,
        0x00,
        0xFC,
        0xFC | (format.chroma_format_idc & 0x03),
        0xF8 | (format.bit_depth_luma_minus8 & 0x07),
        0xF8 | (format.bit_depth_chroma_minus8 & 0x07),
        0,
        0,
        0x0F,
    ]);
    // Three arrays follow, one for each kind of parameter set.
    record.put_u8(3);
    for (unit_type, sets) in [
        (hevc_nal_type::HEVC_NAL_VPS, vps),
        (hevc_nal_type::HEVC_NAL_SPS, sps),
        (hevc_nal_type::HEVC_NAL_PPS, pps),
    ] {
        record.put_u8(0x80 | unit_type);
        record.put_u16(u16::try_from(sets.len()).ok()?);
        for set in sets {
            record.put_u16(u16::try_from(set.len()).ok()?);
            record.extend_from_slice(set);
        }
    }
    Some((
        video_tag_body(
            AvcCodecId::HEVC as u8,
            true,
            avc_packet_type::AVC_SEQHDR,
            0,
            &record,
        ),
        format,
    ))
}

/// The profile, tier and level of an H.265 stream. A video parameter set
/// states it after its header and identifiers, and so does a sequence
/// parameter set after its header and the byte of its identifiers.
fn hevc_profile_tier_level(vps: Option<&[u8]>, sps: &[u8]) -> [u8; 12] {
    const MAIN_PROFILE: [u8; 12] = [0x01, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let stated = |set: &[u8], from: usize| -> Option<[u8; 12]> {
        let rbsp = unescape_rbsp(set.get(2..)?);
        rbsp.get(from..from + 12)?.try_into().ok()
    };
    vps.filter(|vps| vps.first() == Some(&0x40))
        .and_then(|vps| stated(vps, 4))
        .or_else(|| stated(sps, 1))
        .unwrap_or(MAIN_PROFILE)
}

impl HevcFormat {
    /// Reads the format out of a sequence parameter set. A set the reader
    /// cannot follow leaves the format of Main profile pictures.
    fn read(sps: &[u8]) -> Self {
        let main_profile = Self {
            chroma_format_idc: 1,
            ..Self::default()
        };
        let Some(rbsp) = sps.get(2..) else {
            return main_profile;
        };
        let rbsp = unescape_rbsp(rbsp);
        let mut bits = BitCursor::new(&rbsp);
        (|| {
            // The identifiers of the set, then what the video parameter set
            // states about the stream.
            bits.bits(8)?;
            bits.skip(96)?;
            bits.ue()?;
            let chroma_format_idc = bits.ue()?;
            if chroma_format_idc == 3 {
                bits.bits(1)?;
            }
            let width = bits.ue()?;
            let height = bits.ue()?;
            // The samples at the edges of a picture may be left out of what shows.
            let (width, height) = if bits.bits(1)? == 1 {
                let left = bits.ue()?;
                let right = bits.ue()?;
                let top = bits.ue()?;
                let bottom = bits.ue()?;
                let (sub_width, sub_height): (u32, u32) = match chroma_format_idc {
                    0 | 3 => (1, 1),
                    2 => (2, 1),
                    _ => (2, 2),
                };
                (
                    width.checked_sub(sub_width.checked_mul(left.checked_add(right)?)?)?,
                    height.checked_sub(sub_height.checked_mul(top.checked_add(bottom)?)?)?,
                )
            } else {
                (width, height)
            };
            let luma = u8::try_from(bits.ue()?).ok();
            let chroma = u8::try_from(bits.ue()?).ok();
            Some(Self {
                chroma_format_idc: u8::try_from(chroma_format_idc).unwrap_or_default() & 0x03,
                bit_depth_luma_minus8: luma? & 0x07,
                bit_depth_chroma_minus8: chroma? & 0x07,
                width,
                height,
            })
        })()
        .unwrap_or(main_profile)
    }
}

/// Reads the bits of a parameter set from its most significant bit.
struct BitCursor<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitCursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.position += count;
        (self.position <= self.data.len() * 8).then_some(())
    }

    fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0_u32;
        for _ in 0..count {
            let byte = *self.data.get(self.position / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.position % 8)) & 1);
            self.position += 1;
        }
        Some(value)
    }

    /// An Exp-Golomb coded unsigned integer.
    fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0;
        while self.bits(1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 20 {
                return None;
            }
        }
        Some((1 << leading_zeros) - 1 + self.bits(leading_zeros)?)
    }
}

/// Splits an Annex B byte string into its NAL units.
fn annexb_nalus(data: &[u8]) -> Vec<Bytes> {
    let mut units = Vec::new();
    let mut unit_start = None;
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..index + 3] == [0, 0, 1] {
            if let Some(start) = unit_start {
                units.push(Bytes::copy_from_slice(nal_unit(data, start, index)));
            }
            unit_start = Some(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    if let Some(start) = unit_start
        && start < data.len()
    {
        units.push(Bytes::copy_from_slice(&data[start..]));
    }
    units
}

/// The NAL unit that ends where the next one starts. A zero right in front
/// of a start code belongs to a start code of four bytes.
fn nal_unit(data: &[u8], start: usize, end: usize) -> &[u8] {
    let end = if end > start && data[end - 1] == 0 {
        end - 1
    } else {
        end
    };
    &data[start..end]
}

/// One AAC frame of an ADTS byte stream.
struct AdtsFrame<'a> {
    format: AdtsFormat,
    samples: &'a [u8],
    rest: &'a [u8],
}

/// Reads the first AAC frame of an ADTS byte stream.
fn adts_frame(data: &[u8]) -> Option<AdtsFrame<'_>> {
    let header = data.get(..7)?;
    // The sync word, no layer, and the CRC may be there or not.
    if header[0] != 0xFF || header[1] & 0xF6 != 0xF0 {
        return None;
    }
    let format = AdtsFormat {
        object_type: (header[2] >> 6) + 1,
        sampling_frequency_index: (header[2] >> 2) & 0x0F,
        channel_config: ((header[2] & 0x01) << 2) | (header[3] >> 6),
    };
    let frame_length = usize::from(header[3] & 0x03) << 11
        | usize::from(header[4]) << 3
        | usize::from(header[5] >> 5);
    let header_length = if header[1] & 0x01 == 1 { 7 } else { 9 };
    let frame = data.get(..frame_length)?;
    if frame_length < header_length
        || format.channel_config == 0
        || usize::from(format.sampling_frequency_index) >= AAC_SAMPLE_RATES.len()
    {
        return None;
    }
    Some(AdtsFrame {
        format,
        samples: &frame[header_length..],
        rest: &data[frame_length..],
    })
}

/// The AudioSpecificConfig of an AAC stream in a sequence header tag.
fn aac_sequence_header(format: AdtsFormat) -> Option<Bytes> {
    if format.object_type >= 31 || format.sampling_frequency_index == 15 {
        return None;
    }
    let config = [
        (format.object_type << 3) | (format.sampling_frequency_index >> 1),
        ((format.sampling_frequency_index & 1) << 7) | (format.channel_config << 3),
    ];
    Some(audio_tag_body(format, aac_packet_type::AAC_SEQHDR, &config))
}
#[cfg(test)]
mod tests {
    use super::*;
    /// What ffmpeg's muxer writes for a 320x240 picture in H.264 and AAC.
    const H264_AAC_TS: &[u8] = include_bytes!("../../tests/data/publish_h264_aac.ts");
    /// The same picture in H.265 and AAC.
    const HEVC_AAC_TS: &[u8] = include_bytes!("../../tests/data/publish_hevc_aac.ts");
    use crate::bytesio::bytes_reader::BytesReader;
    use crate::flv::amf0::amf0_reader::Amf0Reader;
    use crate::flv::mpeg4_aac::Mpeg4AacProcessor;
    use crate::flv::mpeg4_avc::Mpeg4AvcProcessor;
    use crate::flv::mpeg4_hevc::Mpeg4HevcProcessor;
    use crate::rtmp::session::common::RtmpStreamHandler;
    use crate::streamhub::define::TStreamHandler;

    /// The payload size SRT negotiates for a path over IPv4.
    const PAYLOAD: usize = 1316;

    /// Feeds a transport stream to a publisher the way its payloads arrive,
    /// in slices that do not line up with its packets.
    fn publish(transport_stream: &[u8]) -> Vec<FrameData> {
        let mut publisher = SrtPublisher::default();
        let mut frames = Vec::new();
        let mut now = 0;
        for (index, chunk) in transport_stream.chunks(PAYLOAD / 3).enumerate() {
            now = index as u64 * 2_500;
            publisher.push(now, chunk, &mut frames);
        }
        publisher.flush(now, &mut frames);
        frames
    }

    fn metadata(frames: &[FrameData]) -> Vec<(u32, &[u8])> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                FrameData::MetaData { timestamp, data } => Some((*timestamp, data.as_ref())),
                _ => None,
            })
            .collect()
    }

    fn video(frames: &[FrameData]) -> Vec<(u32, &[u8])> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                FrameData::Video { timestamp, data } => Some((*timestamp, data.as_ref())),
                _ => None,
            })
            .collect()
    }

    fn audio(frames: &[FrameData]) -> Vec<(u32, &[u8])> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                FrameData::Audio { timestamp, data } => Some((*timestamp, data.as_ref())),
                _ => None,
            })
            .collect()
    }

    /// The fields of the one `onMetaData` of a stream.
    fn described(frames: &[FrameData]) -> IndexMap<String, Amf0ValueType> {
        let metadata = metadata(frames);
        assert_eq!(metadata.len(), 1, "the stream states itself once");
        let values = Amf0Reader::new(BytesReader::new(BytesMut::from(metadata[0].1)))
            .read_all()
            .expect("the metadata reads back");
        assert_eq!(
            values[0],
            Amf0ValueType::UTF8String("@setDataFrame".to_string())
        );
        assert_eq!(
            values[1],
            Amf0ValueType::UTF8String("onMetaData".to_string())
        );
        let (Amf0ValueType::EcmaArray(fields) | Amf0ValueType::Object(fields)) = &values[2] else {
            panic!("the metadata carries its fields in a map");
        };
        fields.clone()
    }

    fn number(fields: &IndexMap<String, Amf0ValueType>, key: &str) -> f64 {
        let Amf0ValueType::Number(value) = fields.get(key).expect("the field is stated") else {
            panic!("the field {key} is a number");
        };
        *value
    }

    /// Checks that every NAL unit of a frame carries its length in front of
    /// it, and returns their types.
    fn nal_types(frame: &[u8]) -> Vec<u8> {
        let mut reader = BytesReader::new(BytesMut::from(&frame[5..]));
        let mut types = Vec::new();
        while !reader.is_empty() {
            let size = usize::try_from(
                reader
                    .read_u32::<byteorder::BigEndian>()
                    .expect("a NAL length"),
            )
            .expect("a size");
            let unit = reader.read_bytes(size).expect("a NAL unit");
            types.push(unit[0]);
        }
        types
    }

    /// Feeds the frames to the cache a publisher of the hub keeps.
    fn cache_takes(frames: &[FrameData]) {
        let handler = RtmpStreamHandler::new();
        for frame in frames {
            handler
                .save_frame_data(frame)
                .expect("the cache of the hub takes the frame");
        }
    }

    /// One ADTS frame of AAC LC in stereo at the sample rate of `index`
    /// (3 is 48 kHz, 4 is 44.1 kHz), around `sound`.
    fn adts(index: u8, sound: &[u8]) -> Vec<u8> {
        let length = 7 + sound.len();
        let mut adts = vec![
            0xFF,
            0xF1,
            (1 << 6) | (index << 2),
            (2 << 6) | u8::try_from(length >> 11).expect("a short frame"),
            u8::try_from(length >> 3).expect("a short frame"),
            (u8::try_from(length & 0x07).expect("a short frame") << 5) | 0x1F,
            0xFC,
        ];
        adts.extend_from_slice(sound);
        adts
    }

    /// A payload of sound on its own PID, stating the time of its first frame
    /// in ticks of the MPEG clock, if it states any.
    fn sound_payload(ticks: Option<i64>, index: u8, frames: usize) -> DemuxedEsPacket {
        let sound = (0..frames)
            .map(|n| {
                let byte = u8::try_from(n).expect("a short test");
                adts(index, &[0x21, byte, 0x03])
            })
            .collect::<Vec<_>>()
            .concat();
        DemuxedEsPacket {
            pid: 257,
            stream_type: epsi_stream_type::PSI_STREAM_AAC,
            pts_90k: ticks,
            dts_90k: ticks,
            is_random_access: false,
            payload: Bytes::from(sound),
        }
    }

    #[test]
    fn h264_and_aac_become_the_frames_of_the_hub() {
        let frames = publish(H264_AAC_TS);
        let fields = described(&frames);
        assert_eq!(number(&fields, "width"), 320.0);
        assert_eq!(number(&fields, "height"), 240.0);
        assert_eq!(number(&fields, "videocodecid"), 7.0);
        assert_eq!(number(&fields, "audiosamplerate"), 44_100.0);
        assert_eq!(fields["stereo"], Amf0ValueType::Boolean(true));
        assert_eq!(number(&fields, "audiocodecid"), 10.0);

        let video = video(&frames);
        assert_eq!(&video[0].1[..2], &[0x17, avc_packet_type::AVC_SEQHDR]);
        let mut avc = Mpeg4AvcProcessor::default();
        avc.decoder_configuration_record_load(&mut BytesReader::new(BytesMut::from(
            &video[0].1[5..],
        )))
        .expect("the sequence header reads back");
        assert_eq!((avc.mpeg4_avc.width, avc.mpeg4_avc.height), (320, 240));
        // ffmpeg states the parameter sets again in front of every picture
        // anyone can start decoding at. They go out once.
        assert_eq!(
            video
                .iter()
                .filter(|(_, data)| data[1] == avc_packet_type::AVC_SEQHDR)
                .count(),
            1
        );

        let pictures = &video[1..];
        // 1.2 seconds at 15 pictures a second.
        assert!((17..=18).contains(&pictures.len()), "{}", pictures.len());
        let keyframes = pictures
            .iter()
            .filter(|(_, data)| data[0] & 0xF0 == frame_type::KEY_FRAME << 4)
            .count();
        assert_eq!(keyframes, 2, "a picture anyone can start at each 15");
        assert!(pictures[0].1[0] == 0x17 && pictures[15].1[0] == 0x17);
        for (_, data) in &pictures[..15] {
            assert_eq!(data[1], avc_packet_type::AVC_NALU);
        }
        // The stream reorders pictures: the ones that show late carry their
        // offset from the time they decode, and shown in that order they
        // follow each other fifteen to the second.
        let mut shown = pictures[..15]
            .iter()
            .map(|(timestamp, data)| {
                let offset = <[u8; 3]>::try_from(&data[2..5]).expect("an offset of three bytes");
                timestamp
                    + (u32::from(offset[0]) << 16
                        | u32::from(offset[1]) << 8
                        | u32::from(offset[2]))
            })
            .collect::<Vec<_>>();
        shown.sort_unstable();
        assert!(
            shown
                .windows(2)
                .all(|pair| (66..=67).contains(&(pair[1] - pair[0]))),
            "{shown:?}"
        );
        assert!(
            pictures.windows(2).all(|pair| pair[0].0 <= pair[1].0),
            "pictures go out as they decode"
        );
        // x264 states its settings in front of the first picture.
        assert!(
            nal_types(pictures[0].1)
                .iter()
                .any(|head| head & 0x1F == h264_nal_type::H264_NAL_IDR)
        );

        let audio = audio(&frames);
        assert_eq!(&audio[0].1[..2], &[0xAF, aac_packet_type::AAC_SEQHDR]);
        let mut aac = Mpeg4AacProcessor::new();
        aac.extend_data(&BytesMut::from(&audio[0].1[2..]))
            .expect("the sequence header reads back")
            .audio_specific_config_load()
            .expect("the configuration reads back");
        assert_eq!(aac.mpeg4_aac.object_type, 2);
        assert_eq!(aac.mpeg4_aac.sampling_frequency, 44_100);
        assert_eq!(aac.mpeg4_aac.channels, 2);
        let sound = &audio[1..];
        // 1.2 seconds of 1024 samples at 44.1 kHz, give or take what the
        // encoder pads its start and end with.
        assert!((50..=56).contains(&sound.len()), "{}", sound.len());
        assert!(sound.iter().all(|(_, data)| data[..2] == [0xAF, 1]));
        assert!(
            sound
                .windows(2)
                .all(|pair| (22..=25).contains(&(pair[1].0 - pair[0].0))),
            "1024 samples at 44.1 kHz take 23 milliseconds"
        );
        let span = sound.last().expect("sound goes on").0 - sound[0].0;
        assert_eq!(
            span / u32::try_from(sound.len() - 1).expect("few frames"),
            23
        );

        // The sound starts with the picture. ffmpeg's muxer places it a few
        // frames behind.
        assert!(sound[0].0 <= 150 && video[0].0 <= 100);
        // The stream states itself shortly after its first picture.
        assert!(metadata(&frames)[0].0 <= pictures[0].0 + 500);
        cache_takes(&frames);
    }

    #[test]
    fn hevc_and_aac_become_the_frames_of_the_hub() {
        let frames = publish(HEVC_AAC_TS);
        let fields = described(&frames);
        assert_eq!(number(&fields, "width"), 320.0);
        assert_eq!(number(&fields, "height"), 240.0);
        assert_eq!(number(&fields, "videocodecid"), 12.0);
        assert_eq!(number(&fields, "audiosamplerate"), 48_000.0);
        assert_eq!(fields["stereo"], Amf0ValueType::Boolean(false));

        let video = video(&frames);
        assert_eq!(&video[0].1[..2], &[0x1C, avc_packet_type::AVC_SEQHDR]);
        let mut hevc = Mpeg4HevcProcessor::default();
        hevc.decoder_configuration_record_load(&mut BytesReader::new(BytesMut::from(
            &video[0].1[5..],
        )))
        .expect("the sequence header reads back");
        assert_eq!(hevc.mpeg4_hevc.general_profile_idc, 1);
        assert_eq!(hevc.mpeg4_hevc.general_level_idc, 60, "level 2.0");
        assert_eq!(
            video
                .iter()
                .filter(|(_, data)| data[1] == avc_packet_type::AVC_SEQHDR)
                .count(),
            1
        );

        let pictures = &video[1..];
        assert!((17..=18).contains(&pictures.len()), "{}", pictures.len());
        let first = &pictures[0];
        assert_eq!(
            first.1[0], 0x1C,
            "the first picture is one anyone can start at"
        );
        // What the hub's readers make of it: the Annex B byte stream of the
        // picture, with the parameter sets in front.
        let annexb = hevc
            .hevc_mp4toannexb(&mut BytesReader::new(BytesMut::from(&first.1[5..])))
            .expect("the picture reads back");
        assert_eq!(&annexb[..8], &[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
        // A parameter set keeps its emulation-prevention bytes, so what it
        // states comes out of the byte string without them.
        assert_eq!(
            &video[0].1[5 + 1..5 + 13],
            &[0x01, 0x60, 0, 0, 0x00, 0x90, 0, 0, 0, 0, 0, 0x3C]
        );

        let audio = audio(&frames);
        let mut aac = Mpeg4AacProcessor::new();
        aac.extend_data(&BytesMut::from(&audio[0].1[2..]))
            .expect("the sequence header reads back")
            .audio_specific_config_load()
            .expect("the configuration reads back");
        assert_eq!(aac.mpeg4_aac.sampling_frequency, 48_000);
        assert_eq!(aac.mpeg4_aac.channels, 1);
        let step = audio[2].0 - audio[1].0;
        assert_eq!(step, 21, "1024 samples at 48 kHz take 21 milliseconds");
        cache_takes(&frames);
    }

    #[test]
    fn the_sequence_header_goes_out_again_when_the_parameter_sets_change() {
        let sps = |level: u8| Bytes::copy_from_slice(&[0x67, 0x42, 0xC0, level, 0xDA, 0x01]);
        let pps = Bytes::from_static(&[0x68, 0xCE, 0x38, 0x80]);
        let picture = |head: u8, level: u8| {
            let sps = sps(level);
            Bytes::from(
                [
                    &[0, 0, 0, 1][..],
                    &sps,
                    &[0, 0, 1][..],
                    &pps,
                    &[0, 0, 0, 1][..],
                    &[head, 0x88, 0x84],
                ]
                .concat(),
            )
        };
        let stream = |payload: Bytes, dts: i64| DemuxedEsPacket {
            pid: 256,
            stream_type: epsi_stream_type::PSI_STREAM_H264,
            pts_90k: Some(dts),
            dts_90k: Some(dts),
            is_random_access: true,
            payload,
        };

        let mut publisher = SrtPublisher::default();
        let mut frames = Vec::new();
        publisher.on_elementary_stream(&stream(picture(0x65, 0x1E), 90_000), 0, &mut frames);
        publisher.on_elementary_stream(&stream(picture(0x41, 0x1E), 96_000), 1_000, &mut frames);
        publisher.on_elementary_stream(&stream(picture(0x65, 0x1F), 102_000), 2_000, &mut frames);

        let video = video(&frames);
        let kinds: Vec<u8> = video
            .iter()
            .map(|(_, data)| (data[0] & 0xF0) | data[1])
            .collect();
        assert_eq!(kinds, [0x10, 0x11, 0x21, 0x10, 0x11]);
        // The time counts from the first picture, in milliseconds.
        assert_eq!(
            video
                .iter()
                .map(|(timestamp, _)| *timestamp)
                .collect::<Vec<_>>(),
            [0, 0, 66, 133, 133]
        );
        // The record states the level as its fourth byte.
        assert_eq!(video[3].1[5 + 3], 0x1F, "the new level is stated");
        assert_eq!(nal_types(video[1].1)[0] & 0x1F, h264_nal_type::H264_NAL_IDR);
        assert_eq!(nal_types(video[2].1)[0] & 0x1F, 1);
    }

    #[test]
    fn sound_without_timestamps_follows_the_time_of_its_payloads() {
        let stream = sound_payload(None, 3, 3);

        let mut publisher = SrtPublisher::default();
        publisher.timeline.first_payload(0);
        let mut frames = Vec::new();
        publisher.on_elementary_stream(&stream, 40_000, &mut frames);

        let audio = audio(&frames);
        assert_eq!(audio.len(), 4, "a sequence header and three frames");
        // AAC LC at 48 kHz in stereo.
        assert_eq!(&audio[0].1[..4], &[0xAF, 0, 0x11, 0x90]);
        assert_eq!(
            audio
                .iter()
                .map(|(timestamp, _)| *timestamp)
                .collect::<Vec<_>>(),
            // 1024 samples at 48 kHz take 21 milliseconds.
            [40, 40, 61, 82]
        );
    }

    #[test]
    fn a_payload_that_states_one_time_for_many_frames_keeps_the_clock_of_the_sound() {
        // The muxer of ffmpeg puts sixteen frames of sound in one payload and
        // states the time of the first. The next payload states the time of
        // its frame again, then one comes that states none.
        let mut publisher = SrtPublisher::default();
        let mut frames = Vec::new();
        publisher.on_elementary_stream(&sound_payload(Some(90_000), 4, 16), 0, &mut frames);
        publisher.on_elementary_stream(&sound_payload(Some(123_437), 4, 1), 2_000, &mut frames);
        publisher.on_elementary_stream(&sound_payload(None, 4, 1), 30_000, &mut frames);

        let audio = audio(&frames);
        assert_eq!(audio.len(), 1 + 18, "a sequence header and eighteen frames");
        let times = audio[1..]
            .iter()
            .map(|(timestamp, _)| *timestamp)
            .collect::<Vec<_>>();
        // 1024 samples at 44.1 kHz take 23.22 milliseconds, whichever payload
        // states them.
        assert!(
            times
                .windows(2)
                .all(|pair| (23..=24).contains(&(pair[1] - pair[0]))),
            "{times:?}"
        );
        assert_eq!(&times[..3], &[0, 23, 46]);
        assert_eq!(&times[15..], &[348, 371, 394]);
    }

    #[test]
    fn a_stream_of_sound_alone_states_its_sound() {
        // One frame of 44.1 kHz stereo AAC, of 7 + 4 bytes.
        const ADTS: [u8; 11] = [
            0xFF, 0xF1, 0x50, 0x80, 0x01, 0x7F, 0xFC, 0x00, 0x01, 0x02, 0x03,
        ];
        let mut publisher = SrtPublisher::default();
        let mut frames = Vec::new();
        for index in 0..=u64::from(SOUND_ONLY_PACKETS) {
            publisher.on_elementary_stream(
                &DemuxedEsPacket {
                    pid: 257,
                    stream_type: epsi_stream_type::PSI_STREAM_AAC,
                    pts_90k: None,
                    dts_90k: None,
                    is_random_access: false,
                    payload: Bytes::from_static(&ADTS),
                },
                index * 21_000,
                &mut frames,
            );
        }
        let fields = described(&frames);
        assert!(!fields.contains_key("width"));
        assert_eq!(number(&fields, "audiosamplerate"), 44_100.0);
        assert_eq!(fields["stereo"], Amf0ValueType::Boolean(true));
    }

    #[test]
    fn a_stream_the_hub_cannot_carry_makes_no_frames() {
        let mut publisher = SrtPublisher::default();
        let mut frames = Vec::new();
        publisher.on_elementary_stream(
            &DemuxedEsPacket {
                pid: 257,
                stream_type: epsi_stream_type::PSI_STREAM_MP3,
                pts_90k: Some(0),
                dts_90k: Some(0),
                is_random_access: false,
                payload: Bytes::from_static(&[0xFF, 0xFB, 0x90, 0x00]),
            },
            0,
            &mut frames,
        );
        publisher.on_elementary_stream(
            &DemuxedEsPacket {
                pid: 256,
                stream_type: epsi_stream_type::PSI_STREAM_H264,
                pts_90k: Some(0),
                dts_90k: Some(0),
                is_random_access: true,
                // A start code that leads nowhere, and a NAL unit on its own.
                payload: Bytes::from_static(&[0, 0, 1, 0x09, 0xF0, 0, 0, 0, 0, 0, 0]),
            },
            0,
            &mut frames,
        );
        assert!(frames.is_empty());
    }

    #[test]
    fn a_byte_string_splits_into_its_nal_units() {
        // A start code of four bytes, then one of three behind a zero the
        // unit in front of it does not own, then one of three.
        let units = annexb_nalus(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, //
            0x00, 0x00, 0x01, 0x68, 0xCE, 0x00, //
            0x00, 0x00, 0x01, 0x65, 0x88, 0x00,
        ]);
        assert_eq!(
            units,
            [
                Bytes::from_static(&[0x67, 0x42]),
                Bytes::from_static(&[0x68, 0xCE]),
                Bytes::from_static(&[0x65, 0x88, 0]),
            ]
        );
        assert!(annexb_nalus(&[0, 0, 1]).is_empty());
        assert!(annexb_nalus(&[]).is_empty());
    }
}
