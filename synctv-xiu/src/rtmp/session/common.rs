use crate::flv::define::SoundFormat;
use crate::streamhub::define::{DataSender, StatisticData, StatisticDataSender};
use crate::webrtc::media::AudioFrameEncoder;
use tokio::sync::oneshot;

use {
    super::{
        define::SessionType,
        enhanced::{AUDIO_HEADER_LEN, AudioHeader, VideoHeader, invalid_audio},
        errors::{SessionError, SessionErrorValue},
    },
    crate::rtmp::{
        cache::SplitCache,
        cache::errors::CacheError,
        cache::gop::Gop,
        chunk::{
            ChunkInfo,
            define::{chunk_type, csid_type},
            packetizer::ChunkPacketizer,
        },
        messages::define::msg_type_id,
    },
    crate::streamhub::{
        SubscribeWithRollbackError,
        define::{
            FrameData, FrameDataReceiver, FrameDataSender, FrameTrySendError, NotifyInfo,
            PublishType, PublisherInfo, StreamHubEvent, StreamHubEventSender, SubscribeType,
            SubscriberInfo, TStreamHandler,
        },
        errors::{StreamHubError, StreamHubErrorValue},
        send_event_with_backpressure_timeout,
        stream::StreamIdentifier,
        subscribe_with_rollback_on_timeout,
        utils::Uuid,
    },
    async_trait::async_trait,
    bytes::{Buf, BufMut, Bytes, BytesMut},
    parking_lot::RwLock,
    std::collections::VecDeque,
    std::fmt,
    std::time::{Duration, Instant},
    std::{net::SocketAddr, sync::Arc},
};

// Rate limiting constants for DoS prevention
const MAX_VIDEO_FRAMES_PER_SECOND: usize = 120; // Max 120 FPS video (generous for 60 FPS + margin)
const MAX_AUDIO_FRAMES_PER_SECOND: usize = 200; // Max 200 FPS audio (AAC 48kHz ~47fps, with generous margin)
const MAX_METADATA_FRAMES_PER_SECOND: usize = 10; // Metadata updates are infrequent; 10/s is generous
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);
const STREAM_SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Distinguishes audio vs video for per-track rate limiting.
#[derive(Clone, Copy)]
#[repr(usize)]
enum FrameType {
    Video,
    Audio,
    Metadata,
}

const FRAME_TYPES: usize = 3;

/// How often a track of a publisher that keeps having frames dropped is reported.
const RATE_LIMIT_WARNING_INTERVAL: Duration = Duration::from_secs(1);

impl FrameType {
    const fn name(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Metadata => "metadata",
        }
    }
}

/// The channel count that `OpusHead`, the identification header a sequence
/// start of Opus carries, states.
fn opus_head_channels(head: &[u8]) -> Option<u16> {
    // The magic, the version, then the channel count.
    let channels = *head.get(9)?;
    (head.starts_with(b"OpusHead") && channels > 0).then_some(u16::from(channels))
}

fn usize_to_u32_saturating(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// An AV1 message, which goes into the hub in the enhanced format it came in:
/// the legacy header has no form for the codec. A message that carried
/// extension headers or other tracks goes on as the default track alone.
fn take_av1_message(header: &VideoHeader, data: &mut BytesMut) -> bool {
    use crate::flv::define::enhanced_video as enhanced;

    let taken = matches!(
        header.packet_type,
        enhanced::PACKET_TYPE_SEQUENCE_START
            | enhanced::PACKET_TYPE_CODED_FRAMES
            | enhanced::PACKET_TYPE_SEQUENCE_END
            | enhanced::PACKET_TYPE_CODED_FRAMES_X
    );
    if !taken {
        tracing::warn!(
            packet_type = header.packet_type,
            "dropping an AV1 message of an unsupported packet type"
        );
        return false;
    }
    if header.body > 5 {
        let mut message = BytesMut::with_capacity(5 + data.len() - header.body);
        message.put_u8(enhanced::IS_EX_HEADER | header.frame_type << 4 | header.packet_type);
        message.put(&header.four_cc[..]);
        message.extend_from_slice(&data[header.body..]);
        *data = message;
    }
    true
}

/// Restates the video message of the extended header of Enhanced RTMP in the
/// legacy one, which the hub carries. H.264 and H.265 have a legacy header;
/// AV1 keeps the extended one. Returns whether the message goes on.
fn normalize_enhanced_video_data(data: &mut BytesMut) -> Result<bool, SessionError> {
    use super::enhanced::{invalid, is_enhanced, video_header};
    use crate::flv::define::enhanced_video as enhanced;

    let Some(&flags) = data.first() else {
        return Err(invalid("empty video message"));
    };
    if !is_enhanced(flags) {
        return Ok(true);
    }
    let Some(header) = video_header(data)? else {
        return Ok(false);
    };

    if header.four_cc == enhanced::FOUR_CC_AV1 {
        return Ok(take_av1_message(&header, data));
    }
    let codec_id = match &header.four_cc {
        b"avc1" => crate::flv::define::AvcCodecId::H264 as u8,
        b"hvc1" | b"hev1" => crate::flv::define::AvcCodecId::HEVC as u8,
        fourcc => {
            tracing::warn!(fourcc = ?fourcc, "dropping unsupported enhanced RTMP video codec");
            return Ok(false);
        }
    };

    let legacy_packet_type = match header.packet_type {
        enhanced::PACKET_TYPE_SEQUENCE_START => crate::flv::define::avc_packet_type::AVC_SEQHDR,
        enhanced::PACKET_TYPE_CODED_FRAMES | enhanced::PACKET_TYPE_CODED_FRAMES_X => {
            crate::flv::define::avc_packet_type::AVC_NALU
        }
        enhanced::PACKET_TYPE_SEQUENCE_END => crate::flv::define::avc_packet_type::AVC_EOS,
        enhanced::PACKET_TYPE_METADATA => return Ok(false),
        unsupported => {
            return Err(invalid(format!("packet type {unsupported} is unsupported")));
        }
    };

    if header.packet_type == enhanced::PACKET_TYPE_CODED_FRAMES {
        if data.len() < header.body + 3 {
            return Err(invalid("coded frame is missing its composition time"));
        }
        // Keep the composition time and payload in place after the legacy header.
        data.advance(header.body - 2);
    } else {
        data.advance(header.body - 5);
        data[2..5].fill(0);
    }
    data[0] = header.frame_type << 4 | codec_id;
    data[1] = legacy_packet_type;
    Ok(true)
}

/// Restates an H.265 video message of the legacy format in the enhanced one (Enhanced RTMP
/// v1), the only format the specification defines for the codec. Any other video message is
/// returned unchanged. A frame without a composition time offset goes out as
/// `CodedFramesX`, which carries none.
fn enhance_hevc_video(data: Bytes) -> Bytes {
    use crate::flv::define::enhanced_video;

    let Some(&[flags, packet_type]) = data.get(..2) else {
        return data;
    };
    if flags & enhanced_video::IS_EX_HEADER != 0
        || flags & 0x0f != crate::flv::define::AvcCodecId::HEVC as u8
    {
        return data;
    }
    let (enhanced_packet_type, body) = match packet_type {
        crate::flv::define::avc_packet_type::AVC_SEQHDR => {
            (enhanced_video::PACKET_TYPE_SEQUENCE_START, 5)
        }
        crate::flv::define::avc_packet_type::AVC_EOS => {
            (enhanced_video::PACKET_TYPE_SEQUENCE_END, 5)
        }
        crate::flv::define::avc_packet_type::AVC_NALU if data.get(2..5) == Some(&[0, 0, 0][..]) => {
            (enhanced_video::PACKET_TYPE_CODED_FRAMES_X, 5)
        }
        crate::flv::define::avc_packet_type::AVC_NALU => {
            (enhanced_video::PACKET_TYPE_CODED_FRAMES, 2)
        }
        _ => return data,
    };
    let mut enhanced = BytesMut::with_capacity(5 + data.len() - body);
    enhanced.put_u8(flags & 0xf0 | enhanced_video::IS_EX_HEADER | enhanced_packet_type);
    enhanced.extend_from_slice(b"hvc1");
    enhanced.extend_from_slice(&data[body..]);
    enhanced.freeze()
}

/// Sends a frame of the cache to a subscriber that just joined. Returns `false` when the
/// channel of the subscriber has no room for it.
fn try_send_prior(sender: &FrameDataSender, data: FrameData) -> Result<bool, StreamHubError> {
    match sender.try_send(data) {
        Ok(()) => Ok(true),
        Err(FrameTrySendError::Full(_)) => Ok(false),
        Err(FrameTrySendError::Closed(_)) => Err(StreamHubError {
            value: StreamHubErrorValue::SubscriberClosed,
        }),
    }
}

fn remote_addr_to_string(remote_addr: Option<SocketAddr>) -> String {
    remote_addr.map_or_else(String::new, |addr| addr.to_string())
}

pub struct Common {
    // Stable subscriber/publisher id used by StreamHub maps and statistics.
    session_id: Uuid,
    // Present for sessions that write RTMP chunks to a peer.
    packetizer: Option<ChunkPacketizer>,

    // Set when the session actually subscribes (receiver) or publishes (sender).
    data_receiver: Option<FrameDataReceiver>,
    data_sender: Option<FrameDataSender>,

    event_producer: StreamHubEventSender,
    pub session_type: SessionType,

    // Remote peer address used in subscriber/publisher statistics.
    remote_addr: Option<SocketAddr>,
    // Original request URL from the RTMP peer.
    pub request_url: String,
    pub stream_handler: Arc<RtmpStreamHandler>,
    // StreamHub statistics sink returned by subscribe/publish.
    statistic_data_sender: Option<StatisticDataSender>,

    // Separate per-track rate limiting for DoS prevention (sliding window).
    // Audio and video use independent rate limiters so that high audio frame rates
    // (e.g. AAC 48kHz) do not exhaust the video budget and vice versa.
    video_timestamps: VecDeque<Instant>,
    audio_timestamps: VecDeque<Instant>,
    metadata_timestamps: VecDeque<Instant>,
    // When each track was last reported as over the limit.
    rate_limit_warnings: [Option<Instant>; FRAME_TYPES],
    // Whether the peer decodes or forwards H.265 in the enhanced RTMP format, as it stated in
    // its connect command or in the response to ours.
    peer_takes_enhanced_hevc: bool,
    // Turns the Opus of a publisher that sends it in the enhanced RTMP form
    // into AAC, the audio the hub carries.
    opus_to_aac: Option<AudioFrameEncoder>,
    // The audio FourCC the peer sent that the server passes over, reported once.
    passed_over_audio: Option<[u8; 4]>,
}

impl Common {
    #[must_use]
    pub fn new(
        packetizer: Option<ChunkPacketizer>,
        event_producer: StreamHubEventSender,
        session_type: SessionType,
        remote_addr: Option<SocketAddr>,
    ) -> Self {
        Self {
            session_id: Uuid::new(),
            packetizer,

            data_sender: None,
            data_receiver: None,

            event_producer,
            session_type,
            remote_addr,
            request_url: String::default(),
            stream_handler: Arc::new(RtmpStreamHandler::new()),
            statistic_data_sender: None,
            video_timestamps: VecDeque::with_capacity(MAX_VIDEO_FRAMES_PER_SECOND),
            audio_timestamps: VecDeque::with_capacity(MAX_AUDIO_FRAMES_PER_SECOND),
            metadata_timestamps: VecDeque::with_capacity(MAX_METADATA_FRAMES_PER_SECOND),
            rate_limit_warnings: [None; FRAME_TYPES],
            peer_takes_enhanced_hevc: false,
            opus_to_aac: None,
            passed_over_audio: None,
        }
    }

    /// Records whether the peer takes H.265 in the enhanced RTMP format, from what it stated in
    /// its `connect` command or in the `_result` that answered ours.
    pub(crate) fn set_peer_takes_enhanced_hevc(&mut self, takes: bool) {
        self.peer_takes_enhanced_hevc = takes;
    }

    /// Whether the peer takes H.265 in the enhanced RTMP format.
    #[cfg(test)]
    pub(crate) const fn takes_enhanced_hevc(&self) -> bool {
        self.peer_takes_enhanced_hevc
    }

    /// A video message in the format the peer takes: H.265 goes to a peer that stated the
    /// enhanced format in that format, as the legacy one has no definition for the codec.
    fn video_for_peer(&self, data: Bytes) -> Bytes {
        if self.peer_takes_enhanced_hevc {
            enhance_hevc_video(data)
        } else {
            data
        }
    }

    #[must_use]
    pub const fn session_id(&self) -> Uuid {
        self.session_id
    }

    // Check per-track frame rate limit before accepting new frame.
    // Audio and video have independent sliding-window counters so that one track's
    // high frame rate cannot starve the other.
    fn check_rate_limit(&mut self, frame_type: FrameType) -> bool {
        let (timestamps, max_fps) = match frame_type {
            FrameType::Video => (&mut self.video_timestamps, MAX_VIDEO_FRAMES_PER_SECOND),
            FrameType::Audio => (&mut self.audio_timestamps, MAX_AUDIO_FRAMES_PER_SECOND),
            FrameType::Metadata => (
                &mut self.metadata_timestamps,
                MAX_METADATA_FRAMES_PER_SECOND,
            ),
        };

        let now = Instant::now();

        // Remove timestamps outside the sliding window
        while let Some(&oldest) = timestamps.front() {
            if now.duration_since(oldest) > RATE_LIMIT_WINDOW {
                timestamps.pop_front();
            } else {
                break;
            }
        }

        // Check if we've exceeded the rate limit
        if timestamps.len() >= max_fps {
            return false;
        }

        // Add current timestamp and allow frame
        timestamps.push_back(now);
        true
    }

    fn accept_frame_with_rate_limit(&mut self, frame_type: FrameType) -> bool {
        if self.check_rate_limit(frame_type) {
            return true;
        }

        // A publisher that floods keeps having frames dropped; it is reported
        // once in a while, not for each frame.
        Self::report_dropped_frames(
            &mut self.rate_limit_warnings[frame_type as usize],
            frame_type,
            "the per-track rate limit was exceeded",
        );
        false
    }

    /// Reports a track of a publisher once in a while while it keeps having frames dropped.
    fn report_dropped_frames(
        last_report: &mut Option<Instant>,
        frame_type: FrameType,
        reason: &str,
    ) {
        if last_report.is_none_or(|last| last.elapsed() >= RATE_LIMIT_WARNING_INTERVAL) {
            *last_report = Some(Instant::now());
            tracing::warn!(
                frame_type = frame_type.name(),
                "frames dropped because {reason}"
            );
        }
    }

    fn send_frame_to_channel(
        &mut self,
        channel_data: FrameData,
        frame_type: FrameType,
    ) -> Result<(), SessionError> {
        if let Some(sender) = &self.data_sender {
            match sender.try_send(channel_data) {
                Ok(()) => {}
                Err(FrameTrySendError::Full(_)) => {
                    Self::report_dropped_frames(
                        &mut self.rate_limit_warnings[frame_type as usize],
                        frame_type,
                        "the channel to the stream hub is full",
                    );
                }
                Err(FrameTrySendError::Closed(_)) => {
                    return Err(SessionError {
                        value: SessionErrorValue::SendFrameDataErr,
                    });
                }
            }
        } else {
            return Err(SessionError {
                value: SessionErrorValue::NoneFrameDataSender,
            });
        }

        Ok(())
    }

    pub async fn send_channel_data(&mut self) -> Result<(), SessionError> {
        let mut receiver = self.data_receiver.take().ok_or(SessionError {
            value: SessionErrorValue::NoneFrameDataReceiver,
        })?;
        loop {
            match receiver.recv().await {
                Some(data) => match data {
                    FrameData::Audio { timestamp, data } => {
                        let data_size = data.len();
                        self.send_audio(data, timestamp).await?;

                        if let Some(sender) = &self.statistic_data_sender {
                            let statistic_audio_data = StatisticData::Audio {
                                uuid: Some(self.session_id),
                                aac_packet_type: 1,
                                data_size,
                                duration: 0,
                            };
                            if let Err(err) = sender.send(statistic_audio_data) {
                                tracing::error!("send statistic_data err: {err}");
                            }
                        }
                    }
                    FrameData::Video { timestamp, data } => {
                        let data = self.video_for_peer(data);
                        let data_size = data.len();
                        self.send_video(data, timestamp).await?;

                        if let Some(sender) = &self.statistic_data_sender {
                            let statistic_video_data = StatisticData::Video {
                                uuid: Some(self.session_id),
                                frame_count: 1,
                                data_size,
                                is_key_frame: None,
                                duration: 0,
                            };
                            if let Err(err) = sender.send(statistic_video_data) {
                                tracing::error!("send statistic_data err: {err}");
                            }
                        }
                    }
                    FrameData::MetaData { timestamp, data } => {
                        self.send_metadata(data, timestamp).await?;
                    }
                    FrameData::MediaInfo { .. } => {}
                },
                _ => {
                    // recv() returning None means all senders are dropped -- channel is permanently closed.
                    return Err(SessionError {
                        value: SessionErrorValue::NoMediaDataReceived,
                    });
                }
            }
        }
    }

    pub async fn send_audio(
        &mut self,
        data: impl Into<Bytes>,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        self.send_media(csid_type::AUDIO, msg_type_id::AUDIO, timestamp, data.into())
            .await
    }

    pub async fn send_video(
        &mut self,
        data: impl Into<Bytes>,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        self.send_media(csid_type::VIDEO, msg_type_id::VIDEO, timestamp, data.into())
            .await
    }

    pub async fn send_metadata(
        &mut self,
        data: impl Into<Bytes>,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        self.send_media(
            csid_type::DATA_AMF0_AMF3,
            msg_type_id::DATA_AMF0,
            timestamp,
            data.into(),
        )
        .await
    }

    async fn send_media(
        &mut self,
        csid: u32,
        message_type: u8,
        timestamp: u32,
        data: Bytes,
    ) -> Result<(), SessionError> {
        if let Some(packetizer) = &mut self.packetizer {
            let mut chunk = ChunkInfo::new(
                csid,
                chunk_type::TYPE_0,
                timestamp,
                usize_to_u32_saturating(data.len()),
                message_type,
                0,
                data,
            );
            packetizer.write_chunk(&mut chunk).await?;
        }
        Ok(())
    }

    pub(crate) fn on_video_data(
        &mut self,
        data: &mut BytesMut,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        if !normalize_enhanced_video_data(data)? {
            return Ok(());
        }
        if !self.accept_frame_with_rate_limit(FrameType::Video) {
            return Ok(());
        }

        let frame = data.split().freeze();
        let channel_data = FrameData::Video {
            timestamp,
            data: frame,
        };

        self.send_frame_to_channel(channel_data, FrameType::Video)
    }

    pub(crate) fn on_audio_data(
        &mut self,
        data: &mut BytesMut,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        if !self.accept_frame_with_rate_limit(FrameType::Audio) {
            return Ok(());
        }

        if let Some(header) = super::enhanced::audio_header(data)? {
            return self.on_extended_audio(&header, data, timestamp);
        }

        let frame = data.split().freeze();
        let channel_data = FrameData::Audio {
            timestamp,
            data: frame,
        };

        self.send_frame_to_channel(channel_data, FrameType::Audio)
    }

    /// An audio message in the enhanced RTMP form. AAC goes on in the classic
    /// form. Opus goes on as AAC, as it does from a WebRTC publisher, so that
    /// every output carries the sound.
    fn on_extended_audio(
        &mut self,
        header: &AudioHeader,
        data: &mut BytesMut,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        use crate::flv::define::aac_packet_type as aac;
        use crate::flv::define::enhanced_video as enhanced;

        let packet_type = header.packet_type;
        match (&header.four_cc, packet_type) {
            (b"mp4a", aac::AAC_SEQHDR | aac::AAC_RAW) => {
                // The classic header: AAC, any rate, 16 bits, stereo.
                let body = data.split_off(AUDIO_HEADER_LEN);
                data.clear();
                data.put_u8((SoundFormat::AAC as u8) << 4 | 0x0f);
                data.put_u8(packet_type);
                data.extend_from_slice(&body);
                let frame = data.split().freeze();
                self.send_frame_to_channel(
                    FrameData::Audio {
                        timestamp,
                        data: frame,
                    },
                    FrameType::Audio,
                )
            }
            (b"Opus", enhanced::PACKET_TYPE_SEQUENCE_START) => {
                // An empty identification header leaves the channel count to
                // the decoder, which reads mono in stereo.
                let channels = opus_head_channels(&data[AUDIO_HEADER_LEN..]).unwrap_or(2);
                let mut opus_to_aac = AudioFrameEncoder::new(channels).map_err(|error| {
                    invalid_audio(format!("the Opus decoder cannot start: {error}"))
                })?;
                // The AAC sequence header goes out where the publisher sent its
                // own, ahead of any sound, as it does from an AAC publisher.
                let sequence_header = opus_to_aac.take_sequence_header();
                self.opus_to_aac = Some(opus_to_aac);
                match sequence_header {
                    Some(frame) => self.send_frame_to_channel(frame, FrameType::Audio),
                    None => Ok(()),
                }
            }
            (
                b"Opus",
                enhanced::PACKET_TYPE_CODED_FRAMES | enhanced::PACKET_TYPE_CODED_FRAMES_X,
            ) => {
                let Some(opus_to_aac) = self.opus_to_aac.as_mut() else {
                    // The audio that comes before a sequence start waits for it.
                    return Ok(());
                };
                // Opus runs on a clock of 48 000 ticks a second.
                let frames = opus_to_aac
                    .push_opus(&data[AUDIO_HEADER_LEN..], timestamp.wrapping_mul(48))
                    .map_err(|error| {
                        invalid_audio(format!("the Opus audio cannot be decoded: {error}"))
                    })?;
                for frame in frames {
                    self.send_frame_to_channel(frame, FrameType::Audio)?;
                }
                Ok(())
            }
            // The metadata and the end of a sequence carry no sound.
            (b"Opus", _) => Ok(()),
            (four_cc, packet_type) => {
                if self.passed_over_audio != Some(*four_cc) {
                    self.passed_over_audio = Some(*four_cc);
                    tracing::warn!(
                        four_cc = ?four_cc,
                        packet_type,
                        "passing over audio of a FourCC the server does not take"
                    );
                }
                Ok(())
            }
        }
    }

    pub(crate) fn on_meta_data(
        &mut self,
        data: &mut BytesMut,
        timestamp: u32,
    ) -> Result<(), SessionError> {
        if !self.accept_frame_with_rate_limit(FrameType::Metadata) {
            return Ok(());
        }

        let frame = data.split().freeze();
        let channel_data = FrameData::MetaData {
            timestamp,
            data: frame,
        };

        self.send_frame_to_channel(channel_data, FrameType::Metadata)
    }

    fn get_subscriber_info(&self) -> SubscriberInfo {
        let remote_addr = remote_addr_to_string(self.remote_addr);

        let sub_type = match self.session_type {
            SessionType::Client => SubscribeType::RtmpRelay,
            SessionType::Server => SubscribeType::RtmpPull,
        };

        SubscriberInfo {
            id: self.session_id,
            sub_type,
            sub_data_type: crate::streamhub::define::SubDataType::Frame,
            notify_info: NotifyInfo {
                request_url: self.request_url.clone(),
                remote_addr,
            },
        }
    }

    fn get_publisher_info(&self) -> PublisherInfo {
        let remote_addr = remote_addr_to_string(self.remote_addr);

        let pub_type = match self.session_type {
            SessionType::Client => PublishType::RtmpRelay,
            SessionType::Server => PublishType::RtmpPush,
        };

        PublisherInfo {
            id: self.session_id,
            pub_type,
            pub_data_type: crate::streamhub::define::PubDataType::Frame,
            notify_info: NotifyInfo {
                request_url: self.request_url.clone(),
                remote_addr,
            },
        }
    }

    pub async fn subscribe_from_stream_hub(
        &mut self,
        app_name: String,
        stream_name: String,
    ) -> Result<(), SessionError> {
        tracing::debug!(
            "subscribe_from_stream_hub, app_name: {} stream_name: {} subscribe_id: {}",
            app_name,
            stream_name,
            self.session_id
        );

        let identifier = StreamIdentifier::Rtmp {
            app_name,
            stream_name,
        };

        let subscriber_info = self.get_subscriber_info();
        let result = subscribe_with_rollback_on_timeout(
            &self.event_producer,
            identifier,
            subscriber_info,
            STREAM_SUBSCRIBE_TIMEOUT,
        )
        .await
        .map_err(|err| match err {
            SubscribeWithRollbackError::Timeout => SessionError {
                value: SessionErrorValue::Timeout,
            },
            SubscribeWithRollbackError::StreamHub(_) => SessionError {
                value: SessionErrorValue::StreamHubEventSendErr,
            },
        })?;
        self.data_receiver = Some(result.0.frame_receiver.ok_or(SessionError {
            value: SessionErrorValue::StreamHubEventSendErr,
        })?);

        self.statistic_data_sender = result.1;

        Ok(())
    }

    pub async fn unsubscribe_from_stream_hub(
        &mut self,
        app_name: String,
        stream_name: String,
    ) -> Result<(), SessionError> {
        let identifier = StreamIdentifier::Rtmp {
            app_name,
            stream_name,
        };

        let subscribe_event = StreamHubEvent::UnSubscribe {
            identifier,
            info: self.get_subscriber_info(),
        };
        send_event_with_backpressure_timeout(&self.event_producer, subscribe_event)
            .await
            .map_err(|err| {
                tracing::error!("unsubscribe_from_stream_hub err {err}");
                SessionError {
                    value: SessionErrorValue::ChannelError(err),
                }
            })?;

        Ok(())
    }

    pub async fn publish_to_stream_hub(
        &mut self,
        app_name: String,
        stream_name: String,
        gop_num: usize,
        per_stream_max_bytes: Option<usize>,
    ) -> Result<(), SessionError> {
        let (event_result_sender, event_result_receiver) = oneshot::channel();
        let info = self.get_publisher_info();
        let remote_addr = info.notify_info.remote_addr.clone();

        let publish_event = StreamHubEvent::Publish {
            identifier: StreamIdentifier::Rtmp {
                app_name: app_name.clone(),
                stream_name: stream_name.clone(),
            },
            info,
            stream_handler: self.stream_handler.clone(),
            result_sender: event_result_sender,
        };

        send_event_with_backpressure_timeout(&self.event_producer, publish_event)
            .await
            .map_err(|err| SessionError {
                value: SessionErrorValue::ChannelError(err),
            })?;

        let result = event_result_receiver.await??;
        self.data_sender = Some(result.0.ok_or(SessionError {
            value: SessionErrorValue::StreamHubEventSendErr,
        })?);

        let statistic_data_sender: Option<StatisticDataSender> = result.2;

        if let Some(sender) = &statistic_data_sender {
            let statistic_publisher = StatisticData::Publisher {
                id: self.session_id,
                remote_addr,
                start_time: chrono::Local::now(),
            };
            if let Err(err) = sender.send(statistic_publisher) {
                tracing::error!("send statistic_publisher err: {err}");
            }
        }

        let cache = SplitCache::new(gop_num, per_stream_max_bytes, statistic_data_sender);
        self.stream_handler.set_cache(cache);
        Ok(())
    }

    pub async fn unpublish_to_stream_hub(
        &mut self,
        app_name: String,
        stream_name: String,
    ) -> Result<(), SessionError> {
        tracing::debug!("unpublish_to_stream_hub, app_name:{app_name}, stream_name:{stream_name}");
        let unpublish_event = StreamHubEvent::UnPublish {
            identifier: StreamIdentifier::Rtmp {
                app_name: app_name.clone(),
                stream_name: stream_name.clone(),
            },
            generation_id: self.session_id,
        };

        match send_event_with_backpressure_timeout(&self.event_producer, unpublish_event).await {
            Err(err) => {
                tracing::error!(
                    "unpublish_to_stream_hub error.app_name: {app_name}, stream_name: {stream_name}, err: {err}"
                );
                return Err(SessionError {
                    value: SessionErrorValue::ChannelError(err),
                });
            }
            Ok(()) => {
                tracing::debug!(
                    "unpublish_to_stream_hub succeeded, app_name: {app_name}, stream_name: {stream_name}"
                );
            }
        }
        Ok(())
    }
}

/// RTMP stream handler with split cache for reduced lock contention.
///
/// Uses parking_lot::RwLock instead of `tokio::sync::Mutex` because:
/// 1. Cache operations are synchronous (no async points inside)
/// 2. RwLock allows concurrent reads from multiple subscribers
/// 3. parking_lot has better performance under contention
///
/// The cache is split into independent components:
/// - video_seq: Video sequence header (infrequent updates)
/// - audio_seq: Audio sequence header (infrequent updates)
/// - `metadata`: Stream metadata (infrequent updates)
/// - `gops`: GOP cache (frequent updates, shared by audio and video)
///
/// This design allows:
/// - Concurrent reads from different subscribers
/// - Video and audio saves to proceed in parallel (except for GOP)
/// - Metadata reads without blocking frame processing
pub struct RtmpStreamHandler {
    /// Cached sequence headers, metadata, and GOPs shared by publisher and subscribers.
    pub cache: RwLock<Option<Arc<SplitCache>>>,
}

impl RtmpStreamHandler {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: RwLock::new(Some(Arc::new(SplitCache::new(2, None, None)))),
        }
    }

    /// Set the cache (called once when publishing starts).
    /// Uses a blocking write lock but is only called once per stream.
    pub(crate) fn set_cache(&self, cache: SplitCache) {
        *self.cache.write() = Some(Arc::new(cache));
    }

    /// Save video data to cache.
    /// Acquires write locks only on video_seq and gops, not on audio_seq or metadata.
    pub(crate) fn save_video_data(
        &self,
        chunk_body: &bytes::Bytes,
        timestamp: u32,
    ) -> Result<(), CacheError> {
        if let Some(cache) = &*self.cache.read() {
            cache.save_video_data(chunk_body, timestamp)?;
        }
        Ok(())
    }

    /// Save audio data to cache.
    /// Acquires write locks only on audio_seq and gops, not on video_seq or metadata.
    pub(crate) fn save_audio_data(
        &self,
        chunk_body: &bytes::Bytes,
        timestamp: u32,
    ) -> Result<(), CacheError> {
        if let Some(cache) = &*self.cache.read() {
            cache.save_audio_data(chunk_body, timestamp)?;
        }
        Ok(())
    }

    /// Save metadata to cache.
    /// Acquires write lock only on metadata, not on video_seq, audio_seq, or gops.
    pub(crate) fn save_metadata(&self, chunk_body: &bytes::Bytes, timestamp: u32) {
        if let Some(cache) = &*self.cache.read() {
            cache.save_metadata(chunk_body, timestamp);
        }
    }
}

impl Default for RtmpStreamHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TStreamHandler for RtmpStreamHandler {
    fn save_frame_data(&self, frame: &FrameData) -> Result<(), StreamHubError> {
        let result = match frame {
            FrameData::Video { timestamp, data } => self.save_video_data(data, *timestamp),
            FrameData::Audio { timestamp, data } => self.save_audio_data(data, *timestamp),
            FrameData::MetaData { timestamp, data } => {
                self.save_metadata(data, *timestamp);
                return Ok(());
            }
            FrameData::MediaInfo { .. } => return Ok(()),
        };
        result.map_err(|error| StreamHubError {
            value: StreamHubErrorValue::InternalTaskError(format!(
                "publisher frame cache rejected media: {error}"
            )),
        })
    }

    async fn send_prior_data(
        &self,
        data_sender: DataSender,
        sub_type: SubscribeType,
    ) -> Result<(), StreamHubError> {
        let sender = match data_sender {
            DataSender::Frame { sender } => sender,
            // RTP subscribers receive packets from the live fan-out path and
            // do not use the RTMP frame/GOP cache for prior data.
            DataSender::Packet { sender: _ } => return Ok(()),
        };

        // Read cache reference with minimal lock time
        let cache_ref = {
            let guard = self.cache.read();
            guard.clone()
        };

        if let Some(cache) = cache_ref {
            // Send metadata (uses separate read lock from audio/video seq)
            if let Some(meta_body_data) = cache.get_metadata() {
                try_send_prior(&sender, meta_body_data)?;
            }

            // Send audio sequence header (uses separate read lock)
            if let Some(audio_seq_data) = cache.get_audio_seq() {
                try_send_prior(&sender, audio_seq_data)?;
            }

            // Send video sequence header (uses separate read lock)
            if let Some(video_seq_data) = cache.get_video_seq() {
                try_send_prior(&sender, video_seq_data)?;
            }

            // Send GOP data for relevant subscriber types
            match sub_type {
                SubscribeType::RtmpPull
                | SubscribeType::RtmpRemux2HttpFlv
                | SubscribeType::RtmpRemux2Hls
                | SubscribeType::RtmpRemux2Webrtc => {
                    // get_gops_data clones the GOPs, so we can send without holding the lock
                    if let Some(gops_data) = cache.get_gops_data() {
                        let mut frames = gops_data.iter().flat_map(Gop::frame_data);
                        let mut dropped = 0;
                        for channel_data in frames.by_ref() {
                            if !try_send_prior(&sender, channel_data.clone())? {
                                dropped = 1 + frames.count();
                                break;
                            }
                        }
                        if dropped > 0 {
                            // The subscriber gets what fit, and decodes from the next key
                            // frame on.
                            tracing::warn!(
                                dropped,
                                "the cached frames went beyond the channel of the subscriber"
                            );
                        }
                    }
                }
                SubscribeType::RtmpRelay | SubscribeType::WhepPull => {}
            }
        }

        Ok(())
    }
}

impl fmt::Debug for Common {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        write!(fmt, "S2 {{ member: {:?} }}", self.request_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytesio::{bytesio_errors::BytesIOError, net_io::NetType, net_io::TNetIO};
    use crate::rtmp::chunk::unpacketizer::{ChunkUnpacketizer, UnpackResult};
    use crate::rtmp::session::define::SessionType;
    use crate::streamhub::define::FrameDataSender;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::sync::{Mutex, mpsc};

    fn send_publish_result(event: StreamHubEvent) {
        let StreamHubEvent::Publish { result_sender, .. } = event else {
            panic!("expected publish event");
        };

        let (frame_sender, _frame_receiver) = mpsc::channel(8);
        let (stat_sender, _stat_receiver) = mpsc::unbounded_channel();
        result_sender
            .send(Ok((
                Some(FrameDataSender::bounded(frame_sender)),
                None,
                Some(stat_sender),
            )))
            .expect("publish result should be delivered");
    }

    #[tokio::test]
    async fn rtmp_stream_handler_accepts_packet_subscribers_without_prior_data() {
        let handler = RtmpStreamHandler::new();
        let (sender, _receiver) = mpsc::channel(1);

        handler
            .send_prior_data(DataSender::Packet { sender }, SubscribeType::WhepPull)
            .await
            .expect("packet subscribers do not require RTMP cache data");
    }

    fn assert_rtmp_identifier(
        identifier: StreamIdentifier,
        expected_app: &str,
        expected_stream: &str,
    ) {
        let StreamIdentifier::Rtmp {
            app_name,
            stream_name,
        } = identifier;
        assert_eq!(app_name, expected_app);
        assert_eq!(stream_name, expected_stream);
    }

    fn assert_unsubscribe_event(event: StreamHubEvent, expected_app: &str, expected_stream: &str) {
        let StreamHubEvent::UnSubscribe { identifier, .. } = event else {
            panic!("expected unsubscribe event, got {event:?}");
        };
        assert_rtmp_identifier(identifier, expected_app, expected_stream);
    }

    fn assert_unpublish_event(event: StreamHubEvent, expected_app: &str, expected_stream: &str) {
        let StreamHubEvent::UnPublish { identifier, .. } = event else {
            panic!("expected unpublish event, got {event:?}");
        };
        assert_rtmp_identifier(identifier, expected_app, expected_stream);
    }

    #[test]
    fn remote_addr_to_string_uses_empty_string_for_absent_address() {
        assert_eq!(remote_addr_to_string(None), "");
    }

    #[test]
    fn remote_addr_to_string_formats_present_address() {
        let addr = "127.0.0.1:1935".parse().expect("valid socket address");
        assert_eq!(remote_addr_to_string(Some(addr)), "127.0.0.1:1935");
    }

    #[test]
    fn enhanced_hevc_sequence_start_is_normalized_to_legacy_hvcc() {
        let mut data = BytesMut::from(&b"\x90hvc1\x01\x02\x03"[..]);
        assert!(normalize_enhanced_video_data(&mut data).expect("valid sequence start"));
        assert_eq!(&data[..], b"\x1c\x00\x00\x00\x00\x01\x02\x03");
    }

    #[test]
    fn enhanced_hevc_coded_frames_x_is_normalized_with_zero_composition_time() {
        let mut data = BytesMut::from(&b"\xa3hvc1\x00\x00\x00\x02\x26\x01"[..]);
        assert!(normalize_enhanced_video_data(&mut data).expect("valid coded frame"));
        assert_eq!(&data[..], b"\x2c\x01\x00\x00\x00\x00\x00\x00\x02\x26\x01");
    }

    #[test]
    fn enhanced_hevc_coded_frames_preserves_signed_composition_time_bytes() {
        let mut data = BytesMut::from(&b"\x91hev1\xff\xff\xfe\x00\x00\x00\x02\x26\x01"[..]);
        assert!(normalize_enhanced_video_data(&mut data).expect("valid coded frame"));
        assert_eq!(&data[..], b"\x1c\x01\xff\xff\xfe\x00\x00\x00\x02\x26\x01");
    }

    #[test]
    fn enhanced_av1_goes_to_the_hub_in_the_format_it_came_in() {
        // A sequence start carries the AV1CodecConfigurationRecord.
        let sequence_start = &b"\x90av01\x81\x08\x0c\x00\x0a\x0a\x00\x00\x00"[..];
        let mut data = BytesMut::from(sequence_start);
        assert!(normalize_enhanced_video_data(&mut data).expect("a sequence start"));
        assert_eq!(&data[..], sequence_start);

        // Coded frames carry their OBUs right after the FourCC, in either packet type.
        for frames in [&b"\x92av01\x12\x00\x0a"[..], &b"\x93av01\x12\x00"[..]] {
            let mut data = BytesMut::from(frames);
            assert!(normalize_enhanced_video_data(&mut data).expect("coded frames"));
            assert_eq!(&data[..], frames);
        }

        // So does a sequence end.
        let end = &b"\x82av01"[..];
        let mut data = BytesMut::from(end);
        assert!(normalize_enhanced_video_data(&mut data).expect("a sequence end"));
        assert_eq!(&data[..], end);
    }

    #[test]
    fn enhanced_av1_goes_on_as_its_default_track_without_its_extensions() {
        // A multitrack message of two tracks, the default one second.
        let message = b"\x96\x13av01\x02\x00\x00\x02\xaa\xbb\x00\x00\x00\x03\x11\x22\x33";
        let mut data = BytesMut::from(&message[..]);
        assert!(normalize_enhanced_video_data(&mut data).expect("a multitrack message"));
        assert_eq!(&data[..], b"\x93av01\x11\x22\x33");

        // A ModEx extension that states a nanosecond offset.
        let message = b"\x97\x02\x01\x38\x80\x01av01\x12\x00";
        let mut data = BytesMut::from(&message[..]);
        assert!(normalize_enhanced_video_data(&mut data).expect("a message with an extension"));
        assert_eq!(&data[..], b"\x91av01\x12\x00");
    }

    #[test]
    fn enhanced_av1_metadata_and_commands_go_nowhere() {
        // The color info of a sequence travels in a metadata packet, which
        // the hub does not carry.
        let mut data = BytesMut::from(&b"\x84av01\x00"[..]);
        assert!(!normalize_enhanced_video_data(&mut data).expect("a metadata packet"));

        // A command frame carries a command in the place of video.
        let mut data = BytesMut::from(&b"\xd0av01\x00"[..]);
        assert!(!normalize_enhanced_video_data(&mut data).expect("a command frame"));
    }

    #[test]
    fn enhanced_h264_frames_behind_an_extension_keep_their_composition_time() {
        let message = b"\x97\x00\x00\x01avc1\x00\x00\x2a\x26\x01";
        let mut data = BytesMut::from(&message[..]);
        assert!(normalize_enhanced_video_data(&mut data).expect("a message with an extension"));
        assert_eq!(&data[..], b"\x17\x01\x00\x00\x2a\x26\x01");
    }

    #[test]
    fn enhanced_video_rejects_truncated_and_unknown_packet_types() {
        let truncated = normalize_enhanced_video_data(&mut BytesMut::from(&b"\x90hvc"[..]))
            .expect_err("truncated FourCC must fail");
        assert!(matches!(
            truncated.value,
            SessionErrorValue::InvalidEnhancedVideoData(_)
        ));

        let incomplete = b"\x91avc1\x00\x01";
        let mut data = BytesMut::from(&incomplete[..]);
        assert!(normalize_enhanced_video_data(&mut data).is_err());
        assert_eq!(&data[..], incomplete);

        let unknown = normalize_enhanced_video_data(&mut BytesMut::from(&b"\x96hvc1"[..]))
            .expect_err("multitrack packet must fail until multitrack is supported");
        assert!(matches!(
            unknown.value,
            SessionErrorValue::InvalidEnhancedVideoData(_)
        ));
    }

    #[test]
    fn hevc_video_is_restated_in_the_enhanced_format() {
        // A sequence start.
        assert_eq!(
            &enhance_hevc_video(Bytes::from_static(b"\x1c\x00\x00\x00\x00\x01\x02\x03"))[..],
            b"\x90hvc1\x01\x02\x03"
        );
        // A frame without a composition time offset becomes a CodedFramesX message.
        assert_eq!(
            &enhance_hevc_video(Bytes::from_static(
                b"\x2c\x01\x00\x00\x00\x00\x00\x00\x02\x26\x01"
            ))[..],
            b"\xa3hvc1\x00\x00\x00\x02\x26\x01"
        );
        // A frame with one keeps its bytes in a CodedFrames message.
        assert_eq!(
            &enhance_hevc_video(Bytes::from_static(
                b"\x1c\x01\xff\xff\xfe\x00\x00\x00\x02\x26\x01"
            ))[..],
            b"\x91hvc1\xff\xff\xfe\x00\x00\x00\x02\x26\x01"
        );
        assert_eq!(
            &enhance_hevc_video(Bytes::from_static(b"\x2c\x02\x00\x00\x00"))[..],
            b"\xa2hvc1"
        );
    }

    #[test]
    fn enhanced_hevc_round_trips_through_the_legacy_format() {
        for (incoming, outgoing) in [
            (&b"\x90hvc1\x01\x02\x03"[..], &b"\x90hvc1\x01\x02\x03"[..]),
            (
                &b"\xa3hvc1\x00\x00\x00\x02\x26\x01"[..],
                &b"\xa3hvc1\x00\x00\x00\x02\x26\x01"[..],
            ),
            (
                &b"\x91hev1\xff\xff\xfe\x00\x00\x00\x02\x26\x01"[..],
                &b"\x91hvc1\xff\xff\xfe\x00\x00\x00\x02\x26\x01"[..],
            ),
        ] {
            let mut legacy = BytesMut::from(incoming);
            assert!(
                normalize_enhanced_video_data(&mut legacy).expect("valid enhanced video"),
                "an enhanced message is normalized"
            );
            assert_eq!(&enhance_hevc_video(legacy.freeze())[..], outgoing);
        }
    }

    #[test]
    fn other_video_messages_keep_their_format() {
        // H.264 has a legacy format that every peer takes.
        let avc = Bytes::from_static(b"\x17\x00\x00\x00\x00\x01\x02\x03\x04\x05");
        assert_eq!(enhance_hevc_video(avc.clone()), avc);
        // A message that is already enhanced.
        let enhanced = Bytes::from_static(b"\x90hvc1\x01\x02\x03");
        assert_eq!(enhance_hevc_video(enhanced.clone()), enhanced);
        // A message too short to carry a header.
        let truncated = Bytes::from_static(b"\x1c");
        assert_eq!(enhance_hevc_video(truncated.clone()), truncated);
    }

    #[test]
    fn video_for_peer_switches_on_what_the_peer_takes() {
        let (event_sender, _event_receiver) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender, SessionType::Server, None);
        let hevc = Bytes::from_static(b"\x2c\x01\x00\x00\x00\x00\x00\x00\x02\x26\x01");

        assert_eq!(common.video_for_peer(hevc.clone()), hevc);
        common.set_peer_takes_enhanced_hevc(true);
        assert!(common.takes_enhanced_hevc());
        assert_eq!(&common.video_for_peer(hevc)[..5], b"\xa3hvc1");

        let avc = Bytes::from_static(b"\x17\x01\x00\x00\x00\x00\x00\x00\x65\x88");
        assert_eq!(common.video_for_peer(avc.clone()), avc);
    }

    /// Keeps everything written to it.
    struct RecordingNetIo(Arc<StdMutex<Vec<u8>>>);

    #[async_trait]
    impl TNetIO for RecordingNetIo {
        async fn write(&mut self, bytes: Bytes) -> Result<(), BytesIOError> {
            self.0.lock().expect("write lock").extend_from_slice(&bytes);
            Ok(())
        }

        async fn read(&mut self) -> Result<BytesMut, BytesIOError> {
            std::future::pending().await
        }

        async fn read_timeout(&mut self, _duration: Duration) -> Result<BytesMut, BytesIOError> {
            self.read().await
        }

        async fn shutdown(&mut self) -> Result<(), BytesIOError> {
            Ok(())
        }

        fn get_net_type(&self) -> NetType {
            NetType::TCP
        }
    }

    #[tokio::test]
    async fn video_frames_reach_the_peer_in_the_format_it_takes() {
        let written = Arc::new(StdMutex::new(Vec::new()));
        let io: Arc<Mutex<Box<dyn TNetIO + Send + Sync>>> =
            Arc::new(Mutex::new(Box::new(RecordingNetIo(Arc::clone(&written)))));
        let (event_sender, _event_receiver) = mpsc::channel(1);
        let (sender, receiver) = mpsc::channel(8);
        let mut common = Common::new(
            Some(ChunkPacketizer::new(Arc::clone(&io))),
            event_sender,
            SessionType::Server,
            None,
        );
        common.data_receiver = Some(FrameDataReceiver::bounded(receiver));
        common.set_peer_takes_enhanced_hevc(true);

        let hevc = Bytes::from_static(b"\x2c\x01\x00\x00\x00\x00\x00\x00\x02\x26\x01");
        let avc = Bytes::from_static(b"\x17\x01\x00\x00\x00\x00\x00\x00\x65\x88");
        for data in [hevc, avc] {
            sender
                .send(FrameData::Video { timestamp: 0, data })
                .await
                .expect("the frame reaches the session");
        }
        drop(sender);
        assert!(matches!(
            common.send_channel_data().await,
            Err(SessionError {
                value: SessionErrorValue::NoMediaDataReceived
            })
        ));

        let mut unpacketizer = ChunkUnpacketizer::new();
        unpacketizer
            .extend_data(&written.lock().expect("written bytes"))
            .expect("a valid chunk stream");
        let mut videos = Vec::new();
        while let Ok(UnpackResult::Chunks(chunks)) = unpacketizer.read_chunks() {
            videos.extend(chunks.into_iter().filter_map(|mut chunk| {
                (chunk.message_header.msg_type_id == msg_type_id::VIDEO)
                    .then(|| chunk.payload.copy_to_bytes(chunk.payload.remaining()))
            }));
        }
        assert_eq!(
            videos,
            [
                Bytes::from_static(b"\xa3hvc1\x00\x00\x00\x02\x26\x01"),
                Bytes::from_static(b"\x17\x01\x00\x00\x00\x00\x00\x00\x65\x88"),
            ]
        );
    }

    #[test]
    fn rate_limit_rejects_frames_after_track_budget_is_exhausted() {
        let (event_sender, _event_rx) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender, SessionType::Server, None);

        for _ in 0..MAX_METADATA_FRAMES_PER_SECOND {
            assert!(common.accept_frame_with_rate_limit(FrameType::Metadata));
        }
        assert!(common.rate_limit_warnings[FrameType::Metadata as usize].is_none());

        assert!(!common.accept_frame_with_rate_limit(FrameType::Metadata));

        // The track is reported once in a while, not for every frame dropped.
        let reported = common.rate_limit_warnings[FrameType::Metadata as usize];
        assert!(reported.is_some());
        for _ in 0..100 {
            assert!(!common.accept_frame_with_rate_limit(FrameType::Metadata));
        }
        assert_eq!(
            common.rate_limit_warnings[FrameType::Metadata as usize],
            reported
        );
        assert!(common.rate_limit_warnings[FrameType::Video as usize].is_none());
    }

    #[tokio::test]
    async fn test_unsubscribe_retries_when_event_channel_is_temporarily_full() {
        let (event_sender, mut event_rx) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender.clone(), SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();

        event_sender
            .try_send(StreamHubEvent::UnPublish {
                identifier: StreamIdentifier::Rtmp {
                    app_name: "live".to_string(),
                    stream_name: "blocker".to_string(),
                },
                generation_id: Uuid::new(),
            })
            .expect("prefill event channel");

        let unsubscribe_task = tokio::spawn(async move {
            common
                .unsubscribe_from_stream_hub("live".to_string(), "room/stream".to_string())
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !unsubscribe_task.is_finished(),
            "unsubscribe should wait for temporary backpressure instead of succeeding early"
        );

        let first = event_rx
            .recv()
            .await
            .expect("blocked event should be readable");
        assert!(matches!(first, StreamHubEvent::UnPublish { .. }));

        let unsubscribe = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("unsubscribe should eventually be delivered")
            .expect("event channel should stay open");

        let result = unsubscribe_task
            .await
            .expect("unsubscribe task should join");
        assert!(
            result.is_ok(),
            "unsubscribe should succeed after capacity frees"
        );

        assert_unsubscribe_event(unsubscribe, "live", "room/stream");
    }

    #[tokio::test]
    async fn test_unsubscribe_returns_error_when_event_channel_is_closed() {
        let (event_sender, event_rx) = mpsc::channel(1);
        drop(event_rx);

        let mut common = Common::new(None, event_sender, SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();
        common.stream_handler = Arc::new(RtmpStreamHandler::new());

        let err = common
            .unsubscribe_from_stream_hub("live".to_string(), "room/stream".to_string())
            .await
            .expect_err("closed event channel must surface unsubscribe failure");

        assert!(matches!(err.value, SessionErrorValue::ChannelError(_)));
    }

    #[tokio::test]
    async fn test_publish_retries_when_event_channel_is_temporarily_full() {
        let (event_sender, mut event_rx) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender.clone(), SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();

        event_sender
            .try_send(StreamHubEvent::UnPublish {
                identifier: StreamIdentifier::Rtmp {
                    app_name: "live".to_string(),
                    stream_name: "blocker".to_string(),
                },
                generation_id: Uuid::new(),
            })
            .expect("prefill event channel");

        let publish_task = tokio::spawn(async move {
            common
                .publish_to_stream_hub("live".to_string(), "room/stream".to_string(), 1, None)
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !publish_task.is_finished(),
            "publish should wait for temporary backpressure"
        );

        let first = event_rx
            .recv()
            .await
            .expect("blocked event should be readable");
        assert!(matches!(first, StreamHubEvent::UnPublish { .. }));

        let publish = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("publish should eventually be delivered")
            .expect("event channel should stay open");
        send_publish_result(publish);

        let result = publish_task.await.expect("publish task should join");
        assert!(
            result.is_ok(),
            "publish should succeed after capacity frees"
        );
    }

    #[tokio::test]
    async fn test_publish_returns_error_when_event_channel_is_closed() {
        let (event_sender, event_rx) = mpsc::channel(1);
        drop(event_rx);

        let mut common = Common::new(None, event_sender, SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();

        let err = common
            .publish_to_stream_hub("live".to_string(), "room/stream".to_string(), 1, None)
            .await
            .expect_err("closed event channel must surface publish failure");

        assert!(matches!(err.value, SessionErrorValue::ChannelError(_)));
    }

    #[tokio::test]
    async fn test_unpublish_retries_when_event_channel_is_temporarily_full() {
        let (event_sender, mut event_rx) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender.clone(), SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();

        event_sender
            .try_send(StreamHubEvent::UnSubscribe {
                identifier: StreamIdentifier::Rtmp {
                    app_name: "live".to_string(),
                    stream_name: "blocker".to_string(),
                },
                info: common.get_subscriber_info(),
            })
            .expect("prefill event channel");

        let unpublish_task = tokio::spawn(async move {
            common
                .unpublish_to_stream_hub("live".to_string(), "room/stream".to_string())
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !unpublish_task.is_finished(),
            "unpublish should wait for temporary backpressure instead of failing early"
        );

        let first = event_rx
            .recv()
            .await
            .expect("blocked event should be readable");
        assert!(matches!(first, StreamHubEvent::UnSubscribe { .. }));

        let unpublish = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("unpublish should eventually be delivered")
            .expect("event channel should stay open");

        let result = unpublish_task.await.expect("unpublish task should join");
        assert!(
            result.is_ok(),
            "unpublish should succeed after capacity frees"
        );

        assert_unpublish_event(unpublish, "live", "room/stream");
    }

    #[tokio::test]
    async fn test_unpublish_returns_error_when_event_channel_is_closed() {
        let (event_sender, event_rx) = mpsc::channel(1);
        drop(event_rx);

        let mut common = Common::new(None, event_sender, SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();

        let err = common
            .unpublish_to_stream_hub("live".to_string(), "room/stream".to_string())
            .await
            .expect_err("closed event channel must surface unpublish failure");

        assert!(matches!(err.value, SessionErrorValue::ChannelError(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn test_subscribe_from_stream_hub_times_out_when_result_never_arrives() {
        let (event_sender, mut event_rx) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender, SessionType::Server, None);
        common.request_url = "/live/room/stream".to_string();

        let subscribe_task = tokio::spawn(async move {
            common
                .subscribe_from_stream_hub("live".to_string(), "room/stream".to_string())
                .await
        });

        let event = event_rx
            .recv()
            .await
            .expect("subscribe event should be delivered");
        assert!(matches!(event, StreamHubEvent::Subscribe { .. }));

        tokio::time::advance(STREAM_SUBSCRIBE_TIMEOUT + Duration::from_secs(1)).await;

        let err = subscribe_task
            .await
            .expect("subscribe task should join")
            .expect_err("subscribe should time out when the streamhub result never arrives");

        assert!(matches!(err.value, SessionErrorValue::Timeout));

        let rollback = event_rx
            .recv()
            .await
            .expect("timed-out subscribe should emit rollback unsubscribe");
        assert_unsubscribe_event(rollback, "live", "room/stream");
    }

    /// A session whose frames go to a channel the test reads.
    fn publisher_frames(capacity: usize) -> (Common, FrameDataReceiver) {
        let (event_sender, _event_rx) = mpsc::channel(1);
        let mut common = Common::new(None, event_sender, SessionType::Server, None);
        let (sender, receiver) = FrameDataSender::budgeted(capacity, 1 << 20);
        common.data_sender = Some(sender);
        (common, receiver)
    }

    /// The audio frames the channel holds, with their timestamps.
    fn audio_frames(receiver: &mut FrameDataReceiver) -> Vec<(u32, Bytes)> {
        let mut frames = Vec::new();
        while let Ok(FrameData::Audio { timestamp, data }) = receiver.try_recv() {
            frames.push((timestamp, data));
        }
        frames
    }

    /// An audio message in the enhanced RTMP form.
    fn enhanced_audio(packet_type: u8, four_cc: &[u8; 4], body: &[u8]) -> BytesMut {
        let mut message = BytesMut::from(&[(SoundFormat::EXTENDED as u8) << 4 | packet_type][..]);
        message.extend_from_slice(four_cc);
        message.extend_from_slice(body);
        message
    }

    #[tokio::test]
    async fn enhanced_aac_goes_on_in_the_classic_form() {
        let (mut common, mut receiver) = publisher_frames(16);
        common
            .on_audio_data(&mut enhanced_audio(0, b"mp4a", &[0x12, 0x10]), 0)
            .expect("sequence start");
        common
            .on_audio_data(&mut enhanced_audio(1, b"mp4a", &[0x11, 0x22]), 40)
            .expect("coded frames");

        assert_eq!(
            audio_frames(&mut receiver),
            vec![
                (0, Bytes::from_static(&[0xaf, 0x00, 0x12, 0x10])),
                (40, Bytes::from_static(&[0xaf, 0x01, 0x11, 0x22])),
            ]
        );
    }

    #[tokio::test]
    async fn frames_dropped_on_a_full_channel_are_reported_once_in_a_while() {
        let (mut common, _receiver) = publisher_frames(1);
        let message = || BytesMut::from(&[0xaf, 0x01, 0x00][..]);
        let reports = |common: &Common| common.rate_limit_warnings[FrameType::Audio as usize];
        common
            .on_audio_data(&mut message(), 0)
            .expect("the channel takes the first frame");
        assert!(reports(&common).is_none());

        // The channel is full: the frame is dropped, which is reported.
        common
            .on_audio_data(&mut message(), 40)
            .expect("a dropped frame is no error of the publisher");
        let first_report = reports(&common);
        assert!(first_report.is_some(), "the dropped frame is reported");

        // Soon after, another one is dropped: it is reported once in a while only.
        common
            .on_audio_data(&mut message(), 80)
            .expect("a dropped frame is no error of the publisher");
        assert_eq!(reports(&common), first_report);
    }

    #[tokio::test]
    async fn opus_over_enhanced_rtmp_goes_on_as_aac() -> anyhow::Result<()> {
        let (mut common, mut receiver) = publisher_frames(1_024);
        let mut opus = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Audio)?;

        // Sound that arrives before the sequence start waits for it, and the
        // metadata of Opus carries none.
        let mut payload = vec![0_u8; 1_000];
        let silence = vec![0_i16; 960];
        let written = opus.encode(&silence, &mut payload)?;
        common
            .on_audio_data(&mut enhanced_audio(1, b"Opus", &payload[..written]), 0)
            .expect("coded frames before the sequence start");
        common
            .on_audio_data(&mut enhanced_audio(4, b"Opus", &[0, 4]), 0)
            .expect("metadata");
        assert!(audio_frames(&mut receiver).is_empty());

        // The identification header states one channel; then half a second of
        // a 440 Hz tone in packets of 20 ms.
        let head = [
            b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 1, 0x80, 0x0b, 0x80, 0xbb, 0, 0, 0,
            0, 0,
        ];
        common
            .on_audio_data(&mut enhanced_audio(0, b"Opus", &head), 0)
            .expect("sequence start");
        let mut pcm = vec![0_i16; 960];
        for packet in 0..25_u32 {
            for (index, sample) in pcm.iter_mut().enumerate() {
                let phase = f64::from(index as u32) / 48_000.0 * 440.0 * std::f64::consts::TAU;
                *sample = (phase.sin() * 8_000.0) as i16;
            }
            let written = opus.encode(&pcm, &mut payload)?;
            common
                .on_audio_data(
                    &mut enhanced_audio(1, b"Opus", &payload[..written]),
                    packet * 20,
                )
                .expect("coded frames");
        }

        let frames = audio_frames(&mut receiver);
        let Some((first_timestamp, first)) = frames.first() else {
            anyhow::bail!("no audio went out");
        };
        assert_eq!(
            &first[..],
            &[0xaf, 0x00, 0x11, 0x90],
            "the AAC sequence header comes first"
        );
        assert_eq!(*first_timestamp, 0);
        let coded = &frames[1..];
        // An AAC frame holds 1024 samples, so half a second makes fewer frames than the 25 packets of 960 samples.
        assert!(
            (20..25).contains(&coded.len()),
            "{} AAC frames went out",
            coded.len()
        );
        assert!(
            coded
                .iter()
                .all(|(_, frame)| frame.starts_with(&[0xaf, 0x01]) && frame.len() > 2)
        );
        let timestamps = coded
            .iter()
            .map(|(timestamp, _)| *timestamp)
            .collect::<Vec<_>>();
        assert_eq!(timestamps, {
            let mut sorted = timestamps.clone();
            sorted.sort_unstable();
            sorted
        });
        assert!(timestamps.last().is_some_and(|last| *last < 500));

        // A FourCC the server does not take goes nowhere, and is reported once.
        common
            .on_audio_data(&mut enhanced_audio(1, b"vorb", &[0, 1]), 600)
            .expect("an unsupported FourCC");
        common
            .on_audio_data(&mut enhanced_audio(1, b"vorb", &[0, 1]), 620)
            .expect("an unsupported FourCC again");
        assert_eq!(audio_frames(&mut receiver).len(), 0);
        Ok(())
    }
}
