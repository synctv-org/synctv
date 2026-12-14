// Custom HLS remuxer using xiu's libraries but pluggable storage abstraction
// Architecture:
// - Uses xiu's FlvVideoTagDemuxer/FlvAudioTagDemuxer for FLV parsing
// - Uses xiu's TsMuxer for TS segment generation
// - Uses xiu-storage's HlsStorage trait for segment/playlist storage
// - Generates M3U8 dynamically in memory, no file writes

use crate::av1;
use crate::bytesio::bytes_reader::BytesReader;
use crate::flv::{
    Unmarshal,
    define::{
        AvcCodecId, FlvData, SoundFormat, aac_packet_type, avc_packet_type, enhanced_video,
        frame_type,
    },
    demuxer::{FlvAudioTagDemuxer, FlvVideoTagDemuxer},
    flv_tag_header::{AudioTagHeader, VideoTagHeader},
    mpeg4_aac::Mpeg4AacProcessor,
};
use crate::fmp4::{Sample, Track, TrackCodec, TrackFragment};
use crate::hls::playlist::{HlsPart, HlsPlaylist, SegmentInfo};
use crate::hls::segment_manager::SegmentManager;
use crate::mpegts::{
    define::{MPEG_FLAG_IDR_FRAME, epsi_stream_type},
    ts::TsMuxer,
};
use crate::storage::HlsStorage;
use crate::streamhub::{
    SubscribeWithRollbackError,
    define::{
        BroadcastEvent, BroadcastEventReceiver, FrameData, FrameDataReceiver, NotifyInfo,
        StreamHubEvent, StreamHubEventSender, SubscribeType, SubscriberInfo,
    },
    send_event_with_backpressure_timeout, spawn_event_delivery_with_backpressure_timeout,
    stream::StreamIdentifier,
    subscribe_with_rollback_on_timeout,
    utils::Uuid,
};
use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
const STREAM_SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
const RECV_TIMEOUT_MS: u64 = 65000;
const DTS_REGRESSION_THRESHOLD_MS: i64 = 1000;
const RTMP_TIMESTAMP_MODULUS_MS: i64 = 1_i64 << 32;

/// The header of a video message of the hub, when it reads as one.
fn video_header(data: impl AsRef<[u8]>) -> Option<VideoTagHeader> {
    let data = data.as_ref();
    let mut reader = BytesReader::new(BytesMut::from(&data[..data.len().min(8)]));
    VideoTagHeader::unmarshal(&mut reader).ok()
}

#[derive(Default)]
struct TimestampUnwrapper {
    reference_ms: Option<i64>,
}

impl TimestampUnwrapper {
    fn unwrap(&mut self, timestamp: u32) -> i64 {
        let raw = i64::from(timestamp);
        let Some(reference) = self.reference_ms else {
            self.reference_ms = Some(raw);
            return raw;
        };

        let epoch = reference.div_euclid(RTMP_TIMESTAMP_MODULUS_MS);
        let base = epoch * RTMP_TIMESTAMP_MODULUS_MS + raw;
        let timestamp_ms = [
            base - RTMP_TIMESTAMP_MODULUS_MS,
            base,
            base + RTMP_TIMESTAMP_MODULUS_MS,
        ]
        .into_iter()
        .min_by_key(|candidate| candidate.abs_diff(reference))
        .expect("timestamp candidate set is non-empty");

        self.reference_ms = Some(reference.max(timestamp_ms));
        timestamp_ms
    }
}

fn now_epoch_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(error) => -i64::try_from(error.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

fn current_segment_minute_bucket() -> String {
    let epoch_secs = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(err) => {
            tracing::warn!(
                "system clock is before UNIX_EPOCH while generating HLS segment bucket: {err}"
            );
            0
        }
    };
    (epoch_secs / 60).to_string()
}

fn generate_ts_name() -> String {
    format!(
        "{}_{}",
        current_segment_minute_bucket(),
        synctv_common::snanoid!(12)
    )
}

/// Build the in-memory registry key for one immutable HLS generation.
#[must_use]
pub fn generation_registry_key(app_name: &str, stream_name: &str, generation_id: &str) -> String {
    format!("{app_name}/{stream_name}/{generation_id}")
}

/// Registry of active and recently ended HLS generations.
pub type StreamRegistry = Arc<DashMap<String, Arc<parking_lot::RwLock<StreamProcessorState>>>>;
/// Stream processor state that can be accessed by HTTP server
pub struct StreamProcessorState {
    pub app_name: String,
    pub stream_name: String,
    pub playlist: HlsPlaylist,
    /// Immutable StreamHub publication generation.
    pub generation_id: Uuid,
    /// When set, this stream's segments can be cleaned up immediately.
    /// Set when the stream handler ends to allow memory-conscious cleanup
    /// rather than waiting for the 60-second grace period to elapse.
    pub marked_for_cleanup: bool,
    /// Segment names captured at cleanup-mark time. Only these specific segments
    /// should be deleted by the cleanup task, avoiding a race where a new handler
    /// has already started writing new segments for the same stream key.
    pub cleanup_segment_names: Vec<String>,
}

impl StreamProcessorState {
    /// Generate M3U8 content dynamically with custom TS URL generator
    ///
    /// # Arguments
    /// * `part_url` - Closure that takes the name of a part of the stream and
    ///   the kind of part it is, and returns its full URL (which can carry
    ///   auth tokens)
    ///
    /// # Example
    /// ```text
    /// let m3u8 = state.generate_m3u8(|name, part| {
    /// format!("/api/room/live/hls/data/{}/{}.{}?token={}", room_id, name, part.extension(), token)
    /// });
    /// ```
    pub fn generate_m3u8<F>(&self, part_url: F) -> String
    where
        F: FnMut(&str, HlsPart) -> String,
    {
        self.playlist.generate_m3u8(part_url)
    }
}

fn mark_stream_state_for_cleanup(state: &mut StreamProcessorState) {
    // The initialization segments go with the fragments they belong to.
    state.cleanup_segment_names = state
        .playlist
        .segments
        .iter()
        .flat_map(|segment| {
            std::iter::once(segment.ts_name.clone()).chain(segment.init_segment.clone())
        })
        .collect();
    state.cleanup_segment_names.sort();
    state.cleanup_segment_names.dedup();
    state.marked_for_cleanup = true;
}

/// Callback that returns the list of active RTMP publishers as
/// `(app_name, stream_name, generation_id)` tuples. Used for reconciliation after
/// broadcast channel lag.
pub type ActivePublishersSource = Arc<dyn Fn() -> Vec<(String, String, Uuid)> + Send + Sync>;

#[derive(Clone)]
struct PendingHandler {
    app_name: String,
    stream_name: String,
    generation_id: Uuid,
}

/// Custom HLS remuxer with storage abstraction
pub struct CustomHlsRemuxer {
    /// Event receiver from `StreamHub`
    client_event_consumer: BroadcastEventReceiver,
    /// Event sender to `StreamHub`
    event_producer: StreamHubEventSender,
    /// Segment manager with storage backend
    segment_manager: Arc<SegmentManager>,
    /// Stream registry for M3U8 generation
    stream_registry: StreamRegistry,
    /// Cancellation token for graceful shutdown
    cancel_token: CancellationToken,
    /// Tracked spawned stream handler tasks
    handler_tasks: tokio::task::JoinSet<()>,
    /// Handler generations that have been admitted but have not registered their
    /// playlist state yet. Reconciliation and shutdown must see this window.
    pending_handlers: Arc<DashMap<String, PendingHandler>>,
    /// Optional source of currently active publishers for post-lag reconciliation
    active_publishers_source: Option<ActivePublishersSource>,
}

impl CustomHlsRemuxer {
    #[must_use]
    pub fn new(
        consumer: BroadcastEventReceiver,
        event_producer: StreamHubEventSender,
        segment_manager: Arc<SegmentManager>,
        stream_registry: StreamRegistry,
        cancel_token: CancellationToken,
    ) -> Self {
        Self {
            client_event_consumer: consumer,
            event_producer,
            segment_manager,
            stream_registry,
            cancel_token,
            handler_tasks: tokio::task::JoinSet::new(),
            pending_handlers: Arc::new(DashMap::new()),
            active_publishers_source: None,
        }
    }

    /// Set a source of active publishers for post-lag reconciliation.
    ///
    /// After broadcast channel lag causes a resubscribe, the remuxer queries
    /// this callback for the current list of active RTMP publishers and starts
    /// HLS handlers for any that are missing.
    #[must_use]
    pub fn with_active_publishers_source(mut self, source: ActivePublishersSource) -> Self {
        self.active_publishers_source = Some(source);
        self
    }

    pub async fn run(&mut self) -> Result<(), HlsRemuxerError> {
        tracing::info!("Custom HLS remuxer started");

        // Clean up only segments older than the configured retention window.
        // Shared storage backends may be used by multiple replicas, so startup
        // must not purge fresh objects written by another live publisher.
        match self.segment_manager.cleanup_expired().await {
            Ok(deleted) => {
                if deleted > 0 {
                    tracing::info!("Cleaned up {} expired HLS segments on startup", deleted);
                }
            }
            Err(e) => {
                tracing::warn!("Failed to cleanup orphaned segments on startup: {}", e);
            }
        }

        loop {
            let val = tokio::select! {
                           () = self.cancel_token.cancelled() => {
                               tracing::info!("HLS remuxer cancelled (shutdown), flushing {} handler tasks", self.handler_tasks.len());
                               self.request_unpublish_for_handlers().await;
                               while self.handler_tasks.join_next().await.is_some() {}
                               return Ok(());
                           }
            // Reap completed handler tasks without blocking
                           Some(result) = self.handler_tasks.join_next(), if !self.handler_tasks.is_empty() => {
                               if let Err(e) = result
                                   && !e.is_cancelled() {
                                       tracing::error!("HLS stream handler task panicked: {}", e);
                                   }
                               continue;
                           }
                           result = self.client_event_consumer.recv() => {
                               match result {
                                   Ok(event) => event,
                                   Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                       tracing::warn!(
                                           "HLS remuxer lagged behind by {n} broadcast events; re-subscribing. \
                                            {} active handler tasks remain unaffected.",
                                           self.handler_tasks.len()
                                       );
            // Existing handler tasks are NOT aborted — they have independent
            // data channels. Only Publish events in the skipped window are lost.
                                       self.client_event_consumer = self.client_event_consumer.resubscribe();

            // Reconcile: start HLS handlers for any active publishers
            // that don't already have a running handler.
                                       if let Some(ref source) = self.active_publishers_source {
                                           let active = source();
                                           let mut started = 0u32;
                                           for (app_name, stream_name, generation_id) in active {
                                               let key = generation_registry_key(
                                                   &app_name,
                                                   &stream_name,
                                                   &generation_id.to_string(),
                                               );
                                               if self.stream_registry.contains_key(&key)
                                                   || self.pending_handlers.contains_key(&key)
                                               {
                                                   continue; // handler already running
                                               }
                                               tracing::info!(
                                                   "HLS remuxer reconciliation: starting handler for {}/{}",
                                                   app_name, stream_name
                                               );
                                               self.spawn_handler(
                                                   app_name,
                                                   stream_name,
                                                   generation_id,
                                                   "reconciliation",
                                               );
                                               started += 1;
                                           }
                                           if started > 0 {
                                               tracing::info!(
                                                   "HLS remuxer reconciliation: started {} new handlers after lag",
                                                   started
                                               );
                                           }
                                       }
                                       continue;
                                   }
                                   Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                       return Err(HlsRemuxerError::ReceiveError(
                                           tokio::sync::broadcast::error::RecvError::Closed,
                                       ));
                                   }
                               }
                           }
                       };
            match val {
                BroadcastEvent::Publish {
                    identifier,
                    pub_type,
                    generation_id,
                } => {
                    // Process streams owned by this node. Cross-node relay
                    // streams are mirrored from the publisher node, where HLS
                    // segment generation already happens.
                    if pub_type == crate::streamhub::define::PublishType::RtmpRelay {
                        tracing::debug!("HLS remuxer: skipping relayed stream (RtmpRelay)");
                        continue;
                    }

                    let StreamIdentifier::Rtmp {
                        app_name,
                        stream_name,
                    } = identifier;

                    tracing::info!("HLS remuxer: new stream {}/{}", app_name, stream_name);

                    self.spawn_handler(app_name, stream_name, generation_id, "publish");
                }
                BroadcastEvent::UnPublish { .. } => {
                    tracing::trace!("HLS remuxer: stream unpublished");
                }
            }
        }
    }

    /// Close every active StreamHub publication before joining handlers. This
    /// lets each handler flush its final TS data and mark the playlist ended.
    async fn request_unpublish_for_handlers(&self) {
        let mut handler_keys = std::collections::HashSet::new();
        let mut handlers = Vec::new();
        for entry in self.stream_registry.iter() {
            let state = entry.value().read();
            handler_keys.insert(entry.key().clone());
            handlers.push((
                state.app_name.clone(),
                state.stream_name.clone(),
                state.generation_id,
            ));
        }

        for entry in self.pending_handlers.iter() {
            let pending = entry.value();
            if handler_keys.insert(entry.key().clone()) {
                handlers.push((
                    pending.app_name.clone(),
                    pending.stream_name.clone(),
                    pending.generation_id,
                ));
            }
        }

        for (app_name, stream_name, generation_id) in handlers {
            let event = StreamHubEvent::UnPublish {
                identifier: StreamIdentifier::Rtmp {
                    app_name,
                    stream_name,
                },
                generation_id,
            };
            if let Err(error) =
                send_event_with_backpressure_timeout(&self.event_producer, event).await
            {
                tracing::warn!("Failed to enqueue HLS shutdown UnPublish: {error}");
            }
        }
    }

    fn spawn_handler(
        &mut self,
        app_name: String,
        stream_name: String,
        generation_id: Uuid,
        source: &'static str,
    ) {
        let key = generation_registry_key(&app_name, &stream_name, &generation_id.to_string());
        if self.stream_registry.contains_key(&key) || self.pending_handlers.contains_key(&key) {
            return;
        }

        self.pending_handlers.insert(
            key.clone(),
            PendingHandler {
                app_name: app_name.clone(),
                stream_name: stream_name.clone(),
                generation_id,
            },
        );
        let pending_handlers = Arc::clone(&self.pending_handlers);
        let stream_handler = StreamHandler::new(
            app_name,
            stream_name,
            generation_id,
            self.event_producer.clone(),
            Arc::clone(&self.segment_manager),
            self.stream_registry.clone(),
        );
        self.handler_tasks.spawn(async move {
            if let Err(error) = stream_handler.run().await {
                tracing::error!(source, %error, "HLS stream handler error");
            }
            pending_handlers.remove_if(&key, |_, pending| pending.generation_id == generation_id);
        });
    }
}

/// Drop guard that sends `UnSubscribe` to `StreamHub` on drop.
/// Ensures cleanup even if the handler panics or returns early.
struct UnsubscribeGuard {
    event_producer: StreamHubEventSender,
    subscriber_id: Uuid,
    app_name: String,
    stream_name: String,
    active: bool,
}

impl Drop for UnsubscribeGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let sub_info = SubscriberInfo {
            id: self.subscriber_id,
            sub_type: SubscribeType::RtmpRemux2Hls,
            sub_data_type: crate::streamhub::define::SubDataType::Frame,
            notify_info: NotifyInfo {
                request_url: String::new(),
                remote_addr: String::new(),
            },
        };
        let identifier = StreamIdentifier::Rtmp {
            app_name: self.app_name.clone(),
            stream_name: self.stream_name.clone(),
        };
        let event = StreamHubEvent::UnSubscribe {
            identifier,
            info: sub_info,
        };
        tracing::info!(
            subscriber_id = %self.subscriber_id,
            "UnsubscribeGuard: scheduling unsubscribe on drop"
        );
        spawn_event_delivery_with_backpressure_timeout(self.event_producer.clone(), event);
    }
}

/// Drop guard that removes the stream registry entry on drop.
/// Used to prevent registry leaks if the handler panics.
/// On the normal path, `active` is set to `false` before the delayed remove.
struct StreamRegistryGuard {
    registry: StreamRegistry,
    key: String,
    generation_id: Uuid,
    active: bool,
}

impl Drop for StreamRegistryGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // Only remove if the entry still belongs to this handler
        if let Some(entry) = self.registry.get(&self.key)
            && entry.read().generation_id == self.generation_id
        {
            drop(entry);
            self.registry.remove(&self.key);
            tracing::warn!(
                "StreamRegistryGuard: removed registry entry for {} on panic/early-return",
                self.key
            );
        }
    }
}

/// Handler for a single HLS stream
struct StreamHandler {
    app_name: String,
    stream_name: String,
    generation_id: Uuid,
    event_producer: StreamHubEventSender,
    segment_manager: Arc<SegmentManager>,
    stream_registry: StreamRegistry,
    data_consumer: FrameDataReceiver,
    subscriber_id: Uuid,
}

impl StreamHandler {
    fn new(
        app_name: String,
        stream_name: String,
        generation_id: Uuid,
        event_producer: StreamHubEventSender,
        segment_manager: Arc<SegmentManager>,
        stream_registry: StreamRegistry,
    ) -> Self {
        let (_, data_consumer) =
            mpsc::channel(crate::streamhub::define::FRAME_DATA_CHANNEL_CAPACITY);
        let subscriber_id = Uuid::new();

        Self {
            app_name,
            stream_name,
            generation_id,
            event_producer,
            segment_manager,
            stream_registry,
            data_consumer: crate::streamhub::define::FrameDataReceiver::bounded(data_consumer),
            subscriber_id,
        }
    }

    async fn run(mut self) -> Result<(), HlsRemuxerError> {
        // Subscribe to stream
        self.subscribe_from_stream_hub().await?;

        // Install drop guard to ensure unsubscribe on panic or early return
        let mut unsub_guard = UnsubscribeGuard {
            event_producer: self.event_producer.clone(),
            subscriber_id: self.subscriber_id,
            app_name: self.app_name.clone(),
            stream_name: self.stream_name.clone(),
            active: true,
        };

        // Create registry key
        let registry_key = generation_registry_key(
            &self.app_name,
            &self.stream_name,
            &self.generation_id.to_string(),
        );

        let playlist = HlsPlaylist::new();

        // Register stream in registry
        let state = Arc::new(parking_lot::RwLock::new(StreamProcessorState {
            app_name: self.app_name.clone(),
            stream_name: self.stream_name.clone(),
            playlist,
            generation_id: self.generation_id,
            marked_for_cleanup: false,
            cleanup_segment_names: Vec::new(),
        }));
        self.stream_registry
            .insert(registry_key.clone(), state.clone());

        // Process FLV data and generate HLS segments
        let mut processor = StreamProcessor::new(
            &self.app_name,
            &self.stream_name,
            Arc::clone(&self.segment_manager),
            state.clone(),
        )?;

        // Install registry guard: if the handler panics, immediately remove the
        // registry entry so it doesn't leak. On the normal path we disarm it
        // and do a delayed remove instead.
        let mut registry_guard = StreamRegistryGuard {
            registry: self.stream_registry.clone(),
            key: registry_key.clone(),
            generation_id: self.generation_id,
            active: true,
        };

        processor.process_stream(&mut self.data_consumer).await?;

        // Unsubscribe when done
        self.unsubscribe_from_stream_hub().await?;

        // Deactivate drop guard only after the explicit unsubscribe succeeds.
        // If unsubscribe fails, keep the guards armed so drop-based cleanup still runs.
        unsub_guard.active = false;
        // Disarm registry guard only after the explicit unsubscribe succeeds.
        // This prevents registry leaks on the early-return error path above.
        registry_guard.active = false;

        // Mark the stream state as ended. Storage cleanup is intentionally
        // age-based and asynchronous; deleting by stream prefix is unsafe for
        // shared backends because another replica can republish the same
        // room/media key while this handler is in its grace period.
        {
            let mut state_guard = state.write();
            mark_stream_state_for_cleanup(&mut state_guard);
            self.segment_manager.schedule_generation_cleanup(
                self.app_name.clone(),
                self.stream_name.clone(),
                state_guard.cleanup_segment_names.clone(),
            );
        }

        // Keep the ended state available for the final playlist grace period,
        // while allowing this handler task to finish immediately. This keeps
        // graceful shutdown bounded by media teardown instead of the viewer
        // retention window. The generation key is immutable, so delayed
        // removal cannot affect a later publication for the same stream key.
        let registry = self.stream_registry.clone();
        let app_name = self.app_name.clone();
        let stream_name = self.stream_name.clone();
        let generation_id = self.generation_id;
        let grace = self.segment_manager.final_playlist_grace();
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            if let Some(entry) = registry.get(&registry_key)
                && entry.read().generation_id == generation_id
            {
                drop(entry);
                registry.remove(&registry_key);
                tracing::debug!(
                    "HLS registry cleanup for {app_name}/{stream_name}: ended generation expired"
                );
            }
        });

        Ok(())
    }

    async fn subscribe_from_stream_hub(&mut self) -> Result<(), HlsRemuxerError> {
        let sub_info = SubscriberInfo {
            id: self.subscriber_id,
            sub_type: SubscribeType::RtmpRemux2Hls,
            sub_data_type: crate::streamhub::define::SubDataType::Frame,
            notify_info: NotifyInfo {
                request_url: String::new(),
                remote_addr: String::new(),
            },
        };

        let identifier = StreamIdentifier::Rtmp {
            app_name: self.app_name.clone(),
            stream_name: self.stream_name.clone(),
        };

        let (data_receiver, _stat_sender) = subscribe_with_rollback_on_timeout(
            &self.event_producer,
            identifier,
            sub_info,
            STREAM_SUBSCRIBE_TIMEOUT,
        )
        .await
        .map_err(|err| match err {
            SubscribeWithRollbackError::Timeout => HlsRemuxerError::SubscribeTimeout,
            SubscribeWithRollbackError::StreamHub(err) => HlsRemuxerError::SubscribeError(err),
        })?;

        let receiver = data_receiver
            .frame_receiver
            .ok_or(HlsRemuxerError::NoFrameReceiver)?;

        self.data_consumer = receiver;

        tracing::info!(
            "Subscribed to stream: {}/{}",
            self.app_name,
            self.stream_name
        );

        Ok(())
    }

    async fn unsubscribe_from_stream_hub(&self) -> Result<(), HlsRemuxerError> {
        let sub_info = SubscriberInfo {
            id: self.subscriber_id,
            sub_type: SubscribeType::RtmpRemux2Hls,
            sub_data_type: crate::streamhub::define::SubDataType::Frame,
            notify_info: NotifyInfo {
                request_url: String::new(),
                remote_addr: String::new(),
            },
        };

        let identifier = StreamIdentifier::Rtmp {
            app_name: self.app_name.clone(),
            stream_name: self.stream_name.clone(),
        };

        let unsubscribe_event = StreamHubEvent::UnSubscribe {
            identifier,
            info: sub_info,
        };

        send_event_with_backpressure_timeout(&self.event_producer, unsubscribe_event)
            .await
            .map_err(HlsRemuxerError::StreamHubEventSendError)?;

        tracing::info!(
            "Unsubscribed from stream: {}/{}",
            self.app_name,
            self.stream_name
        );

        Ok(())
    }
}

/// Write data to storage with exponential backoff retry (via `backon` crate)
///
/// Retries transient storage failures (timeouts, connection errors) up to
/// 3 times with exponential backoff (100ms base, 2s max, with jitter).
async fn write_with_retry(
    storage: Arc<dyn HlsStorage>,
    app: String,
    stream: String,
    name: String,
    data: Bytes,
) -> std::io::Result<()> {
    use backon::{ExponentialBuilder, Retryable};

    (|| {
        let storage = storage.clone();
        let app = app.clone();
        let stream = stream.clone();
        let name = name.clone();
        let data = data.clone();
        async move { storage.write(&app, &stream, &name, data).await }
    })
    .retry(
        ExponentialBuilder::default()
            .with_min_delay(Duration::from_millis(100))
            .with_max_delay(Duration::from_secs(2))
            .with_max_times(3)
            .with_jitter(),
    )
    .when(is_transient_error)
    .notify(|e, dur| {
        tracing::warn!("HLS storage write failed: {e} - retrying in {dur:?}");
    })
    .await
}

/// Check if an I/O error is transient and worth retrying
fn is_transient_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    )
}

/// The video track of a stream in fragmented MP4: AV1, with the record its
/// sequence start carried.
struct FragmentedVideo {
    record: Bytes,
    width: u32,
    height: u32,
}

/// The audio track of a stream in fragmented MP4: AAC, with the audio
/// specific config its sequence start carried.
#[derive(Clone)]
struct FragmentedAudio {
    config: Bytes,
    sample_rate: u32,
    channels: u8,
}

/// A sample that waits for its fragment to be written.
struct PendingSample {
    /// When the sample plays from, in milliseconds on the clock of the stream.
    dts: i64,
    is_sync: bool,
    data: Bytes,
}

/// A stream in fragmented MP4: the initialization segment that states its
/// tracks, and the samples of the fragment being written.
struct FragmentedStream {
    video: FragmentedVideo,
    audio: Option<FragmentedAudio>,
    /// An audio configuration that arrived once a fragment went out. It joins
    /// the tracks at the next key frame.
    pending_audio: Option<FragmentedAudio>,
    /// The name the initialization segment is stored under, which changes
    /// with the tracks.
    init_name: String,
    init: Bytes,
    /// Whether a segment that needs the current initialization segment went out.
    published: bool,
    video_samples: Vec<PendingSample>,
    audio_samples: Vec<PendingSample>,
}

impl FragmentedStream {
    const VIDEO_TRACK: u32 = 1;
    const AUDIO_TRACK: u32 = 2;
    /// A millisecond of video is 90 of its time units.
    const VIDEO_TIMESCALE: u32 = 90_000;

    fn new(video: FragmentedVideo, audio: Option<FragmentedAudio>) -> Self {
        let mut stream = Self {
            video,
            audio,
            pending_audio: None,
            init_name: String::new(),
            init: Bytes::new(),
            published: false,
            video_samples: Vec::new(),
            audio_samples: Vec::new(),
        };
        stream.state_tracks();
        stream
    }

    /// States the tracks under a new name. A player that read the previous
    /// initialization segment reads the new one at the discontinuity that
    /// goes with it.
    fn state_tracks(&mut self) {
        let mut tracks = vec![Track {
            id: Self::VIDEO_TRACK,
            codec: TrackCodec::Av1 {
                width: self.video.width,
                height: self.video.height,
                av1c: self.video.record.clone(),
            },
        }];
        if let Some(audio) = &self.audio {
            tracks.push(Track {
                id: Self::AUDIO_TRACK,
                codec: TrackCodec::Aac {
                    sample_rate: audio.sample_rate,
                    channels: audio.channels,
                    audio_specific_config: audio.config.clone(),
                },
            });
        }
        self.init = crate::fmp4::init_segment(&tracks);
        self.init_name = format!("init_{}", synctv_common::snanoid!(12));
        self.published = false;
    }

    const fn is_empty(&self) -> bool {
        self.video_samples.is_empty() && self.audio_samples.is_empty()
    }

    /// The time the fragment that is being written spans, in milliseconds.
    fn duration_ms(&self, end_dts: i64) -> i64 {
        let start = self
            .video_samples
            .first()
            .map_or(i64::MAX, |sample| sample.dts)
            .min(
                self.audio_samples
                    .first()
                    .map_or(i64::MAX, |sample| sample.dts),
            );
        end_dts.saturating_sub(start)
    }

    /// Takes the samples of the fragment that ends at `end_dts` and packs
    /// them into its fragment, numbered `sequence`.
    fn take_fragment(&mut self, end_dts: i64, sequence: u32) -> Bytes {
        let mut tracks = vec![
            track_fragment(
                Self::VIDEO_TRACK,
                &mut self.video_samples,
                end_dts,
                Self::VIDEO_TIMESCALE,
            )
            .expect("a fragment holds the samples of the video track"),
        ];
        if let Some(audio) = &self.audio
            && let Some(track) = track_fragment(
                Self::AUDIO_TRACK,
                &mut self.audio_samples,
                end_dts,
                audio.sample_rate,
            )
        {
            tracks.push(track);
        }
        crate::fmp4::media_fragment(sequence, &tracks)
    }
}

/// Packs the samples a track holds into a fragment that ends at `end_dts`.
/// Each sample plays until the next one starts, and the last one until the
/// fragment ends; a last sample that would play for no time plays as long as
/// the one before it. `None` when the track holds no sample.
fn track_fragment(
    track_id: u32,
    samples: &mut Vec<PendingSample>,
    end_dts: i64,
    timescale: u32,
) -> Option<TrackFragment> {
    let first_dts = samples.first()?.dts;
    let ends = samples
        .iter()
        .skip(1)
        .map(|next| next.dts)
        .chain([end_dts])
        .collect::<Vec<_>>();
    let mut previous_duration = 1;
    let packed = std::mem::take(samples)
        .into_iter()
        .zip(ends)
        .map(|(sample, ends)| {
            let duration = u32::try_from(scaled_time(ends.saturating_sub(sample.dts), timescale))
                .unwrap_or(u32::MAX);
            // A sample that would play for no time plays as long as the
            // one before it.
            let duration = if duration == 0 {
                previous_duration
            } else {
                duration
            };
            previous_duration = duration;
            Sample {
                duration,
                is_sync: sample.is_sync,
                data: sample.data,
            }
        })
        .collect();
    Some(TrackFragment {
        track_id,
        decode_time: scaled_time(first_dts, timescale),
        samples: packed,
    })
}

/// A span in milliseconds, in the units of a timescale, to the nearest unit.
fn scaled_time(milliseconds: i64, timescale: u32) -> u64 {
    let scaled = (i128::from(milliseconds.max(0)) * i128::from(timescale) + 500) / 1000;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// The sound format and the AAC packet type of an audio message, with the
/// body that follows its header.
fn audio_tag(message: &[u8]) -> Option<(u8, u8, &[u8])> {
    let mut reader = BytesReader::new(BytesMut::from(&message[..message.len().min(2)]));
    let header = AudioTagHeader::unmarshal(&mut reader).ok()?;
    let is_aac = header.sound_format == SoundFormat::AAC as u8;
    let body = message.get(1 + usize::from(is_aac)..)?;
    Some((header.sound_format, header.aac_packet_type, body))
}

/// The audio track an AAC sequence start states.
fn aac_track(message: &[u8]) -> Option<FragmentedAudio> {
    let (sound_format, packet_type, config) = audio_tag(message)?;
    if sound_format != SoundFormat::AAC as u8
        || packet_type != aac_packet_type::AAC_SEQHDR
        || config.is_empty()
    {
        return None;
    }
    let mut processor = Mpeg4AacProcessor::new();
    processor.extend_data(&BytesMut::from(config)).ok()?;
    processor.audio_specific_config_load().ok()?;
    Some(FragmentedAudio {
        config: Bytes::copy_from_slice(config),
        sample_rate: processor.mpeg4_aac.sampling_frequency.max(1),
        channels: processor.mpeg4_aac.channels.max(1),
    })
}

/// Processes FLV data and generates HLS segments
struct StreamProcessor {
    app_name: String,
    stream_name: String,
    segment_manager: Arc<SegmentManager>,
    state: Arc<parking_lot::RwLock<StreamProcessorState>>,

    // Demuxers
    video_demuxer: FlvVideoTagDemuxer,
    audio_demuxer: FlvAudioTagDemuxer,

    // TS muxer
    ts_muxer: TsMuxer,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,

    // Fragmented MP4, which the stream goes out in once its video turns out
    // to be AV1.
    fragmented: Option<FragmentedStream>,
    // The audio track an AAC sequence start stated, whichever container the
    // stream goes out in.
    audio_track: Option<FragmentedAudio>,

    // Codec detection keeps PMT stream types aligned with the source codec.
    video_codec_id: Option<u8>,
    /// True after a decodable video frame has been received. Audio-only streams
    /// use audio DTS to rotate live segments because they have no keyframes.
    video_seen: bool,
    /// Audio configuration arrived while a video segment was in progress.
    /// The track is installed at the next video keyframe so the new
    /// discontinuity segment starts at a random-access point.
    audio_track_pending: bool,

    // Segment tracking
    sequence_no: u64,

    // Timing
    segment_duration_ms: i64, // Target segment duration (e.g., 10000ms = 10s)
    last_segment_dts: i64,
    last_dts: i64,
    last_pts: i64,
    timestamp_unwrapper: TimestampUnwrapper,

    /// When set, the next HLS segment will include an #EXT-X-DISCONTINUITY tag.
    /// This is set when frames are dropped (buffer overflow, timestamp issues)
    /// so that HLS players know to reset their PTS decoder.
    discontinuity_pending: bool,

    /// The most recent video sequence header tag. Publishers may legally
    /// re-send one mid-stream (e.g. ffmpeg-based senders changing
    /// resolution without reconnecting); identical re-sends are common
    /// (some encoders repeat the header per keyframe) and must not
    /// trigger anything.
    last_video_sequence_header: Option<Bytes>,
}

impl StreamProcessor {
    fn new(
        app_name: &str,
        stream_name: &str,
        segment_manager: Arc<SegmentManager>,
        state: Arc<parking_lot::RwLock<StreamProcessorState>>,
    ) -> Result<Self, HlsRemuxerError> {
        let (sequence_no, discontinuity_pending) = {
            let state = state.read();
            (
                state
                    .playlist
                    .segments
                    .back()
                    .map_or(0, |segment| segment.sequence.saturating_add(1)),
                !state.playlist.segments.is_empty(),
            )
        };

        Ok(Self {
            app_name: app_name.to_string(),
            stream_name: stream_name.to_string(),
            segment_manager,
            state,
            video_demuxer: FlvVideoTagDemuxer::new(),
            audio_demuxer: FlvAudioTagDemuxer::new(),
            ts_muxer: TsMuxer::new(),
            video_pid: None,
            audio_pid: None,
            fragmented: None,
            audio_track: None,
            video_codec_id: None,
            video_seen: false,
            audio_track_pending: false,
            sequence_no,
            segment_duration_ms: 10000, // 10 seconds
            last_segment_dts: 0,
            last_dts: 0,
            last_pts: 0,
            timestamp_unwrapper: TimestampUnwrapper::default(),
            discontinuity_pending,
            last_video_sequence_header: None,
        })
    }

    async fn process_stream(
        &mut self,
        data_consumer: &mut FrameDataReceiver,
    ) -> Result<(), HlsRemuxerError> {
        // Use a longer timeout for stream end detection
        // The original logic had a flaw: it would increment retry_count on any
        // recv() returning None, even during brief network pauses.
        // Now we use a timeout-based approach instead.
        // Must not be less than the silent publisher timeout (60s) to avoid
        // false stream-end detection while the publisher is still connected.
        loop {
            match tokio::time::timeout(
                std::time::Duration::from_millis(RECV_TIMEOUT_MS),
                data_consumer.recv(),
            )
            .await
            {
                Ok(Some(frame_data)) => {
                    let flv_data = match frame_data {
                        FrameData::Audio { timestamp, data } => FlvData::Audio {
                            timestamp,
                            data: BytesMut::from(data),
                        },
                        FrameData::Video { timestamp, data } => FlvData::Video {
                            timestamp,
                            data: BytesMut::from(data),
                        },
                        _ => continue,
                    };

                    self.process_flv_data(flv_data).await?;
                }
                Ok(None) => {
                    // Channel closed - stream truly ended
                    tracing::info!(
                        "Stream channel closed: {}/{}",
                        self.app_name,
                        self.stream_name
                    );
                    self.flush_remaining_segment().await?;
                    break;
                }
                Err(_timeout) => {
                    // Timeout - no data for RECV_TIMEOUT_MS, consider stream ended
                    tracing::info!(
                        "Stream timeout (no data for {}s): {}/{}",
                        RECV_TIMEOUT_MS / 1000,
                        self.app_name,
                        self.stream_name
                    );
                    self.flush_remaining_segment().await?;
                    break;
                }
            }
        }

        Ok(())
    }

    async fn process_flv_data(&mut self, flv_data: FlvData) -> Result<(), HlsRemuxerError> {
        let previous_dts = self.last_dts;

        let (pid, pts, dts, flags, payload) = match flv_data {
            FlvData::Video { timestamp, data } => {
                let timestamp_offset =
                    self.timestamp_unwrapper.unwrap(timestamp) - i64::from(timestamp);
                let header = video_header(&data);
                // AV1 goes out in fragmented MP4.
                if let Some(header) = header
                    .as_ref()
                    .filter(|header| header.codec_id == AvcCodecId::AV1 as u8)
                {
                    let dts = i64::from(timestamp) + timestamp_offset;
                    return self.process_av1_video(header, dts, data).await;
                }
                let detected_codec =
                    header
                        .as_ref()
                        .map(|header| header.codec_id)
                        .filter(|codec| {
                            *codec == AvcCodecId::H264 as u8 || *codec == AvcCodecId::HEVC as u8
                        });
                // A re-sent video sequence header whose bytes changed means
                // the publisher switched decoder parameters (e.g.
                // resolution) without reconnecting. Cut the current segment
                // and mark a discontinuity so HLS players reinitialize at
                // the next segment instead of feeding the new parameter
                // sets into the old decoder state. Identical re-sends (some
                // encoders repeat the header per keyframe) change nothing.
                if detected_codec.is_some()
                    && header
                        .as_ref()
                        .is_some_and(|header| header.avc_packet_type == avc_packet_type::AVC_SEQHDR)
                {
                    let header = data.clone().freeze();
                    if self
                        .last_video_sequence_header
                        .as_ref()
                        .is_some_and(|previous| previous != &header)
                    {
                        tracing::warn!(
                            "Video sequence header changed mid-stream for {}/{}; marking HLS discontinuity",
                            self.app_name,
                            self.stream_name
                        );
                        let dts = i64::from(timestamp) + timestamp_offset;
                        self.prepare_track_change(dts).await?;
                    }
                    self.last_video_sequence_header = Some(header);
                }
                let video_data = self.video_demuxer.demux(timestamp, data).map_err(|e| {
                    HlsRemuxerError::DemuxError(format!("Video demux error: {e:?}"))
                })?;

                if let Some(codec_id) = detected_codec {
                    self.ensure_video_track(codec_id, i64::from(timestamp) + timestamp_offset)
                        .await?;
                }

                let Some(video_data) = video_data else {
                    return Ok(());
                };

                if self.audio_track_pending && video_data.frame_type == frame_type::KEY_FRAME {
                    self.ensure_audio_track(video_data.dts + timestamp_offset)
                        .await?;
                    self.audio_track_pending = false;
                }
                self.video_seen = true;

                let mut flags = 0;
                let payload = video_data.data;
                let pts = video_data.pts + timestamp_offset;
                let dts = video_data.dts + timestamp_offset;

                // Check if keyframe and if we need new segment
                if video_data.frame_type == frame_type::KEY_FRAME {
                    flags = MPEG_FLAG_IDR_FRAME;

                    if dts - self.last_segment_dts >= self.segment_duration_ms {
                        self.finalize_segment(dts, false).await?;
                    }
                }

                (
                    self.video_pid.ok_or_else(|| {
                        HlsRemuxerError::MuxError("video track was not registered".to_string())
                    })?,
                    pts,
                    dts,
                    flags,
                    payload,
                )
            }
            FlvData::Audio { timestamp, data } => {
                let timestamp_offset =
                    self.timestamp_unwrapper.unwrap(timestamp) - i64::from(timestamp);
                if let Some(track) = aac_track(&data) {
                    self.audio_track = Some(track);
                }
                if self.fragmented.is_some() {
                    let dts = i64::from(timestamp) + timestamp_offset;
                    self.process_fragmented_audio(dts, &data).await?;
                    return Ok(());
                }
                let is_aac = data
                    .first()
                    .is_some_and(|header| header >> 4 == SoundFormat::AAC as u8);
                let audio_data = self.audio_demuxer.demux(timestamp, data).map_err(|e| {
                    HlsRemuxerError::DemuxError(format!("Audio demux error: {e:?}"))
                })?;

                if !audio_data.has_data {
                    if is_aac && self.audio_pid.is_none() {
                        self.audio_track_pending = true;
                    }
                    return Ok(());
                }

                if self.audio_pid.is_none() {
                    if self.video_seen && !self.ts_muxer.is_empty() {
                        self.audio_track_pending = true;
                        return Ok(());
                    }
                    self.ensure_audio_track(audio_data.dts + timestamp_offset)
                        .await?;
                    self.audio_track_pending = false;
                }

                let payload = audio_data.data;

                // Video streams rotate on keyframes. An audio-only RTMP/RTSP
                // source has no keyframes, so use the audio clock to maintain
                // the same live HLS sliding-window behavior.
                let pts = audio_data.pts + timestamp_offset;
                let dts = audio_data.dts + timestamp_offset;
                if !self.video_seen
                    && dts - self.last_segment_dts >= self.segment_duration_ms
                    && self.last_dts > self.last_segment_dts
                {
                    self.finalize_segment(dts, false).await?;
                }

                (
                    self.audio_pid.ok_or_else(|| {
                        HlsRemuxerError::MuxError("audio track was not registered".to_string())
                    })?,
                    pts,
                    dts,
                    0,
                    payload,
                )
            }
            FlvData::MetaData { .. } => return Ok(()),
        };

        // Detect DTS regression (timestamp going backward) which indicates dropped frames
        // or a stream discontinuity. Set the flag so the next segment gets #EXT-X-DISCONTINUITY.
        if previous_dts > 0 && dts < previous_dts - DTS_REGRESSION_THRESHOLD_MS {
            tracing::warn!(
                "DTS regression detected for {}/{}: last_dts={}, current_dts={} — marking discontinuity",
                self.app_name,
                self.stream_name,
                previous_dts,
                dts
            );
            self.discontinuity_pending = true;
        }

        self.last_dts = dts;
        self.last_pts = pts;

        // Write to TS muxer
        self.ts_muxer
            .write(pid, pts * 90, dts * 90, flags, payload)
            .map_err(|e| HlsRemuxerError::MuxError(format!("TS mux error: {e:?}")))?;

        Ok(())
    }

    async fn prepare_track_change(&mut self, current_dts: i64) -> Result<(), HlsRemuxerError> {
        if self.ts_muxer.is_empty()
            && self
                .fragmented
                .as_ref()
                .is_none_or(FragmentedStream::is_empty)
        {
            return Ok(());
        }

        self.finalize_segment(current_dts.max(self.last_dts), false)
            .await?;
        self.discontinuity_pending = true;
        Ok(())
    }

    /// Ends the fragment that is being written when the timestamp went
    /// backwards by more than a dropped frame or two: the source changed, and
    /// what follows plays from a new fragment, behind a discontinuity.
    async fn split_at_regression(&mut self, dts: i64) -> Result<(), HlsRemuxerError> {
        if self.last_dts > 0 && dts < self.last_dts - DTS_REGRESSION_THRESHOLD_MS {
            tracing::warn!(
                "DTS regression detected for {}/{}: last_dts={}, current_dts={} — starting a new fragment",
                self.app_name,
                self.stream_name,
                self.last_dts,
                dts
            );
            self.finalize_segment(self.last_dts, false).await?;
            self.discontinuity_pending = true;
        }
        Ok(())
    }

    /// A video message of AV1, which goes out in fragmented MP4. The stream
    /// starts at the sequence start that states its tracks, and starts over
    /// behind a discontinuity when a sequence start states other tracks.
    async fn process_av1_video(
        &mut self,
        header: &VideoTagHeader,
        dts: i64,
        data: BytesMut,
    ) -> Result<(), HlsRemuxerError> {
        if header.is_sequence_start() {
            let body = &data[header.header_len()..];
            let Some((_, width, height)) =
                av1::parse_av1c(body).filter(|&(_, width, height)| width > 0 && height > 0)
            else {
                tracing::warn!(
                    "The sequence start of AV1 for {}/{} states no frames; its frames wait for one that does",
                    self.app_name,
                    self.stream_name
                );
                return Ok(());
            };
            let video = FragmentedVideo {
                record: Bytes::copy_from_slice(&data[header.header_len()..]),
                width,
                height,
            };
            let states_other_tracks = self.fragmented.as_ref().is_none_or(|stream| {
                stream.video.record != video.record
                    || stream.video.width != width
                    || stream.video.height != height
            });
            if states_other_tracks {
                // What went out so far ends here, in MPEG-TS or in fragments
                // that state other tracks.
                self.prepare_track_change(dts).await?;
                match &mut self.fragmented {
                    None => {
                        self.fragmented =
                            Some(FragmentedStream::new(video, self.audio_track.clone()));
                    }
                    Some(stream) => {
                        stream.video = video;
                        stream.state_tracks();
                    }
                }
            }
            return Ok(());
        }
        if !matches!(
            header.avc_packet_type,
            enhanced_video::PACKET_TYPE_CODED_FRAMES | enhanced_video::PACKET_TYPE_CODED_FRAMES_X
        ) {
            return Ok(());
        }
        // Frames that come before a sequence start wait for it.
        if self.fragmented.is_none() {
            return Ok(());
        }
        self.split_at_regression(dts).await?;

        if header.frame_type == frame_type::KEY_FRAME {
            let joins_audio = self
                .fragmented
                .as_ref()
                .is_some_and(|stream| stream.pending_audio.is_some());
            let long_enough = self
                .fragmented
                .as_ref()
                .is_some_and(|stream| stream.duration_ms(dts) >= self.segment_duration_ms);
            if joins_audio || long_enough {
                self.finalize_segment(dts, false).await?;
            }
            if joins_audio {
                // The audio track joins at the key frame, behind a discontinuity.
                let stream = self.fragmented.as_mut().expect("the stream is fragmented");
                stream.audio = stream.pending_audio.take();
                stream.state_tracks();
                self.discontinuity_pending = true;
            }
        }

        if let Some(sample) = av1::isobmff_sample(&data[header.header_len()..]) {
            self.fragmented
                .as_mut()
                .expect("the stream is fragmented")
                .video_samples
                .push(PendingSample {
                    dts,
                    is_sync: header.frame_type == frame_type::KEY_FRAME,
                    data: sample,
                });
        }
        self.video_seen = true;
        self.last_dts = dts;
        self.last_pts = dts;
        Ok(())
    }

    /// An audio message of a stream in fragmented MP4. AAC forms its audio
    /// track; other sound formats are passed over.
    async fn process_fragmented_audio(
        &mut self,
        dts: i64,
        message: &[u8],
    ) -> Result<(), HlsRemuxerError> {
        let Some((sound_format, packet_type, body)) = audio_tag(message) else {
            return Ok(());
        };
        if sound_format != SoundFormat::AAC as u8 {
            return Ok(());
        }
        self.split_at_regression(dts).await?;

        let mut long_enough = false;
        let Some(stream) = self.fragmented.as_mut() else {
            return Ok(());
        };
        match packet_type {
            aac_packet_type::AAC_SEQHDR => {
                let Some(track) = aac_track(message) else {
                    return Ok(());
                };
                if stream.published {
                    // Fragments went out that need the tracks as they are.
                    stream.pending_audio = Some(track);
                } else {
                    stream.audio = Some(track);
                    stream.state_tracks();
                }
            }
            aac_packet_type::AAC_RAW => {
                if stream.audio.is_some() {
                    stream.audio_samples.push(PendingSample {
                        dts,
                        is_sync: true,
                        data: Bytes::copy_from_slice(body),
                    });
                }
                // A stream that carries no video at the moment rotates on
                // its audio clock.
                long_enough = stream.video_samples.is_empty()
                    && stream.duration_ms(dts) >= self.segment_duration_ms;
            }
            _ => {}
        }
        if long_enough {
            self.finalize_segment(dts, false).await?;
        }
        self.last_dts = dts;
        Ok(())
    }

    async fn ensure_audio_track(&mut self, current_dts: i64) -> Result<(), HlsRemuxerError> {
        if self.audio_pid.is_some() {
            return Ok(());
        }

        self.prepare_track_change(current_dts).await?;
        let pid = self
            .ts_muxer
            .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
            .map_err(|e| HlsRemuxerError::MuxError(format!("Failed to add audio stream: {e:?}")))?;
        self.audio_pid = Some(pid);
        Ok(())
    }

    async fn ensure_video_track(
        &mut self,
        codec_id: u8,
        current_dts: i64,
    ) -> Result<(), HlsRemuxerError> {
        if let Some(active_codec) = self.video_codec_id {
            if active_codec != codec_id {
                return Err(HlsRemuxerError::MuxError(format!(
                    "video codec changed from {active_codec} to {codec_id}"
                )));
            }
            return Ok(());
        }

        self.prepare_track_change(current_dts).await?;
        // From here on the stream goes out in MPEG-TS.
        self.fragmented = None;
        let stream_type = if codec_id == AvcCodecId::HEVC as u8 {
            epsi_stream_type::PSI_STREAM_HEVC
        } else {
            epsi_stream_type::PSI_STREAM_H264
        };
        let pid = self
            .ts_muxer
            .add_stream(stream_type, BytesMut::new())
            .map_err(|e| HlsRemuxerError::MuxError(format!("Failed to add video stream: {e:?}")))?;
        self.video_pid = Some(pid);
        self.video_codec_id = Some(codec_id);
        Ok(())
    }

    /// The MPEG-TS segment the muxer holds, which ends at `current_dts`: its
    /// bytes, how long it plays, and no initialization segment.
    fn take_transport_segment(&mut self, current_dts: i64) -> Option<(Bytes, i64, Option<String>)> {
        if self.ts_muxer.is_empty() {
            return None;
        }

        let ts_data = self.ts_muxer.get_data();
        // Guard against zero or negative segment durations caused by
        // DTS non-monotonicity, first-segment edge cases, or encoder anomalies.
        // A segment with zero/negative duration would produce an invalid M3U8 that
        // players reject with a playlist parse error.
        let raw_duration_ms = current_dts - self.last_segment_dts;
        let duration_ms = if raw_duration_ms <= 0 {
            tracing::warn!(
                "Invalid segment duration {}ms for {}/{} (current_dts={}, last_segment_dts={}). \
                 Using target segment duration {}ms as fallback.",
                raw_duration_ms,
                self.app_name,
                self.stream_name,
                current_dts,
                self.last_segment_dts,
                self.segment_duration_ms,
            );
            self.segment_duration_ms
        } else {
            raw_duration_ms
        };

        Some((ts_data.into(), duration_ms, None))
    }

    /// Writes the segment that ends at `current_dts` and adds it to the
    /// playlist. A last segment, at the end of the stream, is `is_eof`.
    async fn finalize_segment(
        &mut self,
        current_dts: i64,
        is_eof: bool,
    ) -> Result<(), HlsRemuxerError> {
        // What the segment holds, how long it plays, and the initialization
        // segment its fragments need.
        let segment = match &mut self.fragmented {
            Some(stream) if !stream.is_empty() => {
                let duration_ms = stream.duration_ms(current_dts);
                (duration_ms > 0).then(|| {
                    (
                        stream.take_fragment(
                            current_dts,
                            u32::try_from(self.sequence_no & 0xffff_ffff).unwrap_or(u32::MAX),
                        ),
                        duration_ms,
                        Some(stream.init_name.clone()),
                    )
                })
            }
            Some(_) => None,
            None => self.take_transport_segment(current_dts),
        };
        let Some((data, duration_ms, init_segment)) = segment else {
            if is_eof {
                self.state.write().playlist.mark_ended();
            }
            return Ok(());
        };
        let data_len = data.len();

        // Generate segment name with a minute bucket prefix. S3 storage maps
        // this prefix to a real directory while HTTP routes keep a slash-free
        // opaque segment name.
        let ts_name = generate_ts_name();

        // Write segment to storage with retry using structured (app, stream, name)
        let storage = self.segment_manager.storage().clone();
        write_with_retry(
            storage.clone(),
            self.app_name.clone(),
            self.stream_name.clone(),
            ts_name.clone(),
            data,
        )
        .await
        .map_err(|e| {
            tracing::warn!(
                "HLS segment write failed after retries: {}/{}/{} - {}",
                self.app_name,
                self.stream_name,
                ts_name,
                e
            );
            HlsRemuxerError::StorageError(e.to_string())
        })?;

        if init_segment.is_some() {
            // The initialization segment goes out again with each of its
            // fragments, which keeps it for as long as the stream runs in a
            // storage that drops what has not been written for a while.
            let stream = self
                .fragmented
                .as_ref()
                .expect("a segment with an initialization segment belongs to a fragmented stream");
            let (init_name, init) = (stream.init_name.clone(), stream.init.clone());
            write_with_retry(
                storage,
                self.app_name.clone(),
                self.stream_name.clone(),
                init_name.clone(),
                init,
            )
            .await
            .map_err(|e| {
                tracing::warn!(
                    "HLS initialization segment write failed after retries: {}/{}/{} - {}",
                    self.app_name,
                    self.stream_name,
                    init_name,
                    e
                );
                HlsRemuxerError::StorageError(e.to_string())
            })?;
        }

        tracing::debug!(
            "Wrote segment: {}/{}/{} ({}ms, {} bytes)",
            self.app_name,
            self.stream_name,
            ts_name,
            duration_ms,
            data_len
        );

        // Consume the discontinuity flag: if frames were dropped or a DTS regression
        // was detected, mark this segment so the M3U8 playlist includes
        // #EXT-X-DISCONTINUITY before it, telling players to reset their PTS decoder.
        let discontinuity = self.discontinuity_pending;
        self.discontinuity_pending = false;

        let started_at_ms = now_epoch_ms().saturating_sub(duration_ms);

        // Track segment metadata
        let segment_info = SegmentInfo {
            sequence: self.sequence_no,
            duration_ms,
            started_at_ms,
            ts_name,
            discontinuity,
            init_segment,
        };

        // Update the in-memory playlist. Storage cleanup runs independently using
        // the configured retention window so clients can fetch an older segment
        // after it leaves the playlist window.
        {
            let mut state = self.state.write();
            state.playlist.push_segment(segment_info);
            if is_eof {
                state.playlist.mark_ended();
            }
        }
        // Reset for next segment
        self.ts_muxer.reset();
        if let Some(stream) = self.fragmented.as_mut() {
            // Fragments went out that need the tracks as they are.
            stream.published = true;
        }
        self.last_segment_dts = current_dts;
        self.sequence_no += 1;

        Ok(())
    }

    async fn flush_remaining_segment(&mut self) -> Result<(), HlsRemuxerError> {
        let remaining = match &self.fragmented {
            Some(stream) => !stream.is_empty(),
            None => self.last_dts > self.last_segment_dts,
        };
        if remaining {
            self.finalize_segment(self.last_dts, true).await?;
        } else {
            self.state.write().playlist.mark_ended();
        }
        Ok(())
    }
}

// Error types
#[derive(Debug, thiserror::Error)]
pub enum HlsRemuxerError {
    #[error("StreamHub event send error: {0}")]
    StreamHubEventSendError(crate::streamhub::errors::StreamHubError),

    #[error("Subscribe error: {0}")]
    SubscribeError(crate::streamhub::errors::StreamHubError),

    #[error("Subscribe timed out")]
    SubscribeTimeout,

    #[error("No frame receiver")]
    NoFrameReceiver,

    #[error("Demux error: {0}")]
    DemuxError(String),

    #[error("Mux error: {0}")]
    MuxError(String),

    #[error("Storage error: {0}")]
    StorageError(String),

    #[error("Receive error: {0}")]
    ReceiveError(#[from] tokio::sync::broadcast::error::RecvError),
}

impl From<crate::streamhub::errors::StreamHubError> for HlsRemuxerError {
    fn from(error: crate::streamhub::errors::StreamHubError) -> Self {
        Self::SubscribeError(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hls::segment_manager::CleanupConfig;
    use crate::storage::MemoryStorage;

    fn processor() -> (
        StreamProcessor,
        Arc<parking_lot::RwLock<StreamProcessorState>>,
        Arc<MemoryStorage>,
    ) {
        let storage = Arc::new(MemoryStorage::new());
        let manager = Arc::new(SegmentManager::new(
            storage.clone(),
            CleanupConfig {
                interval: Duration::from_secs(60),
                retention: Duration::from_secs(180),
                final_playlist_grace: Duration::from_secs(60),
                ended_segment_grace: Duration::from_secs(90),
                max_segments_per_stream: 0,
            },
        ));
        let state = Arc::new(parking_lot::RwLock::new(StreamProcessorState {
            app_name: "live".to_string(),
            stream_name: "edge".to_string(),
            playlist: HlsPlaylist::new(),
            generation_id: Uuid::new(),
            marked_for_cleanup: false,
            cleanup_segment_names: Vec::new(),
        }));
        let processor = StreamProcessor::new("live", "edge", manager, state.clone())
            .expect("test stream processor");
        (processor, state, storage)
    }

    fn aac_sequence(timestamp: u32) -> FlvData {
        FlvData::Audio {
            timestamp,
            data: BytesMut::from(&[0xaf, 0x00, 0x12, 0x10][..]),
        }
    }

    fn aac_frame(timestamp: u32) -> FlvData {
        FlvData::Audio {
            timestamp,
            data: BytesMut::from(&[0xaf, 0x01, 0x11, 0x22, 0x33][..]),
        }
    }

    #[test]
    fn timestamp_unwrapper_keeps_the_32_bit_rollover_monotonic() {
        let mut unwrapper = TimestampUnwrapper::default();

        assert_eq!(unwrapper.unwrap(u32::MAX - 10), i64::from(u32::MAX) - 10);
        assert_eq!(unwrapper.unwrap(u32::MAX), i64::from(u32::MAX));
        assert_eq!(unwrapper.unwrap(9), RTMP_TIMESTAMP_MODULUS_MS + 9);
    }

    #[test]
    fn timestamp_unwrapper_preserves_small_out_of_order_arrivals_around_rollover() {
        let mut unwrapper = TimestampUnwrapper::default();
        let before_wrap = i64::from(u32::MAX) - 20;

        assert_eq!(unwrapper.unwrap(u32::MAX - 20), before_wrap);
        assert_eq!(unwrapper.unwrap(10), RTMP_TIMESTAMP_MODULUS_MS + 10);
        assert_eq!(unwrapper.unwrap(u32::MAX - 5), i64::from(u32::MAX) - 5);
        assert_eq!(unwrapper.unwrap(20), RTMP_TIMESTAMP_MODULUS_MS + 20);
    }

    // Real x264 baseline AVCDecoderConfigurationRecords (extracted from
    // ffmpeg-produced FLV sequence headers) for two different resolutions.
    const SPS_320X240: &[u8] = &[
        0x01, 0x42, 0xc0, 0x0b, 0xff, 0xe1, 0x00, 0x18, 0x67, 0x42, 0xc0, 0x0b, 0xd9, 0x01, 0x41,
        0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x01, 0x40, 0xf1, 0x42,
        0xa4, 0x80, 0x01, 0x00, 0x05, 0x68, 0xcb, 0x83, 0xcb, 0x20,
    ];
    const SPS_640X480: &[u8] = &[
        0x01, 0x42, 0xc0, 0x16, 0xff, 0xe1, 0x00, 0x18, 0x67, 0x42, 0xc0, 0x16, 0xd9, 0x00, 0xa0,
        0x3d, 0xb0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x14, 0x0f, 0x16,
        0x2e, 0x48, 0x01, 0x00, 0x05, 0x68, 0xcb, 0x83, 0xcb, 0x20,
    ];

    fn video_sequence(config: &[u8]) -> FlvData {
        let mut data = BytesMut::from(&[0x17, 0x00, 0x00, 0x00, 0x00][..]);
        data.extend_from_slice(config);
        FlvData::Video { timestamp: 0, data }
    }

    #[tokio::test]
    async fn changed_video_sequence_header_marks_hls_discontinuity() {
        let (mut processor, state, _storage) = processor();

        // Initial parameters, then some content in the muxer.
        processor
            .process_flv_data(video_sequence(SPS_320X240))
            .await
            .expect("initial sequence header");
        processor
            .process_flv_data(aac_sequence(0))
            .await
            .expect("AAC sequence header");
        processor
            .process_flv_data(aac_frame(1_000))
            .await
            .expect("AAC frame");

        // Identical re-sends (encoders repeat the header per keyframe)
        // must not cut the segment.
        processor
            .process_flv_data(video_sequence(SPS_320X240))
            .await
            .expect("duplicate sequence header");

        // A different sequence header: the publisher changed resolution
        // mid-stream. The current segment is cut and the next one is
        // marked as a discontinuity.
        let mut changed = video_sequence(SPS_640X480);
        let FlvData::Video { timestamp, .. } = &mut changed else {
            unreachable!("constructed above");
        };
        *timestamp = 2_000;
        processor
            .process_flv_data(changed)
            .await
            .expect("changed sequence header");
        assert!(
            processor.discontinuity_pending,
            "a changed sequence header raises the discontinuity flag"
        );

        processor
            .process_flv_data(aac_frame(3_000))
            .await
            .expect("post-change AAC frame");
        processor
            .flush_remaining_segment()
            .await
            .expect("final segment");

        let state = state.read();
        assert_eq!(state.playlist.segments.len(), 2);
        assert!(!state.playlist.segments[0].discontinuity);
        assert!(
            state.playlist.segments[1].discontinuity,
            "the segment after the parameter change carries the discontinuity cue"
        );
        assert!(
            state
                .playlist
                .generate_m3u8(|name, _| name.to_string())
                .contains("#EXT-X-DISCONTINUITY")
        );
    }

    #[tokio::test]
    async fn audio_only_hls_continues_segmenting_across_timestamp_rollover() {
        let (mut processor, state, storage) = processor();
        let initial = u32::MAX - 15_000;
        let first_boundary = u32::MAX - 4_000;

        processor
            .process_flv_data(aac_sequence(initial))
            .await
            .expect("AAC sequence header");
        processor
            .process_flv_data(aac_frame(initial + 1_000))
            .await
            .expect("first AAC frame");
        processor.last_segment_dts = i64::from(initial);
        processor.last_dts = i64::from(initial + 1_000);
        processor
            .process_flv_data(aac_frame(first_boundary))
            .await
            .expect("pre-rollover segment boundary");
        processor
            .process_flv_data(aac_frame(first_boundary + 1_000))
            .await
            .expect("post-boundary AAC frame");
        processor
            .process_flv_data(aac_frame(7_000))
            .await
            .expect("post-rollover segment boundary");
        processor
            .flush_remaining_segment()
            .await
            .expect("final segment");

        let names = {
            let state = state.read();
            assert_eq!(state.playlist.segments.len(), 2);
            assert!(
                state
                    .playlist
                    .generate_m3u8(|name, _| name.to_string())
                    .contains("#EXT-X-ENDLIST")
            );
            assert!(
                state
                    .playlist
                    .segments
                    .iter()
                    .all(|segment| segment.duration_ms > 0 && segment.duration_ms < 20_000)
            );
            state
                .playlist
                .segments
                .iter()
                .map(|segment| segment.ts_name.clone())
                .collect::<Vec<_>>()
        };
        for name in names {
            let data = storage
                .read("live", "edge", &name)
                .await
                .expect("stored TS segment");
            assert_eq!(data.first(), Some(&0x47));
            assert_eq!(data.len() % 188, 0);
        }
    }

    #[tokio::test]
    async fn timestamp_regression_marks_the_next_hls_segment_discontinuous() {
        let (mut processor, state, _) = processor();
        processor
            .process_flv_data(aac_sequence(0))
            .await
            .expect("AAC sequence header");
        for timestamp in [1, 10_001, 11_001, 1_000, 21_001, 22_001] {
            processor
                .process_flv_data(aac_frame(timestamp))
                .await
                .expect("AAC media frame");
        }
        processor
            .flush_remaining_segment()
            .await
            .expect("final segment");

        let state = state.read();
        assert!(
            state
                .playlist
                .generate_m3u8(|name, _| name.to_string())
                .contains("#EXT-X-ENDLIST")
        );
        assert!(state.playlist.segments.len() >= 2);
        assert!(
            state
                .playlist
                .segments
                .iter()
                .skip(1)
                .any(|segment| segment.discontinuity)
        );
    }

    /// A Main profile, level 4.0, 1920x1080, 8-bit 4:2:0 sequence header OBU
    /// with a size field.
    const AV1_SEQUENCE_HEADER: &[u8] = &[
        0x0a, 0x0b, 0x00, 0x00, 0x00, 0x42, 0xab, 0xbf, 0xc3, 0x77, 0x06, 0x80, 0x40,
    ];

    /// An AV1 video message in the form the stream hub carries it in: the
    /// Enhanced RTMP header, the FourCC, and the body.
    fn av1_message(frame_type: u8, packet_type: u8, timestamp: u32, body: &[u8]) -> FlvData {
        let mut data =
            BytesMut::from(&[0x80 | frame_type << 4 | packet_type, b'a', b'v', b'0', b'1'][..]);
        data.extend_from_slice(body);
        FlvData::Video { timestamp, data }
    }

    fn av1_sequence_start(timestamp: u32) -> FlvData {
        // The AV1CodecConfigurationRecord: marker and version, profile and
        // level, the flags, the presentation delay, and the config OBUs.
        let mut record = Vec::from(&[0x81, 0x08, 0x0c, 0x00][..]);
        record.extend_from_slice(AV1_SEQUENCE_HEADER);
        av1_message(
            frame_type::KEY_FRAME,
            enhanced_video::PACKET_TYPE_SEQUENCE_START,
            timestamp,
            &record,
        )
    }

    fn av1_frame(key: bool, timestamp: u32, picture: u8) -> FlvData {
        let mut body = vec![0x12, 0x00]; // the temporal delimiter
        if key {
            body.extend_from_slice(AV1_SEQUENCE_HEADER);
        }
        body.extend_from_slice(&[(av1::OBU_FRAME << 3) | 0x02, 3, 0x00, 0x00, picture]);
        av1_message(
            if key {
                frame_type::KEY_FRAME
            } else {
                frame_type::INTER_FRAME
            },
            enhanced_video::PACKET_TYPE_CODED_FRAMES,
            timestamp,
            &body,
        )
    }

    /// The boxes at one level of an ISO base media file: the type and the body
    /// of each of them.
    fn boxes(data: &[u8]) -> Vec<(&[u8], &[u8])> {
        let mut boxes = Vec::new();
        let mut rest = data;
        while !rest.is_empty() {
            let size = u32::from_be_bytes(rest[..4].try_into().expect("a box size")) as usize;
            assert!(size >= 8 && size <= rest.len(), "a box of {size} bytes");
            boxes.push((&rest[4..8], &rest[8..size]));
            rest = &rest[size..];
        }
        boxes
    }

    fn the_box<'a>(boxes: &[(&'a [u8], &'a [u8])], kind: &[u8]) -> &'a [u8] {
        boxes
            .iter()
            .find(|(name, _)| *name == kind)
            .expect("the box")
            .1
    }

    /// The samples each track of a fragment carries, with when the first one
    /// of the fragment plays from, in the units of its track.
    fn fragment_tracks(fragment: &[u8]) -> Vec<(u32, u64)> {
        let moof = the_box(&boxes(fragment), b"moof");
        boxes(moof)
            .into_iter()
            .filter(|(name, _)| *name == b"traf")
            .map(|(_, traf)| {
                let parts = boxes(traf);
                let decode_time = u64::from_be_bytes(
                    the_box(&parts, b"tfdt")[4..12]
                        .try_into()
                        .expect("a 64-bit decode time"),
                );
                let count = u32::from_be_bytes(
                    the_box(&parts, b"trun")[4..8]
                        .try_into()
                        .expect("a sample count"),
                );
                (count, decode_time)
            })
            .collect()
    }

    async fn stored(storage: &MemoryStorage, name: &str) -> Bytes {
        storage
            .read("live", "edge", name)
            .await
            .expect("a stored part")
    }

    fn segments(state: &parking_lot::RwLock<StreamProcessorState>) -> (Vec<SegmentInfo>, String) {
        let state = state.read();
        (
            state.playlist.segments.iter().cloned().collect(),
            state
                .playlist
                .generate_m3u8(|name, part| format!("/{name}.{}", part.extension())),
        )
    }

    #[tokio::test]
    async fn av1_goes_out_in_fragments_after_their_initialization_segment() {
        let (mut processor, state, storage) = processor();
        processor
            .process_flv_data(aac_sequence(0))
            .await
            .expect("AAC sequence header");
        processor
            .process_flv_data(av1_sequence_start(0))
            .await
            .expect("AV1 sequence start");
        // 30 s at 25 fps with a key frame every 10 s, and 50 audio packets
        // a second.
        for tick in 0..750_u32 {
            let timestamp = tick * 40;
            processor
                .process_flv_data(av1_frame(tick % 250 == 0, timestamp, tick as u8))
                .await
                .expect("AV1 frame");
            for timestamp in [timestamp, timestamp + 20] {
                processor
                    .process_flv_data(aac_frame(timestamp))
                    .await
                    .expect("AAC frame");
            }
        }
        processor
            .flush_remaining_segment()
            .await
            .expect("the last fragment");

        let (segments, m3u8) = segments(&state);
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.duration_ms)
                .collect::<Vec<_>>(),
            [10_000, 10_000, 9_980]
        );
        assert!(segments.iter().all(|segment| !segment.discontinuity));
        let init = segments[0]
            .init_segment
            .clone()
            .expect("an initialization segment");
        assert!(init.starts_with("init_"));
        assert!(
            segments
                .iter()
                .all(|segment| segment.init_segment.as_ref() == Some(&init))
        );

        assert!(m3u8.starts_with("#EXTM3U\n#EXT-X-VERSION:6\n"));
        assert_eq!(
            m3u8.lines()
                .filter(|line| line.starts_with("#EXT-X-MAP"))
                .collect::<Vec<_>>(),
            [format!("#EXT-X-MAP:URI=\"/{init}.mp4\"").as_str()]
        );
        assert_eq!(
            m3u8.lines()
                .filter(|line| line.starts_with('/'))
                .map(|line| line.ends_with(".mp4"))
                .collect::<Vec<_>>(),
            [true, true, true]
        );
        assert!(!m3u8.contains("#EXT-X-DISCONTINUITY"));
        assert!(m3u8.ends_with("#EXT-X-ENDLIST\n"));

        // The initialization segment states an AV1 track and an AAC track.
        let init = stored(&storage, &init).await;
        assert_eq!(
            boxes(&init)
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>(),
            [b"ftyp".as_slice(), b"moov"]
        );
        for entry in [b"av01".as_slice(), b"av1C", b"mp4a", b"esds"] {
            assert!(windows(&init, entry), "the entry {entry:?}");
        }

        // The fragments cut at the key frames at 10 s and 20 s: ten seconds
        // of pictures on the 90 kHz clock and as much audio on its own.
        for (segment, (video_time, audio_time)) in
            segments
                .iter()
                .zip([(0_u64, 0_u64), (900_000, 441_000), (1_800_000, 882_000)])
        {
            let fragment = stored(&storage, &segment.ts_name).await;
            assert_eq!(
                boxes(&fragment)
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>(),
                [b"moof".as_slice(), b"mdat"]
            );
            assert_eq!(
                fragment_tracks(&fragment),
                [(250, video_time), (500, audio_time)]
            );
        }
    }

    /// Whether `data` carries `part` somewhere.
    fn windows(data: &[u8], part: &[u8]) -> bool {
        data.windows(part.len()).any(|window| window == part)
    }

    #[tokio::test]
    async fn audio_that_arrives_late_joins_the_fragments_at_the_next_key_frame() {
        let (mut processor, state, storage) = processor();
        processor.segment_duration_ms = 1_000;
        processor
            .process_flv_data(av1_sequence_start(0))
            .await
            .expect("AV1 sequence start");
        // 10 s with a key frame every 4 s; the sound starts at 5 s.
        for tick in 0..250_u32 {
            let timestamp = tick * 40;
            processor
                .process_flv_data(av1_frame(tick % 100 == 0, timestamp, tick as u8))
                .await
                .expect("AV1 frame");
            if timestamp == 5_000 {
                processor
                    .process_flv_data(aac_sequence(timestamp))
                    .await
                    .expect("AAC sequence header");
            }
            if timestamp >= 5_000 {
                processor
                    .process_flv_data(aac_frame(timestamp))
                    .await
                    .expect("AAC frame");
            }
        }
        processor
            .flush_remaining_segment()
            .await
            .expect("the last fragment");

        let (segments, m3u8) = segments(&state);
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.duration_ms)
                .collect::<Vec<_>>(),
            [4_000, 4_000, 1_960]
        );
        let without_sound = segments[0]
            .init_segment
            .clone()
            .expect("an initialization segment");
        let with_sound = segments[2]
            .init_segment
            .clone()
            .expect("an initialization segment");
        assert_ne!(without_sound, with_sound);
        assert_eq!(segments[0].init_segment, segments[1].init_segment);
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.discontinuity)
                .collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(
            m3u8.lines()
                .filter(|line| line.starts_with("#EXT-X-MAP"))
                .collect::<Vec<_>>(),
            [
                format!("#EXT-X-MAP:URI=\"/{without_sound}.mp4\"").as_str(),
                format!("#EXT-X-MAP:URI=\"/{with_sound}.mp4\"").as_str()
            ]
        );
        assert_eq!(m3u8.matches("#EXT-X-DISCONTINUITY").count(), 1);
        assert!(m3u8.contains(&format!(
            "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"/{with_sound}.mp4\"\n"
        )));

        let silent = stored(&storage, &without_sound).await;
        assert!(windows(&silent, b"av01"));
        assert!(!windows(&silent, b"mp4a"));
        let sounding = stored(&storage, &with_sound).await;
        assert!(windows(&sounding, b"av01") && windows(&sounding, b"mp4a"));

        assert_eq!(
            fragment_tracks(&stored(&storage, &segments[1].ts_name).await),
            [(100, 360_000)]
        );
        assert_eq!(
            fragment_tracks(&stored(&storage, &segments[2].ts_name).await),
            [(50, 720_000), (50, 352_800)]
        );
    }

    #[tokio::test]
    async fn a_timestamp_regression_starts_a_new_fragment_behind_a_discontinuity() {
        let (mut processor, state, _storage) = processor();
        processor
            .process_flv_data(av1_sequence_start(0))
            .await
            .expect("AV1 sequence start");
        for timestamp in (0..2_000).step_by(40) {
            processor
                .process_flv_data(av1_frame(timestamp == 0, timestamp, 0))
                .await
                .expect("AV1 frame");
        }
        // The source starts over: the timestamps go back to the start.
        for timestamp in (0..=400).step_by(40) {
            processor
                .process_flv_data(av1_frame(false, timestamp, 1))
                .await
                .expect("AV1 frame");
        }
        processor
            .flush_remaining_segment()
            .await
            .expect("the last fragment");

        let (segments, m3u8) = segments(&state);
        assert_eq!(
            segments
                .iter()
                .map(|segment| (segment.duration_ms, segment.discontinuity))
                .collect::<Vec<_>>(),
            [(1_960, false), (400, true)]
        );
        assert_eq!(
            segments[0].init_segment, segments[1].init_segment,
            "the tracks did not change"
        );
        assert_eq!(m3u8.matches("#EXT-X-MAP").count(), 2);
    }
}
