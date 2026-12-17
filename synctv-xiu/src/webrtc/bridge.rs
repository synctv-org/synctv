//! Serves the WebRTC viewers of a stream that reaches `StreamHub` as FLV frames, which
//! is every stream but one published over WHIP. One bridge per stream converts the
//! frames into RTP packets for all of its viewers, so a stream is packetized and its
//! audio transcoded once, however many watch it.
//!
//! Derived from the WHEP sender of xiu by HarlanC.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::debug;

use crate::{
    bytesio::bytes_reader::BytesReader,
    flv::{
        Unmarshal,
        define::{
            AvcCodecId, SoundFormat, aac_packet_type, avc_packet_type, enhanced_video, frame_type,
        },
        flv_tag_header::{AudioTagHeader, VideoTagHeader},
    },
    streamhub::{
        define::{
            DataReceiver, FrameData, FrameDataReceiver, NotifyInfo, PacketData, PacketDataReceiver,
            StreamHubEvent, StreamHubEventSender, SubDataType, SubscribeType, SubscriberInfo,
        },
        errors::StreamHubError,
        send_event_with_backpressure_timeout,
        stream::StreamIdentifier,
        utils::Uuid,
    },
};

use super::{
    media::{AacToOpusEncoder, MediaConversionError},
    packetizer::{VideoCodec, VideoPacketizer},
};

/// How long a new bridge waits for the stream to state its video, before it serves what
/// it has seen. A stream that is just starting states it within a few frames.
const MEDIA_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Video frames after which the probe of the media of a stream ends.
const MEDIA_PROBE_FRAMES: u32 = 4;
/// RTP packets a viewer may have queued: the frames since the last keyframe, and the
/// packets it has not written to its connection yet.
const VIEWER_PACKET_CAPACITY: usize = 4_096;
/// The frames since the last keyframe a bridge keeps, for viewers that join mid-GOP.
const MAX_CACHED_PACKETS: usize = 2_048;
const MAX_CACHED_BYTES: usize = 4 * 1024 * 1024;
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(15);
/// How often a request looks for a bridge, when the one it found ends under it.
const ATTACH_ATTEMPTS: usize = 3;
/// RTP clock ticks of H.264 and H.265 per millisecond.
const VIDEO_CLOCK_TICKS_PER_MILLISECOND: u32 = 90;

/// Why a viewer could not be attached to the bridge of a stream.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error(transparent)]
    Hub(#[from] StreamHubError),
    #[error("stream hub subscription timed out")]
    Timeout,
    #[error("stream ended")]
    StreamEnded,
    #[error("stream video uses a codec WebRTC cannot carry")]
    UnsupportedVideo,
    #[error("stream video reorders its frames, which WebRTC players cannot follow")]
    ReorderedVideo,
    #[error("stream audio uses a codec WebRTC cannot carry")]
    UnsupportedAudio,
    #[error("stream carries no media WebRTC can carry")]
    NoMedia,
}

/// The media of a bridged stream, as far as the bridge has seen it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BridgeMedia {
    pub video: Option<VideoCodec>,
    /// The video changes the order its frames are displayed in.
    pub video_reordered: bool,
    /// The stream has video of a codec WebRTC cannot carry.
    pub video_unsupported: bool,
    /// The stream has audio of a codec the bridge cannot convert to Opus.
    pub audio_unsupported: bool,
    /// The stream has AAC audio, which the bridge converts to Opus.
    pub audio: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MediaProbe {
    media: BridgeMedia,
    /// The probe of the stream is over: later viewers are served what has been seen.
    probed: bool,
}

/// A viewer attached to the bridge of a stream. It gets no packet until the session
/// of the viewer takes its start, once the connection of the viewer is up.
pub struct BridgeViewer {
    /// To release the viewer when its session ends.
    pub id: Uuid,
    pub receiver: PacketDataReceiver,
    pub media: BridgeMedia,
    pub bridge: Arc<RtpBridge>,
}

struct Viewer {
    id: Uuid,
    sender: mpsc::Sender<PacketData>,
    /// The viewer took its start, and gets the packets of the stream.
    started: bool,
    /// The viewer missed part of a frame, and gets no video until the next keyframe.
    needs_keyframe: bool,
}

struct BridgeState {
    finished: bool,
    media: BridgeMedia,
    video_frames: u32,
    /// The RTP packets since the last keyframe, and their size.
    gop: Vec<PacketData>,
    gop_bytes: usize,
    viewers: Vec<Viewer>,
    /// Requests that are about to attach a viewer. A bridge ends once it has neither
    /// viewers nor requests.
    interest: usize,
}

fn packet_size(packet: &PacketData) -> usize {
    match packet {
        PacketData::Video { data, .. } | PacketData::Audio { data, .. } => data.len(),
    }
}

/// The codecs of one stream, as the bridge steps through its frames.
#[derive(Default)]
struct Converter {
    video: VideoPacketizer,
    audio: Option<AacToOpusEncoder>,
    /// The composition time offset of the first video frame.
    composition_offset: Option<i32>,
}

/// Converts one stream into RTP packets for any number of WebRTC viewers.
pub struct RtpBridge {
    room_id: String,
    media_id: String,
    subscriber: SubscriberInfo,
    registry: Weak<RtpBridgeRegistry>,
    state: Mutex<BridgeState>,
    media_probe: watch::Sender<MediaProbe>,
    /// Itself, for the task that ends an idle bridge.
    this: Weak<Self>,
}

/// The bridges of a stream hub, at most one per stream.
pub struct RtpBridgeRegistry {
    event_sender: StreamHubEventSender,
    /// Held while a bridge subscribes to its stream, so that a stream gets one bridge.
    creation: tokio::sync::Mutex<()>,
    bridges: Mutex<HashMap<(String, String), Arc<RtpBridge>>>,
}

impl RtpBridgeRegistry {
    #[must_use]
    pub fn new(event_sender: StreamHubEventSender) -> Arc<Self> {
        Arc::new(Self {
            event_sender,
            creation: tokio::sync::Mutex::new(()),
            bridges: Mutex::new(HashMap::new()),
        })
    }

    /// Attaches a viewer to the bridge of a stream, creating the bridge when the stream
    /// has none. The stream is subscribed to as frames, which fails when no publisher
    /// is active.
    pub async fn attach(
        self: &Arc<Self>,
        room_id: &str,
        media_id: &str,
        remote_addr: &str,
    ) -> Result<BridgeViewer, BridgeError> {
        let key = (room_id.to_string(), media_id.to_string());
        for _ in 0..ATTACH_ATTEMPTS {
            let Some(bridge) = self.live_bridge(&key, remote_addr).await? else {
                // The bridge ended between the lookup and this request.
                continue;
            };
            bridge.probe_media().await;
            let media = bridge.media();
            let error = if media.video_unsupported {
                Some(BridgeError::UnsupportedVideo)
            } else if media.video_reordered {
                Some(BridgeError::ReorderedVideo)
            } else if media.audio_unsupported {
                Some(BridgeError::UnsupportedAudio)
            } else if media.video.is_none() && !media.audio {
                Some(BridgeError::NoMedia)
            } else {
                None
            };
            // No viewer can ever watch this stream over WebRTC.
            if let Some(error) = error {
                bridge.finish().await;
                return Err(error);
            }
            match bridge.attach() {
                Ok(viewer) => return Ok(viewer),
                Err(error) => {
                    bridge.leave();
                    return Err(error);
                }
            }
        }
        Err(BridgeError::StreamEnded)
    }

    /// The bridge of a stream, with the request counted as about to attach a viewer.
    /// `None` when the bridge ended before the request reached it.
    async fn live_bridge(
        self: &Arc<Self>,
        key: &(String, String),
        remote_addr: &str,
    ) -> Result<Option<Arc<RtpBridge>>, BridgeError> {
        if let Some(bridge) = self.bridge(key) {
            return Ok(bridge.enter().then_some(bridge));
        }
        let _creation = self.creation.lock().await;
        // A request that held the lock first may have created the bridge meanwhile.
        if let Some(bridge) = self.bridge(key) {
            return Ok(bridge.enter().then_some(bridge));
        }
        let (media_probe, _) = watch::channel(MediaProbe::default());
        let bridge = Arc::new_cyclic(|this| RtpBridge {
            this: this.clone(),
            room_id: key.0.clone(),
            media_id: key.1.clone(),
            subscriber: SubscriberInfo {
                id: Uuid::new(),
                sub_type: SubscribeType::RtmpRemux2Webrtc,
                sub_data_type: SubDataType::Frame,
                notify_info: NotifyInfo {
                    request_url: format!("whep://{}/{}", key.0, key.1),
                    remote_addr: remote_addr.to_string(),
                },
            },
            registry: Arc::downgrade(self),
            state: Mutex::new(BridgeState {
                finished: false,
                media: BridgeMedia::default(),
                video_frames: 0,
                gop: Vec::new(),
                gop_bytes: 0,
                viewers: Vec::new(),
                // The request that created the bridge.
                interest: 1,
            }),
            media_probe,
        });
        let receiver = bridge.subscribe(&self.event_sender).await?;
        self.bridges.lock().insert(key.clone(), Arc::clone(&bridge));
        bridge.run(receiver);
        Ok(Some(bridge))
    }

    fn bridge(&self, key: &(String, String)) -> Option<Arc<RtpBridge>> {
        self.bridges
            .lock()
            .get(key)
            .filter(|bridge| !bridge.is_finished())
            .cloned()
    }

    /// Forgets a bridge that has finished.
    fn remove(&self, bridge: &RtpBridge) {
        let mut bridges = self.bridges.lock();
        if bridges
            .get(&(bridge.room_id.clone(), bridge.media_id.clone()))
            .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), bridge))
        {
            bridges.remove(&(bridge.room_id.clone(), bridge.media_id.clone()));
        }
    }

    /// The number of streams that have a bridge.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bridges.lock().len()
    }

    /// Whether no stream has a bridge.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl RtpBridge {
    fn identifier(&self) -> StreamIdentifier {
        StreamIdentifier::Rtmp {
            app_name: self.room_id.clone(),
            stream_name: self.media_id.clone(),
        }
    }

    /// Subscribes to the stream as frames. The stream hub answers with the frames it has
    /// cached, through which the media of the stream is known before a viewer attaches.
    async fn subscribe(
        &self,
        event_sender: &StreamHubEventSender,
    ) -> Result<FrameDataReceiver, BridgeError> {
        let (result_sender, result_receiver) = oneshot::channel();
        send_event_with_backpressure_timeout(
            event_sender,
            StreamHubEvent::Subscribe {
                identifier: self.identifier(),
                info: self.subscriber.clone(),
                result_sender,
            },
        )
        .await?;
        let result = tokio::time::timeout(SUBSCRIBE_TIMEOUT, result_receiver)
            .await
            .map_err(|_| BridgeError::Timeout)?
            .map_err(|_| BridgeError::Timeout)?;
        let (DataReceiver { frame_receiver, .. }, _) = result?;
        frame_receiver.ok_or(BridgeError::StreamEnded)
    }

    fn run(self: &Arc<Self>, mut receiver: FrameDataReceiver) {
        let bridge = Arc::clone(self);
        tokio::spawn(async move {
            let mut converter = Converter::default();
            while let Some(frame) = receiver.recv().await {
                // A frame the codecs reject is skipped: the stream goes on without it.
                if let Err(error) = bridge.convert(&mut converter, frame) {
                    debug!(%error, "skipped a frame the WebRTC bridge cannot convert");
                }
            }
            // The publisher is gone, and with it the stream. Closing the viewers' channels
            // ends their sessions.
            bridge.finish().await;
        });
    }

    fn convert(
        self: &Arc<Self>,
        converter: &mut Converter,
        frame: FrameData,
    ) -> Result<(), MediaConversionError> {
        match frame {
            FrameData::Video { timestamp, data } => self.convert_video(converter, timestamp, &data),
            FrameData::Audio { timestamp, data } => {
                self.convert_audio(converter, timestamp, &data)?;
            }
            FrameData::MetaData { .. } | FrameData::MediaInfo { .. } => {}
        }
        let state = self.state.lock();
        self.publish_media(&state.media, state.video_frames);
        Ok(())
    }

    fn convert_video(self: &Arc<Self>, converter: &mut Converter, timestamp: u32, data: &Bytes) {
        let mut reader = BytesReader::new(BytesMut::from(&data[..data.len().min(8)]));
        let Ok(header) = VideoTagHeader::unmarshal(&mut reader) else {
            return;
        };
        let codec = match header.codec_id {
            codec_id if codec_id == AvcCodecId::H264 as u8 => VideoCodec::H264,
            codec_id if codec_id == AvcCodecId::HEVC as u8 => VideoCodec::H265,
            codec_id if codec_id == AvcCodecId::AV1 as u8 => VideoCodec::AV1,
            _ => {
                self.state.lock().media.video_unsupported = true;
                return;
            }
        };
        let Some(payload) = data.get(header.header_len()..) else {
            return;
        };
        if codec == VideoCodec::AV1 {
            self.convert_av1(converter, timestamp, &header, payload);
            return;
        }
        if header.avc_packet_type == avc_packet_type::AVC_SEQHDR {
            if converter.video.read_sequence_header(codec, payload) {
                self.state.lock().media.video = Some(codec);
            }
            return;
        }
        if header.avc_packet_type != avc_packet_type::AVC_NALU || self.is_finished() {
            return;
        }
        {
            let mut state = self.state.lock();
            state.video_frames += 1;
            // Frames displayed out of decode order carry composition time offsets that
            // differ from frame to frame. A constant offset only delays the video.
            match converter.composition_offset {
                None => converter.composition_offset = Some(header.composition_time),
                Some(offset) if offset != header.composition_time => {
                    state.media.video_reordered = true;
                }
                Some(_) => {}
            }
        }
        let composition_time = u32::from_ne_bytes(header.composition_time.to_ne_bytes());
        let timestamp = timestamp
            .wrapping_add(composition_time)
            .wrapping_mul(VIDEO_CLOCK_TICKS_PER_MILLISECOND);
        let Some((packets, keyframe)) = converter.video.packetize(
            payload,
            header.frame_type == frame_type::KEY_FRAME,
            timestamp,
        ) else {
            return;
        };
        self.broadcast_video(&packets, keyframe);
    }

    /// AV1 reaches the hub in the enhanced RTMP form: a sequence start carries the
    /// codec record, and coded frames carry a temporal unit. Its frames display in
    /// decode order, so nothing states a composition time.
    fn convert_av1(
        self: &Arc<Self>,
        converter: &mut Converter,
        timestamp: u32,
        header: &VideoTagHeader,
        payload: &[u8],
    ) {
        if header.is_sequence_start() {
            if converter
                .video
                .read_sequence_header(VideoCodec::AV1, payload)
            {
                self.state.lock().media.video = Some(VideoCodec::AV1);
            }
            return;
        }
        let coded_frames = matches!(
            header.avc_packet_type,
            enhanced_video::PACKET_TYPE_CODED_FRAMES | enhanced_video::PACKET_TYPE_CODED_FRAMES_X
        );
        if !coded_frames || self.is_finished() {
            return;
        }
        self.state.lock().video_frames += 1;
        let Some((packets, keyframe)) = converter.video.packetize(
            payload,
            header.frame_type == frame_type::KEY_FRAME,
            timestamp.wrapping_mul(VIDEO_CLOCK_TICKS_PER_MILLISECOND),
        ) else {
            return;
        };
        self.broadcast_video(&packets, keyframe);
    }

    fn convert_audio(
        self: &Arc<Self>,
        converter: &mut Converter,
        timestamp: u32,
        data: &Bytes,
    ) -> Result<(), MediaConversionError> {
        let mut reader = BytesReader::new(BytesMut::from(&data[..data.len().min(2)]));
        let Ok(header) = AudioTagHeader::unmarshal(&mut reader) else {
            return Ok(());
        };
        if header.sound_format != SoundFormat::AAC as u8 {
            // Viewers would get a stream without its sound, so they play it another way.
            self.state.lock().media.audio_unsupported = true;
            return Ok(());
        }
        let Some(payload) = data.get(2..) else {
            return Ok(());
        };
        match header.aac_packet_type {
            aac_packet_type::AAC_SEQHDR => match AacToOpusEncoder::new(payload) {
                Ok(encoder) => {
                    converter.audio = Some(encoder);
                    self.state.lock().media.audio = true;
                }
                Err(error) => {
                    debug!(%error, "stream audio cannot be converted to Opus");
                    self.state.lock().media.audio_unsupported = true;
                }
            },
            aac_packet_type::AAC_RAW => {
                let packets = match &mut converter.audio {
                    Some(encoder) => encoder.push(timestamp, payload)?,
                    None => return Ok(()),
                };
                if !packets.is_empty() {
                    self.broadcast_audio(&packets);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Tells waiting viewers what the stream carries.
    fn publish_media(&self, media: &BridgeMedia, video_frames: u32) {
        self.media_probe.send_if_modified(|probe| {
            let probed = media.video_unsupported
                || media.video_reordered
                || media.audio_unsupported
                || (media.video.is_some() && video_frames >= MEDIA_PROBE_FRAMES);
            if probe.media == *media && probe.probed == probed {
                return false;
            }
            *probe = MediaProbe {
                media: media.clone(),
                probed,
            };
            true
        });
    }

    /// Sends the video packets of one frame to every viewer, and keeps them for viewers
    /// that attach before the next keyframe.
    fn broadcast_video(self: &Arc<Self>, packets: &[PacketData], keyframe: bool) {
        let mut state = self.state.lock();
        if state.finished {
            return;
        }
        Self::send(&mut state, packets, Some(keyframe));
        if keyframe {
            state.gop.clear();
            state.gop_bytes = 0;
        }
        let bytes = packets.iter().map(packet_size).sum::<usize>();
        // A group of pictures that outgrew the cache is not kept: viewers wait for the
        // next one, which they can decode from.
        if !state.gop.is_empty() || keyframe {
            if state.gop.len() + packets.len() <= MAX_CACHED_PACKETS
                && state.gop_bytes + bytes <= MAX_CACHED_BYTES
            {
                state.gop_bytes += bytes;
                state.gop.extend(packets.iter().cloned());
            } else {
                state.gop.clear();
                state.gop_bytes = 0;
            }
        }
        self.leave_state(state);
    }

    fn broadcast_audio(self: &Arc<Self>, packets: &[PacketData]) {
        let mut state = self.state.lock();
        if state.finished {
            return;
        }
        Self::send(&mut state, packets, None);
        self.leave_state(state);
    }

    /// Whether nothing attaches a viewer to the bridge any more.
    fn idle(state: &BridgeState) -> bool {
        !state.finished && state.viewers.is_empty() && state.interest == 0
    }

    /// Ends the bridge when nothing attaches a viewer to it.
    fn leave_state(&self, state: parking_lot::MutexGuard<'_, BridgeState>) {
        let idle = Self::idle(&state);
        drop(state);
        if idle {
            self.schedule_finish();
        }
    }

    /// Counts a request that is about to attach a viewer. `false` when the bridge ended.
    fn enter(&self) -> bool {
        let mut state = self.state.lock();
        if state.finished {
            return false;
        }
        state.interest += 1;
        true
    }

    /// Uncounts a request that attached no viewer.
    fn leave(&self) {
        self.leave_state(self.state.lock());
    }

    /// Sends packets to every viewer that took its start. A viewer that misses part of
    /// a video frame gets no video until the next keyframe, which it can decode from.
    fn send(state: &mut BridgeState, packets: &[PacketData], keyframe: Option<bool>) {
        let mut closed = Vec::new();
        for viewer in &mut state.viewers {
            if !viewer.started {
                continue;
            }
            let mut incomplete = false;
            if keyframe == Some(false) && viewer.needs_keyframe {
                continue;
            }
            for packet in packets {
                match viewer.sender.try_send(packet.clone()) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        incomplete = true;
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        closed.push(viewer.id);
                        break;
                    }
                }
            }
            if keyframe.is_some() {
                viewer.needs_keyframe = incomplete;
            }
        }
        if !closed.is_empty() {
            state.viewers.retain(|viewer| !closed.contains(&viewer.id));
        }
    }

    fn attach(self: &Arc<Self>) -> Result<BridgeViewer, BridgeError> {
        let (sender, receiver) = mpsc::channel(VIEWER_PACKET_CAPACITY);
        let mut state = self.state.lock();
        if state.finished {
            return Err(BridgeError::StreamEnded);
        }
        let id = Uuid::new();
        state.viewers.push(Viewer {
            id,
            sender,
            started: false,
            needs_keyframe: false,
        });
        state.interest = state.interest.saturating_sub(1);
        Ok(BridgeViewer {
            id,
            receiver,
            media: state.media.clone(),
            bridge: Arc::clone(self),
        })
    }

    /// The packets a viewer starts from, once its connection is up: the video packets
    /// since the last keyframe. From then on it gets every packet of the stream.
    pub fn start(&self, viewer: Uuid, receiver: &mut PacketDataReceiver) -> VecDeque<PacketData> {
        let mut state = self.state.lock();
        // A stream that has no keyframe yet is followed from its next one.
        let from_next_keyframe = state.gop.is_empty();
        let Some(viewer) = state
            .viewers
            .iter_mut()
            .find(|current| current.id == viewer)
        else {
            return VecDeque::new();
        };
        // The viewer got nothing so far.
        debug_assert!(receiver.is_empty());
        viewer.started = true;
        viewer.needs_keyframe = from_next_keyframe;
        state.gop.iter().cloned().collect()
    }

    /// Releases a viewer. A bridge without viewers unsubscribes from its stream.
    pub async fn detach(&self, viewer: Uuid) {
        let abandoned = {
            let mut state = self.state.lock();
            state.viewers.retain(|current| current.id != viewer);
            Self::idle(&state)
        };
        if abandoned {
            self.finish().await;
        }
    }

    async fn probe_media(&self) {
        let mut probe = self.media_probe.subscribe();
        let deadline = tokio::time::Instant::now() + MEDIA_PROBE_TIMEOUT;
        let _ = tokio::time::timeout_at(deadline, async {
            while !probe.borrow_and_update().probed {
                if probe.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        // What the stream carries by now is what later viewers are served.
        let _ = self.media_probe.send(MediaProbe {
            media: self.media(),
            probed: true,
        });
    }

    fn media(&self) -> BridgeMedia {
        self.state.lock().media.clone()
    }

    fn is_finished(&self) -> bool {
        self.state.lock().finished
    }

    fn schedule_finish(&self) {
        if let Some(bridge) = self.this.upgrade() {
            tokio::spawn(async move { bridge.finish().await });
        }
    }

    /// Ends the bridge: its viewers' channels close, and it unsubscribes from its stream.
    async fn finish(&self) {
        {
            let mut state = self.state.lock();
            if state.finished {
                return;
            }
            state.finished = true;
            state.gop = Vec::new();
            state.viewers = Vec::new();
        }
        debug!(
            room = %self.room_id,
            media = %self.media_id,
            "stopped the WebRTC bridge of a stream"
        );
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        registry.remove(self);
        if let Err(error) = send_event_with_backpressure_timeout(
            &registry.event_sender,
            StreamHubEvent::UnSubscribe {
                identifier: self.identifier(),
                info: self.subscriber.clone(),
            },
        )
        .await
        {
            debug!(%error, "failed to unsubscribe the WebRTC bridge of a stream");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        av1,
        rtmp::session::common::RtmpStreamHandler,
        streamhub::{
            StreamsHub,
            define::{FrameDataSender, PubDataType, PublishType, PublisherInfo},
        },
    };
    use fdk_aac::enc::{
        AudioObjectType, BitRate as AacBitRate, ChannelMode, Encoder as AacEncoder, EncoderParams,
        Transport as AacEncTransport,
    };
    use rtc::{
        rtp::{codec::av1::Av1Depacketizer, packet::Packet, packetizer::Depacketizer},
        shared::marshal::Unmarshal as _,
    };
    use std::io::Cursor;
    use tokio::task::JoinHandle;

    const ROOM: &str = "room";
    const MEDIA: &str = "media";
    const SPS: [u8; 4] = [0x67, 0x42, 0x00, 0x1f];
    const PPS: [u8; 2] = [0x68, 0xce];

    fn identifier() -> StreamIdentifier {
        StreamIdentifier::Rtmp {
            app_name: ROOM.to_string(),
            stream_name: MEDIA.to_string(),
        }
    }

    /// A stream hub whose event loop runs.
    fn hub() -> (Arc<RtpBridgeRegistry>, StreamHubEventSender, JoinHandle<()>) {
        let (event_sender, event_receiver) = mpsc::channel(256);
        let mut hub = StreamsHub::new(event_sender.clone(), event_receiver);
        let task = tokio::spawn(async move {
            hub.event_loop().await;
        });
        (
            RtpBridgeRegistry::new(event_sender.clone()),
            event_sender,
            task,
        )
    }

    /// Publishes a stream to the hub the way an RTMP publisher does, and returns the
    /// sender its frames go through.
    async fn publish(event_sender: &StreamHubEventSender) -> FrameDataSender {
        let (result_sender, result_receiver) = oneshot::channel();
        send_event_with_backpressure_timeout(
            event_sender,
            StreamHubEvent::Publish {
                identifier: identifier(),
                info: PublisherInfo {
                    id: Uuid::new(),
                    pub_type: PublishType::RtmpPush,
                    pub_data_type: PubDataType::Frame,
                    notify_info: NotifyInfo {
                        request_url: "rtmp://room/media".to_string(),
                        remote_addr: "192.0.2.2:2000".to_string(),
                    },
                },
                stream_handler: Arc::new(RtmpStreamHandler::new()),
                result_sender,
            },
        )
        .await
        .expect("the hub takes the publish event");
        let (frames, _, _) = result_receiver
            .await
            .expect("the hub answers")
            .expect("the stream is published");
        frames.expect("a publisher of frames gets a frame sender")
    }

    fn video_tag(keyframe: bool, packet_type: u8, composition_time: i32, payload: &[u8]) -> Bytes {
        let frame_type_id = if keyframe {
            frame_type::KEY_FRAME
        } else {
            frame_type::INTER_FRAME
        };
        let mut tag = vec![(frame_type_id << 4) | AvcCodecId::H264 as u8, packet_type];
        tag.extend_from_slice(
            &u32::from_ne_bytes(composition_time.to_ne_bytes()).to_be_bytes()[1..],
        );
        tag.extend_from_slice(payload);
        Bytes::from(tag)
    }

    fn sequence_header() -> Bytes {
        let mut config = vec![1, 0x42, 0x00, 0x1f, 0xff, 0xe1];
        config.extend_from_slice(&u16::try_from(SPS.len()).unwrap().to_be_bytes());
        config.extend_from_slice(&SPS);
        config.push(1);
        config.extend_from_slice(&u16::try_from(PPS.len()).unwrap().to_be_bytes());
        config.extend_from_slice(&PPS);
        video_tag(true, avc_packet_type::AVC_SEQHDR, 0, &config)
    }

    /// A coded frame of one NAL unit, four bytes of length in front as the sequence
    /// header states.
    fn coded_frame(keyframe: bool, last_byte: u8) -> Vec<u8> {
        let nalu = if keyframe {
            [0x65, last_byte]
        } else {
            [0x41, last_byte]
        };
        let mut frame = u32::try_from(nalu.len()).unwrap().to_be_bytes().to_vec();
        frame.extend_from_slice(&nalu);
        frame
    }

    async fn publish_video(publisher: &FrameDataSender, timestamp: u32, composition_time: i32) {
        let keyframe = timestamp % 3_000 == 0;
        let frame = coded_frame(keyframe, u8::try_from(timestamp % 251).unwrap());
        publisher
            .send(FrameData::Video {
                timestamp,
                data: video_tag(
                    keyframe,
                    avc_packet_type::AVC_NALU,
                    composition_time,
                    &frame,
                ),
            })
            .await
            .expect("the hub takes the frame");
        // The hub caches the frame before a subscriber can be handed the cache.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    fn audio_tag(packet_type: u8, payload: &[u8]) -> Bytes {
        let flags = ((SoundFormat::AAC as u8) << 4) | (3 << 2) | (1 << 1) | 1;
        let mut tag = vec![flags, packet_type];
        tag.extend_from_slice(payload);
        Bytes::from(tag)
    }

    /// The payloads of video packets.
    fn payloads(packets: &[PacketData]) -> Vec<Bytes> {
        packets
            .iter()
            .map(|packet| {
                let PacketData::Video { data, .. } = packet else {
                    panic!("expected a video packet");
                };
                Packet::unmarshal(&mut Cursor::new(&data[..]))
                    .expect("the packet unmarshals")
                    .payload
            })
            .collect()
    }

    /// The packets the viewer starts from, as its session takes them once its
    /// connection is up.
    fn start(viewer: &mut BridgeViewer) -> Vec<PacketData> {
        viewer.bridge.start(viewer.id, &mut viewer.receiver).into()
    }

    /// The next packet of a viewer, or `None` when its stream ended.
    async fn next(receiver: &mut PacketDataReceiver) -> Option<PacketData> {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("a packet or the end of the stream")
    }

    async fn receive_video(receiver: &mut PacketDataReceiver, count: usize) -> Vec<PacketData> {
        let mut packets = Vec::new();
        while packets.len() < count {
            match next(receiver).await.expect("the stream is live") {
                packet @ PacketData::Video { .. } => packets.push(packet),
                PacketData::Audio { .. } => {}
            }
        }
        packets
    }

    #[tokio::test]
    async fn viewers_start_from_the_cached_gop_and_share_one_bridge() {
        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: sequence_header(),
            })
            .await
            .expect("the hub takes the sequence header");
        for timestamp in [0_u32, 40, 80] {
            publish_video(&publisher, timestamp, 0).await;
        }

        let mut first = registry
            .attach(ROOM, MEDIA, "192.0.2.1:1000")
            .await
            .expect("a viewer attaches");
        assert_eq!(
            first.media,
            BridgeMedia {
                video: Some(VideoCodec::H264),
                video_reordered: false,
                video_unsupported: false,
                audio_unsupported: false,
                audio: false,
            }
        );
        assert_eq!(registry.len(), 1);
        // The viewer starts from the keyframe, with its parameter sets and the frames
        // that follow it.
        let packets = start(&mut first);
        assert_eq!(
            payloads(&packets)[..2],
            [&SPS[..], &PPS[..]],
            "the start goes back to the parameter sets"
        );
        assert_eq!(
            payloads(&packets),
            [
                &SPS[..],
                &PPS[..],
                &[0x65, 0][..],
                &[0x41, 40][..],
                &[0x41, 80][..],
            ]
        );

        // A frame published after the viewer started arrives live.
        publish_video(&publisher, 120, 0).await;
        let live = receive_video(&mut first.receiver, 1).await;
        assert_eq!(payloads(&live), [&[0x41, 120][..]]);

        let mut second = registry
            .attach(ROOM, MEDIA, "192.0.2.1:1001")
            .await
            .expect("a second viewer attaches");
        assert!(Arc::ptr_eq(&first.bridge, &second.bridge));
        // A viewer gets nothing until its session takes its start.
        publish_video(&publisher, 160, 0).await;
        let live = receive_video(&mut first.receiver, 1).await;
        assert_eq!(payloads(&live), [&[0x41, 160][..]], "the stream goes on");
        assert!(
            second.receiver.try_recv().is_err(),
            "nothing reaches a viewer before its start"
        );
        assert_eq!(
            payloads(&start(&mut second)),
            [
                &SPS[..],
                &PPS[..],
                &[0x65, 0][..],
                &[0x41, 40][..],
                &[0x41, 80][..],
                &[0x41, 120][..],
                &[0x41, 160][..],
            ],
            "a viewer that joins later starts from the same keyframe"
        );

        // Without viewers the bridge unsubscribes from its stream. A viewer that comes
        // back gets a new bridge, and the frames the stream hub still has cached.
        let bridge = Arc::clone(&first.bridge);
        bridge.detach(first.id).await;
        assert_eq!(registry.len(), 1, "a viewer is still attached");
        bridge.detach(second.id).await;
        assert_eq!(registry.len(), 0);
        publish_video(&publisher, 200, 0).await;
        let mut third = registry
            .attach(ROOM, MEDIA, "192.0.2.1:1002")
            .await
            .expect("a viewer attaches to a new bridge");
        assert!(!Arc::ptr_eq(&bridge, &third.bridge));
        let mut got = payloads(&start(&mut third));

        // The publisher ends, and the viewer's channel closes.
        drop(publisher);
        let mut receiver = third.receiver;
        while let Some(packet) = next(&mut receiver).await {
            if let packet @ PacketData::Video { .. } = &packet {
                got.push(payloads(std::slice::from_ref(packet))[0].clone());
            }
        }
        assert_eq!(
            got,
            [
                &SPS[..],
                &PPS[..],
                &[0x65, 0][..],
                &[0x41, 40][..],
                &[0x41, 80][..],
                &[0x41, 120][..],
                &[0x41, 160][..],
                &[0x41, 200][..],
            ],
            "the new bridge starts the viewer from the frames the stream hub cached"
        );
        hub.abort();
    }

    #[tokio::test]
    async fn aac_audio_reaches_viewers_as_opus() -> anyhow::Result<()> {
        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: sequence_header(),
            })
            .await
            .expect("the hub takes the sequence header");
        for timestamp in [0_u32, 40, 80, 120] {
            publish_video(&publisher, timestamp, 0).await;
        }
        // 44.1 kHz stereo: the most common audio of published streams.
        let aac = AacEncoder::new(EncoderParams {
            bit_rate: AacBitRate::VbrMedium,
            sample_rate: 44_100,
            transport: AacEncTransport::Raw,
            channels: ChannelMode::Stereo,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .unwrap();
        let info = aac.info().unwrap();
        publisher
            .send(FrameData::Audio {
                timestamp: 0,
                data: audio_tag(
                    aac_packet_type::AAC_SEQHDR,
                    &info.confBuf[..usize::try_from(info.confSize)?],
                ),
            })
            .await
            .expect("the hub takes the audio sequence header");

        let mut viewer = registry
            .attach(ROOM, MEDIA, "192.0.2.1:1000")
            .await
            .expect("a viewer attaches");
        assert!(viewer.media.audio);
        let _ = start(&mut viewer);

        let mut encoded = vec![0_u8; 2_048];
        let mut silence = vec![0_i16; 1_024 * 2];
        for index in 0..40_u32 {
            let size = aac.encode(&silence, &mut encoded).unwrap().output_size;
            silence[0] = i16::try_from(index)?;
            publisher
                .send(FrameData::Audio {
                    timestamp: index * 23,
                    data: audio_tag(aac_packet_type::AAC_RAW, &encoded[..size]),
                })
                .await
                .expect("the hub takes the audio frame");
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut audio = Vec::new();
        while audio.len() < 20 {
            let Some(packet) = tokio::time::timeout_at(deadline, viewer.receiver.recv()).await?
            else {
                panic!("the stream ended early");
            };
            if let PacketData::Audio { timestamp, data } = packet {
                audio.push((timestamp, data));
            }
        }
        // Every packet carries 20 ms, and the packets follow the audio timeline.
        for (index, (timestamp, data)) in audio.iter().enumerate() {
            let packet = Packet::unmarshal(&mut Cursor::new(&data[..]))?;
            assert_eq!(packet.header.timestamp, *timestamp);
            assert!(packet.header.marker);
            assert_eq!(*timestamp, audio[0].0 + 960 * u32::try_from(index)?);
        }

        viewer.bridge.detach(viewer.id).await;
        assert_eq!(registry.len(), 0);
        hub.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_video_codec_webrtc_cannot_carry_is_refused() {
        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        // Sorenson Spark, codec id 2: a header byte, then the frame.
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: Bytes::from_static(&[0x12, 1, 2, 3]),
            })
            .await
            .expect("the hub takes the frame");
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(matches!(
            registry.attach(ROOM, MEDIA, "192.0.2.1:1000").await,
            Err(BridgeError::UnsupportedVideo)
        ));
        assert_eq!(registry.len(), 0);
        hub.abort();
    }

    #[tokio::test]
    async fn av1_video_reaches_viewers_in_rtp_packets() -> anyhow::Result<()> {
        use crate::av1::fixtures::{frame_obu, sequence_header_obu, temporal_unit};

        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        // The video tags of Enhanced RTMP: the frame type and the packet type, the
        // FourCC, then the codec record or the temporal unit.
        let tag = |frame_type: u8, packet_type: u8, payload: &[u8]| {
            let mut tag = vec![
                enhanced_video::IS_EX_HEADER | frame_type << 4 | packet_type,
                b'a',
                b'v',
                b'0',
                b'1',
            ];
            tag.extend_from_slice(payload);
            Bytes::from(tag)
        };
        let (record, ..) = av1::build_av1c(&sequence_header_obu()).expect("a sequence header");
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: tag(
                    frame_type::KEY_FRAME,
                    enhanced_video::PACKET_TYPE_SEQUENCE_START,
                    &record,
                ),
            })
            .await
            .expect("the hub takes the sequence start");
        for (timestamp, keyframe, obus) in [
            (
                0_u32,
                true,
                vec![sequence_header_obu(), frame_obu(true, 40)],
            ),
            (40, false, vec![frame_obu(false, 40)]),
        ] {
            let frame_type = if keyframe {
                frame_type::KEY_FRAME
            } else {
                frame_type::INTER_FRAME
            };
            publisher
                .send(FrameData::Video {
                    timestamp,
                    data: tag(
                        frame_type,
                        enhanced_video::PACKET_TYPE_CODED_FRAMES,
                        &temporal_unit(&obus),
                    ),
                })
                .await
                .expect("the hub takes the frame");
            // The hub caches the frame before a subscriber can be handed the cache.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut viewer = registry
            .attach(ROOM, MEDIA, "192.0.2.1:1000")
            .await
            .expect("a viewer attaches");
        assert_eq!(viewer.media.video, Some(VideoCodec::AV1));
        let packets = start(&mut viewer);

        // The OBUs of the two frames, and the marker that ends each of them.
        let mut kinds = Vec::new();
        let mut markers = 0;
        for packet in &packets {
            let PacketData::Video { data, .. } = packet else {
                panic!("expected a video packet");
            };
            let packet =
                Packet::unmarshal(&mut Cursor::new(&data[..])).expect("the packet unmarshals");
            markers += usize::from(packet.header.marker);
            let obus = Av1Depacketizer::default()
                .depacketize(&packet.payload)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            kinds.extend(
                av1::split_obus(&obus)
                    .iter()
                    .map(|obu| av1::parse_obu(obu).expect("an OBU").0),
            );
        }
        assert_eq!(
            kinds,
            [av1::OBU_SEQUENCE_HEADER, av1::OBU_FRAME, av1::OBU_FRAME]
        );
        assert_eq!(markers, 2);

        drop(publisher);
        hub.abort();
        Ok(())
    }

    #[tokio::test]
    async fn audio_webrtc_cannot_carry_is_refused() {
        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: sequence_header(),
            })
            .await
            .expect("the hub takes the sequence header");
        publish_video(&publisher, 0, 0).await;
        // MP3, sound format 2: the header byte, then the frame.
        let flags = (2_u8 << 4) | (3 << 2) | (1 << 1) | 1;
        publisher
            .send(FrameData::Audio {
                timestamp: 0,
                data: Bytes::from(vec![flags, 1, 2, 3]),
            })
            .await
            .expect("the hub takes the frame");
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(matches!(
            registry.attach(ROOM, MEDIA, "192.0.2.1:1000").await,
            Err(BridgeError::UnsupportedAudio)
        ));
        assert_eq!(registry.len(), 0);
        hub.abort();
    }

    #[tokio::test]
    async fn video_that_reorders_its_frames_is_refused() {
        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: sequence_header(),
            })
            .await
            .expect("the hub takes the sequence header");
        // A keyframe and a P frame displayed two frames after their decode time, then
        // the B frame that is displayed before them.
        for (timestamp, composition_time) in [(0_u32, 2_i32), (40, 2), (80, 0)] {
            publish_video(&publisher, timestamp, composition_time).await;
        }

        assert!(matches!(
            registry.attach(ROOM, MEDIA, "192.0.2.1:1000").await,
            Err(BridgeError::ReorderedVideo)
        ));
        assert_eq!(registry.len(), 0);
        hub.abort();
    }

    #[tokio::test]
    async fn a_constant_composition_offset_only_shifts_the_timestamps() {
        let (registry, event_sender, hub) = hub();
        let publisher = publish(&event_sender).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: sequence_header(),
            })
            .await
            .expect("the hub takes the sequence header");
        for timestamp in [0_u32, 40, 80, 120] {
            publish_video(&publisher, timestamp, 33).await;
        }

        let mut viewer = registry
            .attach(ROOM, MEDIA, "192.0.2.1:1000")
            .await
            .expect("a viewer attaches");
        assert!(!viewer.media.video_reordered);
        let mut packets = start(&mut viewer);
        assert!(packets.len() >= 5, "the frames since the keyframe");
        packets.truncate(5);
        let timestamps: Vec<u32> = packets
            .iter()
            .map(|packet| match packet {
                PacketData::Video { timestamp, .. } => *timestamp,
                PacketData::Audio { .. } => panic!("expected a video packet"),
            })
            .collect();
        // (0 ms + 33 ms) × 90, then every 40 ms.
        assert_eq!(timestamps, [2_970, 2_970, 2_970, 6_570, 10_170]);
        hub.abort();
    }

    #[tokio::test]
    async fn a_stream_without_a_publisher_is_reported() {
        let (registry, _, hub) = hub();

        assert!(matches!(
            registry.attach(ROOM, MEDIA, "192.0.2.1:1000").await,
            Err(BridgeError::Hub(_))
        ));
        assert_eq!(registry.len(), 0);
        hub.abort();
    }
}
