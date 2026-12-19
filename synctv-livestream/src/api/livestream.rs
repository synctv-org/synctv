// Live streaming API helpers used by synctv-api HTTP endpoints.

use crate::livestream::server::HlsStorageBackend;
use crate::livestream::webrtc_session_manager::{IceCandidateOutcome, WebRtcSessionManager};
use crate::{
    error::StreamError,
    grpc::{HlsProxyClient, StreamRelayServiceImpl, WebRtcSessionRouter},
    livestream::{
        SegmentManager, external_publish_manager::ExternalPublishManager,
        managed_stream::ManagedStream, pull_manager::PullStreamManager,
    },
    relay::{
        ActiveStreamGeneration, NodeVerdicts, StreamGeneration, StreamRegistryTrait,
        WebRtcSessionKind, release_stream_of_gone_node,
    },
};
use anyhow::{Context, Result};
use bytes::Bytes;
use std::collections::BTreeSet;
use std::sync::Arc;
use synctv_common::ssrf::SsrfGuard;
use synctv_xiu::hls::{HlsPart, remuxer::StreamRegistry as HlsStreamRegistry};
use synctv_xiu::httpflv::HttpFlvSession;
use synctv_xiu::streamhub::{
    define::{StreamHubEvent, StreamHubEventSender},
    send_event_with_backpressure_timeout_for,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

pub use super::tracker::{StreamSubscriberGuard, StreamTracker};

const KICK_PUBLISHER_EVENT_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const HLS_ACTIVE_GENERATION_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const HLS_GENERATION_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const HLS_GENERATION_READY_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(25);

pub(crate) async fn find_hls_generation_state(
    hls_registry: &HlsStreamRegistry,
    room_id: &str,
    media_id: &str,
    generation_id: &str,
    wait_for_ready: bool,
) -> Option<Arc<parking_lot::RwLock<synctv_xiu::hls::StreamProcessorState>>> {
    let stream_key = synctv_xiu::hls::generation_registry_key(room_id, media_id, generation_id);
    let deadline = tokio::time::Instant::now() + HLS_GENERATION_READY_TIMEOUT;

    loop {
        if let Some(state) = hls_registry
            .get(&stream_key)
            .map(|entry| Arc::clone(entry.value()))
        {
            let ready = {
                let playlist = &state.read().playlist;
                !playlist.segments.is_empty() || playlist.is_ended()
            };
            if ready {
                return Some(state);
            }
            if !wait_for_ready {
                return None;
            }
        }
        if !wait_for_ready || tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(HLS_GENERATION_READY_POLL_INTERVAL).await;
    }
}

#[derive(Clone)]
pub struct LiveStreamingInfrastructure {
    /// Registry for finding publishers (Redis)
    pub(crate) registry: Arc<dyn StreamRegistryTrait>,
    /// `StreamHub` event sender for subscribing to streams
    pub(crate) stream_hub_event_sender: StreamHubEventSender,
    /// Pull stream manager for gRPC relay (cross-node pull)
    pub(crate) pull_manager: Arc<PullStreamManager>,
    /// External publish manager for RTMP, RTSP, and HTTP-FLV pull-to-publish streams.
    pub(crate) external_publish_manager: Arc<ExternalPublishManager>,
    /// Segment manager for HLS storage
    pub(crate) segment_manager: Option<Arc<SegmentManager>>,
    /// HLS stream registry for M3U8 generation
    pub(crate) hls_stream_registry: Option<HlsStreamRegistry>,
    /// Tracks active RTMP publishers by `user_id` for kick-on-ban
    pub(crate) user_stream_tracker: Arc<StreamTracker>,
    /// Local node ID for comparing with publisher node
    pub(crate) local_node_id: String,
    /// HLS segment storage backend.
    pub(crate) hls_storage_backend: HlsStorageBackend,
    /// HLS proxy client for fetching playlists/segments from remote publisher nodes
    pub(crate) hls_proxy: Option<HlsProxyClient>,
    /// Owns WHIP/WHEP peer connections and their StreamHub resources.
    pub(crate) webrtc_session_manager: Arc<WebRtcSessionManager>,
    /// Authenticated client for forwarding session deletion to its owner node.
    pub(crate) webrtc_session_router: Option<WebRtcSessionRouter>,
    /// Live transcode orchestrator, present only when transcode is enabled.
    pub(crate) transcode: Option<Arc<crate::livestream::transcode::TranscodeManager>>,
    /// The verdicts of the cluster on its nodes, in a cluster. They let this
    /// node pull a source again when the node that pulled it for the cluster
    /// went away.
    pub(crate) node_verdicts: Option<Arc<dyn NodeVerdicts>>,
}

impl LiveStreamingInfrastructure {
    pub fn new(
        registry: Arc<dyn StreamRegistryTrait>,
        stream_hub_event_sender: StreamHubEventSender,
        user_stream_tracker: Arc<StreamTracker>,
        local_node_id: String,
        ssrf_guard: SsrfGuard,
    ) -> crate::error::StreamResult<Self> {
        let pull_manager = Arc::new(PullStreamManager::new(
            registry.clone(),
            stream_hub_event_sender.clone(),
        ));
        let external_publish_manager = Arc::new(ExternalPublishManager::new(
            registry.clone(),
            local_node_id.clone(),
            stream_hub_event_sender.clone(),
            ssrf_guard,
        )?);
        let webrtc_session_manager = Arc::new(WebRtcSessionManager::new(
            stream_hub_event_sender.clone(),
            None,
            crate::WebRtcSessionConfig::default(),
        ));

        Ok(Self::from_parts(
            registry,
            stream_hub_event_sender,
            pull_manager,
            external_publish_manager,
            user_stream_tracker,
            local_node_id,
        )
        .with_webrtc_session_manager(webrtc_session_manager))
    }

    /// Create infrastructure from preconfigured internal managers.
    pub(crate) fn from_parts(
        registry: Arc<dyn StreamRegistryTrait>,
        stream_hub_event_sender: StreamHubEventSender,
        pull_manager: Arc<PullStreamManager>,
        external_publish_manager: Arc<ExternalPublishManager>,
        user_stream_tracker: Arc<StreamTracker>,
        local_node_id: String,
    ) -> Self {
        let webrtc_session_manager = Arc::new(WebRtcSessionManager::new(
            stream_hub_event_sender.clone(),
            None,
            crate::WebRtcSessionConfig::default(),
        ));
        Self {
            registry,
            stream_hub_event_sender,
            pull_manager,
            external_publish_manager,
            segment_manager: None,
            hls_stream_registry: None,
            user_stream_tracker,
            local_node_id,
            hls_storage_backend: HlsStorageBackend::Memory,
            hls_proxy: None,
            webrtc_session_manager,
            webrtc_session_router: None,
            transcode: None,
            node_verdicts: None,
        }
    }

    #[must_use]
    pub(crate) fn with_segment_manager(mut self, segment_manager: Arc<SegmentManager>) -> Self {
        self.segment_manager = Some(segment_manager);
        self
    }

    #[must_use]
    pub(crate) fn with_hls_stream_registry(
        mut self,
        hls_stream_registry: HlsStreamRegistry,
    ) -> Self {
        self.hls_stream_registry = Some(hls_stream_registry);
        self
    }

    #[must_use]
    pub(crate) fn with_hls_storage_backend(mut self, backend: HlsStorageBackend) -> Self {
        self.hls_storage_backend = backend;
        self
    }

    #[must_use]
    pub(crate) fn with_hls_proxy(mut self, hls_proxy: HlsProxyClient) -> Self {
        self.hls_proxy = Some(hls_proxy);
        self
    }

    #[must_use]
    pub(crate) fn with_webrtc_session_manager(
        mut self,
        manager: Arc<WebRtcSessionManager>,
    ) -> Self {
        self.webrtc_session_manager = manager;
        self
    }

    #[must_use]
    pub(crate) fn with_webrtc_session_router(mut self, router: WebRtcSessionRouter) -> Self {
        self.webrtc_session_router = Some(router);
        self
    }

    #[must_use]
    pub(crate) fn with_transcode(
        mut self,
        manager: Option<Arc<crate::livestream::transcode::TranscodeManager>>,
    ) -> Self {
        self.transcode = manager;
        self
    }

    #[must_use]
    pub(crate) fn with_node_verdicts(mut self, verdicts: Arc<dyn NodeVerdicts>) -> Self {
        self.pull_manager.set_node_verdicts(Arc::clone(&verdicts));
        self.node_verdicts = Some(verdicts);
        self
    }

    /// Whether a source another node pulls from its origin for the cluster
    /// can be pulled here instead: the cluster reports that node gone, and the
    /// registration it left is released. A source this node pulls, or one a
    /// node the cluster reports alive pulls, is left alone. Without the
    /// verdicts of the cluster nothing is released.
    pub(crate) async fn source_can_be_pulled_here(
        &self,
        room_id: &str,
        media_id: &str,
    ) -> crate::error::StreamResult<bool> {
        match &self.node_verdicts {
            Some(verdicts) => {
                release_stream_of_gone_node(
                    self.registry.as_ref(),
                    verdicts.as_ref(),
                    &self.local_node_id,
                    room_id,
                    media_id,
                )
                .await
            }
            None => Ok(false),
        }
    }

    /// Starts, or joins, this node's pull of a source for a viewer. The
    /// returned guard ends the viewer's share of the pull when dropped.
    ///
    /// A relay of the stream still on this node ends first: it would be a
    /// second publisher of the stream in the hub, and its sessions are let go
    /// of to land on the stream as it is published here.
    async fn pull_source_here(
        &self,
        room_id: &str,
        media_id: &str,
        source: &synctv_core::models::ExternalLiveSourceConfig,
    ) -> Result<StreamSubscriberGuard> {
        self.pull_manager.stop_pull_stream(room_id, media_id).await;
        let stream = self
            .external_publish_manager
            .get_or_create(room_id, media_id, source)
            .await
            .context("Failed to create external publish stream")?;
        Ok(StreamSubscriberGuard::new(move || {
            stream.decrement_subscriber_count();
        }))
    }

    /// The live transcode manager when transcode is enabled.
    #[must_use]
    pub fn transcode_manager(&self) -> Option<Arc<crate::livestream::transcode::TranscodeManager>> {
        self.transcode.clone()
    }

    #[must_use]
    pub fn webrtc_session_manager(&self) -> Arc<WebRtcSessionManager> {
        Arc::clone(&self.webrtc_session_manager)
    }

    async fn remote_webrtc_session_owner(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        expected_kind: WebRtcSessionKind,
    ) -> crate::error::StreamResult<Option<crate::relay::WebRtcSessionOwner>> {
        let owner = self
            .registry
            .get_webrtc_session_owner(session_id)
            .await
            .map_err(|error| StreamError::RegistryError(error.to_string()))?;
        let Some(owner) = owner else {
            return Ok(None);
        };
        if owner.room_id != room_id || owner.media_id != media_id || owner.kind != expected_kind {
            return Ok(None);
        }
        if self.is_local_publisher_node(&owner.node_id) {
            return Ok(None);
        }
        Ok(Some(owner))
    }

    async fn delete_remote_webrtc_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        expected_kind: WebRtcSessionKind,
        publish_token: Option<&str>,
    ) -> crate::error::StreamResult<bool> {
        let Some(owner) = self
            .remote_webrtc_session_owner(session_id, room_id, media_id, expected_kind)
            .await?
        else {
            return Ok(false);
        };
        let router = self.webrtc_session_router.as_ref().ok_or_else(|| {
            StreamError::InvalidState(
                "WebRTC cluster session routing is not configured".to_string(),
            )
        })?;
        let deleted = router
            .delete_session(session_id, &owner, publish_token)
            .await?;
        if !deleted {
            let _ = self
                .registry
                .unregister_webrtc_session(session_id, &owner.node_id)
                .await;
        }
        Ok(deleted)
    }

    pub async fn delete_whip_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        token: &str,
    ) -> crate::error::StreamResult<bool> {
        if self
            .webrtc_session_manager
            .delete_whip_session(session_id, room_id, media_id, token)
            .await?
        {
            return Ok(true);
        }
        self.delete_remote_webrtc_session(
            session_id,
            room_id,
            media_id,
            WebRtcSessionKind::Whip,
            Some(token),
        )
        .await
    }

    pub async fn delete_whep_session(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
    ) -> crate::error::StreamResult<bool> {
        if self
            .webrtc_session_manager
            .delete_whep_session(session_id, room_id, media_id)
            .await?
        {
            return Ok(true);
        }
        self.delete_remote_webrtc_session(
            session_id,
            room_id,
            media_id,
            WebRtcSessionKind::Whep,
            None,
        )
        .await
    }

    /// Adds the ICE candidates a WHIP client trickles to its session.
    pub async fn add_whip_ice_candidates(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        token: &str,
        fragment: &str,
    ) -> crate::error::StreamResult<IceCandidateOutcome> {
        let outcome = self
            .webrtc_session_manager
            .add_whip_ice_candidates(session_id, room_id, media_id, token, fragment)
            .await?;
        if outcome != IceCandidateOutcome::UnknownSession {
            return Ok(outcome);
        }
        self.add_remote_webrtc_ice_candidates(
            session_id,
            room_id,
            media_id,
            WebRtcSessionKind::Whip,
            Some(token),
            fragment,
        )
        .await
    }

    /// Adds the ICE candidates a WHEP client trickles to its session.
    pub async fn add_whep_ice_candidates(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        fragment: &str,
    ) -> crate::error::StreamResult<IceCandidateOutcome> {
        let outcome = self
            .webrtc_session_manager
            .add_whep_ice_candidates(session_id, room_id, media_id, fragment)
            .await?;
        if outcome != IceCandidateOutcome::UnknownSession {
            return Ok(outcome);
        }
        self.add_remote_webrtc_ice_candidates(
            session_id,
            room_id,
            media_id,
            WebRtcSessionKind::Whep,
            None,
            fragment,
        )
        .await
    }

    async fn add_remote_webrtc_ice_candidates(
        &self,
        session_id: &str,
        room_id: &str,
        media_id: &str,
        expected_kind: WebRtcSessionKind,
        publish_token: Option<&str>,
        fragment: &str,
    ) -> crate::error::StreamResult<IceCandidateOutcome> {
        let Some(owner) = self
            .remote_webrtc_session_owner(session_id, room_id, media_id, expected_kind)
            .await?
        else {
            return Ok(IceCandidateOutcome::UnknownSession);
        };
        let router = self.webrtc_session_router.as_ref().ok_or_else(|| {
            StreamError::InvalidState(
                "WebRTC cluster session routing is not configured".to_string(),
            )
        })?;
        let outcome = router
            .add_ice_candidates(session_id, &owner, publish_token, fragment)
            .await?;
        if outcome == IceCandidateOutcome::UnknownSession {
            let _ = self
                .registry
                .unregister_webrtc_session(session_id, &owner.node_id)
                .await;
        }
        Ok(outcome)
    }

    /// Enqueue a local `UnPublish` event for an RTMP publisher.
    pub async fn kick_publisher(&self, room_id: &str, media_id: &str) -> Result<()> {
        use synctv_xiu::streamhub::stream::StreamIdentifier;

        // StreamHub uses canonical (room_id, media_id) identifiers after auth rewrite
        let identifier = StreamIdentifier::Rtmp {
            app_name: room_id.to_string(),
            stream_name: media_id.to_string(),
        };

        send_event_with_backpressure_timeout_for(
            &self.stream_hub_event_sender,
            StreamHubEvent::ForceUnPublish { identifier },
            KICK_PUBLISHER_EVENT_SEND_TIMEOUT,
        )
        .await
        .map_err(|_| anyhow::anyhow!("Failed to send unpublish event (StreamHub not running)"))?;

        Ok(())
    }

    fn is_local_publisher_node(&self, node_id: &str) -> bool {
        self.local_node_id.is_empty() || node_id == self.local_node_id
    }

    async fn registry_stream_owned_by_local_node(&self, room_id: &str, media_id: &str) -> bool {
        match self.registry.get_active_generation(room_id, media_id).await {
            Ok(Some(publisher)) => self.is_local_publisher_node(&publisher.node_id),
            Ok(None) => false,
            Err(error) => {
                warn!(
                    room_id = %room_id,
                    media_id = %media_id,
                    error = %error,
                    "Failed to load publisher owner from shared registry"
                );
                false
            }
        }
    }

    pub async fn stream_is_remote(&self, room_id: &str, media_id: &str) -> Result<bool> {
        self.registry
            .get_active_generation(room_id, media_id)
            .await
            .map(|publisher| {
                publisher.is_some_and(|publisher| !self.is_local_publisher_node(&publisher.node_id))
            })
            .map_err(|error| anyhow::anyhow!("Failed to load publisher owner: {error}"))
    }

    /// Common error handler for registry queries.
    fn handle_registry_error<T>(error: &anyhow::Error, context: &str) -> Vec<T> {
        warn!(
            error = %error,
            context = context,
            "Failed to load publishers from shared registry"
        );
        Vec::new()
    }

    async fn filter_local_registry_streams(
        &self,
        registry_streams: Vec<(String, String)>,
    ) -> Vec<(String, String)> {
        let mut local_streams = Vec::with_capacity(registry_streams.len());
        for (room_id, media_id) in registry_streams {
            if self
                .registry_stream_owned_by_local_node(&room_id, &media_id)
                .await
            {
                local_streams.push((room_id, media_id));
            }
        }
        local_streams
    }

    async fn local_registry_user_publishers(&self, user_id: &str) -> Vec<(String, String)> {
        match self.registry.get_user_publishers(user_id).await {
            Ok(registry_streams) => self.filter_local_registry_streams(registry_streams).await,
            Err(error) => Self::handle_registry_error(&error, &format!("user_id={user_id}")),
        }
    }

    async fn local_registry_user_room_publishers(
        &self,
        room_id: &str,
        user_id: &str,
    ) -> Vec<(String, String)> {
        match self
            .registry
            .get_user_publishers_for_room(room_id, user_id)
            .await
        {
            Ok(registry_streams) => self.filter_local_registry_streams(registry_streams).await,
            Err(error) => Self::handle_registry_error(
                &error,
                &format!("room_id={room_id}, user_id={user_id}"),
            ),
        }
    }

    async fn local_registry_room_publishers(&self, room_id: &str) -> Vec<String> {
        match self.registry.list_streams_for_room(room_id).await {
            Ok(registry_media_ids) => {
                let mut local_media_ids = Vec::new();
                for media_id in registry_media_ids {
                    if self
                        .registry_stream_owned_by_local_node(room_id, &media_id)
                        .await
                    {
                        local_media_ids.push(media_id);
                    }
                }
                local_media_ids
            }
            Err(error) => Self::handle_registry_error(&error, &format!("room_id={room_id}")),
        }
    }

    pub async fn kick_user_publishers(&self, user_id: &str) {
        let mut streams: BTreeSet<_> = self
            .user_stream_tracker
            .get_user_streams(user_id)
            .into_iter()
            .collect();
        streams.extend(self.local_registry_user_publishers(user_id).await);

        for (room_id, media_id) in streams {
            info!(
                user_id = %user_id,
                room_id = %room_id,
                media_id = %media_id,
                "Kicking RTMP publisher for banned user"
            );
            if let Err(e) = self.kick_stream(&room_id, &media_id).await {
                error!("Failed to kick publisher for user {}: {}", user_id, e);
            }
        }
    }

    pub async fn kick_user_room_publishers(&self, room_id: &str, user_id: &str) {
        let mut streams: BTreeSet<_> = self
            .user_stream_tracker
            .get_user_streams(user_id)
            .into_iter()
            .filter(|(stream_room_id, _)| stream_room_id == room_id)
            .collect();
        streams.extend(
            self.local_registry_user_room_publishers(room_id, user_id)
                .await,
        );

        for (_, media_id) in streams {
            info!(
                user_id = %user_id,
                room_id = %room_id,
                media_id = %media_id,
                "Kicking RTMP publisher for user removed from room"
            );
            if let Err(e) = self.kick_stream(room_id, &media_id).await {
                error!(
                    user_id = %user_id,
                    room_id = %room_id,
                    media_id = %media_id,
                    error = %e,
                    "Failed to kick room-scoped publisher"
                );
            }
        }
    }

    pub async fn kick_room_publishers(&self, room_id: &str) {
        let mut media_ids: BTreeSet<_> = self
            .user_stream_tracker
            .get_room_streams(room_id)
            .into_iter()
            .collect();
        media_ids.extend(self.local_registry_room_publishers(room_id).await);

        for media_id in media_ids {
            let user_id = self.user_stream_tracker.get_stream_user(room_id, &media_id);
            if let Some(user_id) = user_id.as_ref() {
                info!(
                    user_id = %user_id,
                    room_id = %room_id,
                    media_id = %media_id,
                    "Kicking RTMP publisher for banned room"
                );
            }
            if let Err(e) = self.kick_stream(room_id, &media_id).await {
                error!("Failed to kick publisher in room {}: {}", room_id, e);
            }
        }
    }

    /// Publisher ownership is removed later by the RTMP auth/PublisherManager
    /// unpublish path, which fences cleanup against the publisher lease_epoch. Do not
    /// unregister here: this method only enqueues the control event, and deleting
    /// ownership before StreamHub processes it can let a replacement publisher
    /// register and then be torn down by the delayed unpublish.
    pub async fn kick_stream(&self, room_id: &str, media_id: &str) -> Result<()> {
        if let Some(publisher) = self
            .registry
            .get_active_generation(room_id, media_id)
            .await?
            && !self.is_local_publisher_node(&publisher.node_id)
        {
            warn!(
                room_id = %room_id,
                media_id = %media_id,
                publisher_node_id = %publisher.node_id,
                local_node_id = %self.local_node_id,
                "Skipping non-local publisher kick on this replica"
            );
            return Ok(());
        }

        // Send UnPublish to StreamHub
        self.kick_publisher(room_id, media_id).await?;

        Ok(())
    }

    /// Returns a [`StreamSubscriberGuard`] that decrements the subscriber count
    /// when dropped. For FLV, hold it in the streaming task; for HLS, let it
    /// drop at the end of the request (the `last_active_time` touch keeps the
    /// stream alive across polling intervals).
    pub async fn ensure_pull_stream(
        &self,
        room_id: &str,
        media_id: &str,
        external_source: Option<&synctv_core::models::ExternalLiveSourceConfig>,
    ) -> Result<StreamSubscriberGuard> {
        self.ensure_pull_stream_internal(room_id, media_id, external_source)
            .await
    }

    pub async fn ensure_external_pull_stream(
        &self,
        room_id: &str,
        media_id: &str,
        source_config: &synctv_core::models::LiveProxyMediaSourceConfig,
    ) -> Result<StreamSubscriberGuard> {
        self.ensure_pull_stream_internal(room_id, media_id, Some(&source_config.source))
            .await
    }

    async fn ensure_pull_stream_internal(
        &self,
        room_id: &str,
        media_id: &str,
        external_source: Option<&synctv_core::models::ExternalLiveSourceConfig>,
    ) -> Result<StreamSubscriberGuard> {
        // Check Redis for an existing publisher
        let publisher = self
            .registry
            .get_active_generation(room_id, media_id)
            .await
            .map_err(|e| StreamError::RegistryError(format!("Failed to check publisher: {e}")))?;

        if let Some(publisher_info) = publisher {
            let is_local = self.is_local_publisher_node(&publisher_info.node_id);

            if is_local {
                match self
                    .registry
                    .validate_lease(
                        room_id,
                        media_id,
                        &publisher_info.generation_id,
                        publisher_info.lease_epoch,
                    )
                    .await
                {
                    Ok(true) => {
                        tracing::debug!(
                            "Epoch {} validated for local publisher {}/{}",
                            publisher_info.lease_epoch,
                            room_id,
                            media_id
                        );
                        if let Some(source) = external_source {
                            if let Some(stream) = self
                                .external_publish_manager
                                .subscribe_existing(room_id, media_id, source)
                                .await
                                .context("Failed to subscribe to local external stream")?
                            {
                                return Ok(StreamSubscriberGuard::new(move || {
                                    stream.decrement_subscriber_count();
                                }));
                            }

                            // Redis can outlive a local process or pool entry.
                            // Re-enter the manager's single-flight creation path
                            // so the source is restored or replaced atomically.
                            let stream = self
                                .external_publish_manager
                                .get_or_create(room_id, media_id, source)
                                .await
                                .context("Failed to restore local external stream")?;
                            return Ok(StreamSubscriberGuard::new(move || {
                                stream.decrement_subscriber_count();
                            }));
                        }
                        return Ok(StreamSubscriberGuard::new(|| {}));
                    }
                    Ok(false) => {
                        warn!(
                            "Epoch {} is stale for local publisher {}/{}, publisher may have changed",
                            publisher_info.lease_epoch, room_id, media_id
                        );
                        return Err(anyhow::anyhow!(
                            "Stale lease_epoch {} for local publisher {}/{}",
                            publisher_info.lease_epoch,
                            room_id,
                            media_id
                        ));
                    }
                    Err(e) => {
                        error!(
                            "Failed to validate lease_epoch for local publisher {}/{}: {}. \
                             Rejecting to prevent potential split-brain.",
                            room_id, media_id, e
                        );
                        return Err(anyhow::anyhow!(
                            "Epoch validation failed for local publisher {room_id}/{media_id}: {e}"
                        ));
                    }
                }
            }

            // The node that pulled this source for the cluster may have gone
            // away without unregistering it: once the cluster reports it gone,
            // the source is pulled here instead of relayed from it.
            if let Some(source) = external_source
                && self.source_can_be_pulled_here(room_id, media_id).await?
            {
                return self.pull_source_here(room_id, media_id, source).await;
            }

            let stream = self
                .pull_manager
                .get_or_create_pull_stream(room_id, media_id)
                .await
                .context("Failed to create pull stream")?;
            // The owner counts the relay pull of a rung as a viewer of it for
            // as long as the pull exists: it ends with the last session that
            // plays the rung here.
            let guard = if self.route_stream_key(media_id).rung.is_some() {
                let manager = Arc::clone(&self.pull_manager);
                let room_id = room_id.to_string();
                let media_id = media_id.to_string();
                StreamSubscriberGuard::new(move || {
                    manager.release_rung_session(&room_id, &media_id, &stream);
                })
            } else {
                StreamSubscriberGuard::new(move || {
                    stream.lifecycle().decrement_subscriber_count();
                })
            };
            return Ok(guard);
        }

        if let Some(source) = external_source {
            return self.pull_source_here(room_id, media_id, source).await;
        }

        Err(anyhow::anyhow!(
            "No publisher found for {room_id}/{media_id}"
        ))
    }

    pub fn local_room_streams(&self, room_id: &str) -> Vec<String> {
        self.user_stream_tracker.get_room_streams(room_id)
    }

    pub fn local_user_streams(&self, user_id: &str) -> Vec<(String, String)> {
        self.user_stream_tracker.get_user_streams(user_id)
    }

    /// Build the authenticated cross-node relay service for the current infrastructure.
    #[must_use]
    pub fn relay_service(
        &self,
        node_id: String,
        cluster_secret: String,
        cancel_token: CancellationToken,
    ) -> StreamRelayServiceImpl {
        let relay_service = StreamRelayServiceImpl::new(
            self.registry.clone(),
            node_id,
            self.stream_hub_event_sender.clone(),
            cancel_token,
        )
        .with_cluster_secret(cluster_secret)
        .with_external_publish_manager(Arc::clone(&self.external_publish_manager))
        .with_webrtc_session_manager(Arc::clone(&self.webrtc_session_manager))
        .with_transcode_manager(self.transcode.clone());

        let relay_service = if let Some(segment_manager) = &self.segment_manager {
            relay_service.with_segment_manager(segment_manager.clone())
        } else {
            relay_service
        };

        if let Some(hls_stream_registry) = &self.hls_stream_registry {
            relay_service.with_hls_stream_registry(hls_stream_registry.clone())
        } else {
            relay_service
        }
    }

    pub async fn find_publisher(
        &self,
        room_id: &str,
        media_id: &str,
    ) -> Result<Option<StreamGeneration>> {
        self.registry
            .get_active_generation(room_id, media_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get publisher: {e}"))
    }

    pub async fn is_stream_active(&self, room_id: &str, media_id: &str) -> Result<bool> {
        self.registry
            .is_stream_active(room_id, media_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to check active stream: {e}"))
    }

    pub async fn list_streams_for_room(&self, room_id: &str) -> Result<Vec<String>> {
        self.registry
            .list_streams_for_room(room_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list room streams: {e}"))
    }

    pub async fn list_active_generations(&self) -> Result<Vec<ActiveStreamGeneration>> {
        self.registry
            .list_active_generations()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list active streams: {e}"))
    }

    pub async fn cleanup_local_publishers(&self, timeout: std::time::Duration) -> bool {
        if self.local_node_id.is_empty() {
            self.user_stream_tracker.clear();
            return true;
        }

        if timeout.is_zero() {
            warn!(
                node_id = %self.local_node_id,
                "Skipping local publisher cleanup before livestream shutdown because no shutdown budget remains"
            );
            self.user_stream_tracker.clear();
            return false;
        }

        let cleanup_timeout = timeout.min(std::time::Duration::from_secs(2));
        let cleanup_result = tokio::time::timeout(
            cleanup_timeout,
            self.registry
                .deactivate_all_generations_for_node_preserving_hls(&self.local_node_id),
        )
        .await;

        match cleanup_result {
            Ok(Ok(())) => {
                info!(
                    node_id = %self.local_node_id,
                    "Cleaned up local publisher registrations before livestream shutdown"
                );
                self.user_stream_tracker.clear();
                true
            }
            Ok(Err(error)) => {
                warn!(
                    node_id = %self.local_node_id,
                    error = %error,
                    "Failed to cleanup local publisher registrations before livestream shutdown"
                );
                self.user_stream_tracker.clear();
                false
            }
            Err(_) => {
                warn!(
                    node_id = %self.local_node_id,
                    "Timed out cleaning local publisher registrations before livestream shutdown"
                );
                self.user_stream_tracker.clear();
                false
            }
        }
    }
}

pub struct FlvStreamingApi;

impl FlvStreamingApi {
    async fn create_session(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
    ) -> Result<mpsc::Receiver<Result<Bytes, std::io::Error>>> {
        infrastructure
            .find_publisher(room_id, media_id)
            .await?
            .is_some()
            .then_some(())
            .ok_or_else(|| StreamError::NoPublisher(format!("{room_id}/{media_id}")))?;

        let (tx, rx) = mpsc::channel(synctv_xiu::httpflv::FLV_RESPONSE_CHANNEL_CAPACITY);

        let mut flv_session = HttpFlvSession::new(
            room_id.to_string(),
            media_id.to_string(),
            infrastructure.stream_hub_event_sender.clone(),
            tx,
        );

        tokio::spawn(async move {
            if let Err(e) = flv_session.run().await {
                error!("FLV session error: {}", e);
            }
        });

        Ok(rx)
    }

    /// Returns `(receiver, guards)`. The caller **must** hold the
    /// [`LiveStreamGuards`] for the lifetime of the FLV streaming task so
    /// subscriber counts drop when the viewer disconnects.
    ///
    /// `media_id` may address a transcode rung (`{mediaId}-{rung}`): the
    /// source stream is ensured first, the rung demand is registered, and the
    /// session subscribes to the rung stream (relaying it when another node
    /// owns the rung).
    ///
    /// # Arguments
    /// * `external_source` - If provided and no Redis publisher exists, starts an
    ///   external RTMP, RTSP, or HTTP-FLV pull.
    pub async fn create_session_with_pull(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        external_source: Option<&synctv_core::models::LiveProxyMediaSourceConfig>,
    ) -> Result<(
        mpsc::Receiver<Result<Bytes, std::io::Error>>,
        LiveStreamGuards,
    )> {
        let route = infrastructure.route_stream_key(media_id);

        // The source stream must exist before any rung of it can: ensure (or
        // lazily start) it under its base id.
        let source = match external_source {
            Some(config) => Some(
                infrastructure
                    .ensure_external_pull_stream(room_id, &route.base_media_id, config)
                    .await?,
            ),
            None if route.rung.is_some() => None,
            None => Some(
                infrastructure
                    .ensure_pull_stream(room_id, media_id, None)
                    .await?,
            ),
        };

        // Register rung demand (source-owning node schedules it) and make
        // the rung stream servable locally, relaying from a remote owner.
        let mut rung = None;
        let mut rung_pull = None;
        if let (Some(rung_name), Some(manager)) = (&route.rung, &infrastructure.transcode) {
            rung = Some(
                manager
                    .ensure_rung_stream(room_id, &route.base_media_id, rung_name)
                    .await?,
            );
            rung_pull = Some(
                infrastructure
                    .ensure_pull_stream(room_id, &route.stream_media_id, None)
                    .await?,
            );
        }

        let rx = Self::create_session(infrastructure, room_id, &route.stream_media_id).await?;
        Ok((
            rx,
            LiveStreamGuards {
                source,
                rung,
                rung_pull,
            },
        ))
    }
}

/// Lifetimes a live session depends on: the source pull (if relayed or
/// external), the rung demand registration, and the rung relay pull. The
/// guards act through `Drop`; their fields are never read.
#[allow(dead_code)]
pub struct LiveStreamGuards {
    source: Option<StreamSubscriberGuard>,
    rung: Option<crate::livestream::transcode::RungViewerGuard>,
    rung_pull: Option<StreamSubscriberGuard>,
}

/// A media id that may address a transcode rung of a source stream.
pub(crate) struct RoutedStreamKey {
    pub base_media_id: String,
    pub rung: Option<String>,
    pub stream_media_id: String,
}

impl LiveStreamingInfrastructure {
    /// Split a requested media id into its source and rung parts. A rung
    /// suffix only counts when transcode is enabled and the suffix names a
    /// configured preset; anything else addresses a plain stream.
    pub(crate) fn route_stream_key(&self, media_id: &str) -> RoutedStreamKey {
        if let Some(manager) = &self.transcode
            && let Some((base, rung)) =
                crate::livestream::transcode::split_rung_stream_name(media_id)
            && manager.presets().iter().any(|preset| preset.name == rung)
        {
            return RoutedStreamKey {
                base_media_id: base.to_string(),
                rung: Some(rung.to_string()),
                stream_media_id: media_id.to_string(),
            };
        }
        RoutedStreamKey {
            base_media_id: media_id.to_string(),
            rung: None,
            stream_media_id: media_id.to_string(),
        }
    }

    /// Refresh viewer accounting for a rung-addressed stream key, used by
    /// per-request paths (HLS playlists and segments) whose cadence is far
    /// below the rung idle grace.
    pub(crate) fn attach_rung_viewer_for_stream_key(
        &self,
        room_id: &str,
        media_id: &str,
    ) -> Option<crate::livestream::transcode::RungViewerGuard> {
        self.transcode
            .as_ref()?
            .attach_rung_viewer_for_stream_key(room_id, media_id)
    }
}

/// In cluster mode, local-only backends proxy remote publisher reads through
/// the publisher node. The `shared_file` backend reads segment files from the
/// current node's shared mount.
pub struct HlsStreamingApi;

impl HlsStreamingApi {
    async fn wait_for_active_generation(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
    ) -> Result<Option<StreamGeneration>> {
        let deadline = tokio::time::Instant::now() + HLS_ACTIVE_GENERATION_READY_TIMEOUT;
        loop {
            let generation = infrastructure
                .registry
                .get_active_generation(room_id, media_id)
                .await
                .map_err(|error| {
                    StreamError::RegistryError(format!(
                        "Failed to resolve active HLS generation: {error}"
                    ))
                })?;
            if generation.is_some() || tokio::time::Instant::now() >= deadline {
                return Ok(generation);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// Resolve the active generation used by an HLS master playlist.
    ///
    /// For live_proxy media, the external source is lazily pulled even when the
    /// first viewer is an HLS client. Source and transcode rung demand stay
    /// registered until generation resolution finishes. Subsequent playlist
    /// and segment requests refresh viewer accounting for their own duration.
    pub async fn resolve_active_generation_with_pull(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        external_source: Option<&synctv_core::models::LiveProxyMediaSourceConfig>,
    ) -> Result<Option<StreamGeneration>> {
        let route = infrastructure.route_stream_key(media_id);
        let _source_guard = if let Some(source) = external_source {
            let active = infrastructure
                .registry
                .get_active_generation(room_id, &route.base_media_id)
                .await
                .map_err(|error| {
                    StreamError::RegistryError(format!(
                        "Failed to resolve active HLS publisher: {error}"
                    ))
                })?;
            match active {
                // The node that pulled this source for the cluster may have
                // gone away without unregistering it: once the cluster reports
                // it gone, the source is pulled here instead of relayed from it.
                Some(publisher)
                    if !infrastructure.is_local_publisher_node(&publisher.node_id)
                        && !infrastructure
                            .source_can_be_pulled_here(room_id, &route.base_media_id)
                            .await? =>
                {
                    None
                }
                _ => Some(
                    infrastructure
                        .ensure_external_pull_stream(room_id, &route.base_media_id, source)
                        .await?,
                ),
            }
        } else {
            None
        };
        let _rung_guard =
            if let (Some(rung), Some(manager)) = (&route.rung, &infrastructure.transcode) {
                Some(
                    manager
                        .ensure_rung_stream(room_id, &route.base_media_id, rung)
                        .await?,
                )
            } else {
                None
            };

        Self::wait_for_active_generation(infrastructure, room_id, &route.stream_media_id).await
    }

    /// The generation to serve the media playlist of a transcode rung from.
    ///
    /// A rung stops once nobody watches it and starts again on demand, so the
    /// generation a variant URL names is the one the ladder listed when the
    /// player fetched it. The rung's current generation is served under that
    /// URL. A rung that is not live is brought live when its stream is: a
    /// player asking for the playlist of a rung watches it.
    ///
    /// A registration the node that went away left is not served: the owner
    /// the registry names takes it back first, so a player that fetched its
    /// ladder before a replica went away gets the quality from its new owner.
    pub async fn rung_generation(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        rung: &str,
        listed_generation_id: &str,
    ) -> Result<String> {
        async fn current_generation(
            infrastructure: &LiveStreamingInfrastructure,
            room_id: &str,
            media_id: &str,
            rung: &str,
        ) -> std::result::Result<Option<String>, StreamError> {
            infrastructure
                .registry
                .get_active_generation(
                    room_id,
                    &crate::livestream::transcode::rung_stream_name(media_id, rung),
                )
                .await
                .map(|generation| generation.map(|generation| generation.generation_id))
                .map_err(|error| {
                    StreamError::RegistryError(format!(
                        "Failed to resolve rung '{rung}' of {room_id}/{media_id}: {error}"
                    ))
                })
        }

        // A registration the node that went away left is not served.
        if let Some(manager) = infrastructure.transcode.as_ref() {
            manager.take_back_leftover_rungs(room_id, media_id).await;
        }

        if let Some(current) = current_generation(infrastructure, room_id, media_id, rung).await? {
            return Ok(current);
        }
        if let Some(manager) = infrastructure.transcode.as_ref() {
            // The demand lasts until the playlist is generated.
            if let Ok(_demand) = manager.ensure_rung_stream(room_id, media_id, rung).await
                && let Some(current) =
                    current_generation(infrastructure, room_id, media_id, rung).await?
            {
                return Ok(current);
            }
        }
        Ok(listed_generation_id.to_string())
    }

    /// The generation the media playlist of the source quality of a stream
    /// comes from: the one the stream is registered under, or the one the
    /// player holds while the stream is registered no more, for as long as
    /// that one is kept.
    ///
    /// A stream is registered under a new generation whenever its publisher
    /// reconnects or another node takes it over, so the generation a player's
    /// URLs name is the one its master playlist listed when the player
    /// fetched it. The player follows the stream under those URLs: what it
    /// asks for is served from the generation named here, and what remains of
    /// an ended stream from the generation it holds.
    pub async fn source_generation_of(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        listed_generation_id: &str,
    ) -> Result<String> {
        Ok(infrastructure
            .registry
            .get_active_generation(room_id, media_id)
            .await
            .map_err(hls_route_error)?
            .map_or_else(
                || listed_generation_id.to_string(),
                |current| current.generation_id,
            ))
    }

    /// Whether a source is to be pulled on this node for a media playlist
    /// request, as a master playlist request pulls it: the stream is
    /// registered nowhere, or the node that holds it is gone, in which case
    /// the registration it left is released. The source is then pulled by
    /// [`Self::source_generation`].
    ///
    /// A stream this node holds, or one a node the cluster reports alive
    /// holds, is served where it is.
    pub async fn source_is_to_be_pulled_here(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
    ) -> Result<bool> {
        let holder = infrastructure
            .registry
            .get_active_generation(room_id, media_id)
            .await
            .map_err(hls_route_error)?;
        Ok(match holder {
            None => true,
            Some(holder) if !infrastructure.is_local_publisher_node(&holder.node_id) => {
                infrastructure
                    .source_can_be_pulled_here(room_id, media_id)
                    .await?
            }
            Some(_) => false,
        })
    }

    /// Pulls a source on this node, or joins this node's pull of it, and
    /// returns the generation its stream is served under, as
    /// [`Self::source_generation_of`] names it.
    ///
    /// The pull counts for the time the generation is resolved; the playlist
    /// and segment requests that follow keep the stream alive.
    pub async fn source_generation(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        listed_generation_id: &str,
        source: &synctv_core::models::LiveProxyMediaSourceConfig,
    ) -> Result<String> {
        let _pull = infrastructure
            .ensure_external_pull_stream(room_id, media_id, source)
            .await?;
        Self::wait_for_active_generation(infrastructure, room_id, media_id).await?;
        Self::source_generation_of(infrastructure, room_id, media_id, listed_generation_id).await
    }

    /// Returns `Ok(Some(playlist))` when a stream is found, `Ok(None)` when
    /// the stream is not yet available (caller should return HTTP 404 or retry),
    /// and `Err` on infrastructure failures.
    ///
    /// HLS requests do NOT trigger gRPC RTMP pull streams. Only FLV needs that.
    pub async fn generate_playlist<F>(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        generation_id: &str,
        url_generator: F,
    ) -> Result<Option<String>>
    where
        F: Fn(&str, HlsPart) -> String,
    {
        let _rung_guard = infrastructure.attach_rung_viewer_for_stream_key(room_id, media_id);
        let _activity_guard = infrastructure
            .external_publish_manager
            .subscribe_active_generation(room_id, media_id, generation_id)
            .await;
        let generation = infrastructure
            .registry
            .get_generation(room_id, media_id, generation_id)
            .await
            .map_err(hls_route_error)?;

        let Some(generation) = generation else {
            return Ok(None);
        };

        let is_local = infrastructure.is_local_publisher_node(&generation.node_id);
        let wait_for_ready = generation.ended_at.is_none();

        if !is_local && let Some(hls_proxy) = &infrastructure.hls_proxy {
            let cluster_address = generation
                .validate_cluster_address()
                .map_err(|e| anyhow::anyhow!("Cannot proxy HLS for {room_id}/{media_id}: {e}"))?;

            // The node that holds the stream hands the extension of the
            // parts to the suffix when the stream is not MPEG-TS.
            let sample_url = url_generator("__PLACEHOLDER__", HlsPart::TsSegment);
            let (segment_url_base, segment_url_suffix) =
                sample_url.rsplit_once("__PLACEHOLDER__").map_or_else(
                    || (String::new(), String::new()),
                    |(base, suffix)| (base.to_string(), suffix.to_string()),
                );

            let playlist = hls_proxy
                .get_playlist(
                    crate::grpc::HlsRelayRoute::new(
                        cluster_address,
                        room_id,
                        media_id,
                        generation_id,
                        generation.lease_epoch,
                    ),
                    &segment_url_base,
                    &segment_url_suffix,
                )
                .await?;

            return Ok(playlist);
        }

        Ok(Self::generate_playlist_local(
            infrastructure,
            room_id,
            media_id,
            generation_id,
            wait_for_ready,
            url_generator,
        )
        .await)
    }

    async fn generate_playlist_local<F>(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        generation_id: &str,
        wait_for_ready: bool,
        url_generator: F,
    ) -> Option<String>
    where
        F: Fn(&str, HlsPart) -> String,
    {
        if let Some(hls_registry) = &infrastructure.hls_stream_registry {
            let stream_state = find_hls_generation_state(
                hls_registry,
                room_id,
                media_id,
                generation_id,
                wait_for_ready,
            )
            .await?;
            let state = stream_state.read();
            Some(state.generate_m3u8(url_generator))
        } else {
            None
        }
    }

    pub async fn generate_playlist_simple(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        generation_id: &str,
        segment_url_base: &str,
    ) -> Result<Option<String>> {
        Self::generate_playlist(
            infrastructure,
            room_id,
            media_id,
            generation_id,
            |name, part| format!("{segment_url_base}{name}.{}", part.extension()),
        )
        .await
    }

    /// HLS segment requests do NOT trigger gRPC RTMP pull streams.
    pub async fn get_segment(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        generation_id: &str,
        segment_name: &str,
    ) -> Result<Bytes> {
        let _rung_guard = infrastructure.attach_rung_viewer_for_stream_key(room_id, media_id);
        let publisher_info =
            segment_generation(infrastructure, room_id, media_id, generation_id).await?;
        let _activity_guard = infrastructure
            .external_publish_manager
            .subscribe_active_generation(
                room_id,
                media_id,
                publisher_info
                    .as_ref()
                    .map_or(generation_id, |holder| holder.generation_id.as_str()),
            )
            .await;

        let Some(publisher_info) = publisher_info else {
            return Err(StreamError::StreamNotFound(format!(
                "HLS generation {generation_id} for {room_id}/{media_id}"
            ))
            .into());
        };

        let is_local = infrastructure.is_local_publisher_node(&publisher_info.node_id);

        if !is_local
            && !infrastructure
                .hls_storage_backend
                .supports_cross_node_read()
            && let Some(hls_proxy) = &infrastructure.hls_proxy
        {
            let cluster_address = publisher_info.validate_cluster_address().map_err(|e| {
                anyhow::anyhow!("Cannot proxy HLS segment for {room_id}/{media_id}: {e}")
            })?;

            let segment = hls_proxy
                .get_segment(
                    crate::grpc::HlsRelayRoute::new(
                        cluster_address,
                        room_id,
                        media_id,
                        &publisher_info.generation_id,
                        publisher_info.lease_epoch,
                    ),
                    segment_name,
                )
                .await?;

            return segment.ok_or_else(|| {
                StreamError::StreamNotFound(format!(
                    "segment {segment_name} for {room_id}/{media_id} on publisher node"
                ))
                .into()
            });
        }

        Self::get_segment_local(infrastructure, room_id, media_id, segment_name).await
    }

    async fn get_segment_local(
        infrastructure: &LiveStreamingInfrastructure,
        room_id: &str,
        media_id: &str,
        segment_name: &str,
    ) -> Result<Bytes> {
        if let Some(segment_manager) = &infrastructure.segment_manager {
            segment_manager
                .storage()
                .read(room_id, media_id, segment_name)
                .await
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        StreamError::StreamNotFound(format!(
                            "segment {segment_name} for {room_id}/{media_id}"
                        ))
                        .into()
                    } else {
                        anyhow::anyhow!("Failed to read segment: {e}")
                    }
                })
        } else {
            Err(StreamError::InvalidState("Segment manager not configured".to_string()).into())
        }
    }
}

/// The registry's answer to a route lookup, as an HLS error.
fn hls_route_error(error: impl std::fmt::Display) -> StreamError {
    StreamError::RegistryError(format!("Failed to resolve HLS route: {error}"))
}

/// The generation a segment of a stream is read through.
///
/// A segment is read through the generation it was asked for as long as the
/// registry knows that generation: the stream may have ended there, and its
/// last segments stay readable for a while. A generation the registry knows
/// no more was released, by a node taking the stream over; the segment is
/// read through the stream's current generation then, so that a player
/// finishes what it buffered while the stream moved.
async fn segment_generation(
    infrastructure: &LiveStreamingInfrastructure,
    room_id: &str,
    media_id: &str,
    listed_generation_id: &str,
) -> Result<Option<StreamGeneration>> {
    let listed = infrastructure
        .registry
        .get_generation(room_id, media_id, listed_generation_id)
        .await
        .map_err(hls_route_error)?;
    if listed.is_some() {
        return Ok(listed);
    }
    Ok(infrastructure
        .registry
        .get_active_generation(room_id, media_id)
        .await
        .map_err(hls_route_error)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{StreamGeneration, test_registry::TestStreamRegistry};
    use crate::util::TEST_GENERATION_ID;
    use synctv_xiu::storage::HlsStorage as _;
    use synctv_xiu::streamhub::define::StreamHubEvent;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn test_error(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
        anyhow::anyhow!(message.into()).into()
    }

    fn make_infrastructure_with_publisher(
        local_node_id: &str,
        publisher_node_id: &str,
        cluster_address: &str,
    ) -> std::result::Result<LiveStreamingInfrastructure, crate::error::StreamError> {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: publisher_node_id.to_string(),
                    cluster_address: cluster_address.to_string(),
                    app_name: "live".to_string(),
                    user_id: String::new(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ));
        let (event_sender, _event_receiver) = mpsc::channel(64);
        LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            local_node_id.to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )
    }

    async fn recv_force_unpublish_event(
        event_receiver: &mut mpsc::Receiver<StreamHubEvent>,
    ) -> TestResult {
        let event = event_receiver
            .recv()
            .await
            .ok_or_else(|| test_error("expected ForceUnPublish event"))?;
        match event {
            StreamHubEvent::ForceUnPublish { .. } => Ok(()),
            other => Err(test_error(format!(
                "expected ForceUnPublish event, got {other:?}"
            ))),
        }
    }

    #[tokio::test]
    async fn test_ensure_pull_stream_skips_grpc_relay_for_local_publisher() -> TestResult {
        let infrastructure = make_infrastructure_with_publisher("node-local", "node-local", "")?;

        let guard = infrastructure
            .ensure_pull_stream("room1", "media1", None)
            .await?;

        drop(guard);
        Ok(())
    }

    #[tokio::test]
    async fn rtmp_hls_master_waits_for_delayed_active_generation() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let (event_sender, _event_receiver) = mpsc::channel(8);
        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;
        let generation_id = synctv_xiu::streamhub::utils::Uuid::new().to_string();
        let delayed_generation_id = generation_id.clone();
        let register_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            registry
                .try_activate_generation(
                    "room-master",
                    "media-master",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &delayed_generation_id,
                )
                .await
        });

        let generation = HlsStreamingApi::resolve_active_generation_with_pull(
            &infrastructure,
            "room-master",
            "media-master",
            None,
        )
        .await?
        .ok_or_else(|| test_error("master should wait for publisher registration"))?;
        assert!(register_task.await??);

        assert_eq!(generation.generation_id, generation_id);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn rtmp_hls_master_times_out_when_stream_stays_offline() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let (event_sender, _event_receiver) = mpsc::channel(8);
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;
        let started_at = tokio::time::Instant::now();

        let generation = HlsStreamingApi::resolve_active_generation_with_pull(
            &infrastructure,
            "room-offline",
            "media-offline",
            None,
        )
        .await?;

        assert!(generation.is_none());
        assert!(started_at.elapsed() >= HLS_ACTIVE_GENERATION_READY_TIMEOUT);
        Ok(())
    }

    #[tokio::test]
    async fn active_local_playlist_waits_for_first_complete_segment() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let generation_id = synctv_xiu::streamhub::utils::Uuid::new();
        let generation_id_string = generation_id.to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room-ready",
                    "media-ready",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &generation_id_string,
                )
                .await?
        );
        let (event_sender, _event_receiver) = mpsc::channel(8);
        let hls_registry = Arc::new(dashmap::DashMap::new());
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?
        .with_hls_stream_registry(hls_registry.clone());

        let stream_state = Arc::new(parking_lot::RwLock::new(
            synctv_xiu::hls::StreamProcessorState {
                app_name: "room-ready".to_string(),
                stream_name: "media-ready".to_string(),
                playlist: synctv_xiu::hls::HlsPlaylist::new(),
                generation_id,
                marked_for_cleanup: false,
                cleanup_segment_names: Vec::new(),
            },
        ));
        hls_registry.insert(
            synctv_xiu::hls::generation_registry_key(
                "room-ready",
                "media-ready",
                &generation_id_string,
            ),
            stream_state.clone(),
        );

        let delayed_state = stream_state;
        let insert_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            delayed_state
                .write()
                .playlist
                .push_segment(synctv_xiu::hls::SegmentInfo {
                    sequence: 0,
                    duration_ms: 1_000,
                    started_at_ms: 0,
                    ts_name: "ready-segment".to_string(),
                    discontinuity: false,
                    init_segment: None,
                });
        });

        let playlist = HlsStreamingApi::generate_playlist_simple(
            &infrastructure,
            "room-ready",
            "media-ready",
            &generation_id_string,
            "/segments/",
        )
        .await?
        .ok_or_else(|| test_error("active generation should wait for remuxer state"))?;
        insert_task.await?;

        assert!(playlist.contains("/segments/ready-segment.ts"));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn active_local_playlist_times_out_before_returning_an_empty_manifest() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let generation_id = synctv_xiu::streamhub::utils::Uuid::new();
        let generation_id_string = generation_id.to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room-empty",
                    "media-empty",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &generation_id_string,
                )
                .await?
        );
        let (event_sender, _event_receiver) = mpsc::channel(8);
        let hls_registry = Arc::new(dashmap::DashMap::new());
        hls_registry.insert(
            synctv_xiu::hls::generation_registry_key(
                "room-empty",
                "media-empty",
                &generation_id_string,
            ),
            Arc::new(parking_lot::RwLock::new(
                synctv_xiu::hls::StreamProcessorState {
                    app_name: "room-empty".to_string(),
                    stream_name: "media-empty".to_string(),
                    playlist: synctv_xiu::hls::HlsPlaylist::new(),
                    generation_id,
                    marked_for_cleanup: false,
                    cleanup_segment_names: Vec::new(),
                },
            )),
        );
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?
        .with_hls_stream_registry(hls_registry);
        let started_at = tokio::time::Instant::now();

        let playlist = HlsStreamingApi::generate_playlist_simple(
            &infrastructure,
            "room-empty",
            "media-empty",
            &generation_id_string,
            "/segments/",
        )
        .await?;

        assert!(playlist.is_none());
        assert!(started_at.elapsed() >= HLS_GENERATION_READY_TIMEOUT);
        Ok(())
    }

    #[tokio::test]
    async fn ended_local_playlist_remains_available_after_publisher_unregister() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let generation_id = synctv_xiu::streamhub::utils::Uuid::new();
        let generation_id_string = generation_id.to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &generation_id_string,
                )
                .await?
        );
        let publisher = registry
            .get_active_generation("room1", "media1")
            .await?
            .ok_or_else(|| test_error("registered publisher should exist"))?;
        let (event_sender, _event_receiver) = mpsc::channel(64);
        let mut infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;
        let hls_registry = Arc::new(dashmap::DashMap::new());
        let mut playlist = synctv_xiu::hls::HlsPlaylist::new();
        playlist.mark_ended();
        hls_registry.insert(
            synctv_xiu::hls::generation_registry_key("room1", "media1", &generation_id_string),
            Arc::new(parking_lot::RwLock::new(
                synctv_xiu::hls::StreamProcessorState {
                    app_name: "room1".to_string(),
                    stream_name: "media1".to_string(),
                    playlist,
                    generation_id,
                    marked_for_cleanup: true,
                    cleanup_segment_names: Vec::new(),
                },
            )),
        );
        infrastructure = infrastructure.with_hls_stream_registry(hls_registry);
        infrastructure = infrastructure.with_segment_manager(Arc::new(SegmentManager::new(
            Arc::new(synctv_xiu::storage::MemoryStorage::new()),
            crate::livestream::CleanupConfig::default(),
        )));
        registry
            .deactivate_generation_preserving_hls_if_lease_matches(
                "room1",
                "media1",
                &generation_id.to_string(),
                publisher.lease_epoch,
            )
            .await?;

        let playlist = HlsStreamingApi::generate_playlist_simple(
            &infrastructure,
            "room1",
            "media1",
            &generation_id_string,
            "/segments/",
        )
        .await?
        .ok_or_else(|| test_error("ended local playlist should remain available"))?;

        assert!(playlist.contains("#EXT-X-ENDLIST"));
        Ok(())
    }

    #[tokio::test]
    async fn final_playlist_expires_before_ended_generation_segments() -> TestResult {
        let generation_id = synctv_xiu::streamhub::utils::Uuid::new();
        let generation_id_string = generation_id.to_string();
        let registry = Arc::new(TestStreamRegistry::new());
        assert!(
            registry
                .try_activate_generation(
                    "room-grace",
                    "media-grace",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &generation_id_string,
                )
                .await?
        );
        let lease_epoch = registry
            .get_active_generation("room-grace", "media-grace")
            .await?
            .ok_or_else(|| test_error("publisher should exist"))?
            .lease_epoch;

        let storage = Arc::new(synctv_xiu::storage::MemoryStorage::unlimited());
        storage
            .write(
                "room-grace",
                "media-grace",
                "segment001",
                Bytes::from_static(b"retained-segment"),
            )
            .await?;
        // The test checks an order of events: the final playlist goes first,
        // its segments later, and the segment only once the playlist is gone.
        // The margins are wide enough for a runner that is busy with the rest
        // of the suite.
        let cleanup_config = crate::livestream::CleanupConfig {
            interval: std::time::Duration::from_millis(10),
            retention: std::time::Duration::from_hours(1),
            final_playlist_grace: std::time::Duration::from_secs(1),
            ended_segment_grace: std::time::Duration::from_secs(5),
            max_segments_per_stream: 0,
        };
        let segment_manager = Arc::new(SegmentManager::new(storage.clone(), cleanup_config));
        segment_manager.schedule_generation_cleanup(
            "room-grace".to_string(),
            "media-grace".to_string(),
            vec!["segment001".to_string()],
        );
        let cleanup_shutdown = CancellationToken::new();
        let cleanup_task =
            Arc::clone(&segment_manager).start_cleanup_task(cleanup_shutdown.clone());

        let mut playlist = synctv_xiu::hls::HlsPlaylist::new();
        playlist.push_segment(synctv_xiu::hls::SegmentInfo {
            sequence: 0,
            duration_ms: 1_000,
            started_at_ms: 0,
            ts_name: "segment001".to_string(),
            discontinuity: false,
            init_segment: None,
        });
        playlist.mark_ended();
        let hls_registry = Arc::new(dashmap::DashMap::new());
        hls_registry.insert(
            synctv_xiu::hls::generation_registry_key(
                "room-grace",
                "media-grace",
                &generation_id_string,
            ),
            Arc::new(parking_lot::RwLock::new(
                synctv_xiu::hls::StreamProcessorState {
                    app_name: "room-grace".to_string(),
                    stream_name: "media-grace".to_string(),
                    playlist,
                    generation_id,
                    marked_for_cleanup: true,
                    cleanup_segment_names: vec!["segment001".to_string()],
                },
            )),
        );
        let (event_sender, _event_receiver) = mpsc::channel(8);
        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?
        .with_hls_stream_registry(hls_registry.clone())
        .with_segment_manager(segment_manager);
        registry
            .deactivate_generation_preserving_hls_if_lease_matches(
                "room-grace",
                "media-grace",
                &generation_id.to_string(),
                lease_epoch,
            )
            .await?;

        let final_playlist = HlsStreamingApi::generate_playlist_simple(
            &infrastructure,
            "room-grace",
            "media-grace",
            &generation_id_string,
            "/segments/",
        )
        .await?
        .ok_or_else(|| test_error("final playlist should be visible during its grace period"))?;
        assert!(final_playlist.contains("#EXT-X-ENDLIST"));

        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
        hls_registry.remove(&synctv_xiu::hls::generation_registry_key(
            "room-grace",
            "media-grace",
            &generation_id_string,
        ));
        assert!(
            HlsStreamingApi::generate_playlist_simple(
                &infrastructure,
                "room-grace",
                "media-grace",
                &generation_id_string,
                "/segments/",
            )
            .await?
            .is_none()
        );
        assert_eq!(
            HlsStreamingApi::get_segment(
                &infrastructure,
                "room-grace",
                "media-grace",
                &generation_id_string,
                "segment001",
            )
            .await?,
            Bytes::from_static(b"retained-segment")
        );

        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if HlsStreamingApi::get_segment(
                    &infrastructure,
                    "room-grace",
                    "media-grace",
                    &generation_id_string,
                    "segment001",
                )
                .await
                .is_err()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;

        cleanup_shutdown.cancel();
        cleanup_task.await?;
        Ok(())
    }

    #[tokio::test]
    async fn hls_only_live_proxy_playlist_poll_refreshes_local_activity() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let (event_sender, _event_receiver) = mpsc::channel(8);
        let mut infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;
        let source = synctv_core::models::ExternalLiveSourceConfig::HttpFlv {
            url: "http://127.0.0.1/live.flv".to_string(),
        };
        let (stream, generation_id) = infrastructure
            .external_publish_manager
            .install_running_test_stream("room-activity", "media-activity", source.clone());
        let generation_id_string = generation_id.to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room-activity",
                    "media-activity",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &generation_id_string,
                )
                .await?
        );

        let mut playlist = synctv_xiu::hls::HlsPlaylist::new();
        playlist.push_segment(synctv_xiu::hls::SegmentInfo {
            sequence: 0,
            duration_ms: 1_000,
            started_at_ms: 0,
            ts_name: "segment001".to_string(),
            discontinuity: false,
            init_segment: None,
        });
        let hls_registry = Arc::new(dashmap::DashMap::new());
        hls_registry.insert(
            synctv_xiu::hls::generation_registry_key(
                "room-activity",
                "media-activity",
                &generation_id_string,
            ),
            Arc::new(parking_lot::RwLock::new(
                synctv_xiu::hls::StreamProcessorState {
                    app_name: "room-activity".to_string(),
                    stream_name: "media-activity".to_string(),
                    playlist,
                    generation_id,
                    marked_for_cleanup: false,
                    cleanup_segment_names: Vec::new(),
                },
            )),
        );
        infrastructure = infrastructure.with_hls_stream_registry(hls_registry);

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while stream.lifecycle().last_active_elapsed_secs() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await?;
        let config = synctv_core::models::LiveProxyMediaSourceConfig { source };
        let active_generation = HlsStreamingApi::resolve_active_generation_with_pull(
            &infrastructure,
            "room-activity",
            "media-activity",
            Some(&config),
        )
        .await?
        .ok_or_else(|| test_error("active external stream should expose a generation"))?;
        let playlist = HlsStreamingApi::generate_playlist(
            &infrastructure,
            "room-activity",
            "media-activity",
            &active_generation.generation_id,
            |segment, part| {
                format!(
                    "/segments/{}/{}{}",
                    active_generation.generation_id,
                    segment,
                    part.extension()
                )
            },
        )
        .await?
        .ok_or_else(|| test_error("active external stream should expose a playlist"))?;

        assert!(playlist.contains(&generation_id_string));
        assert_eq!(stream.lifecycle().last_active_elapsed_secs(), 0);
        assert_eq!(stream.lifecycle().subscriber_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_live_proxy_prefers_registered_remote_publisher_before_external_pull() -> TestResult
    {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: "node-remote".to_string(),
                    cluster_address: String::new(),
                    app_name: "live".to_string(),
                    user_id: String::new(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ));
        let (event_sender, _event_receiver) = mpsc::channel(64);
        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        let source = synctv_core::models::ExternalLiveSourceConfig::HttpFlv {
            url: "http://127.0.0.1:8080/live.flv".to_string(),
        };
        let error = infrastructure
            .ensure_pull_stream("room1", "media1", Some(&source))
            .await
            .expect_err("remote publisher relay should fail fast because cluster_address is empty");

        assert!(
            error.to_string().contains("Failed to create pull stream")
                || error.to_string().contains("cluster_address"),
            "unexpected error: {error}"
        );
        assert_eq!(
            registry.register_call_count(),
            0,
            "live_proxy must relay an existing remote publisher before creating a local external puller"
        );
        Ok(())
    }

    /// What the cluster says about its nodes, as a test states it.
    struct StatedNodeVerdicts {
        verdicts: std::collections::HashMap<&'static str, Option<crate::relay::NodeVerdict>>,
        current: bool,
    }

    #[tonic::async_trait]
    impl crate::relay::NodeVerdicts for StatedNodeVerdicts {
        async fn verdict_on(&self, node_id: &str) -> Option<crate::relay::NodeVerdict> {
            self.verdicts.get(node_id).copied().flatten()
        }

        fn are_current(&self) -> bool {
            self.current
        }
    }

    /// The verdicts of the cluster on every node, as a test states them: what
    /// the last round of probes found, and what one asked for now finds.
    struct ProbedNodeVerdicts {
        last: Option<crate::relay::NodeVerdict>,
        now: Option<crate::relay::NodeVerdict>,
        probes: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[tonic::async_trait]
    impl crate::relay::NodeVerdicts for ProbedNodeVerdicts {
        async fn verdict_on(&self, _node_id: &str) -> Option<crate::relay::NodeVerdict> {
            self.last
        }

        async fn verdict_on_now(&self, _node_id: &str) -> Option<crate::relay::NodeVerdict> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.now
        }

        fn are_current(&self) -> bool {
            true
        }
    }

    const GONE_NODE: &str = "node-remote";

    /// A registry in which another node registered a source it pulled, the
    /// way a node that went away leaves it.
    fn source_left_by_gone_node() -> Arc<TestStreamRegistry> {
        Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: GONE_NODE.to_string(),
                    cluster_address: String::new(),
                    app_name: "live".to_string(),
                    user_id: String::new(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ))
    }

    /// An infrastructure of `node-local` with the stated verdicts of the
    /// cluster, and a source nothing serves.
    fn node_with_verdicts(
        registry: Arc<TestStreamRegistry>,
        verdicts: impl crate::relay::NodeVerdicts + 'static,
    ) -> std::result::Result<
        (
            LiveStreamingInfrastructure,
            synctv_core::models::ExternalLiveSourceConfig,
        ),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let (event_sender, _event_receiver) = mpsc::channel(64);
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?
        .with_node_verdicts(Arc::new(verdicts));
        let source = synctv_core::models::ExternalLiveSourceConfig::HttpFlv {
            url: "http://127.0.0.1:1/live.flv".to_string(),
        };
        Ok((infrastructure, source))
    }

    #[tokio::test]
    async fn a_pulled_source_of_a_node_the_cluster_reports_gone_is_pulled_here() -> TestResult {
        use crate::relay::NodeVerdict;
        use crate::relay::StreamRegistryTrait as _;

        let registry = source_left_by_gone_node();
        let (infrastructure, source) = node_with_verdicts(
            Arc::clone(&registry),
            StatedNodeVerdicts {
                verdicts: std::collections::HashMap::from([(
                    GONE_NODE,
                    Some(NodeVerdict::Unhealthy),
                )]),
                current: true,
            },
        )?;

        // Nothing serves the origin in a test: the pull is what matters.
        let error = infrastructure
            .ensure_pull_stream("room1", "media1", Some(&source))
            .await
            .expect_err("nothing serves the origin");
        assert!(
            error
                .to_string()
                .contains("Failed to create external publish stream"),
            "the source is pulled here instead of relayed from the node that went away: {error}"
        );
        assert_eq!(
            registry.unregister_if_lease_matches_call_count(),
            1,
            "the registration the gone node left is released"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_none(),
            "a pull that fails leaves no registration behind"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_pulled_source_of_a_node_that_went_away_since_the_last_probes_is_pulled_here()
    -> TestResult {
        use crate::relay::NodeVerdict;
        use crate::relay::StreamRegistryTrait as _;

        let registry = source_left_by_gone_node();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let verdicts = ProbedNodeVerdicts {
            last: Some(NodeVerdict::Healthy),
            now: Some(NodeVerdict::Unhealthy),
            probes: Arc::clone(&probes),
        };

        let (infrastructure, source) = node_with_verdicts(Arc::clone(&registry), verdicts)?;

        // Nothing serves the origin in a test: the pull is what matters.
        let error = infrastructure
            .ensure_pull_stream("room1", "media1", Some(&source))
            .await
            .expect_err("nothing serves the origin");

        assert!(
            error
                .to_string()
                .contains("Failed to create external publish stream"),
            "the source is pulled here as soon as a probe finds the node gone, not at the next round: {error}"
        );
        assert_eq!(
            probes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the node is probed for the request"
        );
        assert_eq!(
            registry.unregister_if_lease_matches_call_count(),
            1,
            "the registration the gone node left is released"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_none(),
            "a pull that fails leaves no registration behind"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_pulled_source_stays_with_a_node_that_answers_the_probe() -> TestResult {
        use crate::relay::NodeVerdict;

        let registry = source_left_by_gone_node();
        let (infrastructure, source) = node_with_verdicts(
            Arc::clone(&registry),
            ProbedNodeVerdicts {
                last: Some(NodeVerdict::Degraded),
                now: Some(NodeVerdict::Healthy),
                probes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
        )?;

        let error = infrastructure
            .ensure_pull_stream("room1", "media1", Some(&source))
            .await
            .expect_err("the relay from the registered node fails in a test");

        assert!(
            error.to_string().contains("Failed to create pull stream"),
            "the source is relayed from the node that pulls it: {error}"
        );
        assert_eq!(
            registry.unregister_if_lease_matches_call_count(),
            0,
            "a node that answers the probe keeps its registration"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_pulled_source_stays_with_a_node_the_cluster_reports_alive() -> TestResult {
        use crate::relay::NodeVerdict;

        for (verdict, current) in [
            (Some(NodeVerdict::Healthy), true),
            (Some(NodeVerdict::Degraded), true),
            (Some(NodeVerdict::Unhealthy), false),
        ] {
            let registry = source_left_by_gone_node();
            let (infrastructure, source) = node_with_verdicts(
                Arc::clone(&registry),
                StatedNodeVerdicts {
                    verdicts: std::collections::HashMap::from([(GONE_NODE, verdict)]),
                    current,
                },
            )?;

            let error = infrastructure
                .ensure_pull_stream("room1", "media1", Some(&source))
                .await
                .expect_err("the relay from the registered node fails in a test");

            assert!(
                error.to_string().contains("Failed to create pull stream"),
                "the source is relayed from the node that pulls it: {error}"
            );
            assert_eq!(
                registry.unregister_if_lease_matches_call_count(),
                0,
                "nothing is released on a verdict of {verdict:?} read {}",
                if current { "just now" } else { "earlier" }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_hls_master_playlist_pulls_here_a_source_of_a_gone_node() -> TestResult {
        use crate::relay::NodeVerdict;

        let registry = source_left_by_gone_node();
        let (infrastructure, source) = node_with_verdicts(
            Arc::clone(&registry),
            StatedNodeVerdicts {
                verdicts: std::collections::HashMap::from([(
                    GONE_NODE,
                    Some(NodeVerdict::Unhealthy),
                )]),
                current: true,
            },
        )?;
        let config = synctv_core::models::LiveProxyMediaSourceConfig { source };

        // Nothing serves the origin in a test: the pull is what matters.
        let error = HlsStreamingApi::resolve_active_generation_with_pull(
            &infrastructure,
            "room1",
            "media1",
            Some(&config),
        )
        .await
        .expect_err("nothing serves the origin");
        assert!(
            error
                .to_string()
                .contains("Failed to create external publish stream"),
            "the source is pulled here instead of relayed from the node that went away: {error}"
        );
        assert_eq!(
            registry.unregister_if_lease_matches_call_count(),
            1,
            "the registration the gone node left is released"
        );

        // A node the cluster reports alive keeps the source it pulls.
        let registry = source_left_by_gone_node();
        let (infrastructure, source) = node_with_verdicts(
            Arc::clone(&registry),
            StatedNodeVerdicts {
                verdicts: std::collections::HashMap::from([(
                    GONE_NODE,
                    Some(NodeVerdict::Healthy),
                )]),
                current: true,
            },
        )?;
        let generation = HlsStreamingApi::resolve_active_generation_with_pull(
            &infrastructure,
            "room1",
            "media1",
            Some(&synctv_core::models::LiveProxyMediaSourceConfig { source }),
        )
        .await?
        .expect("the generation of the node that pulls the source is the one served");
        assert_eq!(generation.node_id, GONE_NODE);
        assert_eq!(registry.unregister_if_lease_matches_call_count(), 0);
        Ok(())
    }

    /// A node with nothing published to it, whose HLS states a test fills in.
    fn node_with_hls_states(
        registry: Arc<TestStreamRegistry>,
    ) -> std::result::Result<
        (LiveStreamingInfrastructure, HlsStreamRegistry),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let (event_sender, _event_receiver) = mpsc::channel(64);
        let states = Arc::new(dashmap::DashMap::new());
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?
        .with_hls_stream_registry(states.clone());
        Ok((infrastructure, states))
    }

    /// The HLS state of a stream generation that wrote one segment.
    fn hls_state_with_segment(
        room_id: &str,
        media_id: &str,
        generation_id: synctv_xiu::streamhub::utils::Uuid,
        segment: &str,
    ) -> Arc<parking_lot::RwLock<synctv_xiu::hls::StreamProcessorState>> {
        let mut playlist = synctv_xiu::hls::HlsPlaylist::new();
        playlist.push_segment(synctv_xiu::hls::SegmentInfo {
            sequence: 0,
            duration_ms: 1_000,
            started_at_ms: 0,
            ts_name: segment.to_string(),
            discontinuity: false,
            init_segment: None,
        });
        Arc::new(parking_lot::RwLock::new(
            synctv_xiu::hls::StreamProcessorState {
                app_name: room_id.to_string(),
                stream_name: media_id.to_string(),
                playlist,
                generation_id,
                marked_for_cleanup: false,
                cleanup_segment_names: Vec::new(),
            },
        ))
    }

    /// A stream that is registered again, by its publisher reconnecting or by
    /// another node taking it over, is served under the generation a player's
    /// URLs name: the one its master playlist listed.
    #[tokio::test]
    async fn a_media_playlist_follows_the_stream_to_its_new_generation() -> TestResult {
        use crate::relay::StreamRegistryTrait as _;

        let registry = Arc::new(TestStreamRegistry::new());
        let listed = synctv_xiu::streamhub::utils::Uuid::new().to_string();
        let current = synctv_xiu::streamhub::utils::Uuid::new();
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &listed,
                )
                .await?
        );
        assert!(
            registry
                .deactivate_generation_if_lease_matches("room1", "media1", &listed, 1)
                .await?
        );
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &current.to_string(),
                )
                .await?
        );
        assert!(
            registry
                .get_generation("room1", "media1", &listed)
                .await?
                .is_none(),
            "the registration the player's URLs name is gone"
        );

        let (infrastructure, states) = node_with_hls_states(registry)?;
        states.insert(
            synctv_xiu::hls::generation_registry_key("room1", "media1", &current.to_string()),
            hls_state_with_segment("room1", "media1", current, "segment-of-the-new-generation"),
        );

        let served =
            HlsStreamingApi::source_generation_of(&infrastructure, "room1", "media1", &listed)
                .await?;
        assert_eq!(
            served,
            current.to_string(),
            "the player is served from the stream's new generation"
        );
        let playlist = HlsStreamingApi::generate_playlist_simple(
            &infrastructure,
            "room1",
            "media1",
            &served,
            "/segments/",
        )
        .await?
        .ok_or_else(|| test_error("the stream is live, so its playlist is served"))?;
        assert!(
            playlist.contains("/segments/segment-of-the-new-generation.ts"),
            "the playlist is the one of the stream's new generation: {playlist}"
        );
        Ok(())
    }

    /// A stream that is registered again, elsewhere, is served under the
    /// generation a player's URLs name: what is asked for under a generation
    /// the registry released goes to the node the stream is registered with
    /// now.
    #[tokio::test]
    async fn what_a_player_holds_is_served_by_the_node_that_took_the_stream_over() -> TestResult {
        use crate::relay::StreamRegistryTrait as _;

        let registry = source_left_by_gone_node();
        assert!(
            registry
                .deactivate_generation_if_lease_matches("room1", "media1", TEST_GENERATION_ID, 1)
                .await?
        );
        let taken_over = synctv_xiu::streamhub::utils::Uuid::new().to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-that-took-it-over",
                    "",
                    "192.0.2.10:50052",
                    &taken_over,
                )
                .await?
        );
        let (infrastructure, _source) = node_with_verdicts(
            registry,
            StatedNodeVerdicts {
                verdicts: std::collections::HashMap::new(),
                current: true,
            },
        )?;

        let never_registered = synctv_xiu::streamhub::utils::Uuid::new().to_string();
        for listed in [TEST_GENERATION_ID, never_registered.as_str()] {
            assert_eq!(
                HlsStreamingApi::source_generation_of(&infrastructure, "room1", "media1", listed)
                    .await?,
                taken_over,
                "the playlist comes from the generation the stream is registered under"
            );
            let segment_route = segment_generation(&infrastructure, "room1", "media1", listed)
                .await?
                .ok_or_else(|| test_error("the stream is live"))?;
            assert_eq!(segment_route.node_id, "node-that-took-it-over");
            assert_eq!(segment_route.generation_id, taken_over);
        }
        Ok(())
    }

    /// The last segments of a stream that ended stay readable through the
    /// node it ended on, while its playlist is already the one of the stream
    /// that is registered again.
    #[tokio::test]
    async fn the_last_segments_of_an_ended_stream_stay_with_the_node_it_ended_on() -> TestResult {
        use crate::relay::StreamRegistryTrait as _;

        let registry = Arc::new(TestStreamRegistry::new());
        let ended = synctv_xiu::streamhub::utils::Uuid::new().to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-remote",
                    "",
                    "192.0.2.10:50052",
                    &ended,
                )
                .await?
        );
        registry
            .deactivate_generation_preserving_hls_if_lease_matches("room1", "media1", &ended, 1)
            .await?;
        let again = synctv_xiu::streamhub::utils::Uuid::new().to_string();
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    &again
                )
                .await?
        );
        let (infrastructure, _source) = node_with_verdicts(
            registry,
            StatedNodeVerdicts {
                verdicts: std::collections::HashMap::new(),
                current: true,
            },
        )?;

        let segment_route = segment_generation(&infrastructure, "room1", "media1", &ended)
            .await?
            .ok_or_else(|| test_error("the registry keeps the generation that ended"))?;
        assert_eq!(segment_route.node_id, "node-remote");
        assert_eq!(
            HlsStreamingApi::source_generation_of(&infrastructure, "room1", "media1", &ended)
                .await?,
            again,
            "the playlist is the one of the stream that is registered again"
        );
        // What remains of a stream nobody registered again is served from
        // the generation the player holds.
        assert_eq!(
            HlsStreamingApi::source_generation_of(
                &infrastructure,
                "room1",
                "media2",
                "ended-alone"
            )
            .await?,
            "ended-alone"
        );
        Ok(())
    }

    /// A media playlist request finds the node that holds its stream gone and
    /// releases the registration the node left, as a master playlist request
    /// does, and has a source nobody holds pulled, so that the source is
    /// pulled on the node asked.
    #[tokio::test]
    async fn a_playlist_request_finds_the_node_of_its_stream_gone() -> TestResult {
        use crate::relay::NodeVerdict;
        use std::collections::HashMap;

        async fn to_be_pulled_here(
            infrastructure: &LiveStreamingInfrastructure,
        ) -> std::result::Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(
                HlsStreamingApi::source_is_to_be_pulled_here(infrastructure, "room1", "media1")
                    .await?,
            )
        }
        let gone = || StatedNodeVerdicts {
            verdicts: HashMap::from([(GONE_NODE, Some(NodeVerdict::Unhealthy))]),
            current: true,
        };
        let registry = source_left_by_gone_node();
        let (infrastructure, _source) = node_with_verdicts(Arc::clone(&registry), gone())?;
        assert!(
            to_be_pulled_here(&infrastructure).await?,
            "the node that holds the stream is gone"
        );
        assert_eq!(
            registry.unregister_if_lease_matches_call_count(),
            1,
            "the registration the gone node left is released"
        );

        // A node the cluster reports alive keeps the stream it holds.
        let registry = source_left_by_gone_node();
        let (infrastructure, _source) = node_with_verdicts(
            Arc::clone(&registry),
            StatedNodeVerdicts {
                verdicts: HashMap::from([(GONE_NODE, Some(NodeVerdict::Healthy))]),
                current: true,
            },
        )?;
        assert!(!to_be_pulled_here(&infrastructure).await?);
        assert_eq!(registry.unregister_if_lease_matches_call_count(), 0);

        // A source nobody holds is pulled here; a stream this node holds is
        // left alone.
        let registry = Arc::new(TestStreamRegistry::new());
        let (infrastructure, _source) = node_with_verdicts(Arc::clone(&registry), gone())?;
        assert!(
            to_be_pulled_here(&infrastructure).await?,
            "a source nobody holds is pulled here"
        );
        assert!(
            registry
                .try_activate_generation(
                    "room1",
                    "media1",
                    "node-local",
                    "",
                    "127.0.0.1:50051",
                    TEST_GENERATION_ID,
                )
                .await?
        );
        assert!(!to_be_pulled_here(&infrastructure).await?);
        assert_eq!(registry.unregister_if_lease_matches_call_count(), 0);

        // Without the verdicts of the cluster no node is reported gone.
        let infrastructure =
            make_infrastructure_with_publisher("node-local", "node-remote", "192.0.2.10:50052")?;
        assert!(!to_be_pulled_here(&infrastructure).await?);
        let (infrastructure, _states) = node_with_hls_states(Arc::new(TestStreamRegistry::new()))?;
        assert!(
            to_be_pulled_here(&infrastructure).await?,
            "a source nobody holds is pulled here without the verdicts of the cluster"
        );
        Ok(())
    }

    /// A media playlist request pulls a source of a gone node here, as a
    /// master playlist request does.
    #[tokio::test]
    async fn a_playlist_request_pulls_here_a_source_of_a_gone_node() -> TestResult {
        use crate::relay::NodeVerdict;
        use std::collections::HashMap;

        let registry = source_left_by_gone_node();
        let (infrastructure, source) = node_with_verdicts(
            Arc::clone(&registry),
            StatedNodeVerdicts {
                verdicts: HashMap::from([(GONE_NODE, Some(NodeVerdict::Unhealthy))]),
                current: true,
            },
        )?;
        let config = synctv_core::models::LiveProxyMediaSourceConfig { source };

        // Nothing serves the origin in a test: the pull is what matters.
        let error = HlsStreamingApi::source_generation(
            &infrastructure,
            "room1",
            "media1",
            TEST_GENERATION_ID,
            &config,
        )
        .await
        .expect_err("nothing serves the origin");
        assert!(
            error
                .to_string()
                .contains("Failed to create external publish stream"),
            "the source is pulled here instead of served from the node that went away: {error}"
        );
        assert_eq!(
            registry.unregister_if_lease_matches_call_count(),
            1,
            "the registration the gone node left is released"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_empty_local_node_id_treats_registry_publisher_as_local() -> TestResult {
        let infrastructure = make_infrastructure_with_publisher("", "node-local", "")?;

        let guard = infrastructure
            .ensure_pull_stream("room1", "media1", None)
            .await?;

        drop(guard);
        Ok(())
    }

    #[tokio::test]
    async fn test_ensure_pull_stream_validates_epoch_for_local_publisher() -> TestResult {
        use std::collections::HashMap;

        let registry = Arc::new(TestStreamRegistry::with_publishers(HashMap::from([(
            ("room1".to_string(), "media1".to_string()),
            StreamGeneration {
                node_id: "node-local".to_string(),
                cluster_address: String::new(),
                app_name: "live".to_string(),
                user_id: String::new(),
                started_at: synctv_core::SystemClock.now(),
                ready_at: None,
                ended_at: None,
                lease_epoch: 1,
                generation_id: TEST_GENERATION_ID.to_string(),
                supports_rtp: false,
            },
        )])));

        let (event_sender, _event_receiver) = mpsc::channel(1);
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            Arc::new(StreamTracker::new()),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        let result = infrastructure
            .ensure_pull_stream("room1", "media1", None)
            .await;
        assert!(
            result.is_ok(),
            "Local publisher with valid lease_epoch should succeed, got error: {:?}",
            result.err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_create_session_with_pull_keeps_local_publishers_local() -> TestResult {
        let infrastructure = make_infrastructure_with_publisher("node-local", "node-local", "")?;

        let result =
            FlvStreamingApi::create_session_with_pull(&infrastructure, "room1", "media1", None)
                .await;

        assert!(
            result.is_ok(),
            "local publisher should create FLV session without requiring gRPC pull"
        );
        Ok(())
    }

    #[tokio::test]
    async fn shared_backends_are_read_directly_on_non_publisher_nodes() -> TestResult {
        for backend in [HlsStorageBackend::SharedFile, HlsStorageBackend::S3] {
            let storage: Arc<dyn synctv_xiu::storage::HlsStorage> =
                Arc::new(synctv_xiu::storage::MemoryStorage::new());
            storage
                .write("room1", "media1", "seg1", Bytes::from_static(b"segment"))
                .await?;

            let segment_manager = Arc::new(SegmentManager::new(
                storage,
                crate::livestream::CleanupConfig::default(),
            ));
            let infrastructure =
                make_infrastructure_with_publisher("node-local", "node-remote", "")?
                    .with_segment_manager(segment_manager)
                    .with_hls_storage_backend(backend)
                    .with_hls_proxy(HlsProxyClient::with_defaults(Some(
                        "cluster-secret".to_string(),
                    )));

            let segment = HlsStreamingApi::get_segment(
                &infrastructure,
                "room1",
                "media1",
                TEST_GENERATION_ID,
                "seg1",
            )
            .await?;
            assert_eq!(
                segment,
                Bytes::from_static(b"segment"),
                "backend={backend:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_stream_does_not_delete_tracking_when_unpublish_signal_fails() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: "node-local".to_string(),
                    cluster_address: "127.0.0.1:50051".to_string(),
                    app_name: "live".to_string(),
                    user_id: "user1".to_string(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ));
        let (event_sender, event_receiver) = mpsc::channel(1);
        drop(event_receiver);

        let tracker = Arc::new(StreamTracker::new());
        tracker.insert(
            "user1".to_string(),
            "room1".to_string(),
            "media1".to_string(),
        );

        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender.clone(),
            tracker.clone(),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        let err = match infrastructure.kick_stream("room1", "media1").await {
            Ok(()) => return Err(test_error("closed StreamHub channel should fail the kick")),
            Err(err) => err,
        };

        assert!(
            err.to_string().contains("StreamHub not running"),
            "unexpected error: {err}"
        );
        assert_eq!(
            tracker.get_stream_user("room1", "media1").as_deref(),
            Some("user1"),
            "tracker entry must remain until UnPublish is accepted"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_some(),
            "registry entry must remain until UnPublish is accepted"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_stream_keeps_registry_and_tracker_until_unpublish_processing() -> TestResult
    {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: "node-local".to_string(),
                    cluster_address: "127.0.0.1:50051".to_string(),
                    app_name: "live".to_string(),
                    user_id: "user1".to_string(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ));
        let (event_sender, mut event_receiver) = mpsc::channel(1);

        let tracker = Arc::new(StreamTracker::new());
        tracker.insert(
            "user1".to_string(),
            "room1".to_string(),
            "media1".to_string(),
        );

        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            tracker.clone(),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        infrastructure.kick_stream("room1", "media1").await?;

        recv_force_unpublish_event(&mut event_receiver).await?;

        assert_eq!(
            tracker.get_stream_user("room1", "media1").as_deref(),
            Some("user1"),
            "kick_stream must keep tracker entry until StreamHub processes UnPublish"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_some(),
            "kick_stream must keep registry entry until lease_epoch-fenced unpublish cleanup"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_stream_waits_for_streamhub_backpressure_to_clear() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: "node-local".to_string(),
                    cluster_address: "127.0.0.1:50051".to_string(),
                    app_name: "live".to_string(),
                    user_id: "user1".to_string(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ));
        let (event_sender, mut event_receiver) = mpsc::channel(1);
        event_sender
            .try_send(StreamHubEvent::ForceUnPublish {
                identifier: synctv_xiu::streamhub::stream::StreamIdentifier::Rtmp {
                    app_name: "blocked".to_string(),
                    stream_name: "blocked".to_string(),
                },
            })
            .map_err(|error| test_error(format!("failed to prefill channel: {error}")))?;

        let tracker = Arc::new(StreamTracker::new());
        let infrastructure = LiveStreamingInfrastructure::new(
            registry,
            event_sender,
            tracker,
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        let kick = tokio::spawn(async move { infrastructure.kick_stream("room1", "media1").await });
        let blocked = event_receiver
            .recv()
            .await
            .ok_or_else(|| test_error("expected prefilled event"))?;
        assert!(
            matches!(blocked, StreamHubEvent::ForceUnPublish { .. }),
            "expected prefilled ForceUnPublish event, got {blocked:?}"
        );

        kick.await
            .map_err(|error| test_error(format!("kick task panicked: {error}")))??;
        recv_force_unpublish_event(&mut event_receiver).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_user_publishers_keep_registry_and_tracker_until_unpublish_processing()
    -> TestResult {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([
                (
                    ("room1".to_string(), "media1".to_string()),
                    StreamGeneration {
                        node_id: "node-local".to_string(),
                        cluster_address: "127.0.0.1:50051".to_string(),
                        app_name: "live".to_string(),
                        user_id: "user1".to_string(),
                        started_at: synctv_core::SystemClock.now(),
                        ready_at: None,
                        ended_at: None,
                        lease_epoch: 1,
                        generation_id: TEST_GENERATION_ID.to_string(),
                        supports_rtp: false,
                    },
                ),
                (
                    ("room2".to_string(), "media2".to_string()),
                    StreamGeneration {
                        node_id: "node-local".to_string(),
                        cluster_address: "127.0.0.1:50051".to_string(),
                        app_name: "live".to_string(),
                        user_id: "user1".to_string(),
                        started_at: synctv_core::SystemClock.now(),
                        ready_at: None,
                        ended_at: None,
                        lease_epoch: 1,
                        generation_id: TEST_GENERATION_ID.to_string(),
                        supports_rtp: false,
                    },
                ),
            ]),
        ));
        let (event_sender, mut event_receiver) = mpsc::channel(2);

        let tracker = Arc::new(StreamTracker::new());
        tracker.insert(
            "user1".to_string(),
            "room1".to_string(),
            "media1".to_string(),
        );
        tracker.insert(
            "user1".to_string(),
            "room2".to_string(),
            "media2".to_string(),
        );

        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            tracker.clone(),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        infrastructure.kick_user_publishers("user1").await;

        for _ in 0..2 {
            recv_force_unpublish_event(&mut event_receiver).await?;
        }

        let remaining_streams = tracker.get_user_streams("user1");
        assert_eq!(remaining_streams.len(), 2);
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_some(),
            "kick_user_publishers must keep the first registry entry until unpublish cleanup"
        );
        assert!(
            registry
                .get_active_generation("room2", "media2")
                .await?
                .is_some(),
            "kick_user_publishers must keep the second registry entry until unpublish cleanup"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_user_room_publishers_only_removes_streams_in_target_room() -> TestResult {
        let registry = Arc::new(crate::relay::TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([
                (
                    ("room1".to_string(), "media1".to_string()),
                    StreamGeneration {
                        node_id: "node-local".to_string(),
                        cluster_address: "127.0.0.1:50051".to_string(),
                        app_name: "live".to_string(),
                        user_id: "user1".to_string(),
                        started_at: synctv_core::SystemClock.now(),
                        ready_at: None,
                        ended_at: None,
                        lease_epoch: 1,
                        generation_id: TEST_GENERATION_ID.to_string(),
                        supports_rtp: false,
                    },
                ),
                (
                    ("room2".to_string(), "media2".to_string()),
                    StreamGeneration {
                        node_id: "node-local".to_string(),
                        cluster_address: "127.0.0.1:50051".to_string(),
                        app_name: "live".to_string(),
                        user_id: "user1".to_string(),
                        started_at: synctv_core::SystemClock.now(),
                        ready_at: None,
                        ended_at: None,
                        lease_epoch: 1,
                        generation_id: TEST_GENERATION_ID.to_string(),
                        supports_rtp: false,
                    },
                ),
            ]),
        ));
        let (event_sender, mut event_receiver) = mpsc::channel(2);

        let tracker = Arc::new(StreamTracker::new());
        tracker.insert(
            "user1".to_string(),
            "room1".to_string(),
            "media1".to_string(),
        );
        tracker.insert(
            "user1".to_string(),
            "room2".to_string(),
            "media2".to_string(),
        );

        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            tracker.clone(),
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        infrastructure
            .kick_user_room_publishers("room1", "user1")
            .await;

        recv_force_unpublish_event(&mut event_receiver).await?;
        assert!(
            event_receiver.try_recv().is_err(),
            "room-scoped kick should only enqueue the room-local publisher"
        );

        assert!(
            tracker.get_stream_user("room1", "media1").is_some(),
            "target room publisher must remain tracked until unpublish cleanup"
        );
        assert_eq!(
            tracker.get_stream_user("room2", "media2").as_deref(),
            Some("user1"),
            "publishers in other rooms must remain tracked"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_some(),
            "target room publisher must remain registered until unpublish cleanup"
        );
        assert!(
            registry
                .get_active_generation("room2", "media2")
                .await?
                .is_some(),
            "publishers in other rooms must remain registered"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_user_publishers_skips_remote_registry_publishers() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([
                (
                    ("room1".to_string(), "media1".to_string()),
                    StreamGeneration {
                        node_id: "node-local".to_string(),
                        cluster_address: "127.0.0.1:50051".to_string(),
                        app_name: "live".to_string(),
                        user_id: "user1".to_string(),
                        started_at: synctv_core::SystemClock.now(),
                        ready_at: None,
                        ended_at: None,
                        lease_epoch: 1,
                        generation_id: TEST_GENERATION_ID.to_string(),
                        supports_rtp: false,
                    },
                ),
                (
                    ("room2".to_string(), "media2".to_string()),
                    StreamGeneration {
                        node_id: "node-remote".to_string(),
                        cluster_address: "127.0.0.1:50052".to_string(),
                        app_name: "live".to_string(),
                        user_id: "user1".to_string(),
                        started_at: synctv_core::SystemClock.now(),
                        ready_at: None,
                        ended_at: None,
                        lease_epoch: 1,
                        generation_id: TEST_GENERATION_ID.to_string(),
                        supports_rtp: false,
                    },
                ),
            ]),
        ));
        let (event_sender, mut event_receiver) = mpsc::channel(2);
        let tracker = Arc::new(StreamTracker::new());
        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            tracker,
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        infrastructure.kick_user_publishers("user1").await;

        recv_force_unpublish_event(&mut event_receiver).await?;
        assert!(
            event_receiver.try_recv().is_err(),
            "remote publisher must not be kicked by a non-owner replica"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_some(),
            "local publisher must remain registered until its owner processes UnPublish"
        );
        assert!(
            registry
                .get_active_generation("room2", "media2")
                .await?
                .is_some(),
            "remote publisher must remain registered for its owner node to terminate"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_stream_skips_remote_publisher_registry_entry() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::with_publishers(
            std::collections::HashMap::from([(
                ("room1".to_string(), "media1".to_string()),
                StreamGeneration {
                    node_id: "node-remote".to_string(),
                    cluster_address: "127.0.0.1:50052".to_string(),
                    app_name: "live".to_string(),
                    user_id: "user1".to_string(),
                    started_at: synctv_core::SystemClock.now(),
                    ready_at: None,
                    ended_at: None,
                    lease_epoch: 1,
                    generation_id: TEST_GENERATION_ID.to_string(),
                    supports_rtp: false,
                },
            )]),
        ));
        let (event_sender, mut event_receiver) = mpsc::channel(1);
        let tracker = Arc::new(StreamTracker::new());
        let infrastructure = LiveStreamingInfrastructure::new(
            registry.clone(),
            event_sender,
            tracker,
            "node-local".to_string(),
            synctv_common::ssrf::SsrfGuard::disabled(),
        )?;

        infrastructure.kick_stream("room1", "media1").await?;

        assert!(
            event_receiver.try_recv().is_err(),
            "non-owner replica must not send local UnPublish for remote publisher"
        );
        assert!(
            registry
                .get_active_generation("room1", "media1")
                .await?
                .is_some(),
            "non-owner replica must not remove remote publisher registry entry"
        );
        Ok(())
    }
}
