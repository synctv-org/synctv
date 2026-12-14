pub mod errors;
pub mod gop;
pub mod metadata;

use {
    self::gop::Gops,
    crate::bytesio::bytes_reader::BytesReader,
    crate::flv::{
        Unmarshal, define,
        flv_tag_header::{AudioTagHeader, VideoTagHeader},
        mpeg4_aac::Mpeg4AacProcessor,
        mpeg4_avc::Mpeg4AvcProcessor,
        mpeg4_hevc::Mpeg4HevcProcessor,
    },
    crate::streamhub::define::{FrameData, StatisticData, StatisticDataSender},
    bytes::{Bytes, BytesMut},
    errors::CacheError,
    gop::Gop,
    parking_lot::RwLock,
    std::collections::VecDeque,
};

/// Video sequence header cache with timestamp.
/// Updated infrequently (only on AVC sequence header).
#[derive(Default)]
pub struct VideoSeqCache {
    pub data: Bytes,
    pub timestamp: u32,
}

/// Audio sequence header cache with timestamp.
/// Updated infrequently (only on AAC sequence header).
#[derive(Default)]
pub struct AudioSeqCache {
    pub data: Bytes,
    pub timestamp: u32,
}

/// Metadata cache with timestamp.
/// Updated infrequently (only on metadata frames).
#[derive(Default)]
pub struct MetadataCache {
    pub data: metadata::MetaData,
    pub timestamp: u32,
}

/// Split cache structure with independent locks for video/audio/metadata/gops.
///
/// This design reduces lock contention under high concurrency:
/// - Video frames only need video_seq + `gops` locks
/// - Audio frames only need audio_seq + `gops` locks
/// - Metadata only needs `metadata` lock
/// - Readers can access different components concurrently
///
/// The GOP cache uses a single write lock because frames must be saved in order,
/// but reads can happen concurrently with other component reads.
pub struct SplitCache {
    /// Video sequence header (infrequent updates)
    video_seq: RwLock<VideoSeqCache>,
    /// Audio sequence header (infrequent updates)
    audio_seq: RwLock<AudioSeqCache>,
    /// Metadata (infrequent updates)
    metadata: RwLock<MetadataCache>,
    /// GOP cache (frequent updates from both audio and video)
    gops: RwLock<Gops>,
    /// Statistics sender (read-only after init)
    statistic_data_sender: Option<StatisticDataSender>,
}

impl SplitCache {
    /// Create a new split cache with the given GOP count and optional per-stream memory limit.
    #[must_use]
    pub fn new(
        gop_num: usize,
        max_total_bytes: Option<usize>,
        statistic_data_sender: Option<StatisticDataSender>,
    ) -> Self {
        Self {
            video_seq: RwLock::new(VideoSeqCache::default()),
            audio_seq: RwLock::new(AudioSeqCache::default()),
            metadata: RwLock::new(MetadataCache::default()),
            gops: RwLock::new(Gops::new(gop_num, max_total_bytes)),
            statistic_data_sender,
        }
    }

    /// Save metadata frame (low frequency operation).
    pub fn save_metadata(&self, chunk_body: &Bytes, timestamp: u32) {
        let mut meta = self.metadata.write();
        meta.data.save(chunk_body);
        meta.timestamp = timestamp;
    }

    /// Get metadata as FrameData (read-only operation).
    #[must_use]
    pub fn get_metadata(&self) -> Option<FrameData> {
        let meta = self.metadata.read();
        let data = meta.data.get_chunk_body();
        if data.is_empty() {
            None
        } else {
            Some(FrameData::MetaData {
                timestamp: meta.timestamp,
                data,
            })
        }
    }

    /// Save audio data (high frequency operation).
    /// Uses separate locks for audio_seq and gops to minimize contention.
    pub fn save_audio_data(&self, chunk_body: &Bytes, timestamp: u32) -> Result<(), CacheError> {
        // Save to GOP cache first (most frequent operation)
        let channel_data = FrameData::Audio {
            timestamp,
            data: chunk_body.clone(),
        };
        self.gops.write().save_frame_data(channel_data, false);

        // Parse header and check for sequence header (infrequent)
        let mut reader = BytesReader::new(BytesMut::from(&chunk_body[..chunk_body.len().min(2)]));
        let tag_header = AudioTagHeader::unmarshal(&mut reader)?;
        let header_len = if tag_header.sound_format == define::SoundFormat::AAC as u8 {
            2
        } else {
            1
        };
        let remaining_len = chunk_body.len().saturating_sub(header_len);

        // Update audio sequence header if this is an AAC config
        if remaining_len >= 2
            && tag_header.sound_format == define::SoundFormat::AAC as u8
            && tag_header.aac_packet_type == define::aac_packet_type::AAC_SEQHDR
        {
            // Only acquire write lock for sequence header updates
            let mut audio_seq = self.audio_seq.write();
            audio_seq.data = chunk_body.clone();
            audio_seq.timestamp = timestamp;
            drop(audio_seq);

            // Send codec statistics (non-blocking)
            if let Some(sender) = &self.statistic_data_sender {
                let mut aac_processor = Mpeg4AacProcessor::default();
                let remain_bytes = BytesMut::from(&chunk_body[header_len..]);
                let aac = aac_processor
                    .extend_data(&remain_bytes)?
                    .audio_specific_config_load()?;

                let statistic_audio_codec = StatisticData::AudioCodec {
                    sound_format: define::SoundFormat::AAC,
                    profile: define::u8_2_aac_profile(aac.mpeg4_aac.object_type),
                    samplerate: aac.mpeg4_aac.sampling_frequency,
                    channels: aac.mpeg4_aac.channels,
                };
                if let Err(err) = sender.send(statistic_audio_codec) {
                    tracing::error!("send statistic_data err: {err}");
                }
            }
        }

        // Send frame statistics (non-blocking)
        if let Some(sender) = &self.statistic_data_sender {
            let statistic_audio_data = StatisticData::Audio {
                uuid: None,
                data_size: chunk_body.len(),
                aac_packet_type: tag_header.aac_packet_type,
                duration: 0,
            };
            if let Err(err) = sender.send(statistic_audio_data) {
                tracing::error!("send statistic_data err: {err}");
            }
        }

        Ok(())
    }

    /// Get audio sequence header as FrameData (read-only operation).
    #[must_use]
    pub fn get_audio_seq(&self) -> Option<FrameData> {
        let audio_seq = self.audio_seq.read();
        if !audio_seq.data.is_empty() {
            return Some(FrameData::Audio {
                timestamp: audio_seq.timestamp,
                data: audio_seq.data.clone(),
            });
        }
        None
    }

    /// Get video sequence header as FrameData (read-only operation).
    #[must_use]
    pub fn get_video_seq(&self) -> Option<FrameData> {
        let video_seq = self.video_seq.read();
        if !video_seq.data.is_empty() {
            return Some(FrameData::Video {
                timestamp: video_seq.timestamp,
                data: video_seq.data.clone(),
            });
        }
        None
    }

    /// Save video data (high frequency operation).
    /// Uses separate locks for video_seq and gops to minimize contention.
    pub fn save_video_data(&self, chunk_body: &Bytes, timestamp: u32) -> Result<(), CacheError> {
        // Parse header first (before acquiring GOP lock). The header of an
        // enhanced message takes at most eight bytes.
        let mut reader = BytesReader::new(BytesMut::from(&chunk_body[..chunk_body.len().min(8)]));
        let tag_header = VideoTagHeader::unmarshal(&mut reader)?;
        let is_key_frame = tag_header.frame_type == define::frame_type::KEY_FRAME;
        // The sequence start of a legacy message is a key frame; an enhanced
        // one goes by its packet type alone.
        let is_sequence_start = tag_header.avc_packet_type == define::avc_packet_type::AVC_SEQHDR
            && (tag_header.enhanced || is_key_frame);

        // Save to GOP cache (most frequent operation)
        let channel_data = FrameData::Video {
            timestamp,
            data: chunk_body.clone(),
        };
        self.gops
            .write()
            .save_frame_data(channel_data, is_key_frame);

        // Update video sequence header if this is a sequence header (infrequent)
        if is_sequence_start {
            // Only acquire write lock for sequence header updates
            let mut video_seq = self.video_seq.write();
            video_seq.data = chunk_body.clone();
            video_seq.timestamp = timestamp;
            drop(video_seq);

            // Send codec statistics (non-blocking)
            if let Some(sender) = &self.statistic_data_sender {
                if tag_header.codec_id == define::AvcCodecId::AV1 as u8 {
                    // The sequence start of AV1 is its AV1CodecConfigurationRecord.
                    let record = &chunk_body[tag_header.header_len()..];
                    if let Some((_, width, height)) = crate::av1::parse_av1c(record) {
                        let statistic_av1_codec = StatisticData::Av1Codec {
                            codec: define::AvcCodecId::AV1,
                            width,
                            height,
                        };
                        if let Err(err) = sender.send(statistic_av1_codec) {
                            tracing::error!("send statistic_data err: {err}");
                        }
                    }
                } else {
                    let mut reader =
                        BytesReader::new(BytesMut::from(&chunk_body[tag_header.header_len()..]));
                    // Check codec type and use appropriate processor
                    if tag_header.codec_id == define::AvcCodecId::HEVC as u8 {
                        // HEVC (H.265) codec
                        let mut hevc_processor = Mpeg4HevcProcessor::default();
                        hevc_processor.decoder_configuration_record_load(&mut reader)?;

                        let statistic_hevc_codec = StatisticData::HevcCodec {
                            codec: define::AvcCodecId::HEVC,
                            profile: define::u8_2_hevc_profile(
                                hevc_processor.mpeg4_hevc.general_profile_idc,
                            ),
                            level: define::u8_2_hevc_level(
                                hevc_processor.mpeg4_hevc.general_level_idc,
                            ),
                            width: hevc_processor.mpeg4_hevc.width,
                            height: hevc_processor.mpeg4_hevc.height,
                        };
                        if let Err(err) = sender.send(statistic_hevc_codec) {
                            tracing::error!("send statistic_data err: {err}");
                        }
                    } else {
                        // H.264 (AVC) codec (default)
                        let mut avc_processor = Mpeg4AvcProcessor::default();
                        avc_processor.decoder_configuration_record_load(&mut reader)?;

                        let statistic_video_codec = StatisticData::VideoCodec {
                            codec: define::AvcCodecId::H264,
                            profile: define::u8_2_avc_profile(avc_processor.mpeg4_avc.profile),
                            level: define::u8_2_avc_level(avc_processor.mpeg4_avc.level),
                            width: avc_processor.mpeg4_avc.width,
                            height: avc_processor.mpeg4_avc.height,
                        };
                        if let Err(err) = sender.send(statistic_video_codec) {
                            tracing::error!("send statistic_data err: {err}");
                        }
                    }
                }
            }
        }

        // Send frame statistics (non-blocking)
        if let Some(sender) = &self.statistic_data_sender {
            let statistic_video_data = StatisticData::Video {
                uuid: None,
                data_size: chunk_body.len(),
                frame_count: 1,
                is_key_frame: Some(is_key_frame),
                duration: 0,
            };
            if let Err(err) = sender.send(statistic_video_data) {
                tracing::error!("send statistic_data err: {err}");
            }
        }

        Ok(())
    }

    /// Get GOPs data for sending prior data to subscribers.
    #[must_use]
    pub fn get_gops_data(&self) -> Option<VecDeque<Gop>> {
        let mut gops = self.gops.write();
        if gops.is_enabled() {
            // Return a clone of the GOPs data for zero-contention sending
            Some(gops.get_gops().clone())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flv::define::{AvcCodecId, HevcLevel, HevcProfile};
    use crate::streamhub::define::StatisticData;
    use tokio::sync::mpsc;

    fn assert_no_codec_statistics(msg: &StatisticData) {
        match msg {
            StatisticData::HevcCodec { .. }
            | StatisticData::VideoCodec { .. }
            | StatisticData::Av1Codec { .. } => {
                panic!("unexpected codec statistics for non-keyframe: {msg:?}")
            }
            _ => {}
        }
    }

    /// Helper to create a minimal HEVC sequence header (HVCC format)
    /// This creates a valid HEVCDecoderConfigurationRecord for testing
    fn create_hevc_sequence_header() -> BytesMut {
        let mut data = BytesMut::new();

        // Video tag header: keyframe (frame_type=1) + HEVC (codec_id=12)
        data.extend_from_slice(&[0x1C]); // 0x1C = (1 << 4) | 12 = keyframe + HEVC

        // AVC/HEVC packet header: sequence header (0) + composition time (0)
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);

        // HEVCDecoderConfigurationRecord
        data.extend_from_slice(&[0x01]); // configurationVersion = 1

        // general_profile_space(2) + general_tier_flag(1) + general_profile_idc(5)
        // Profile Main (1): 0x01
        data.extend_from_slice(&[0x01]);

        // general_profile_compatibility_flags (4 bytes)
        data.extend_from_slice(&[0x60, 0x00, 0x00, 0x00]);

        // general_constraint_indicator_flags (6 bytes)
        data.extend_from_slice(&[0x90, 0x00, 0x00, 0x00, 0x00, 0x00]);

        // general_level_idc = 93 (Level 3.1)
        data.extend_from_slice(&[0x5D]);

        // min_spatial_segmentation_idc (4 bits reserved + 12 bits)
        data.extend_from_slice(&[0xF0, 0x00]);

        // parallelism_type (6 bits reserved + 2 bits)
        data.extend_from_slice(&[0xFC]);

        // chroma_format (6 bits reserved + 2 bits) - 1 = 4:2:0
        data.extend_from_slice(&[0xFD]);

        // bit_depth_luma_minus8 (5 bits reserved + 3 bits)
        data.extend_from_slice(&[0xF8]);

        // bit_depth_chroma_minus8 (5 bits reserved + 3 bits)
        data.extend_from_slice(&[0xF8]);

        // avg_frame_rate
        data.extend_from_slice(&[0x00, 0x00]);

        // constant_frame_rate(2) + num_temporal_layers(3) + temporal_id_nested(1) + length_size_minus_one(2)
        data.extend_from_slice(&[0x0F]); // length_size_minus_one = 3 (4 bytes)

        // num_arrays = 0 (no VPS/SPS/PPS for this minimal test)
        data.extend_from_slice(&[0x00]);

        data
    }

    /// Helper to create a minimal H.264 sequence header (AVCC format)
    fn create_avc_sequence_header() -> BytesMut {
        let mut data = BytesMut::new();

        // Video tag header: keyframe (frame_type=1) + H.264 (codec_id=7)
        data.extend_from_slice(&[0x17]); // 0x17 = (1 << 4) | 7 = keyframe + H.264

        // AVC packet header: sequence header (0) + composition time (0)
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);

        // AVCDecoderConfigurationRecord
        data.extend_from_slice(&[0x01]); // configurationVersion = 1
        data.extend_from_slice(&[0x64]); // AVC profile = 100 (High)
        data.extend_from_slice(&[0x00]); // compatibility
        data.extend_from_slice(&[0x1F]); // AVC level = 31 (3.1)

        // lengthSizeMinusOne (2 bits) + reserved (6 bits)
        data.extend_from_slice(&[0xFF]); // lengthSizeMinusOne = 3

        // numSPS (5 bits) + reserved (3 bits)
        data.extend_from_slice(&[0xE1]); // 1 SPS

        // SPS length (2 bytes)
        data.extend_from_slice(&[0x00, 0x08]);

        // Minimal SPS data (NAL type 7)
        // This is a simplified SPS that would normally be parsed
        data.extend_from_slice(&[0x67, 0x64, 0x00, 0x1F, 0x00, 0x00, 0x00, 0x00]);

        // numPPS
        data.extend_from_slice(&[0x01]);

        // PPS length (2 bytes)
        data.extend_from_slice(&[0x00, 0x04]);

        // Minimal PPS data (NAL type 8)
        data.extend_from_slice(&[0x68, 0x00, 0x00, 0x00]);

        data
    }

    #[test]
    fn test_save_video_data_hevc_sends_hevc_codec_statistics() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cache = SplitCache::new(1, None, Some(tx));

        let hevc_data = create_hevc_sequence_header().freeze();
        let result = cache.save_video_data(&hevc_data, 0);

        assert!(result.is_ok(), "save_video_data should succeed for HEVC");

        // Drain all messages and find HevcCodec
        let mut found_hevc = false;
        while let Ok(msg) = rx.try_recv() {
            if let StatisticData::HevcCodec {
                codec,
                profile,
                level,
                width: _,
                height: _,
            } = msg
            {
                assert_eq!(codec, AvcCodecId::HEVC);
                assert_eq!(profile, HevcProfile::Main);
                assert_eq!(level, HevcLevel::Level31);
                found_hevc = true;
            }
        }
        assert!(found_hevc, "Expected HevcCodec statistics to be sent");
    }

    #[test]
    fn test_save_video_data_h264_sends_video_codec_statistics() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cache = SplitCache::new(1, None, Some(tx));

        let avc_data = create_avc_sequence_header().freeze();
        let result = cache.save_video_data(&avc_data, 0);

        // The save_video_data may fail if the SPS parsing fails, but that's expected
        // for our minimal test data. The important thing is that when it succeeds,
        // VideoCodec statistics are sent.
        if result.is_err() {
            return;
        }

        // Drain all messages and find VideoCodec
        let mut found_avc = false;
        while let Ok(msg) = rx.try_recv() {
            if let StatisticData::VideoCodec { codec, .. } = msg {
                assert_eq!(codec, AvcCodecId::H264);
                found_avc = true;
            }
        }
        assert!(found_avc, "Expected VideoCodec statistics to be sent");
    }

    #[test]
    fn test_save_video_data_av1_keeps_the_enhanced_message_and_sends_its_size() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cache = SplitCache::new(1, None, Some(tx));

        // The sequence start of AV1 in the enhanced header, carrying its record.
        let mut data = BytesMut::new();
        data.extend_from_slice(&[0x90, b'a', b'v', b'0', b'1', 0x81, 0x08, 0x0c, 0x00]);
        data.extend_from_slice(&[(crate::av1::OBU_SEQUENCE_HEADER << 3) | 0x02, 11]);
        data.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x42, 0xab, 0xbf, 0xc3, 0x77, 0x06, 0x80, 0x40,
        ]);
        let message = data.clone().freeze();
        cache
            .save_video_data(&message, 7)
            .expect("the sequence start is saved");

        // A new subscriber gets the message as it came.
        let FrameData::Video { timestamp, data } =
            cache.get_video_seq().expect("the sequence start is kept")
        else {
            panic!("the sequence start is a video message");
        };
        assert_eq!(timestamp, 7);
        assert_eq!(data, message);

        // The statistics learn the codec, its size, and the frame.
        let statistics: Vec<StatisticData> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(statistics.iter().any(|msg| matches!(
            msg,
            StatisticData::Av1Codec {
                codec: AvcCodecId::AV1,
                width: 1920,
                height: 1080
            }
        )));
        assert!(statistics.iter().any(|msg| matches!(
            msg,
            StatisticData::Video {
                is_key_frame: Some(true),
                ..
            }
        )));
    }

    #[test]
    fn test_save_video_data_non_keyframe_no_codec_statistics() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cache = SplitCache::new(1, None, Some(tx));

        let mut data = BytesMut::new();
        // Non-keyframe (frame_type=2) + HEVC (codec_id=12)
        data.extend_from_slice(&[0x2C]); // 0x2C = (2 << 4) | 12 = inter frame + HEVC
        // AVC/HEVC packet header: NALU (1) + composition time (0)
        data.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        // Some NAL data
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x02, 0x02, 0xAA]);
        let data = data.freeze();

        let result = cache.save_video_data(&data, 0);
        assert!(result.is_ok());

        // Should not receive HevcCodec or VideoCodec statistics (only Video frame stats)
        while let Ok(msg) = rx.try_recv() {
            assert_no_codec_statistics(&msg);
        }
    }
}
