use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::{BufMut as _, Bytes, BytesMut};
use fdk_aac::{
    dec::{Decoder as AacDecoder, Transport as AacDecTransport},
    enc::{AudioObjectType, BitRate, ChannelMode, Encoder as AacEncoder, EncoderParams},
};
use opus::{Channels, Decoder as OpusDecoder, Encoder as OpusEncoder};
use rtc::{
    rtp::{
        codec::av1::Av1Depacketizer, codec::h264::H264Packet, packet::Packet,
        packetizer::Depacketizer,
    },
    rtp_transceiver::rtp_sender::RtpCodecKind,
    shared::marshal::Marshal,
};
use std::collections::VecDeque;

use crate::{
    av1,
    flv::define::{self, aac_packet_type, avc_packet_type, enhanced_video},
    streamhub::define::{FrameData, PacketData},
};

const H264_CLOCK_RATE: u32 = 90_000;
const OPUS_CLOCK_RATE: u32 = 48_000;
const AAC_SAMPLES_PER_FRAME: usize = 1_024;
const AAC_CHANNELS: usize = 2;
const MAX_OPUS_SAMPLES_PER_CHANNEL: usize = 5_760;
const MAX_AAC_OUTPUT_BYTES: usize = 16 * 1024;
const H264_NAL_TYPE_MASK: u8 = 0x1f;
const H264_NAL_IDR: u8 = 5;
const H264_NAL_SPS: u8 = 7;
const H264_NAL_PPS: u8 = 8;
const H264_NAL_FUA: u8 = 28;
const FUA_START: u8 = 0x80;

/// The SPS and PPS NAL units an H.264 `fmtp` line states with `sprop-parameter-sets`
/// (RFC 6184 section 8.1), when it states both in a shape the sequence header can carry.
pub(crate) fn sprop_parameter_sets(fmtp: &str) -> Option<(Bytes, Bytes)> {
    let parameter = super::peer::fmtp_parameter(fmtp, "sprop-parameter-sets")?;
    let mut sps = None;
    let mut pps = None;
    for encoded in parameter.split(',') {
        let Ok(nalu) = BASE64.decode(encoded.trim()) else {
            continue;
        };
        match nalu.first().map(|first| first & H264_NAL_TYPE_MASK) {
            Some(H264_NAL_SPS) if nalu.len() >= 4 && sps.is_none() => sps = Some(Bytes::from(nalu)),
            Some(H264_NAL_PPS) if !nalu.is_empty() && pps.is_none() => {
                pps = Some(Bytes::from(nalu));
            }
            _ => {}
        }
    }
    Some((sps?, pps?))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum MediaConversionError {
    #[error("unsupported WebRTC codec: {0}")]
    UnsupportedCodec(String),
    #[error("invalid H.264 RTP payload: {0}")]
    InvalidH264(String),
    #[error("invalid AV1 RTP payload: {0}")]
    InvalidAv1(String),
    #[error("invalid Opus RTP payload: {0}")]
    InvalidOpus(String),
    #[error("AAC encoder failed: {0}")]
    AacEncoder(String),
    #[error("AAC decoder failed: {0}")]
    AacDecoder(String),
    #[error("Opus encoder failed: {0}")]
    OpusEncoder(String),
    #[error("H.264 parameter set is too large")]
    ParameterSetTooLarge,
}

pub(crate) enum TrackFrameEncoder {
    Video(VideoFrameEncoder),
    Av1(Av1FrameEncoder),
    Audio(AudioFrameEncoder),
}

impl TrackFrameEncoder {
    /// `parameter_sets` are the SPS and PPS the publisher stated out of band, when it did. The
    /// encoder emits them as the sequence header before the first frame, so that a publisher
    /// which sends its parameter sets in band only with later keyframes, or never, still
    /// produces a stream that can be decoded from its start.
    pub(crate) fn new(
        kind: RtpCodecKind,
        mime_type: &str,
        channels: u16,
        parameter_sets: Option<(Bytes, Bytes)>,
    ) -> Result<Self, MediaConversionError> {
        match (kind, mime_type.to_ascii_lowercase().as_str()) {
            (RtpCodecKind::Video, "video/h264") => Ok(Self::Video(match parameter_sets {
                Some((sps, pps)) => VideoFrameEncoder::with_parameter_sets(sps, pps),
                None => VideoFrameEncoder::default(),
            })),
            (RtpCodecKind::Video, "video/av1") => Ok(Self::Av1(Av1FrameEncoder::default())),
            (RtpCodecKind::Audio, "audio/opus") => {
                AudioFrameEncoder::new(channels).map(Self::Audio)
            }
            _ => Err(MediaConversionError::UnsupportedCodec(
                mime_type.to_string(),
            )),
        }
    }

    pub(crate) fn push(&mut self, packet: &Packet) -> Result<Vec<FrameData>, MediaConversionError> {
        match self {
            Self::Video(encoder) => encoder.push(packet),
            Self::Av1(encoder) => encoder.push(packet),
            Self::Audio(encoder) => encoder.push(packet),
        }
    }

    /// Whether the frame that ended with the packet pushed last is a key frame, which a
    /// viewer can start from. `None` when that packet ended no frame, or when the track
    /// carries no video frames.
    pub(crate) fn ended_frame_is_key(&self) -> Option<bool> {
        match self {
            Self::Video(encoder) => encoder.ended_key_frame,
            Self::Av1(encoder) => encoder.ended_key_frame,
            Self::Audio(_) => None,
        }
    }
}

fn timestamp_millis(base: u32, timestamp: u32, clock_rate: u32) -> u32 {
    let elapsed = u64::from(timestamp.wrapping_sub(base));
    let millis = elapsed.saturating_mul(1_000) / u64::from(clock_rate);
    u32::try_from(millis).unwrap_or(u32::MAX)
}

fn video_tag_body(keyframe: bool, packet_type: u8, payload: &[u8]) -> Bytes {
    let mut body = BytesMut::with_capacity(5 + payload.len());
    let frame_type = if keyframe {
        define::frame_type::KEY_FRAME
    } else {
        define::frame_type::INTER_FRAME
    };
    body.extend_from_slice(&[
        (frame_type << 4) | define::AvcCodecId::H264 as u8,
        packet_type,
        0,
        0,
        0,
    ]);
    body.extend_from_slice(payload);
    body.freeze()
}

fn audio_tag_body(packet_type: u8, payload: &[u8]) -> Bytes {
    let flags = ((define::SoundFormat::AAC as u8) << 4) | (3 << 2) | (1 << 1) | 1;
    let mut body = BytesMut::with_capacity(2 + payload.len());
    body.extend_from_slice(&[flags, packet_type]);
    body.extend_from_slice(payload);
    body.freeze()
}

fn split_length_prefixed_nalus(mut data: Bytes) -> Result<Vec<Bytes>, MediaConversionError> {
    let mut nalus = Vec::new();
    while !data.is_empty() {
        if data.len() < 4 {
            return Err(MediaConversionError::InvalidH264(
                "truncated AVC NAL length".to_string(),
            ));
        }
        let length = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let length = usize::try_from(length).map_err(|_| {
            MediaConversionError::InvalidH264("NAL length exceeds usize".to_string())
        })?;
        data = data.slice(4..);
        if length == 0 || length > data.len() {
            return Err(MediaConversionError::InvalidH264(
                "invalid AVC NAL length".to_string(),
            ));
        }
        nalus.push(data.slice(..length));
        data = data.slice(length..);
    }
    Ok(nalus)
}

fn avc_sequence_header(sps: &[u8], pps: &[u8]) -> Result<Bytes, MediaConversionError> {
    if sps.len() < 4 {
        return Err(MediaConversionError::InvalidH264(
            "SPS is too short".to_string(),
        ));
    }
    let sps_len =
        u16::try_from(sps.len()).map_err(|_| MediaConversionError::ParameterSetTooLarge)?;
    let pps_len =
        u16::try_from(pps.len()).map_err(|_| MediaConversionError::ParameterSetTooLarge)?;
    let mut config = BytesMut::with_capacity(11 + sps.len() + pps.len());
    config.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
    config.put_u16(sps_len);
    config.extend_from_slice(sps);
    config.put_u8(1);
    config.put_u16(pps_len);
    config.extend_from_slice(pps);
    Ok(video_tag_body(true, avc_packet_type::AVC_SEQHDR, &config))
}

/// The access unit as a video message, and whether it is a key frame.
fn avc_access_unit(nalus: &[Bytes]) -> Result<(Bytes, bool), MediaConversionError> {
    let payload_len = nalus.iter().try_fold(0_usize, |total, nalu| {
        u32::try_from(nalu.len())
            .map_err(|_| MediaConversionError::InvalidH264("NAL is too large".to_string()))?;
        total.checked_add(4 + nalu.len()).ok_or_else(|| {
            MediaConversionError::InvalidH264("access unit is too large".to_string())
        })
    })?;
    let mut payload = BytesMut::with_capacity(payload_len);
    for nalu in nalus {
        payload.put_u32(
            u32::try_from(nalu.len())
                .map_err(|_| MediaConversionError::InvalidH264("NAL is too large".to_string()))?,
        );
        payload.extend_from_slice(nalu);
    }
    let keyframe = nalus.iter().any(|nalu| {
        nalu.first()
            .is_some_and(|value| value & H264_NAL_TYPE_MASK == H264_NAL_IDR)
    });
    Ok((
        video_tag_body(keyframe, avc_packet_type::AVC_NALU, &payload),
        keyframe,
    ))
}

/// Where a packet sits in the fragmented NAL unit it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FragmentPosition {
    /// The packet carries no fragment of a fragmented NAL unit.
    Whole,
    /// The first fragment of a fragmented NAL unit.
    Start,
    /// A following fragment of a fragmented NAL unit.
    Continuation,
}

fn fragment_position(payload: &[u8]) -> FragmentPosition {
    match payload {
        [indicator, header, ..] if indicator & H264_NAL_TYPE_MASK == H264_NAL_FUA => {
            if header & FUA_START != 0 {
                FragmentPosition::Start
            } else {
                FragmentPosition::Continuation
            }
        }
        _ => FragmentPosition::Whole,
    }
}

/// Whether `sequence` lies at least two packets ahead of `last`, so that packets went missing.
fn sequence_jumped_ahead(last: Option<u16>, sequence: u16) -> bool {
    last.is_some_and(|last| (2..0x8000).contains(&sequence.wrapping_sub(last)))
}

#[derive(Default)]
pub(crate) struct VideoFrameEncoder {
    depacketizer: H264Packet,
    access_unit: Vec<Bytes>,
    access_unit_timestamp: Option<u32>,
    base_timestamp: Option<u32>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    emitted_parameter_sets: Option<(Bytes, Bytes)>,
    last_sequence: Option<u16>,
    /// A fragment of the NAL unit being assembled went missing; the rest of it is skipped.
    skipping_fragment: bool,
    /// Whether the frame that ended with the packet pushed last is a key frame.
    ended_key_frame: Option<bool>,
}

impl VideoFrameEncoder {
    /// An encoder that starts from the SPS and PPS an offer stated out of band. Parameter sets
    /// that arrive in band replace them.
    fn with_parameter_sets(sps: Bytes, pps: Bytes) -> Self {
        Self {
            sps: Some(sps),
            pps: Some(pps),
            ..Self::default()
        }
    }

    fn flush_access_unit(&mut self) -> Result<Option<FrameData>, MediaConversionError> {
        let Some(timestamp) = self.access_unit_timestamp.take() else {
            return Ok(None);
        };
        if self.access_unit.is_empty() {
            return Ok(None);
        }
        let (data, keyframe) = avc_access_unit(&self.access_unit)?;
        self.ended_key_frame = Some(keyframe);
        self.access_unit.clear();
        let base = *self.base_timestamp.get_or_insert(timestamp);
        Ok(Some(FrameData::Video {
            timestamp: timestamp_millis(base, timestamp, H264_CLOCK_RATE),
            data,
        }))
    }

    fn maybe_sequence_header(&mut self) -> Result<Option<FrameData>, MediaConversionError> {
        let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
            return Ok(None);
        };
        if self
            .emitted_parameter_sets
            .as_ref()
            .is_some_and(|(old_sps, old_pps)| old_sps == sps && old_pps == pps)
        {
            return Ok(None);
        }
        let data = avc_sequence_header(sps, pps)?;
        self.emitted_parameter_sets = Some((sps.clone(), pps.clone()));
        Ok(Some(FrameData::Video { timestamp: 0, data }))
    }

    pub(crate) fn push(&mut self, packet: &Packet) -> Result<Vec<FrameData>, MediaConversionError> {
        self.depacketizer.is_avc = true;
        self.ended_key_frame = None;
        let mut frames = Vec::new();
        let position = fragment_position(&packet.payload);
        let jumped_ahead = sequence_jumped_ahead(self.last_sequence, packet.header.sequence_number);
        if position == FragmentPosition::Continuation && jumped_ahead {
            // What is left of a NAL unit that lost a fragment cannot be decoded.
            self.skipping_fragment = true;
            self.depacketizer = H264Packet::default();
        } else if position != FragmentPosition::Continuation {
            self.skipping_fragment = false;
        }
        self.last_sequence = Some(packet.header.sequence_number);
        if self.skipping_fragment {
            return Ok(frames);
        }
        if self
            .access_unit_timestamp
            .is_some_and(|timestamp| timestamp != packet.header.timestamp)
            && let Some(frame) = self.flush_access_unit()?
        {
            frames.push(frame);
        }
        self.access_unit_timestamp = Some(packet.header.timestamp);

        let depacketized = self
            .depacketizer
            .depacketize(&packet.payload)
            .map_err(|error| MediaConversionError::InvalidH264(error.to_string()))?;
        for nalu in split_length_prefixed_nalus(depacketized)? {
            let Some(first) = nalu.first() else {
                continue;
            };
            match first & H264_NAL_TYPE_MASK {
                H264_NAL_SPS => self.sps = Some(nalu),
                H264_NAL_PPS => self.pps = Some(nalu),
                _ => self.access_unit.push(nalu),
            }
        }
        if let Some(sequence) = self.maybe_sequence_header()? {
            frames.push(sequence);
        }
        if packet.header.marker
            && let Some(frame) = self.flush_access_unit()?
        {
            frames.push(frame);
        }
        Ok(frames)
    }
}

/// The body of an AV1 video message in the enhanced form, the one the hub
/// carries the codec in. `packet_type` is zero for a sequence start, whose
/// payload is the codec configuration record, and one for coded frames, whose
/// payload is their OBUs, each with a size field.
fn av1_tag_body(packet_type: u8, keyframe: bool, payload: &[u8]) -> Bytes {
    let frame_type = if keyframe {
        define::frame_type::KEY_FRAME
    } else {
        define::frame_type::INTER_FRAME
    };
    let mut body = BytesMut::with_capacity(5 + payload.len());
    body.put_u8(enhanced_video::IS_EX_HEADER | frame_type << 4 | packet_type);
    body.extend_from_slice(&enhanced_video::FOUR_CC_AV1);
    body.extend_from_slice(payload);
    body.freeze()
}

/// The largest temporal unit assembled from the packets of a publisher. A unit no
/// frame needs the size of, or a publisher that marks no end to its units, buffers
/// nothing beyond it.
const MAX_AV1_TEMPORAL_UNIT_BYTES: usize = 16 * 1024 * 1024;

/// The frames of an AV1 publisher, taken out of the RTP packets of its track.
pub(crate) struct Av1FrameEncoder {
    depacketizer: Av1Depacketizer,
    /// The OBUs of the temporal unit being assembled, each with a size field.
    temporal_unit: Vec<u8>,
    temporal_unit_timestamp: Option<u32>,
    /// A temporal unit is being assembled: its first packet arrived, and its marked
    /// end did not. Its first packets may hold nothing whole yet, as fragments of an
    /// OBU stay with the depacketizer until they are complete.
    unit_in_progress: bool,
    base_timestamp: Option<u32>,
    /// The record of the sequence header that went out last.
    emitted_record: Option<Bytes>,
    last_sequence: Option<u16>,
    /// A packet of the temporal unit being assembled went missing, so what is
    /// left of it cannot be decoded and is skipped.
    skipping_unit: bool,
    max_temporal_unit_bytes: usize,
    /// Whether the frame that ended with the packet pushed last is a key frame.
    ended_key_frame: Option<bool>,
}

impl Default for Av1FrameEncoder {
    fn default() -> Self {
        Self {
            depacketizer: Av1Depacketizer::default(),
            temporal_unit: Vec::new(),
            temporal_unit_timestamp: None,
            unit_in_progress: false,
            base_timestamp: None,
            emitted_record: None,
            last_sequence: None,
            skipping_unit: false,
            max_temporal_unit_bytes: MAX_AV1_TEMPORAL_UNIT_BYTES,
            ended_key_frame: None,
        }
    }
}

impl Av1FrameEncoder {
    pub(crate) fn push(&mut self, packet: &Packet) -> Result<Vec<FrameData>, MediaConversionError> {
        let mut frames = Vec::new();
        self.ended_key_frame = None;
        let sequence = packet.header.sequence_number;
        // Whether the packet opens an OBU instead of continuing one from the packet
        // before it. The first packet of a temporal unit does, and so may a later one.
        let opens_obu = self.depacketizer.is_partition_head(&packet.payload);
        if self
            .last_sequence
            .is_some_and(|last| sequence != last.wrapping_add(1))
        {
            // Packets went missing, or arrived late or twice. A unit that lost some
            // of it cannot be decoded, whatever arrives of it now, so what is left
            // of the one in progress is skipped. When none is, a unit went missing
            // whole, and the one the packet opens is taken.
            self.depacketizer = Av1Depacketizer::default();
            self.skipping_unit = self.unit_in_progress || !opens_obu;
        }
        self.last_sequence = Some(sequence);
        if self.skipping_unit {
            if packet.header.marker {
                self.skipping_unit = false;
                self.abandon_unit();
            }
            return Ok(frames);
        }

        let obus = self
            .depacketizer
            .depacketize(&packet.payload)
            .map_err(|error| MediaConversionError::InvalidAv1(error.to_string()))?;
        if self.temporal_unit.len() + obus.len() > self.max_temporal_unit_bytes {
            // What is left of the unit is skipped, as after a lost packet.
            self.skipping_unit = !packet.header.marker;
            self.abandon_unit();
            return Err(MediaConversionError::InvalidAv1(
                "temporal unit exceeds the size a frame needs".to_string(),
            ));
        }
        if !self.unit_in_progress {
            self.unit_in_progress = true;
            self.temporal_unit_timestamp = Some(packet.header.timestamp);
        }
        self.temporal_unit.extend_from_slice(&obus);
        if !packet.header.marker {
            return Ok(frames);
        }
        let Some(timestamp) = self.temporal_unit_timestamp.take() else {
            return Ok(frames);
        };
        let unit = std::mem::take(&mut self.temporal_unit);
        self.unit_in_progress = false;
        if unit.is_empty() {
            return Ok(frames);
        }

        // The sequence header that states the frames to come goes out ahead of
        // them, as a sequence start, each time it changes.
        let obus = av1::split_obus(&unit);
        if let Some(sequence_header) = obus.iter().find(|obu| {
            av1::parse_obu(obu).is_some_and(|(kind, ..)| kind == av1::OBU_SEQUENCE_HEADER)
        }) && let Some((record, ..)) = av1::build_av1c(sequence_header)
            && self.emitted_record.as_ref() != Some(&record)
        {
            self.emitted_record = Some(record.clone());
            frames.push(FrameData::Video {
                timestamp: 0,
                data: av1_tag_body(avc_packet_type::AVC_SEQHDR, true, &record),
            });
        }

        let base = *self.base_timestamp.get_or_insert(timestamp);
        let keyframe = av1::is_keyframe(&obus);
        frames.push(FrameData::Video {
            timestamp: timestamp_millis(base, timestamp, H264_CLOCK_RATE),
            data: av1_tag_body(enhanced_video::PACKET_TYPE_CODED_FRAMES, keyframe, &unit),
        });
        self.ended_key_frame = Some(keyframe);
        Ok(frames)
    }

    /// Drops the temporal unit being assembled.
    fn abandon_unit(&mut self) {
        self.unit_in_progress = false;
        self.temporal_unit.clear();
        self.temporal_unit_timestamp = None;
    }
}

pub(crate) struct AudioFrameEncoder {
    decoder: OpusDecoder,
    encoder: AacEncoder,
    input_channels: usize,
    pcm: Vec<i16>,
    base_timestamp: Option<u32>,
    pcm_start_timestamp: Option<u32>,
    next_packet_timestamp: Option<u32>,
    pending_frame_timestamps: VecDeque<u32>,
    sequence_header_sent: bool,
}

impl AudioFrameEncoder {
    /// `channels` is the channel count of the Opus stream to decode.
    pub(crate) fn new(channels: u16) -> Result<Self, MediaConversionError> {
        let (opus_channels, input_channels) = if channels == 1 {
            (Channels::Mono, 1)
        } else {
            (Channels::Stereo, 2)
        };
        let decoder = OpusDecoder::new(OPUS_CLOCK_RATE, opus_channels)
            .map_err(|error| MediaConversionError::InvalidOpus(error.to_string()))?;
        let encoder = AacEncoder::new(EncoderParams {
            bit_rate: BitRate::VbrMedium,
            sample_rate: OPUS_CLOCK_RATE,
            transport: fdk_aac::enc::Transport::Raw,
            channels: ChannelMode::Stereo,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .map_err(|error| MediaConversionError::AacEncoder(format!("{error:?}")))?;
        Ok(Self {
            decoder,
            encoder,
            input_channels,
            pcm: Vec::with_capacity(AAC_SAMPLES_PER_FRAME * AAC_CHANNELS * 2),
            base_timestamp: None,
            pcm_start_timestamp: None,
            next_packet_timestamp: None,
            pending_frame_timestamps: VecDeque::new(),
            sequence_header_sent: false,
        })
    }

    fn decode(&mut self, payload: &[u8]) -> Result<u32, MediaConversionError> {
        let mut decoded = vec![0_i16; MAX_OPUS_SAMPLES_PER_CHANNEL * self.input_channels];
        let samples_per_channel = self
            .decoder
            .decode(payload, &mut decoded, false)
            .map_err(|error| MediaConversionError::InvalidOpus(error.to_string()))?;
        decoded.truncate(samples_per_channel * self.input_channels);
        if self.input_channels == 1 {
            self.pcm
                .extend(decoded.into_iter().flat_map(|sample| [sample, sample]));
        } else {
            self.pcm.extend(decoded);
        }
        u32::try_from(samples_per_channel).map_err(|_| {
            MediaConversionError::InvalidOpus("decoded sample count exceeds u32".to_string())
        })
    }

    pub(crate) fn push(&mut self, packet: &Packet) -> Result<Vec<FrameData>, MediaConversionError> {
        self.push_opus(&packet.payload, packet.header.timestamp)
    }

    /// The AAC sequence header of the output, the first time it is asked for.
    pub(crate) fn take_sequence_header(&mut self) -> Option<FrameData> {
        if self.sequence_header_sent {
            return None;
        }
        self.sequence_header_sent = true;
        Some(FrameData::Audio {
            timestamp: 0,
            data: audio_tag_body(aac_packet_type::AAC_SEQHDR, &[0x11, 0x90]),
        })
    }

    /// Decodes one Opus packet, `payload`, that plays from `timestamp` on the 48 kHz
    /// clock of Opus, and encodes what it decoded as AAC.
    pub(crate) fn push_opus(
        &mut self,
        payload: &[u8],
        timestamp: u32,
    ) -> Result<Vec<FrameData>, MediaConversionError> {
        let mut frames = Vec::new();
        frames.extend(self.take_sequence_header());
        let packet_timestamp = timestamp;
        self.base_timestamp.get_or_insert(packet_timestamp);
        if self
            .next_packet_timestamp
            .is_some_and(|expected| expected != packet_timestamp)
        {
            self.pcm.clear();
            self.pcm_start_timestamp = Some(packet_timestamp);
        } else if self.pcm_start_timestamp.is_none() {
            self.pcm_start_timestamp = Some(packet_timestamp);
        }
        let decoded_samples = self.decode(payload)?;
        self.next_packet_timestamp = Some(packet_timestamp.wrapping_add(decoded_samples));

        let samples_per_frame = AAC_SAMPLES_PER_FRAME * AAC_CHANNELS;
        while self.pcm.len() >= samples_per_frame {
            let frame_timestamp = self.pcm_start_timestamp.ok_or_else(|| {
                MediaConversionError::InvalidOpus(
                    "AAC input is missing its RTP timestamp".to_string(),
                )
            })?;
            let pcm: Vec<_> = self.pcm.drain(..samples_per_frame).collect();
            self.pcm_start_timestamp = Some(frame_timestamp.wrapping_add(
                u32::try_from(AAC_SAMPLES_PER_FRAME).expect("AAC frame sample count fits in u32"),
            ));
            self.pending_frame_timestamps.push_back(frame_timestamp);
            let mut output = vec![0_u8; MAX_AAC_OUTPUT_BYTES];
            let info = self
                .encoder
                .encode(&pcm, &mut output)
                .map_err(|error| MediaConversionError::AacEncoder(format!("{error:?}")))?;
            if info.output_size == 0 {
                continue;
            }
            output.truncate(info.output_size);
            let output_timestamp = self.pending_frame_timestamps.pop_front().ok_or_else(|| {
                MediaConversionError::AacEncoder(
                    "AAC encoder produced output without an input timestamp".to_string(),
                )
            })?;
            let timestamp = timestamp_millis(
                self.base_timestamp.unwrap_or(output_timestamp),
                output_timestamp,
                OPUS_CLOCK_RATE,
            );
            frames.push(FrameData::Audio {
                timestamp,
                data: audio_tag_body(aac_packet_type::AAC_RAW, &output),
            });
        }
        Ok(frames)
    }
}

/// Samples of Opus in one packet: 20 ms at 48 kHz.
const OPUS_SAMPLES_PER_PACKET: usize = 960;
/// Opus bitrate for stereo, at which the codec is transparent to most listeners.
const OPUS_BITRATE: i32 = 128_000;
/// An audio timeline that moves by more than this between two frames is a new one.
const AUDIO_DISCONTINUITY_SAMPLES: u64 = 12_000;
/// The largest AAC frame, and the largest channel count, the decoder is asked for.
const MAX_AAC_FRAME_SAMPLES: usize = 2_048;
const MAX_AAC_CHANNELS: usize = 8;
/// The largest Opus packet, for the frames of 20 ms this encoder sends.
const MAX_OPUS_PACKET_BYTES: usize = 1_275;

/// Kaiser window parameter, for about 80 dB of stopband attenuation.
const RESAMPLER_BETA: f64 = 7.857;
/// Filter taps per phase when the two rates are equal. The filter is the longer, the
/// further the rates are apart: its transition band is a fixed share of the lower rate.
const RESAMPLER_TAPS: u64 = 48;
const RESAMPLER_MAX_TAPS: u64 = 192;
/// Where the filter crosses its nominal cutoff, relative to the lower Nyquist frequency.
const RESAMPLER_CUTOFF: f64 = 0.98;

/// Streaming resampler between two fixed sample rates, for audio that moves to WebRTC,
/// where Opus has 48 kHz only.
///
/// A windowed-sinc low-pass filter run as a polyphase FIR of the rate ratio. It keeps
/// the band below the lower of the two Nyquist frequencies and removes the images the
/// rate change creates.
struct RationalResampler {
    /// Interpolation factor of the rate ratio, in lowest terms.
    interpolate: usize,
    /// Decimation factor of the rate ratio, in lowest terms.
    decimate: usize,
    /// The coefficients of the prototype filter: one row of `taps` values per phase.
    table: Vec<f32>,
    taps: usize,
    /// Input samples no output has consumed yet, one buffer per channel.
    input: Vec<Vec<f32>>,
    /// Where the next output sample lies in the input: a sample, and a phase in between.
    position: usize,
    phase: usize,
}

impl RationalResampler {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn new(input_rate: u32, output_rate: u32, channels: usize) -> Self {
        let divisor = gcd(input_rate, output_rate);
        let interpolate = (output_rate / divisor) as usize;
        let decimate = (input_rate / divisor) as usize;
        let low = u64::from(input_rate.min(output_rate));
        let high = u64::from(input_rate.max(output_rate));
        let taps = ((RESAMPLER_TAPS * high)
            .div_ceil(low)
            .clamp(RESAMPLER_TAPS, RESAMPLER_MAX_TAPS)
            | 1) as usize;

        let length = interpolate * taps;
        // The filter is centered on the middle tap of the first phase, so that every
        // output sample is the filter centered on its own position in the input.
        let center = f64::from((length - interpolate) as u32) / 2.0;
        // Cycles per sample of the rate in between the two rates: the input rate,
        // interpolated by `interpolate`.
        let cutoff = RESAMPLER_CUTOFF * f64::from(low as u32)
            / (2.0 * f64::from(input_rate) * interpolate as f64);
        let window_scale = 1.0 / bessel_i0(RESAMPLER_BETA);
        let prototype: Vec<f64> = (0..length)
            .map(|index| {
                let distance = f64::from(index as u32) - center;
                sinc(2.0 * std::f64::consts::PI * cutoff * distance)
                    * kaiser(distance / center, window_scale)
            })
            .collect();
        // Each phase passes DC unchanged, whichever of the shifted filters it is. The taps
        // are stored reversed: every output sample is the filter centered on the input
        // sample it is computed from.
        let mut table = Vec::with_capacity(length);
        for phase in 0..interpolate {
            let row: Vec<f64> = (0..taps)
                .map(|tap| prototype[(taps - 1 - tap) * interpolate + phase])
                .collect();
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|value| (value / sum) as f32));
        }
        Self {
            interpolate,
            decimate,
            table,
            taps,
            // Half a filter of silence before the stream, for the first output samples.
            input: vec![vec![0.0; (taps - 1) / 2]; channels],
            position: 0,
            phase: 0,
        }
    }

    /// Appends interleaved input samples.
    fn push(&mut self, samples: &[f32]) {
        for (index, sample) in samples.iter().enumerate() {
            let channel = index % self.input.len();
            self.input[channel].push(*sample);
        }
    }

    /// Computes every output sample whose input has arrived, as interleaved samples.
    fn drain(&mut self, output: &mut Vec<f32>) {
        while self.input[0].len() >= self.position + self.taps {
            let row = &self.table[self.phase * self.taps..][..self.taps];
            let first = self.position;
            for channel in &self.input {
                let window = &channel[first..first + self.taps];
                output.push(
                    row.iter()
                        .zip(window)
                        .map(|(coefficient, sample)| coefficient * sample)
                        .sum(),
                );
            }
            self.phase += self.decimate;
            self.position += self.phase / self.interpolate;
            self.phase %= self.interpolate;
        }
        if self.position > 0 {
            for channel in &mut self.input {
                channel.drain(..self.position);
            }
            self.position = 0;
        }
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 { 1.0 } else { x.sin() / x }
}

/// The Kaiser window at `ratio`, which lies from -1 to 1 across the filter.
fn kaiser(ratio: f64, window_scale: f64) -> f64 {
    bessel_i0(RESAMPLER_BETA * (1.0 - ratio * ratio).max(0.0).sqrt()) * window_scale
}

/// The modified Bessel function of the first kind, order zero, by its power series.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..50 {
        term *= (x / 2.0) / f64::from(k);
        term *= (x / 2.0) / f64::from(k);
        sum += term;
        if term < sum * 1e-18 {
            break;
        }
    }
    sum
}

/// Converts the AAC audio of a stream into Opus, the audio codec WebRTC has.
pub(crate) struct AacToOpusEncoder {
    decoder: AacDecoder,
    encoder: OpusEncoder,
    /// `None` while the audio is at 48 kHz already.
    resampler: Option<RationalResampler>,
    /// The sample rate and channel count the decoder reported last.
    source_format: Option<(u32, usize)>,
    decoded: Vec<i16>,
    /// The frames of the AAC frame converted last: their samples, and for each its
    /// rate, channel count and size.
    decoded_samples: Vec<i16>,
    decoded_frames: Vec<(u32, usize, usize)>,
    /// Stereo samples at 48 kHz that no Opus packet carries yet.
    pcm: Vec<f32>,
    pcm_i16: Vec<i16>,
    resampled: Vec<f32>,
    output: Vec<u8>,
    sequence: u16,
    /// Where the current audio timeline started, as an RTP timestamp, and the samples
    /// per channel produced since.
    timeline: Option<(u32, u64)>,
    /// The timestamp of the frame converted last, in the same units.
    timeline_timestamp: Option<u32>,
}

impl AacToOpusEncoder {
    pub(crate) fn new(audio_specific_config: &[u8]) -> Result<Self, MediaConversionError> {
        let mut decoder = AacDecoder::new(AacDecTransport::Raw);
        decoder
            .config_raw(audio_specific_config)
            .map_err(|error| MediaConversionError::AacDecoder(format!("{error:?}")))?;
        let mut encoder = OpusEncoder::new(
            OPUS_CLOCK_RATE,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )
        .map_err(|error| MediaConversionError::OpusEncoder(error.to_string()))?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE))
            .map_err(|error| MediaConversionError::OpusEncoder(error.to_string()))?;
        Ok(Self {
            decoder,
            encoder,
            resampler: None,
            source_format: None,
            decoded: vec![0; MAX_AAC_FRAME_SAMPLES * MAX_AAC_CHANNELS],
            decoded_samples: Vec::new(),
            decoded_frames: Vec::new(),
            pcm: Vec::with_capacity(OPUS_SAMPLES_PER_PACKET * 2 * 2),
            pcm_i16: vec![0; OPUS_SAMPLES_PER_PACKET * 2],
            resampled: Vec::new(),
            output: vec![0; MAX_OPUS_PACKET_BYTES],
            sequence: 0,
            timeline: None,
            timeline_timestamp: None,
        })
    }

    /// Converts one raw AAC frame, whose first sample is at `timestamp` milliseconds.
    pub(crate) fn push(
        &mut self,
        timestamp: u32,
        frame: &[u8],
    ) -> Result<Vec<PacketData>, MediaConversionError> {
        if frame.is_empty() {
            return Ok(Vec::new());
        }
        let frame_timestamp = timestamp.wrapping_mul(OPUS_CLOCK_RATE / 1_000);
        // The timestamps of an uninterrupted stream follow its samples. One that moved by
        // more than a frame was interrupted, and starts over from this frame. A frame
        // that repeats the timestamp of the one before leaves the timeline alone: some
        // publishers stamp every audio frame alike.
        let repeats_timestamp = self.timeline_timestamp == Some(frame_timestamp);
        if !repeats_timestamp
            && self.timeline.is_none_or(|(start, produced)| {
                u64::from(frame_timestamp.wrapping_sub(start)).abs_diff(produced)
                    > AUDIO_DISCONTINUITY_SAMPLES
            })
        {
            self.pcm.clear();
            self.resampler = None;
            self.source_format = None;
            self.timeline = Some((frame_timestamp, 0));
        }
        self.timeline_timestamp = Some(frame_timestamp);
        let mut offset = 0;
        let mut consumed = 0;
        let mut samples = std::mem::take(&mut self.decoded_samples);
        let mut frames = std::mem::take(&mut self.decoded_frames);
        while offset < frame.len() {
            let filled = self
                .decoder
                .fill(&frame[offset..])
                .map_err(|error| MediaConversionError::AacDecoder(format!("{error:?}")))?;
            if filled == 0 {
                break;
            }
            offset += filled;
            while self.decoder.decode_frame(&mut self.decoded).is_ok() {
                let size = self.decoder.decoded_frame_size();
                let info = self.decoder.stream_info();
                let rate = u32::try_from(info.sampleRate).unwrap_or(0);
                let channels = usize::try_from(info.numChannels).unwrap_or(0);
                if rate > 0 && channels > 0 && size >= channels {
                    samples.extend_from_slice(&self.decoded[..size]);
                    frames.push((rate, channels, size));
                }
            }
        }
        for (rate, channels, size) in frames.drain(..) {
            self.resample(&samples[consumed..consumed + size], rate, channels);
            consumed += size;
        }
        samples.clear();
        self.decoded_samples = samples;
        self.decoded_frames = frames;
        self.emit_packets()
    }

    /// Moves one decoded frame, `channels` interleaved channels at `rate`, into the
    /// 48 kHz stereo buffer.
    fn resample(&mut self, frame: &[i16], rate: u32, channels: usize) {
        if self.source_format != Some((rate, channels)) {
            self.resampler = (rate != OPUS_CLOCK_RATE)
                .then(|| RationalResampler::new(rate, OPUS_CLOCK_RATE, channels));
            self.source_format = Some((rate, channels));
        }
        let samples: Vec<f32> = frame
            .iter()
            .map(|sample| f32::from(*sample) / 32768.0)
            .collect();
        let input = match &mut self.resampler {
            Some(resampler) => {
                resampler.push(&samples);
                self.resampled.clear();
                resampler.drain(&mut self.resampled);
                &self.resampled
            }
            None => &samples,
        };
        for frame_sample in input.chunks_exact(channels) {
            let (left, right) = match frame_sample {
                [left] => (left, left),
                [left, right, ..] => (left, right),
                [] => continue,
            };
            self.pcm.push(*left);
            self.pcm.push(*right);
        }
        if let Some((_, produced)) = &mut self.timeline {
            *produced += u64::try_from(input.len() / channels).unwrap_or(u64::MAX);
        }
    }

    fn emit_packets(&mut self) -> Result<Vec<PacketData>, MediaConversionError> {
        let Some((start, produced)) = self.timeline else {
            return Ok(Vec::new());
        };
        let mut packets = Vec::new();
        while self.pcm.len() >= OPUS_SAMPLES_PER_PACKET * 2 {
            for (slot, sample) in self
                .pcm_i16
                .iter_mut()
                .zip(&self.pcm[..OPUS_SAMPLES_PER_PACKET * 2])
            {
                *slot = f32_to_i16(*sample);
            }
            let pending = u64::try_from(self.pcm.len() / 2).unwrap_or(u64::MAX);
            let timestamp = start
                .wrapping_add(u32::try_from(produced.saturating_sub(pending)).unwrap_or(u32::MAX));
            self.pcm.drain(..OPUS_SAMPLES_PER_PACKET * 2);
            let length = self
                .encoder
                .encode(&self.pcm_i16, &mut self.output)
                .map_err(|error| MediaConversionError::OpusEncoder(error.to_string()))?;
            if length == 0 {
                continue;
            }
            let sequence = self.sequence;
            self.sequence = self.sequence.wrapping_add(1);
            let packet = Packet {
                header: rtc::rtp::header::Header {
                    version: 2,
                    marker: true,
                    sequence_number: sequence,
                    timestamp,
                    ..Default::default()
                },
                payload: Bytes::copy_from_slice(&self.output[..length]),
            };
            // A header without extensions always marshals into its own size.
            let data = packet
                .marshal()
                .map_or_else(|_| Bytes::new(), bytes::BytesMut::freeze);
            packets.push(PacketData::Audio { timestamp, data });
        }
        Ok(packets)
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn f32_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use opus::{Application, Encoder as OpusEncoder};
    use rtc::rtp::{codec::av1::Av1Payloader, packetizer::Payloader};
    use rtc::shared::marshal::Unmarshal;
    use std::io::Cursor;

    use super::*;

    #[test]
    fn creates_avc_sequence_and_access_unit_tags() -> Result<(), MediaConversionError> {
        let sps = [0x67, 0x42, 0x00, 0x1f, 0xe5];
        let pps = [0x68, 0xce, 0x06, 0xe2];
        let sequence = avc_sequence_header(&sps, &pps)?;
        assert_eq!(&sequence[..5], &[0x17, 0, 0, 0, 0]);
        assert_eq!(sequence[5], 1);
        assert_eq!(sequence[6], 0x42);

        let (frame, keyframe) = avc_access_unit(&[Bytes::from_static(&[0x65, 1, 2])])?;
        assert_eq!(&frame[..5], &[0x17, 1, 0, 0, 0]);
        assert_eq!(&frame[5..9], &[0, 0, 0, 3]);
        assert!(keyframe, "an IDR slice is a key frame");
        let (_, keyframe) = avc_access_unit(&[Bytes::from_static(&[0x41, 1, 2])])?;
        assert!(!keyframe, "a slice that is no IDR is not");
        Ok(())
    }

    const SPS: [u8; 5] = [0x67, 0x42, 0x00, 0x1f, 0xe5];
    const PPS: [u8; 4] = [0x68, 0xce, 0x06, 0xe2];

    #[test]
    fn reads_the_parameter_sets_an_fmtp_line_states_out_of_band() {
        // `Z0IAH5WoFAFuQA==` and `aM4G4g==` are the SPS and the PPS of an encoder.
        const ENCODED_SPS: [u8; 10] = [0x67, 0x42, 0x00, 0x1f, 0x95, 0xa8, 0x14, 0x01, 0x6e, 0x40];
        const ENCODED_PPS: [u8; 4] = [0x68, 0xce, 0x06, 0xe2];
        let stated = Some((
            Bytes::from_static(&ENCODED_SPS),
            Bytes::from_static(&ENCODED_PPS),
        ));
        assert_eq!(
            sprop_parameter_sets(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f;sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM4G4g=="
            ),
            stated
        );
        // Spaces and further parameter sets are tolerated.
        assert_eq!(
            sprop_parameter_sets("sprop-parameter-sets=Z0IAH5WoFAFuQA== , aM4G4g==, aM4G4g=="),
            stated
        );
        // Both parameter sets have to be there, and in a shape the sequence header carries.
        for fmtp in [
            "packetization-mode=1",
            "sprop-parameter-sets=Z0IAH5WoFAFuQA==",
            "sprop-parameter-sets=aM4G4g==",
            "sprop-parameter-sets=!not base64,aM4G4g==",
            "sprop-parameter-sets=Z0A=,aM4G4g==",
        ] {
            assert_eq!(sprop_parameter_sets(fmtp), None, "{fmtp}");
        }
    }

    #[test]
    fn publishes_the_sequence_header_from_the_parameter_sets_of_the_offer()
    -> Result<(), MediaConversionError> {
        let sps = Bytes::from_static(&SPS);
        let pps = Bytes::from_static(&PPS);
        let mut encoder = TrackFrameEncoder::new(
            RtpCodecKind::Video,
            "video/H264",
            0,
            Some((sps.clone(), pps.clone())),
        )?;

        // A keyframe that carries no parameter set: the header comes from the offer.
        let frames = encoder.push(&video_packet(0, 1_000, true, &[0x65, 0x88, 0x84, 0x21]))?;
        assert_eq!(frames.len(), 2);
        let [
            FrameData::Video { data, .. },
            FrameData::Video { data: keyframe, .. },
        ] = frames.as_slice()
        else {
            panic!("the frames are video");
        };
        assert_eq!(data, &avc_sequence_header(&sps, &pps)?);
        assert_eq!(&keyframe[..5], &[0x17, 1, 0, 0, 0]);

        // The header goes out once.
        let frames = encoder.push(&video_packet(1, 1_033, true, &[0x65, 0x88, 0x84, 0x21]))?;
        assert_eq!(frames.len(), 1);
        Ok(())
    }

    #[test]
    fn parameter_sets_in_band_replace_the_ones_of_the_offer() -> Result<(), MediaConversionError> {
        let mut encoder = TrackFrameEncoder::new(
            RtpCodecKind::Video,
            "video/H264",
            0,
            Some((Bytes::from_static(&SPS), Bytes::from_static(&PPS))),
        )?;
        let mut changed_sps = SPS;
        changed_sps[4] = 0x1a;
        let changed_pps = [0x68, 0xce, 0x06, 0xe3];

        let frames = encoder.push(&video_packet(0, 1_000, true, &changed_sps))?;
        assert_eq!(frames.len(), 1);
        let frames = encoder.push(&video_packet(1, 1_000, true, &changed_pps))?;
        assert_eq!(frames.len(), 1);
        let [FrameData::Video { data, .. }] = frames.as_slice() else {
            panic!("the frame is video");
        };
        assert_eq!(data, &avc_sequence_header(&changed_sps, &changed_pps)?);
        Ok(())
    }

    #[test]
    fn a_publisher_without_out_of_band_parameter_sets_waits_for_in_band_ones()
    -> Result<(), MediaConversionError> {
        let mut encoder = TrackFrameEncoder::new(RtpCodecKind::Video, "video/H264", 0, None)?;
        let frames = encoder.push(&video_packet(0, 1_000, true, &[0x65, 0x88, 0x84, 0x21]))?;
        assert_eq!(frames.len(), 1);
        let [FrameData::Video { data, .. }] = frames.as_slice() else {
            panic!("the frame is video");
        };
        assert_eq!(data[1], avc_packet_type::AVC_NALU);
        Ok(())
    }

    #[test]
    fn rejects_truncated_length_prefixed_nalus() {
        let error = split_length_prefixed_nalus(Bytes::from_static(&[0, 0, 0, 8, 1]))
            .expect_err("truncated NAL must fail");
        assert!(matches!(error, MediaConversionError::InvalidH264(_)));
    }

    #[test]
    fn rtp_timestamp_wraps_safely() {
        assert_eq!(
            timestamp_millis(u32::MAX - 89_999, 0, H264_CLOCK_RATE),
            1_000
        );
    }

    #[test]
    fn converts_opus_packets_to_aac_frames() -> Result<()> {
        let mut opus_encoder =
            OpusEncoder::new(OPUS_CLOCK_RATE, Channels::Stereo, Application::Audio)?;
        let mut converter = AudioFrameEncoder::new(2)?;
        let pcm = vec![0_i16; 960 * AAC_CHANNELS];
        let mut sequence_header_seen = false;
        let mut raw_frame_seen = false;

        for index in 0_u32..10 {
            let mut payload = vec![0_u8; 4_000];
            let payload_len = opus_encoder.encode(&pcm, &mut payload)?;
            payload.truncate(payload_len);
            let packet = Packet {
                header: rtc::rtp::header::Header {
                    timestamp: index * 960,
                    ..Default::default()
                },
                payload: Bytes::from(payload),
            };
            for frame in converter.push(&packet)? {
                if let FrameData::Audio { data, .. } = frame {
                    sequence_header_seen |=
                        data.get(1).copied() == Some(aac_packet_type::AAC_SEQHDR);
                    raw_frame_seen |= data.get(1).copied() == Some(aac_packet_type::AAC_RAW);
                }
            }
        }

        assert!(sequence_header_seen);
        assert!(raw_frame_seen);
        Ok(())
    }

    #[test]
    fn preserves_opus_rtp_timestamp_gaps_in_aac_output() -> Result<()> {
        let mut opus_encoder =
            OpusEncoder::new(OPUS_CLOCK_RATE, Channels::Stereo, Application::Audio)?;
        let mut converter = AudioFrameEncoder::new(2)?;
        let pcm = vec![0_i16; 960 * AAC_CHANNELS];
        let mut raw_timestamps = Vec::new();

        for timestamp in (0_u32..10)
            .map(|index| index * 960)
            .chain((0_u32..10).map(|index| 48_000 + index * 960))
        {
            let mut payload = vec![0_u8; 4_000];
            let payload_len = opus_encoder.encode(&pcm, &mut payload)?;
            payload.truncate(payload_len);
            let packet = Packet {
                header: rtc::rtp::header::Header {
                    timestamp,
                    ..Default::default()
                },
                payload: Bytes::from(payload),
            };
            for frame in converter.push(&packet)? {
                if let FrameData::Audio {
                    timestamp, data, ..
                } = frame
                    && data.get(1).copied() == Some(aac_packet_type::AAC_RAW)
                {
                    raw_timestamps.push(timestamp);
                }
            }
        }

        assert!(raw_timestamps.iter().any(|timestamp| *timestamp >= 1_000));
        assert!(raw_timestamps.windows(2).all(|pair| pair[0] <= pair[1]));
        Ok(())
    }

    fn video_packet(sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Packet {
        Packet {
            header: rtc::rtp::header::Header {
                sequence_number: sequence,
                timestamp,
                marker,
                ..Default::default()
            },
            payload: Bytes::copy_from_slice(payload),
        }
    }

    /// One fragment of an IDR slice carried in a FU-A packet.
    fn fragment(
        sequence: u16,
        timestamp: u32,
        start: bool,
        end: bool,
        marker: bool,
        data: &[u8],
    ) -> Packet {
        let fu_header = H264_NAL_IDR | (u8::from(start) << 7) | (u8::from(end) << 6);
        let mut payload = vec![0x7c, fu_header];
        payload.extend_from_slice(data);
        video_packet(sequence, timestamp, marker, &payload)
    }

    /// The length-prefixed NAL units of the video frames.
    fn video_nalus(frames: &[FrameData]) -> Vec<&[u8]> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                FrameData::Video { data, .. }
                    if data.get(1).copied() == Some(avc_packet_type::AVC_NALU) =>
                {
                    Some(&data[5..])
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_nalu_that_lost_a_fragment_is_dropped_as_a_whole() -> Result<(), MediaConversionError> {
        let mut encoder = VideoFrameEncoder::default();
        // One NAL unit in three fragments, the middle one lost on the way.
        encoder.push(&fragment(100, 9_000, true, false, false, &[0xaa]))?;
        let frames = [
            encoder.push(&fragment(102, 9_000, false, false, false, &[0xbb]))?,
            encoder.push(&fragment(103, 9_000, false, true, true, &[0xcc]))?,
        ]
        .concat();
        assert!(video_nalus(&frames).is_empty());

        // The NAL unit that follows is assembled again.
        let frames = [
            encoder.push(&fragment(104, 12_000, true, false, false, &[0x11]))?,
            encoder.push(&fragment(105, 12_000, false, false, false, &[0x22]))?,
            encoder.push(&fragment(106, 12_000, false, true, true, &[0x33]))?,
        ]
        .concat();
        assert_eq!(
            video_nalus(&frames),
            [&[0, 0, 0, 4, 0x65, 0x11, 0x22, 0x33][..]]
        );
        Ok(())
    }

    #[test]
    fn a_late_fragment_does_not_revive_a_dropped_nalu() -> Result<(), MediaConversionError> {
        let mut encoder = VideoFrameEncoder::default();
        encoder.push(&fragment(100, 9_000, true, false, false, &[0xaa]))?;
        encoder.push(&fragment(102, 9_000, false, false, false, &[0xbb]))?;
        // The publisher answers the loss report after the gap was seen.
        let frames = [
            encoder.push(&fragment(101, 9_000, false, false, false, &[0xab]))?,
            encoder.push(&fragment(103, 9_000, false, true, true, &[0xcc]))?,
        ]
        .concat();
        assert!(video_nalus(&frames).is_empty());
        Ok(())
    }

    #[test]
    fn a_nalu_is_kept_when_its_sequence_numbers_wrap() -> Result<(), MediaConversionError> {
        let mut encoder = VideoFrameEncoder::default();
        let frames = [
            encoder.push(&fragment(u16::MAX - 1, 9_000, true, false, false, &[0xaa]))?,
            encoder.push(&fragment(u16::MAX, 9_000, false, false, false, &[0xbb]))?,
            encoder.push(&fragment(0, 9_000, false, true, true, &[0xcc]))?,
        ]
        .concat();
        assert_eq!(
            video_nalus(&frames),
            [&[0, 0, 0, 4, 0x65, 0xaa, 0xbb, 0xcc][..]]
        );
        Ok(())
    }

    #[test]
    fn a_gap_between_access_units_keeps_the_next_nalu() -> Result<(), MediaConversionError> {
        let mut encoder = VideoFrameEncoder::default();
        encoder.push(&video_packet(10, 9_000, true, &[0x65, 0xaa, 0x01]))?;
        let frames = encoder.push(&video_packet(20, 12_000, true, &[0x65, 0xbb, 0x02]))?;
        assert_eq!(video_nalus(&frames), [&[0, 0, 0, 3, 0x65, 0xbb, 0x02][..]]);
        Ok(())
    }

    #[test]
    fn the_packet_that_ends_a_frame_states_whether_it_is_a_key_frame()
    -> Result<(), MediaConversionError> {
        let mut encoder = VideoFrameEncoder::default();
        // A key frame of two fragments.
        encoder.push(&fragment(0, 0, true, false, false, &[0x65, 1, 2]))?;
        assert_eq!(
            encoder.ended_key_frame, None,
            "the frame did not end with the packet"
        );
        encoder.push(&fragment(1, 0, false, true, true, &[3, 4]))?;
        assert_eq!(encoder.ended_key_frame, Some(true));

        encoder.push(&video_packet(2, 3_000, true, &[0x41, 5, 6]))?;
        assert_eq!(encoder.ended_key_frame, Some(false));
        Ok(())
    }

    /// Where a sample of `rate` hertz lies on the timeline of seconds.
    fn seconds_of(sample: usize, rate: u32) -> f64 {
        f64::from(u32::try_from(sample).expect("a second of samples fits in a u32"))
            / f64::from(rate)
    }

    /// One second of a sine of `frequency` hertz, interleaved.
    fn sine(rate: u32, frequency: f64, channels: usize) -> Vec<f32> {
        (0..rate as usize)
            .flat_map(|sample| {
                let phase = 2.0 * std::f64::consts::PI * frequency * seconds_of(sample, rate);
                std::iter::repeat_n(phase.sin() as f32, channels)
            })
            .collect()
    }

    #[test]
    fn resampler_keeps_a_tone_and_its_timeline() {
        for (input_rate, channels) in [
            (44_100_u32, 2_usize),
            (22_050, 1),
            (96_000, 2),
            (16_000, 1),
            (48_000, 2),
        ] {
            let mut resampler = RationalResampler::new(input_rate, OPUS_CLOCK_RATE, channels);
            let input = sine(input_rate, 1_000.0, channels);
            let mut output = Vec::new();
            // The decoder delivers 1024 samples per frame.
            for frame in input.chunks(1024 * channels) {
                resampler.push(frame);
                resampler.drain(&mut output);
            }

            let produced = output.len() / channels;
            // The last half filter of input has no output: it lacks the samples after it.
            let tolerance = (resampler.taps / 2 + 1) * 48_000 / input_rate as usize + 1;
            assert!(
                (48_000 - tolerance..=48_000).contains(&produced),
                "{input_rate} Hz produced {produced} samples"
            );
            let mut signal = 0.0_f64;
            let mut error = 0.0_f64;
            for sample in resampler.taps..produced - resampler.taps {
                let ideal =
                    (2.0 * std::f64::consts::PI * 1_000.0 * seconds_of(sample, 48_000)).sin();
                let deviation = f64::from(output[sample * channels]) - ideal;
                signal += ideal * ideal;
                error += deviation * deviation;
            }
            let ratio = signal / error;
            assert!(
                ratio > 10_f64.powi(4),
                "{input_rate} Hz: signal to error ratio {ratio}"
            );
        }
    }

    #[test]
    fn aac_becomes_opus_on_the_sample_clock() -> Result<()> {
        // 44.1 kHz stereo: the most common audio of published streams.
        const RATE: u32 = 44_100;
        const FRAMES: usize = 40;
        let aac = AacEncoder::new(EncoderParams {
            bit_rate: BitRate::VbrMedium,
            sample_rate: RATE,
            transport: fdk_aac::enc::Transport::Raw,
            channels: ChannelMode::Stereo,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .map_err(|error| MediaConversionError::AacEncoder(format!("{error:?}")))?;
        let info = aac
            .info()
            .map_err(|error| MediaConversionError::AacEncoder(format!("{error:?}")))?;
        let mut converter =
            AacToOpusEncoder::new(&info.confBuf[..usize::try_from(info.confSize)?])?;
        let tone = sine(RATE, 440.0, 2);
        let mut opus_decoder = opus::Decoder::new(OPUS_CLOCK_RATE, Channels::Stereo)
            .map_err(|error| MediaConversionError::OpusEncoder(error.to_string()))?;
        let mut encoded = vec![0_u8; 2_048];
        let mut decoded_all: Vec<i16> = Vec::new();
        let mut timestamps = Vec::new();
        for index in 0..FRAMES {
            let frame = &tone[index * 1_024 * 2..(index + 1) * 1_024 * 2];
            let pcm: Vec<i16> = frame.iter().map(|sample| f32_to_i16(*sample)).collect();
            let size = aac
                .encode(&pcm, &mut encoded)
                .map_err(|error| MediaConversionError::AacEncoder(format!("{error:?}")))?
                .output_size;
            let timestamp = u32::try_from(index)? * 23;
            for packet in converter.push(timestamp, &encoded[..size])? {
                let PacketData::Audio { timestamp, data } = packet else {
                    panic!("the packet is audio");
                };
                let packet = Packet::unmarshal(&mut Cursor::new(&data[..]))?;
                assert_eq!(packet.header.timestamp, timestamp);
                assert!(packet.header.marker);
                let mut decoded = vec![0_i16; 5_760 * 2];
                let samples = opus_decoder
                    .decode(&packet.payload, &mut decoded, false)
                    .map_err(|error| MediaConversionError::OpusEncoder(error.to_string()))?;
                assert_eq!(samples, OPUS_SAMPLES_PER_PACKET);
                decoded_all.extend_from_slice(&decoded[..samples * 2]);
                timestamps.push(timestamp);
            }
        }

        // 40 frames of 1024 samples at 44.1 kHz are 44 898 samples at 48 kHz: 46 packets.
        assert!((45..=47).contains(&timestamps.len()), "{timestamps:?}");
        assert_eq!(timestamps[0], 0);
        assert!(
            timestamps
                .windows(2)
                .all(|pair| pair[1] - pair[0] == OPUS_SAMPLES_PER_PACKET as u32)
        );
        // The left channel, from the first sample the encoder let through: the encoder
        // holds back its first frames.
        let left: Vec<i16> = decoded_all
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| frame[0])
            .skip_while(|sample| sample.unsigned_abs() < 100)
            .collect();
        let cycles = left
            .windows(2)
            .filter(|pair| pair[0] <= 0 && pair[1] > 0)
            .count();
        let seconds = f64::from(u32::try_from(left.len())?) / f64::from(OPUS_CLOCK_RATE);
        let frequency = f64::from(u32::try_from(cycles)?) / seconds;
        assert!((434.0..446.0).contains(&frequency), "{frequency} Hz");

        // A stream that skipped ahead starts a new timeline at the frame that resumes it.
        let frame = &tone[..1_024 * 2];
        let pcm: Vec<i16> = frame.iter().map(|sample| f32_to_i16(*sample)).collect();
        let size = aac
            .encode(&pcm, &mut encoded)
            .map_err(|error| MediaConversionError::AacEncoder(format!("{error:?}")))?
            .output_size;
        let resumed = converter.push(10_000, &encoded[..size])?;
        assert!(
            resumed.is_empty()
                || resumed.iter().all(|packet| matches!(
                    packet, PacketData::Audio { timestamp, .. } if *timestamp >= 480_000
                ))
        );
        Ok(())
    }

    use crate::av1::fixtures::{
        frame_obu as av1_frame, sequence_header_obu as av1_sequence_header_obu,
        temporal_unit as av1_unit,
    };

    /// The RTP packets that carry a temporal unit, the way a publisher's
    /// packetizer splits it, numbered from `sequence` and on `timestamp` of the
    /// 90 kHz clock.
    fn av1_packets(sequence: u16, timestamp: u32, unit: &Bytes) -> Result<Vec<Packet>> {
        let mut payloader = Av1Payloader::default();
        let payloads = payloader.payload(1_200, unit)?;
        let last = payloads.len() - 1;
        let mut packets = Vec::new();
        for (index, payload) in payloads.into_iter().enumerate() {
            packets.push(Packet {
                header: rtc::rtp::header::Header {
                    sequence_number: sequence + u16::try_from(index)?,
                    timestamp,
                    marker: index == last,
                    ..Default::default()
                },
                payload,
            });
        }
        Ok(packets)
    }

    /// The bytes and the timestamp of a video message.
    fn video(frame: &FrameData) -> (Bytes, u32) {
        let FrameData::Video { timestamp, data } = frame else {
            panic!("a video message");
        };
        (data.clone(), *timestamp)
    }

    /// The types of the OBUs a coded-frames message of AV1 carries.
    fn obu_kinds(message: &[u8]) -> Vec<u8> {
        av1::split_obus(&message[5..])
            .iter()
            .map(|obu| av1::parse_obu(obu).expect("an OBU").0)
            .collect()
    }

    #[test]
    fn av1_frames_come_out_of_the_rtp_packets_of_a_publisher() -> Result<()> {
        let mut encoder = Av1FrameEncoder::default();
        let key = av1_unit(&[av1_sequence_header_obu(), av1_frame(true, 40)]);
        let inter = av1_unit(&[av1_frame(false, 40)]);
        let mut frames = Vec::new();
        for (index, unit) in [&key, &inter, &key].into_iter().enumerate() {
            let index = u32::try_from(index)?;
            for packet in av1_packets(u16::try_from(index)? * 10, index * 3_000, unit)? {
                frames.extend(encoder.push(&packet)?);
            }
        }

        // The sequence start goes out ahead of the first key frame that
        // carries its sequence header, and not again while the header stays.
        assert_eq!(frames.len(), 4);
        let (record, timestamp) = video(&frames[0]);
        assert_eq!(
            &record[..9],
            &[0x90, b'a', b'v', b'0', b'1', 0x81, 0x08, 0x0c, 0x00]
        );
        assert_eq!(timestamp, 0);
        let (frame, timestamp) = video(&frames[1]);
        assert_eq!(
            &frame[..6],
            &[
                0x91,
                b'a',
                b'v',
                b'0',
                b'1',
                (av1::OBU_SEQUENCE_HEADER << 3) | 0x02
            ]
        );
        assert_eq!(
            obu_kinds(&frame),
            [av1::OBU_SEQUENCE_HEADER, av1::OBU_FRAME]
        );
        assert_eq!(timestamp, 0);
        let (frame, timestamp) = video(&frames[2]);
        assert_eq!(frame[0], 0xa1);
        assert_eq!(obu_kinds(&frame), [av1::OBU_FRAME]);
        assert_eq!(timestamp, 33);
        let (frame, timestamp) = video(&frames[3]);
        assert_eq!(frame[0], 0x91);
        assert_eq!(
            obu_kinds(&frame),
            [av1::OBU_SEQUENCE_HEADER, av1::OBU_FRAME]
        );
        assert_eq!(timestamp, 66);
        Ok(())
    }

    #[test]
    fn a_lost_packet_skips_the_rest_of_its_av1_temporal_unit() -> Result<()> {
        let mut encoder = Av1FrameEncoder::default();
        let packets = av1_packets(0, 0, &av1_unit(&[av1_frame(true, 3_000)]))?;
        assert!(packets.len() > 2, "the frame spans several packets");
        let mut frames = Vec::new();
        for packet in &packets[..1] {
            frames.extend(encoder.push(packet)?);
        }
        // The packet in the middle is lost.
        for packet in &packets[2..] {
            frames.extend(encoder.push(packet)?);
        }
        assert!(
            frames.is_empty(),
            "what is left of the unit cannot be decoded"
        );

        // The next unit arrives whole.
        for packet in av1_packets(10, 3_000, &av1_unit(&[av1_frame(false, 40)]))? {
            frames.extend(encoder.push(&packet)?);
        }
        assert_eq!(frames.len(), 1);
        let (frame, timestamp) = video(&frames[0]);
        assert_eq!(frame[0], 0xa1);
        // The timeline starts at the first frame that goes out.
        assert_eq!(timestamp, 0);
        Ok(())
    }

    #[test]
    fn a_packet_lost_inside_a_unit_skips_it_whatever_arrives_of_it() -> Result<()> {
        // The first packet of a unit: an aggregation header that opens an OBU and
        // states that it continues in a later packet, then a fragment of the OBU.
        let mut payload = vec![0x50];
        payload.extend_from_slice(&av1_frame(false, 3_000)[..600]);
        let fragment = Packet {
            header: rtc::rtp::header::Header::default(),
            payload: Bytes::from(payload),
        };
        // A packet that opens an OBU of its own, the end of a unit.
        let mut payload = vec![0x10];
        payload.extend_from_slice(&av1_frame(false, 40));
        let opened = Packet {
            header: rtc::rtp::header::Header {
                sequence_number: 3,
                marker: true,
                ..Default::default()
            },
            payload: Bytes::from(payload),
        };
        assert!(
            Av1Depacketizer::default().is_partition_head(&opened.payload),
            "the packet opens an OBU"
        );

        let mut encoder = Av1FrameEncoder::default();
        let mut frames = Vec::new();
        frames.extend(encoder.push(&fragment)?);
        // The two packets after the first are lost. What arrives then opens an
        // OBU, which still belongs to the unit that lost packets.
        frames.extend(encoder.push(&opened)?);
        assert!(
            frames.is_empty(),
            "the unit lost packets in the middle, so none of it goes out"
        );

        for packet in av1_packets(10, 3_000, &av1_unit(&[av1_frame(false, 40)]))? {
            frames.extend(encoder.push(&packet)?);
        }
        assert_eq!(frames.len(), 1, "the next unit arrives whole");
        Ok(())
    }

    #[test]
    fn a_packet_that_arrives_late_or_twice_does_not_change_the_unit_in_progress() -> Result<()> {
        let mut encoder = Av1FrameEncoder::default();
        // A unit of two packets.
        let packets = av1_packets(0, 0, &av1_unit(&[av1_frame(false, 1_500)]))?;
        assert_eq!(packets.len(), 2, "the frame spans two packets");
        let mut frames = Vec::new();
        frames.extend(encoder.push(&packets[0])?);
        // The first packet again, then the end of the unit.
        frames.extend(encoder.push(&packets[0])?);
        frames.extend(encoder.push(&packets[1])?);
        assert!(
            frames.is_empty(),
            "a unit a packet of which arrived twice goes out whole or not at all"
        );

        for packet in av1_packets(10, 3_000, &av1_unit(&[av1_frame(false, 40)]))? {
            frames.extend(encoder.push(&packet)?);
        }
        assert_eq!(frames.len(), 1, "the next unit arrives whole");
        Ok(())
    }

    #[test]
    fn a_temporal_unit_beyond_the_size_a_frame_needs_is_refused_not_buffered() -> Result<()> {
        let mut encoder = Av1FrameEncoder {
            max_temporal_unit_bytes: 100,
            ..Av1FrameEncoder::default()
        };
        // The packet of a unit whose end is never marked, in sequence again and again.
        let packets = av1_packets(0, 0, &av1_unit(&[av1_frame(false, 60)]))?;
        assert_eq!(packets.len(), 1);
        let packet = |sequence: u16| Packet {
            header: rtc::rtp::header::Header {
                marker: false,
                sequence_number: sequence,
                ..Default::default()
            },
            payload: packets[0].payload.clone(),
        };
        assert!(encoder.push(&packet(0))?.is_empty());
        assert!(matches!(
            encoder.push(&packet(1)),
            Err(MediaConversionError::InvalidAv1(_))
        ));
        // What follows of that unit is skipped, and the next one arrives whole.
        assert!(encoder.push(&packet(2))?.is_empty());
        let mut frames = Vec::new();
        for packet in av1_packets(10, 3_000, &av1_unit(&[av1_frame(false, 40)]))? {
            frames.extend(encoder.push(&packet)?);
        }
        assert_eq!(frames.len(), 1);
        Ok(())
    }

    #[test]
    fn the_packet_that_ends_a_temporal_unit_states_whether_it_is_a_key_frame() -> Result<()> {
        let mut encoder = Av1FrameEncoder::default();
        // A key temporal unit with its sequence header, too large for one packet.
        let key = av1_packets(
            0,
            0,
            &av1_unit(&[av1_sequence_header_obu(), av1_frame(true, 1_500)]),
        )?;
        assert!(key.len() > 1, "the unit spans several packets");
        for packet in &key[..key.len() - 1] {
            encoder.push(packet)?;
            assert_eq!(encoder.ended_key_frame, None);
        }
        encoder.push(key.last().expect("a last packet"))?;
        assert_eq!(encoder.ended_key_frame, Some(true));

        for packet in av1_packets(10, 3_000, &av1_unit(&[av1_frame(false, 40)]))? {
            encoder.push(&packet)?;
        }
        assert_eq!(encoder.ended_key_frame, Some(false));
        Ok(())
    }
}
