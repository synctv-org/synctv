use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use subtle::ConstantTimeEq;
use synctv_xiu::{
    rtmp::{
        auth::{AuthCallback, PublishAuthError, RtmpStreamMode},
        session::common::RtmpStreamHandler,
    },
    streamhub::{
        define::{
            NotifyInfo, PacketDataReceiver, PubDataType, PublishType, PublisherInfo,
            StreamHubEvent, StreamHubEventSender, SubDataType, SubscribeType, SubscriberInfo,
            VideoCodecReader, VideoCodecType,
        },
        errors::StreamHubErrorValue,
        send_event_with_backpressure_timeout_for,
        stream::StreamIdentifier,
        utils::Uuid,
    },
    webrtc::{
        BridgeError, PeerSession, RtpBridge, RtpBridgeRegistry, VideoCodec, ViewerStart,
        WebRtcConfig, WebRtcError, WhepMedia, create_whep_session, create_whip_session,
    },
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    api::tracker::StreamSubscriberGuard,
    error::StreamError,
    relay::{StreamRegistryTrait, WebRtcSessionKind, WebRtcSessionOwner},
};

const STREAMHUB_EVENT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAMHUB_RESULT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a viewer waits for a stream to state its video codec. The publication of
/// a stream on the node that relays it states the codec with the first video packets
/// it receives.
const VIDEO_CODEC_STATEMENT_TIMEOUT: Duration = Duration::from_millis(1_500);

/// The video codec of a stream, as its publisher stated it. A stream that states no
/// codec within [`VIDEO_CODEC_STATEMENT_TIMEOUT`], or that ends before it states one,
/// is H.264: the codec every publisher of packets sent with before codecs were stated.
async fn stated_video_codec(codec: Option<&mut VideoCodecReader>) -> VideoCodecType {
    let Some(codec) = codec else {
        return VideoCodecType::H264;
    };
    let deadline = tokio::time::Instant::now() + VIDEO_CODEC_STATEMENT_TIMEOUT;
    loop {
        if let Some(stated) = codec.get() {
            return stated;
        }
        let changed = tokio::time::timeout_at(deadline, codec.changed()).await;
        match changed {
            Ok(Ok(())) => {}
            // The stream is gone, or it states no codec in time.
            Ok(Err(_)) | Err(_) => return VideoCodecType::H264,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebRtcAnswer {
    pub session_id: String,
    pub answer_sdp: String,
}

/// What became of the ICE candidates a client sent for its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IceCandidateOutcome {
    /// The candidates were added to the peer connection.
    Added,
    /// No session of the client exists.
    UnknownSession,
    /// The candidates restart ICE, which sessions do not support.
    RestartUnsupported,
}

#[derive(Debug, Clone)]
pub struct WebRtcSessionConfig {
    pub enabled: bool,
    pub peer: WebRtcConfig,
    pub max_sessions: usize,
    pub max_session_duration: Duration,
}

impl Default for WebRtcSessionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            peer: WebRtcConfig::default(),
            max_sessions: 1_000,
            max_session_duration: Duration::from_hours(24),
        }
    }
}

enum SessionKind {
    Whip {
        generation_id: Uuid,
        room_id: String,
        media_id: String,
        auth_query: String,
    },
    Whep {
        room_id: String,
        media_id: String,
        source: WhepSource,
    },
}

/// Where a WHEP session gets the packets it sends a viewer.
enum WhepSource {
    /// The stream is published over WHIP, and provides its RTP packets itself.
    Packets(SubscriberInfo),
    /// The stream reaches the hub as frames, which a bridge converts for its viewers.
    Frames {
        bridge: Arc<RtpBridge>,
        viewer: Uuid,
    },
}

/// Why a stream could not be subscribed to for its RTP packets.
enum PacketSubscription {
    /// The stream reaches the hub as frames, and provides no packets of its own.
    NoRtp,
    Failed(StreamError),
}

impl PacketSubscription {
    fn failed(error: impl Into<StreamError>) -> Self {
        Self::Failed(error.into())
    }
}

impl SessionKind {
    fn owner(&self, node_id: &str, cluster_address: &str) -> WebRtcSessionOwner {
        let (room_id, media_id, kind) = match self {
            Self::Whip {
                room_id, media_id, ..
            } => (room_id, media_id, WebRtcSessionKind::Whip),
            Self::Whep {
                room_id, media_id, ..
            } => (room_id, media_id, WebRtcSessionKind::Whep),
        };
        WebRtcSessionOwner {
            node_id: node_id.to_string(),
            cluster_address: cluster_address.to_string(),
            room_id: room_id.clone(),
            media_id: media_id.clone(),
            kind,
        }
    }
}

#[derive(Clone)]
struct WebRtcSessionDirectory {
    registry: Arc<dyn StreamRegistryTrait>,
    node_id: String,
    cluster_address: String,
}

struct ManagedSession {
    peer: PeerSession,
    kind: SessionKind,
    cleanup_started: AtomicBool,
    stream_guard: parking_lot::Mutex<Option<StreamSubscriberGuard>>,
    _capacity_permit: OwnedSemaphorePermit,
}

impl ManagedSession {
    fn new(
        peer: PeerSession,
        kind: SessionKind,
        stream_guard: Option<StreamSubscriberGuard>,
        capacity_permit: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            peer,
            kind,
            cleanup_started: AtomicBool::new(false),
            stream_guard: parking_lot::Mutex::new(stream_guard),
            _capacity_permit: capacity_permit,
        }
    }
}

pub struct WebRtcSessionManager {
    event_sender: StreamHubEventSender,
    auth: Option<Arc<dyn AuthCallback>>,
    config: WebRtcSessionConfig,
    sessions: Arc<DashMap<Uuid, Arc<ManagedSession>>>,
    capacity: Arc<Semaphore>,
    cancel_token: CancellationToken,
    session_directory: Option<WebRtcSessionDirectory>,
    /// Converts the frames of the streams that have WebRTC viewers into RTP packets.
    bridges: Arc<RtpBridgeRegistry>,
}

impl WebRtcSessionManager {
    #[must_use]
    pub fn new(
        event_sender: StreamHubEventSender,
        auth: Option<Arc<dyn AuthCallback>>,
        config: WebRtcSessionConfig,
    ) -> Self {
        let max_sessions = config.max_sessions;
        Self {
            event_sender: event_sender.clone(),
            auth,
            config,
            sessions: Arc::new(DashMap::new()),
            capacity: Arc::new(Semaphore::new(max_sessions)),
            cancel_token: CancellationToken::new(),
            session_directory: None,
            bridges: RtpBridgeRegistry::new(event_sender),
        }
    }

    #[must_use]
    pub(crate) fn with_session_directory(
        mut self,
        registry: Arc<dyn StreamRegistryTrait>,
        node_id: String,
        cluster_address: String,
    ) -> Self {
        self.session_directory = Some(WebRtcSessionDirectory {
            registry,
            node_id,
            cluster_address,
        });
        self
    }

    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.config.enabled
    }

    #[must_use]
    pub const fn max_sdp_bytes(&self) -> usize {
        self.config.peer.max_sdp_bytes
    }

    fn map_peer_error(error: &WebRtcError) -> StreamError {
        match error {
            WebRtcError::EmptySdp
            | WebRtcError::SdpTooLarge { .. }
            | WebRtcError::InvalidSdp(_)
            | WebRtcError::IncompatibleWhipVideoCodec
            | WebRtcError::NoCompatibleWhipMedia
            | WebRtcError::NoCompatibleWhepMedia => StreamError::InvalidInput(error.to_string()),
            WebRtcError::Negotiation(_)
            | WebRtcError::IceGatheringTimeout(_)
            | WebRtcError::MissingLocalDescription => {
                StreamError::ConnectionFailed(error.to_string())
            }
        }
    }

    fn acquire_capacity(&self) -> Result<OwnedSemaphorePermit, StreamError> {
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| StreamError::ResourceExhausted("WebRTC session limit reached".to_string()))
    }

    async fn send_event(&self, event: StreamHubEvent) -> Result<(), StreamError> {
        send_event_with_backpressure_timeout_for(&self.event_sender, event, STREAMHUB_EVENT_TIMEOUT)
            .await
            .map_err(|error| StreamError::StreamHubError(error.to_string()))
    }

    async fn publish_stream(
        &self,
        generation_id: Uuid,
        room_id: &str,
        media_id: &str,
        remote_addr: &str,
    ) -> Result<
        (
            synctv_xiu::streamhub::define::FrameDataSender,
            synctv_xiu::streamhub::define::PacketDataSender,
        ),
        StreamError,
    > {
        let (result_sender, result_receiver) = oneshot::channel();
        self.send_event(StreamHubEvent::Publish {
            identifier: StreamIdentifier::Rtmp {
                app_name: room_id.to_string(),
                stream_name: media_id.to_string(),
            },
            info: PublisherInfo {
                id: generation_id,
                pub_type: PublishType::WhipPush,
                pub_data_type: PubDataType::Both,
                notify_info: NotifyInfo {
                    request_url: format!("whip://{room_id}/{media_id}"),
                    remote_addr: remote_addr.to_string(),
                },
            },
            result_sender,
            stream_handler: Arc::new(RtmpStreamHandler::new()),
        })
        .await?;
        let (frame_sender, packet_sender, _) =
            tokio::time::timeout(STREAMHUB_RESULT_TIMEOUT, result_receiver)
                .await
                .map_err(|_| StreamError::StreamHubError("WebRTC publish timed out".to_string()))?
                .map_err(|_| {
                    StreamError::StreamHubError("WebRTC publish result channel closed".to_string())
                })?
                .map_err(|error| StreamError::StreamHubError(error.to_string()))?;
        Ok((
            frame_sender.ok_or_else(|| {
                StreamError::StreamHubError("WebRTC publish returned no frame sender".to_string())
            })?,
            packet_sender.ok_or_else(|| {
                StreamError::StreamHubError("WebRTC publish returned no packet sender".to_string())
            })?,
        ))
    }

    async fn unpublish_stream(&self, room_id: &str, media_id: &str, generation_id: Uuid) {
        if let Err(error) = self
            .send_event(StreamHubEvent::UnPublish {
                identifier: StreamIdentifier::Rtmp {
                    app_name: room_id.to_string(),
                    stream_name: media_id.to_string(),
                },
                generation_id,
            })
            .await
        {
            warn!(room_id, media_id, %generation_id, %error, "failed to unpublish WHIP stream");
        }
    }

    async fn authenticate_publish(
        &self,
        generation_id: Uuid,
        room_id: &str,
        media_id: &str,
        token: &str,
    ) -> Result<(String, String, String, RtmpStreamMode), StreamError> {
        let auth = self.auth.as_ref().ok_or_else(|| {
            StreamError::PermissionDenied("WHIP publishing is not configured".to_string())
        })?;
        let auth_query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", token)
            .finish();
        let rewrite = auth
            .on_publish(generation_id, room_id, media_id, Some(&auth_query))
            .await
            .map_err(|error| {
                if let Some(auth_error) = error.downcast_ref::<PublishAuthError>() {
                    StreamError::Authentication(auth_error.to_string())
                } else {
                    StreamError::PermissionDenied(error.to_string())
                }
            })?;
        let (room_id, media_id, media_mode) = rewrite.map_or_else(
            || {
                (
                    room_id.to_string(),
                    media_id.to_string(),
                    RtmpStreamMode::Default,
                )
            },
            |rewrite| (rewrite.app_name, rewrite.stream_name, rewrite.media_mode),
        );
        Ok((room_id, media_id, auth_query, media_mode))
    }

    async fn rollback_publish_auth(
        &self,
        generation_id: Uuid,
        room_id: &str,
        media_id: &str,
        auth_query: &str,
    ) {
        if let Some(auth) = &self.auth {
            auth.on_publish_rollback(generation_id, room_id, media_id, Some(auth_query))
                .await;
        }
    }

    async fn enable_publisher_rtp_capability(
        &self,
        generation_id: Uuid,
        room_id: &str,
        media_id: &str,
    ) -> Result<(), StreamError> {
        let Some(directory) = &self.session_directory else {
            return Ok(());
        };
        let generation = directory
            .registry
            .get_active_generation(room_id, media_id)
            .await
            .map_err(|error| StreamError::RegistryError(error.to_string()))?
            .ok_or_else(|| {
                StreamError::InvalidState(
                    "WHIP publisher registration disappeared during authentication".to_string(),
                )
            })?;
        if generation.generation_id != generation_id.to_string() {
            return Err(StreamError::InvalidState(
                "WHIP publisher ownership changed during authentication".to_string(),
            ));
        }
        let updated = directory
            .registry
            .set_generation_supports_rtp(
                room_id,
                media_id,
                &generation.generation_id,
                generation.lease_epoch,
                true,
            )
            .await
            .map_err(|error| StreamError::RegistryError(error.to_string()))?;
        if !updated {
            return Err(StreamError::InvalidState(
                "WHIP publisher ownership changed before RTP capability update".to_string(),
            ));
        }
        Ok(())
    }

    pub async fn publish_whip(
        &self,
        public_room_id: &str,
        public_media_id: &str,
        token: &str,
        offer_sdp: &str,
        remote_addr: &str,
    ) -> Result<WebRtcAnswer, StreamError> {
        if !self.config.enabled {
            return Err(StreamError::InvalidState(
                "WebRTC livestreaming is disabled".to_string(),
            ));
        }
        if self.cancel_token.is_cancelled() {
            return Err(StreamError::InvalidState(
                "WebRTC session manager is shutting down".to_string(),
            ));
        }
        let capacity_permit = self.acquire_capacity()?;
        let generation_id = Uuid::new();
        let (room_id, media_id, auth_query, media_mode) = self
            .authenticate_publish(generation_id, public_room_id, public_media_id, token)
            .await?;
        if let Err(error) = self
            .enable_publisher_rtp_capability(generation_id, &room_id, &media_id)
            .await
        {
            self.rollback_publish_auth(generation_id, &room_id, &media_id, &auth_query)
                .await;
            return Err(error);
        }
        let (frame_sender, packet_sender) = match self
            .publish_stream(generation_id, &room_id, &media_id, remote_addr)
            .await
        {
            Ok(senders) => senders,
            Err(error) => {
                self.rollback_publish_auth(generation_id, &room_id, &media_id, &auth_query)
                    .await;
                return Err(error);
            }
        };
        let peer = match create_whip_session(
            offer_sdp,
            frame_sender,
            packet_sender,
            media_mode,
            &self.config.peer,
        )
        .await
        {
            Ok(peer) => peer,
            Err(error) => {
                self.unpublish_stream(&room_id, &media_id, generation_id)
                    .await;
                self.rollback_publish_auth(generation_id, &room_id, &media_id, &auth_query)
                    .await;
                return Err(Self::map_peer_error(&error));
            }
        };
        let answer_sdp = peer.answer_sdp.clone();
        let session = Arc::new(ManagedSession::new(
            peer,
            SessionKind::Whip {
                generation_id,
                room_id,
                media_id,
                auth_query,
            },
            None,
            capacity_permit,
        ));
        if let Err(error) = self
            .insert_session(generation_id, Arc::clone(&session))
            .await
        {
            Self::cleanup_session(
                &self.event_sender,
                self.auth.as_ref(),
                &session,
                generation_id,
                self.session_directory.as_ref(),
            )
            .await;
            return Err(error);
        }
        Ok(WebRtcAnswer {
            session_id: generation_id.to_string(),
            answer_sdp,
        })
    }

    /// Subscribes to the packets of a stream published over WHIP, and reads the video
    /// codec its publisher stated for it.
    async fn subscribe_packets(
        &self,
        session_id: Uuid,
        room_id: &str,
        media_id: &str,
        remote_addr: &str,
    ) -> Result<(PacketDataReceiver, VideoCodec, ViewerStart, SubscriberInfo), PacketSubscription>
    {
        let subscriber = SubscriberInfo {
            id: session_id,
            sub_type: SubscribeType::WhepPull,
            sub_data_type: SubDataType::Packet,
            notify_info: NotifyInfo {
                request_url: format!("whep://{room_id}/{media_id}"),
                remote_addr: remote_addr.to_string(),
            },
        };
        let (result_sender, result_receiver) = oneshot::channel();
        self.send_event(StreamHubEvent::Subscribe {
            identifier: StreamIdentifier::Rtmp {
                app_name: room_id.to_string(),
                stream_name: media_id.to_string(),
            },
            info: subscriber.clone(),
            result_sender,
        })
        .await
        .map_err(PacketSubscription::failed)?;
        let subscribe = async {
            let (mut receiver, _) = result_receiver
                .await
                .map_err(|_| {
                    PacketSubscription::failed(StreamError::StreamHubError(
                        "WHEP subscribe result channel closed".to_string(),
                    ))
                })?
                .map_err(|error| match error.value {
                    StreamHubErrorValue::NotCorrectDataSenderType => PacketSubscription::NoRtp,
                    other => {
                        PacketSubscription::failed(StreamError::StreamHubError(other.to_string()))
                    }
                })?;
            // A stream whose publisher stated no video codec is H.264, the codec every
            // publisher of packets sent with before codecs were stated. A publisher
            // that has not stated its codec yet gets a moment to: the publication of
            // another node states it with the first video packets it relays.
            let video_codec = stated_video_codec(receiver.video_codec.as_mut()).await;
            // The hub states where a viewer starts. A hub that states none serves
            // the viewer the packets from its connection on.
            let start = receiver
                .packet_start
                .map_or(ViewerStart::Live, ViewerStart::Packets);
            receiver
                .packet_receiver
                .map(|packets| (packets, video_codec.into(), start))
                .ok_or(PacketSubscription::NoRtp)
        };
        let subscription = tokio::time::timeout(STREAMHUB_RESULT_TIMEOUT, subscribe)
            .await
            .map_err(|_| {
                PacketSubscription::failed(StreamError::StreamHubError(
                    "WHEP subscribe timed out".to_string(),
                ))
            })??;
        let (packet_receiver, video_codec, start) = subscription;
        Ok((packet_receiver, video_codec, start, subscriber))
    }

    pub async fn play_whep(
        &self,
        room_id: &str,
        media_id: &str,
        offer_sdp: &str,
        remote_addr: &str,
        stream_guard: StreamSubscriberGuard,
    ) -> Result<WebRtcAnswer, StreamError> {
        if !self.config.enabled {
            return Err(StreamError::InvalidState(
                "WebRTC livestreaming is disabled".to_string(),
            ));
        }
        if self.cancel_token.is_cancelled() {
            return Err(StreamError::InvalidState(
                "WebRTC session manager is shutting down".to_string(),
            ));
        }
        let capacity_permit = self.acquire_capacity()?;
        let session_id = Uuid::new();
        // The packets a session sends, the media they belong to, where the viewer
        // starts from, and where the packets come from.
        let (packet_receiver, media, start, source) = match self
            .subscribe_packets(session_id, room_id, media_id, remote_addr)
            .await
        {
            Ok((packet_receiver, video_codec, start, subscriber)) => (
                packet_receiver,
                WhepMedia {
                    video: Some(video_codec),
                    audio: true,
                },
                start,
                WhepSource::Packets(subscriber),
            ),
            Err(PacketSubscription::NoRtp) => {
                // The stream reaches the hub as frames: a bridge converts them for its viewers.
                let viewer = self
                    .bridges
                    .attach(room_id, media_id, remote_addr)
                    .await
                    .map_err(Self::map_bridge_error)?;
                let bridge = Arc::clone(&viewer.bridge);
                (
                    viewer.receiver,
                    WhepMedia {
                        video: viewer.media.video,
                        audio: viewer.media.audio,
                    },
                    ViewerStart::Frames {
                        bridge: Arc::clone(&bridge),
                        viewer: viewer.id,
                    },
                    WhepSource::Frames {
                        bridge,
                        viewer: viewer.id,
                    },
                )
            }
            Err(PacketSubscription::Failed(error)) => return Err(error),
        };
        let peer =
            match create_whep_session(offer_sdp, packet_receiver, media, start, &self.config.peer)
                .await
            {
                Ok(peer) => peer,
                Err(error) => {
                    self.release_whep_source(room_id, media_id, &source).await;
                    return Err(Self::map_peer_error(&error));
                }
            };
        let answer_sdp = peer.answer_sdp.clone();
        let session = Arc::new(ManagedSession::new(
            peer,
            SessionKind::Whep {
                room_id: room_id.to_string(),
                media_id: media_id.to_string(),
                source,
            },
            Some(stream_guard),
            capacity_permit,
        ));
        if let Err(error) = self.insert_session(session_id, Arc::clone(&session)).await {
            Self::cleanup_session(
                &self.event_sender,
                self.auth.as_ref(),
                &session,
                session_id,
                self.session_directory.as_ref(),
            )
            .await;
            return Err(error);
        }
        Ok(WebRtcAnswer {
            session_id: session_id.to_string(),
            answer_sdp,
        })
    }

    /// A stream WebRTC cannot carry refuses every viewer the same way, so the viewer
    /// learns to play it over another protocol. The other failures belong to the
    /// service, and a viewer may try again.
    fn map_bridge_error(error: BridgeError) -> StreamError {
        match error {
            BridgeError::UnsupportedVideo => StreamError::InvalidInput(
                "Stream video codec cannot be carried over WebRTC".to_string(),
            ),
            BridgeError::ReorderedVideo => StreamError::InvalidInput(
                "Stream video reorders its frames, which WebRTC players cannot follow".to_string(),
            ),
            BridgeError::UnsupportedAudio => StreamError::InvalidInput(
                "Stream audio codec cannot be carried over WebRTC".to_string(),
            ),
            BridgeError::Hub(error) => StreamError::StreamHubError(error.to_string()),
            BridgeError::Timeout => {
                StreamError::StreamHubError("WebRTC bridge subscription timed out".to_string())
            }
            BridgeError::StreamEnded => StreamError::InvalidState("Stream ended".to_string()),
            BridgeError::NoMedia => {
                StreamError::InvalidState("Stream carries no media WebRTC can carry".to_string())
            }
        }
    }

    /// Gives back what a WHEP session subscribed to when it sends no more packets.
    async fn release_whep_source(&self, room_id: &str, media_id: &str, source: &WhepSource) {
        match source {
            WhepSource::Packets(subscriber) => {
                self.unsubscribe_stream(room_id, media_id, subscriber.clone())
                    .await;
            }
            WhepSource::Frames { bridge, viewer } => bridge.detach(*viewer).await,
        }
    }

    async fn unsubscribe_stream(&self, room_id: &str, media_id: &str, subscriber: SubscriberInfo) {
        if let Err(error) = self
            .send_event(StreamHubEvent::UnSubscribe {
                identifier: StreamIdentifier::Rtmp {
                    app_name: room_id.to_string(),
                    stream_name: media_id.to_string(),
                },
                info: subscriber,
            })
            .await
        {
            debug!(room_id, media_id, %error, "failed to unsubscribe WHEP session");
        }
    }

    async fn insert_session(
        &self,
        session_id: Uuid,
        session: Arc<ManagedSession>,
    ) -> Result<(), StreamError> {
        if let Some(directory) = &self.session_directory {
            let owner = session
                .kind
                .owner(&directory.node_id, &directory.cluster_address);
            let registered = directory
                .registry
                .try_register_webrtc_session(
                    &session_id.to_string(),
                    &owner,
                    self.config.max_session_duration,
                )
                .await
                .map_err(|error| StreamError::RegistryError(error.to_string()))?;
            if !registered {
                return Err(StreamError::Internal(
                    "WebRTC session identifier collision".to_string(),
                ));
            }
        }
        if self
            .sessions
            .insert(session_id, Arc::clone(&session))
            .is_some()
        {
            return Err(StreamError::Internal(
                "WebRTC session identifier collision".to_string(),
            ));
        }
        let sessions = Arc::clone(&self.sessions);
        let event_sender = self.event_sender.clone();
        let auth = self.auth.clone();
        let manager_cancel = self.cancel_token.clone();
        let ttl = self.config.max_session_duration;
        let session_directory = self.session_directory.clone();
        tokio::spawn(async move {
            let peer_cancel = session.peer.cancellation_token();
            tokio::select! {
                () = peer_cancel.cancelled() => {}
                () = manager_cancel.cancelled() => {}
                () = tokio::time::sleep(ttl) => {}
            }
            sessions.remove(&session_id);
            Self::cleanup_session(
                &event_sender,
                auth.as_ref(),
                &session,
                session_id,
                session_directory.as_ref(),
            )
            .await;
        });
        Ok(())
    }

    async fn cleanup_session(
        event_sender: &StreamHubEventSender,
        auth: Option<&Arc<dyn AuthCallback>>,
        session: &ManagedSession,
        session_id: Uuid,
        session_directory: Option<&WebRtcSessionDirectory>,
    ) {
        if session.cleanup_started.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Err(error) = session.peer.close().await {
            debug!(%error, "WebRTC peer close returned an error");
        }
        match &session.kind {
            SessionKind::Whip {
                generation_id,
                room_id,
                media_id,
                auth_query,
            } => {
                let _ = send_event_with_backpressure_timeout_for(
                    event_sender,
                    StreamHubEvent::UnPublish {
                        identifier: StreamIdentifier::Rtmp {
                            app_name: room_id.clone(),
                            stream_name: media_id.clone(),
                        },
                        generation_id: *generation_id,
                    },
                    STREAMHUB_EVENT_TIMEOUT,
                )
                .await;
                if let Some(auth) = auth {
                    auth.on_unpublish(*generation_id, room_id, media_id, Some(auth_query))
                        .await;
                }
            }
            SessionKind::Whep {
                room_id,
                media_id,
                source,
            } => match source {
                WhepSource::Packets(subscriber) => {
                    let _ = send_event_with_backpressure_timeout_for(
                        event_sender,
                        StreamHubEvent::UnSubscribe {
                            identifier: StreamIdentifier::Rtmp {
                                app_name: room_id.clone(),
                                stream_name: media_id.clone(),
                            },
                            info: subscriber.clone(),
                        },
                        STREAMHUB_EVENT_TIMEOUT,
                    )
                    .await;
                }
                WhepSource::Frames { bridge, viewer } => bridge.detach(*viewer).await,
            },
        }
        session.stream_guard.lock().take();
        if let Some(directory) = session_directory
            && let Err(error) = directory
                .registry
                .unregister_webrtc_session(&session_id.to_string(), &directory.node_id)
                .await
        {
            warn!(%session_id, %error, "failed to unregister WebRTC session owner");
        }
    }

    fn parse_session_id(session_id: &str) -> Result<Uuid, StreamError> {
        Uuid::parse_str(session_id)
            .map_err(|_| StreamError::InvalidInput("Invalid WebRTC session identifier".to_string()))
    }

    fn session(&self, session_id: Uuid) -> Option<Arc<ManagedSession>> {
        self.sessions
            .get(&session_id)
            .map(|entry| Arc::clone(entry.value()))
    }

    async fn remove_session(
        &self,
        session_id: Uuid,
        expected: &Arc<ManagedSession>,
    ) -> Result<bool, StreamError> {
        let Some((_, session)) = self.sessions.remove(&session_id) else {
            return Ok(false);
        };
        if !Arc::ptr_eq(&session, expected) {
            self.sessions.insert(session_id, session);
            return Ok(false);
        }
        Self::cleanup_session(
            &self.event_sender,
            self.auth.as_ref(),
            &session,
            session_id,
            self.session_directory.as_ref(),
        )
        .await;
        Ok(true)
    }

    /// The WHIP session a client addresses, when its stream and publish key match.
    fn whip_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        token: &str,
    ) -> Result<Option<(Uuid, Arc<ManagedSession>)>, StreamError> {
        let session_id = Self::parse_session_id(session_id)?;
        let Some(session) = self.session(session_id) else {
            return Ok(None);
        };
        let SessionKind::Whip {
            room_id: session_room_id,
            media_id: session_media_id,
            auth_query,
            ..
        } = &session.kind
        else {
            return Ok(None);
        };
        if session_room_id != room_id || session_media_id != media_id {
            return Ok(None);
        }
        let supplied_auth_query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", token)
            .finish();
        if !bool::from(auth_query.as_bytes().ct_eq(supplied_auth_query.as_bytes())) {
            return Err(StreamError::Authentication(
                "WHIP session credentials do not match".to_string(),
            ));
        }
        Ok(Some((session_id, session)))
    }

    /// The WHEP session a client addresses, when its stream matches.
    fn whep_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
    ) -> Result<Option<(Uuid, Arc<ManagedSession>)>, StreamError> {
        let session_id = Self::parse_session_id(session_id)?;
        let Some(session) = self.session(session_id) else {
            return Ok(None);
        };
        let SessionKind::Whep {
            room_id: session_room_id,
            media_id: session_media_id,
            ..
        } = &session.kind
        else {
            return Ok(None);
        };
        if session_room_id != room_id || session_media_id != media_id {
            return Ok(None);
        }
        Ok(Some((session_id, session)))
    }

    pub async fn delete_whip_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        token: &str,
    ) -> Result<bool, StreamError> {
        let Some((session_id, session)) =
            self.whip_session(session_id, room_id, media_id, token)?
        else {
            return Ok(false);
        };
        self.remove_session(session_id, &session).await
    }

    pub async fn delete_whep_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
    ) -> Result<bool, StreamError> {
        let Some((session_id, session)) = self.whep_session(session_id, room_id, media_id)? else {
            return Ok(false);
        };
        self.remove_session(session_id, &session).await
    }

    pub async fn add_whip_ice_candidates(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        token: &str,
        fragment: &str,
    ) -> Result<IceCandidateOutcome, StreamError> {
        let Some((_, session)) = self.whip_session(session_id, room_id, media_id, token)? else {
            return Ok(IceCandidateOutcome::UnknownSession);
        };
        Self::add_ice_candidates(&session, fragment).await
    }

    pub async fn add_whep_ice_candidates(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        fragment: &str,
    ) -> Result<IceCandidateOutcome, StreamError> {
        let Some((_, session)) = self.whep_session(session_id, room_id, media_id)? else {
            return Ok(IceCandidateOutcome::UnknownSession);
        };
        Self::add_ice_candidates(&session, fragment).await
    }

    async fn add_ice_candidates(
        session: &ManagedSession,
        fragment: &str,
    ) -> Result<IceCandidateOutcome, StreamError> {
        // A session whose peer is closing is on its way out of the registry; answer as if it
        // were gone instead of failing on the closed peer connection.
        if session.peer.cancellation_token().is_cancelled() {
            return Ok(IceCandidateOutcome::UnknownSession);
        }
        let added = session
            .peer
            .add_ice_candidates(fragment)
            .await
            .map_err(|error| Self::map_peer_error(&error))?;
        Ok(if added {
            IceCandidateOutcome::Added
        } else {
            IceCandidateOutcome::RestartUnsupported
        })
    }

    pub async fn shutdown(&self) {
        self.cancel_token.cancel();
        let sessions: Vec<_> = self
            .sessions
            .iter()
            .map(|entry| (*entry.key(), Arc::clone(entry.value())))
            .collect();
        self.sessions.clear();
        for (session_id, session) in sessions {
            Self::cleanup_session(
                &self.event_sender,
                self.auth.as_ref(),
                &session,
                session_id,
                self.session_directory.as_ref(),
            )
            .await;
        }
    }
}

impl Drop for WebRtcSessionManager {
    fn drop(&mut self) {
        self.cancel_token.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use synctv_xiu::{
        flv::define::{AvcCodecId, avc_packet_type, frame_type},
        streamhub::define::{FrameData, MediaInfo},
    };

    struct VideoOnlyAuth;

    struct InvalidPublishKeyAuth;

    #[async_trait::async_trait]
    impl AuthCallback for VideoOnlyAuth {
        async fn on_publish(
            &self,
            _generation_id: Uuid,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<
            Option<synctv_xiu::rtmp::auth::AuthPublishRewrite>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Some(synctv_xiu::rtmp::auth::AuthPublishRewrite {
                app_name: "canonical-room".to_string(),
                stream_name: "canonical-media".to_string(),
                media_mode: RtmpStreamMode::VideoOnly,
            }))
        }

        async fn on_play(
            &self,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl AuthCallback for InvalidPublishKeyAuth {
        async fn on_publish(
            &self,
            _generation_id: Uuid,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<
            Option<synctv_xiu::rtmp::auth::AuthPublishRewrite>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Err(Box::new(PublishAuthError::new("invalid publish key")))
        }

        async fn on_play(
            &self,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    #[test]
    fn capacity_is_bounded() {
        let (event_sender, _) = tokio::sync::mpsc::channel(1);
        let manager = WebRtcSessionManager::new(
            event_sender,
            None,
            WebRtcSessionConfig {
                max_sessions: 1,
                ..WebRtcSessionConfig::default()
            },
        );
        let permit = manager.acquire_capacity().expect("first permit should fit");
        assert!(matches!(
            manager.acquire_capacity(),
            Err(StreamError::ResourceExhausted(_))
        ));
        drop(permit);
        assert!(manager.acquire_capacity().is_ok());
    }

    #[tokio::test]
    async fn publish_auth_preserves_rewrite_media_mode() {
        let (event_sender, _) = tokio::sync::mpsc::channel(1);
        let manager = WebRtcSessionManager::new(
            event_sender,
            Some(Arc::new(VideoOnlyAuth)),
            WebRtcSessionConfig::default(),
        );

        let (room_id, media_id, auth_query, media_mode) = manager
            .authenticate_publish(Uuid::new(), "public-room", "public-media", "secret")
            .await
            .expect("publish authentication should succeed");

        assert_eq!(room_id, "canonical-room");
        assert_eq!(media_id, "canonical-media");
        assert_eq!(auth_query, "token=secret");
        assert_eq!(media_mode, RtmpStreamMode::VideoOnly);
    }

    #[tokio::test]
    async fn publish_key_errors_remain_authentication_failures() {
        let (event_sender, _) = tokio::sync::mpsc::channel(1);
        let manager = WebRtcSessionManager::new(
            event_sender,
            Some(Arc::new(InvalidPublishKeyAuth)),
            WebRtcSessionConfig::default(),
        );

        let error = manager
            .authenticate_publish(Uuid::new(), "public-room", "public-media", "invalid")
            .await
            .expect_err("invalid publish key should fail authentication");
        assert!(matches!(error, StreamError::Authentication(_)));
    }

    /// A WHIP offer that was sent before any candidate had been gathered.
    const TRICKLE_WHIP_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:8zhY\r\n\
a=ice-pwd:Sdf0rdqGqZU9Nkz9H8DsTJE\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 D2:FA:0E:C3:22:59:5E:14:95:69:92:3D:13:B4:84:24:2C:C2:A2:C0:3E:FD:34:8E:5E:EA:6F:AF:52:CE:E6:0F\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";

    struct AcceptingAuth;

    #[async_trait::async_trait]
    impl AuthCallback for AcceptingAuth {
        async fn on_publish(
            &self,
            _generation_id: Uuid,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<
            Option<synctv_xiu::rtmp::auth::AuthPublishRewrite>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(None)
        }

        async fn on_play(
            &self,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    /// Answers the publishes the manager sends, in place of a stream hub.
    async fn accept_publishes(mut events: tokio::sync::mpsc::Receiver<StreamHubEvent>) {
        // The receivers stay alive, or the hub side of each channel would read as closed.
        let mut receivers = Vec::new();
        while let Some(event) = events.recv().await {
            if let StreamHubEvent::Publish { result_sender, .. } = event {
                let (frames, frame_receiver) = tokio::sync::mpsc::channel(16);
                let (packets, packet_receiver) = tokio::sync::mpsc::channel(16);
                receivers.push((frame_receiver, packet_receiver));
                let _ = result_sender.send(Ok((
                    Some(synctv_xiu::streamhub::define::FrameDataSender::bounded(
                        frames,
                    )),
                    Some(packets),
                    None,
                )));
            }
        }
    }

    #[tokio::test]
    async fn whip_session_takes_trickled_candidates_until_it_is_deleted() {
        let (event_sender, events) = tokio::sync::mpsc::channel(16);
        let manager = WebRtcSessionManager::new(
            event_sender,
            Some(Arc::new(AcceptingAuth)),
            WebRtcSessionConfig::default(),
        );
        let hub = tokio::spawn(accept_publishes(events));
        let answer = manager
            .publish_whip(
                "room",
                "media",
                "secret",
                TRICKLE_WHIP_OFFER,
                "192.0.2.1:1000",
            )
            .await
            .expect("the offer is answered");
        let session = answer.session_id.as_str();

        // The fragment of RFC 9725 section 4.3.2.
        let fragment = "a=candidate:1387637174 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag 8zhY network-id 1\r\n\
a=end-of-candidates\r\n";
        assert_eq!(
            manager
                .add_whip_ice_candidates(session, "room", "media", "secret", fragment)
                .await
                .expect("candidates are added"),
            IceCandidateOutcome::Added
        );
        assert_eq!(
            manager
                .add_whip_ice_candidates(
                    session,
                    "room",
                    "media",
                    "secret",
                    "a=ice-ufrag:9f2e\r\na=ice-pwd:other\r\n",
                )
                .await
                .expect("a restart request is answered"),
            IceCandidateOutcome::RestartUnsupported
        );
        assert!(matches!(
            manager
                .add_whip_ice_candidates(
                    session,
                    "room",
                    "media",
                    "secret",
                    "a=candidate:short\r\n"
                )
                .await,
            Err(StreamError::InvalidInput(_))
        ));
        assert!(matches!(
            manager
                .add_whip_ice_candidates(session, "room", "media", "another-key", fragment)
                .await,
            Err(StreamError::Authentication(_))
        ));

        let unknown = IceCandidateOutcome::UnknownSession;
        assert_eq!(
            manager
                .add_whip_ice_candidates(session, "room", "another-media", "secret", fragment)
                .await
                .expect("a session of another stream is not addressed"),
            unknown
        );
        assert_eq!(
            manager
                .add_whep_ice_candidates(session, "room", "media", fragment)
                .await
                .expect("a WHIP session is not a WHEP session"),
            unknown
        );

        assert!(
            manager
                .delete_whip_session(session, "room", "media", "secret")
                .await
                .expect("the session is deleted")
        );
        assert_eq!(
            manager
                .add_whip_ice_candidates(session, "room", "media", "secret", fragment)
                .await
                .expect("a deleted session is not addressed"),
            unknown
        );
        hub.abort();
    }

    /// A WHIP offer that ranks AV1 ahead of H.264, the way a publisher that chose AV1 does.
    const AV1_FIRST_WHIP_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 45 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:8zhY\r\n\
a=ice-pwd:Sdf0rdqGqZU9Nkz9H8DsTJE\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 D2:FA:0E:C3:22:59:5E:14:95:69:92:3D:13:B4:84:24:2C:C2:A2:C0:3E:FD:34:8E:5E:EA:6F:AF:52:CE:E6:0F\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:45 AV1/90000\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";

    /// A WHIP offer that ranks AV1 behind codecs the bridge takes none of and ahead of
    /// H.264, the way a browser states its codecs by default.
    const DEFAULT_ORDER_WHIP_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 45 102\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:8zhY\r\n\
a=ice-pwd:Sdf0rdqGqZU9Nkz9H8DsTJE\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 D2:FA:0E:C3:22:59:5E:14:95:69:92:3D:13:B4:84:24:2C:C2:A2:C0:3E:FD:34:8E:5E:EA:6F:AF:52:CE:E6:0F\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtpmap:45 AV1/90000\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";

    #[tokio::test]
    async fn a_whip_publisher_states_the_video_codec_it_is_answered_for() {
        for (offer, negotiated, stated) in [
            (AV1_FIRST_WHIP_OFFER, "AV1/90000", VideoCodecType::AV1),
            (DEFAULT_ORDER_WHIP_OFFER, "H264/90000", VideoCodecType::H264),
        ] {
            let (event_sender, mut events) = tokio::sync::mpsc::channel(16);
            let manager = WebRtcSessionManager::new(
                event_sender,
                Some(Arc::new(AcceptingAuth)),
                WebRtcSessionConfig::default(),
            );
            let (published, mut publications) = tokio::sync::mpsc::channel(4);
            let hub = tokio::spawn(async move {
                // The packet receivers stay alive, or the hub side of each channel would
                // read as closed.
                let mut packets = Vec::new();
                while let Some(event) = events.recv().await {
                    if let StreamHubEvent::Publish { result_sender, .. } = event {
                        let (frames, frame_receiver) = tokio::sync::mpsc::channel(16);
                        let (packet_sender, packet_receiver) = tokio::sync::mpsc::channel(16);
                        packets.push(packet_receiver);
                        let _ = published.send(frame_receiver).await;
                        let _ = result_sender.send(Ok((
                            Some(synctv_xiu::streamhub::define::FrameDataSender::bounded(
                                frames,
                            )),
                            Some(packet_sender),
                            None,
                        )));
                    }
                }
            });

            let answer = manager
                .publish_whip(ROOM, MEDIA, "secret", offer, "192.0.2.1:1000")
                .await
                .expect("the offer is answered");
            let mut frames = publications.recv().await.expect("the stream is published");
            let first = frames
                .recv()
                .await
                .expect("the hub side of the channel stays open");
            let FrameData::MediaInfo { media_info } = first else {
                panic!("the publisher states its media first: {first:?}");
            };
            assert_eq!(media_info.vcodec, stated, "{offer}");
            let video = media_section_of(&answer.answer_sdp, "video").unwrap_or_default();
            assert!(video.contains(negotiated), "{video}");
            let other = if negotiated.starts_with("AV1") {
                "H264"
            } else {
                "AV1"
            };
            assert!(
                !video.contains(other),
                "only the codec the publisher sends with is negotiated: {video}"
            );

            assert!(
                manager
                    .delete_whip_session(&answer.session_id, ROOM, MEDIA, "secret")
                    .await
                    .expect("the session is deleted")
            );
            hub.abort();
        }
    }

    const ROOM: &str = "room";
    const MEDIA: &str = "media";

    /// A WHEP offer of a viewer that receives H.264 video and Opus audio.
    const WHEP_VIEWER_OFFER: &str = "v=0\r\n\
o=- 2 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:8zhY\r\n\
a=ice-pwd:Sdf0rdqGqZU9Nkz9H8DsTJE\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 D2:FA:0E:C3:22:59:5E:14:95:69:92:3D:13:B4:84:24:2C:C2:A2:C0:3E:FD:34:8E:5E:EA:6F:AF:52:CE:E6:0F\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:8zhY\r\n\
a=ice-pwd:Sdf0rdqGqZU9Nkz9H8DsTJE\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 D2:FA:0E:C3:22:59:5E:14:95:69:92:3D:13:B4:84:24:2C:C2:A2:C0:3E:FD:34:8E:5E:EA:6F:AF:52:CE:E6:0F\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n\
";

    /// A WHEP offer of a viewer that receives H.265 video only.
    fn h265_viewer_offer() -> String {
        WHEP_VIEWER_OFFER
            .replace("H264/90000", "H265/90000")
            .replace(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
                "level-id=150;profile-id=1;tier-flag=0;tx-mode=SRST",
            )
    }

    /// A WHEP offer of a viewer that receives AV1 video. AV1 states no format parameters.
    fn av1_viewer_offer() -> String {
        WHEP_VIEWER_OFFER
            .replace("H264/90000", "AV1/90000")
            .replace(
                "a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n",
                "",
            )
    }

    /// The lines of the media section of a description that is of a kind, from its
    /// `m=` line to the next one.
    fn media_section_of<'a>(description: &'a str, kind: &str) -> Option<&'a str> {
        let start = description.find(&format!("m={kind} ")[..])?;
        let rest = &description[start..];
        let end = rest[1..].find("\nm=").map_or(rest.len(), |end| end + 1);
        Some(&rest[..end])
    }

    async fn play_whep(
        manager: &WebRtcSessionManager,
        offer_sdp: &str,
    ) -> Result<WebRtcAnswer, StreamError> {
        manager
            .play_whep(
                ROOM,
                MEDIA,
                offer_sdp,
                "192.0.2.1:1000",
                StreamSubscriberGuard::new(|| {}),
            )
            .await
    }

    /// A running stream hub, with a session manager in front of it.
    fn live_hub() -> (WebRtcSessionManager, tokio::task::JoinHandle<()>) {
        let (event_sender, event_receiver) = tokio::sync::mpsc::channel(256);
        let mut hub = synctv_xiu::streamhub::StreamsHub::new(event_sender.clone(), event_receiver);
        let task = tokio::spawn(async move { hub.event_loop().await });
        let manager = WebRtcSessionManager::new(event_sender, None, WebRtcSessionConfig::default());
        (manager, task)
    }

    /// Publishes a stream to the hub the way an RTMP publisher does, and returns the
    /// sender its frames go through.
    async fn publish_frames(
        manager: &WebRtcSessionManager,
    ) -> synctv_xiu::streamhub::define::FrameDataSender {
        let (result_sender, result_receiver) = oneshot::channel();
        manager
            .send_event(StreamHubEvent::Publish {
                identifier: StreamIdentifier::Rtmp {
                    app_name: ROOM.to_string(),
                    stream_name: MEDIA.to_string(),
                },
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
            })
            .await
            .expect("the hub takes the publish event");
        let (frames, _, _) = result_receiver
            .await
            .expect("the hub answers")
            .expect("the stream is published");
        frames.expect("a publisher of frames gets a frame sender")
    }

    /// A video frame as an FLV tag carries it: its tag header, then its payload.
    fn video_tag(codec: u8, keyframe: bool, packet_type: u8, payload: &[u8]) -> bytes::Bytes {
        let frame_type_id = if keyframe {
            frame_type::KEY_FRAME
        } else {
            frame_type::INTER_FRAME
        };
        let mut tag = vec![(frame_type_id << 4) | codec, packet_type, 0, 0, 0];
        tag.extend_from_slice(payload);
        bytes::Bytes::from(tag)
    }

    /// An AVCDecoderConfigurationRecord of a stream whose frames are NAL units behind
    /// a four byte length.
    fn h264_sequence_header() -> Vec<u8> {
        const SPS: [u8; 4] = [0x67, 0x42, 0x00, 0x1f];
        const PPS: [u8; 2] = [0x68, 0xce];
        let mut config = vec![1, 0x42, 0x00, 0x1f, 0xff, 0xe1];
        config.extend_from_slice(
            &u16::try_from(SPS.len())
                .expect("fits the length field")
                .to_be_bytes(),
        );
        config.extend_from_slice(&SPS);
        config.push(1);
        config.extend_from_slice(
            &u16::try_from(PPS.len())
                .expect("fits the length field")
                .to_be_bytes(),
        );
        config.extend_from_slice(&PPS);
        config
    }

    /// An H.264 stream whose frames state its video codec and end the probe of it.
    async fn publish_h264_stream(
        manager: &WebRtcSessionManager,
    ) -> synctv_xiu::streamhub::define::FrameDataSender {
        let publisher = publish_frames(manager).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: video_tag(
                    AvcCodecId::H264 as u8,
                    true,
                    avc_packet_type::AVC_SEQHDR,
                    &h264_sequence_header(),
                ),
            })
            .await
            .expect("the hub takes the sequence header");
        for (index, timestamp) in [0_u32, 40, 80, 120].into_iter().enumerate() {
            let keyframe = index == 0;
            let nalu = [
                if keyframe { 0x65 } else { 0x41 },
                u8::try_from(index).expect("four frames"),
            ];
            let mut frame = u32::try_from(nalu.len())
                .expect("fits the length field")
                .to_be_bytes()
                .to_vec();
            frame.extend_from_slice(&nalu);
            publisher
                .send(FrameData::Video {
                    timestamp,
                    data: video_tag(
                        AvcCodecId::H264 as u8,
                        keyframe,
                        avc_packet_type::AVC_NALU,
                        &frame,
                    ),
                })
                .await
                .expect("the hub takes the frame");
            // The hub caches the frame before a subscriber can be handed the cache.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        publisher
    }

    #[tokio::test]
    async fn whep_viewers_of_a_frame_stream_are_answered_for_its_video() {
        let (manager, hub) = live_hub();
        let publisher = publish_h264_stream(&manager).await;

        let first = play_whep(&manager, WHEP_VIEWER_OFFER)
            .await
            .expect("the viewer is answered");
        let video = media_section_of(&first.answer_sdp, "video").expect("the answer has video");
        assert!(
            video.contains("a=sendonly") && video.contains("H264/90000"),
            "{video}"
        );
        // The stream has no audio, so the viewer is promised none.
        let audio = media_section_of(&first.answer_sdp, "audio").expect("the answer has audio");
        assert!(audio.contains("a=inactive"), "{audio}");
        let second = play_whep(&manager, WHEP_VIEWER_OFFER)
            .await
            .expect("a second viewer is answered");
        // All the viewers of a stream share the conversion of its frames.
        assert_eq!(manager.bridges.len(), 1);

        let fragment = "a=candidate:1387637174 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag 8zhY network-id 1\r\n\
a=end-of-candidates\r\n";
        assert_eq!(
            manager
                .add_whep_ice_candidates(&first.session_id, ROOM, MEDIA, fragment)
                .await
                .expect("candidates are added"),
            IceCandidateOutcome::Added
        );

        assert!(
            manager
                .delete_whep_session(&first.session_id, ROOM, MEDIA)
                .await
                .expect("the session is deleted")
        );
        assert_eq!(manager.bridges.len(), 1, "a viewer is still watching");
        assert!(
            manager
                .delete_whep_session(&second.session_id, ROOM, MEDIA)
                .await
                .expect("the session is deleted")
        );
        assert!(manager.bridges.is_empty());
        drop(publisher);
        hub.abort();
    }

    #[tokio::test]
    async fn a_stream_webrtc_cannot_carry_is_refused_to_whep_viewers() {
        let (manager, hub) = live_hub();
        // Screen video.
        let publisher = publish_frames(&manager).await;
        publisher
            .send(FrameData::Video {
                timestamp: 0,
                data: video_tag(3, true, avc_packet_type::AVC_NALU, &[0, 0]),
            })
            .await
            .expect("the hub takes the frame");

        let error = play_whep(&manager, WHEP_VIEWER_OFFER)
            .await
            .expect_err("WebRTC does not carry the video codec");
        assert!(matches!(error, StreamError::InvalidInput(_)));
        assert!(manager.bridges.is_empty());
        drop(publisher);
        hub.abort();
    }

    #[tokio::test]
    async fn an_offer_without_the_video_of_the_stream_leaves_no_bridge_behind() {
        let (manager, hub) = live_hub();
        let publisher = publish_h264_stream(&manager).await;

        let error = play_whep(&manager, &h265_viewer_offer())
            .await
            .expect_err("the viewer cannot receive the video codec");
        assert!(matches!(error, StreamError::InvalidInput(_)));
        assert!(manager.bridges.is_empty());
        drop(publisher);
        hub.abort();
    }

    /// Answers the subscriptions the manager sends, in place of a stream hub whose
    /// stream provides its RTP packets, and reports when it is unsubscribed from.
    async fn serve_packets(
        mut events: tokio::sync::mpsc::Receiver<StreamHubEvent>,
        mut unsubscribed: Option<oneshot::Sender<()>>,
    ) {
        // The receivers stay alive, or the hub side of the channel would read as closed.
        let mut receivers = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                StreamHubEvent::Subscribe { result_sender, .. } => {
                    let (packets, packet_receiver) = tokio::sync::mpsc::channel(16);
                    receivers.push(packets);
                    let _ = result_sender.send(Ok((
                        synctv_xiu::streamhub::define::DataReceiver {
                            frame_receiver: None,
                            packet_receiver: Some(packet_receiver),
                            video_codec: None,
                            packet_start: None,
                        },
                        None,
                    )));
                }
                StreamHubEvent::UnSubscribe { .. } => {
                    if let Some(unsubscribed) = unsubscribed.take() {
                        let _ = unsubscribed.send(());
                    }
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn whep_viewers_of_a_whip_stream_get_its_packets() {
        let (event_sender, events) = tokio::sync::mpsc::channel(16);
        let manager = WebRtcSessionManager::new(event_sender, None, WebRtcSessionConfig::default());
        let (unsubscribed, was_unsubscribed) = oneshot::channel();
        let hub = tokio::spawn(serve_packets(events, Some(unsubscribed)));

        let answer = play_whep(&manager, WHEP_VIEWER_OFFER)
            .await
            .expect("the viewer is answered");
        for (kind, codec) in [("video", "H264/90000"), ("audio", "opus/48000/2")] {
            let section = media_section_of(&answer.answer_sdp, kind)
                .unwrap_or_else(|| panic!("the answer has {kind}"));
            assert!(
                section.contains("a=sendonly") && section.contains(codec),
                "{section}"
            );
        }
        assert!(manager.bridges.is_empty());

        assert!(
            manager
                .delete_whep_session(&answer.session_id, ROOM, MEDIA)
                .await
                .expect("the session is deleted")
        );
        tokio::time::timeout(Duration::from_secs(5), was_unsubscribed)
            .await
            .expect("the hub is told")
            .expect("the hub is told once");
        hub.abort();
    }

    #[tokio::test]
    async fn whep_viewers_of_an_av1_whip_stream_are_answered_for_av1() {
        let (manager, hub) = live_hub();
        let (result_sender, result_receiver) = oneshot::channel();
        manager
            .send_event(StreamHubEvent::Publish {
                identifier: StreamIdentifier::Rtmp {
                    app_name: ROOM.to_string(),
                    stream_name: MEDIA.to_string(),
                },
                info: PublisherInfo {
                    id: Uuid::new(),
                    pub_type: PublishType::WhipPush,
                    pub_data_type: PubDataType::Both,
                    notify_info: NotifyInfo {
                        request_url: "whip://room/media".to_string(),
                        remote_addr: "192.0.2.2:2000".to_string(),
                    },
                },
                stream_handler: Arc::new(RtmpStreamHandler::new()),
                result_sender,
            })
            .await
            .expect("the hub takes the publish event");
        let (frames, packets, _) = result_receiver
            .await
            .expect("the hub answers")
            .expect("the stream is published");
        let (frames, packets) = (
            frames.expect("a WebRTC publisher gets a frame sender"),
            packets.expect("a WebRTC publisher gets a packet sender"),
        );
        // What the WHIP session of a publisher that sends AV1 states for its stream.
        frames
            .send(FrameData::MediaInfo {
                media_info: MediaInfo {
                    audio_clock_rate: 48_000,
                    video_clock_rate: 90_000,
                    vcodec: VideoCodecType::AV1,
                },
            })
            .await
            .expect("the hub takes the media info");
        // The hub states the codec to its packet subscribers once it read the media info.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let answer = play_whep(&manager, &av1_viewer_offer())
            .await
            .expect("a viewer that receives AV1 is answered");
        let video = media_section_of(&answer.answer_sdp, "video").unwrap_or_default();
        assert!(
            video.contains("a=sendonly") && video.contains("AV1/90000"),
            "{video}"
        );
        assert!(
            manager.bridges.is_empty(),
            "the packets of the publisher go out as they came"
        );
        let error = play_whep(&manager, WHEP_VIEWER_OFFER)
            .await
            .expect_err("the viewer cannot receive the video codec");
        assert!(matches!(error, StreamError::InvalidInput(_)));

        drop(packets);
        drop(frames);
        hub.abort();
    }
}
