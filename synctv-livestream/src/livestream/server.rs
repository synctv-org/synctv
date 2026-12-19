// Livestream server facade
// Single entry point for starting the entire livestream infrastructure:
// StreamHub, RTMP server, HLS remuxer, PullStreamManager,
// ExternalPublishManager, PublisherManager, and LiveStreamingInfrastructure.
// The synctv binary never touches synctv_xiu directly -- all xiu interaction
// is encapsulated here.

use crate::{
    api::{livestream::LiveStreamingInfrastructure, tracker::StreamTracker},
    error::StreamResult,
    livestream::{
        CleanupConfig, SegmentManager,
        external_publish_manager::ExternalPublishManager,
        pull_manager::PullStreamManager,
        webrtc_session_manager::{WebRtcSessionConfig, WebRtcSessionManager},
    },
    relay::{
        publisher_manager::{
            PublisherControlHandle, PublisherMaintenanceCommand, PublisherManager,
        },
        registry_trait::StreamRegistryTrait,
    },
};
use dashmap::DashMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};
use synctv_common::ssrf::SsrfGuard;
use synctv_core::service::LeaderCheck;
use synctv_xiu::hls::{CustomHlsRemuxer, StreamRegistry, segment_manager::CleanupAuthority};
use synctv_xiu::rtmp::auth::AuthCallback;
use synctv_xiu::storage::{FileStorage, HlsStorage, MemoryStorage, S3Config, S3Storage};
use synctv_xiu::streamhub::StreamsHub;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Maximum number of `StreamHub` automatic restart attempts before giving up.
const HUB_MAX_RESTARTS: u32 = 10;
const HUB_REREGISTER_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HlsStorageBackend {
    #[default]
    Memory,
    File,
    SharedFile,
    S3,
}

impl HlsStorageBackend {
    #[must_use]
    pub const fn supports_cross_node_read(self) -> bool {
        matches!(self, Self::SharedFile | Self::S3)
    }
}

#[derive(Clone)]
pub struct HlsS3Options {
    pub endpoint: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub bucket: String,
    pub region: Option<String>,
    pub base_path: String,
}

impl Default for HlsS3Options {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            bucket: String::new(),
            region: None,
            base_path: "hls/".to_string(),
        }
    }
}

type ReregisterRequest = oneshot::Sender<()>;

struct AbortOnDrop(AbortHandle);

impl AbortOnDrop {
    fn new(handle: &JoinHandle<()>) -> Self {
        Self(handle.abort_handle())
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn abort_and_log_join(task_name: &'static str, handle: &mut JoinHandle<()>) {
    handle.abort();
    match handle.await {
        Ok(()) => {}
        Err(error) if error.is_cancelled() => {}
        Err(error) => {
            warn!(
                task = task_name,
                error = %error,
                "livestream background task returned join error after abort"
            );
        }
    }
}

async fn join_task_with_deadline(
    task_name: &'static str,
    handle: &mut JoinHandle<()>,
    deadline: tokio::time::Instant,
) -> bool {
    let _abort_on_drop = AbortOnDrop::new(handle);
    match tokio::time::timeout(
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        &mut *handle,
    )
    .await
    {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            warn!(task = task_name, error = %error, "livestream task failed during graceful shutdown");
            false
        }
        Err(_) => {
            warn!(
                task = task_name,
                "livestream task exceeded shutdown deadline; aborting"
            );
            handle.abort();
            let _ = handle.await;
            false
        }
    }
}

fn notify_oneshot(sender: oneshot::Sender<()>, description: &'static str) {
    if sender.send(()).is_err() {
        tracing::debug!(
            description,
            "oneshot receiver dropped before livestream notification"
        );
    }
}

async fn request_publisher_reregistration(
    reregister_tx: &mpsc::Sender<ReregisterRequest>,
    is_restarting: &AtomicBool,
    timeout_duration: std::time::Duration,
) {
    let (done_tx, done_rx) = oneshot::channel::<()>();

    match reregister_tx.try_send(done_tx) {
        Ok(()) => match tokio::time::timeout(timeout_duration, done_rx).await {
            Ok(Ok(())) => {
                info!("StreamHub restart: publisher re-registration completed");
            }
            Ok(Err(_)) => {
                warn!(
                    "StreamHub restart: publisher re-registration task dropped completion signal"
                );
            }
            Err(_) => {
                warn!(
                    timeout_secs = timeout_duration.as_secs(),
                    "StreamHub restart: publisher re-registration timed out; clearing restart guard"
                );
            }
        },
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!("StreamHub restart: re-registration channel full; clearing restart guard");
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            warn!("StreamHub restart: re-registration task exited; clearing restart guard");
        }
    }

    is_restarting.store(false, Ordering::Release);
}

struct LeaderCleanupAuthority {
    leader_check: Arc<dyn LeaderCheck>,
}

impl LeaderCleanupAuthority {
    fn new(leader_check: Arc<dyn LeaderCheck>) -> Self {
        Self { leader_check }
    }
}

impl CleanupAuthority for LeaderCleanupAuthority {
    fn should_cleanup(&self) -> bool {
        self.leader_check.is_leader()
    }
}

struct HubCycleTasks {
    rtmp_cancel_token: CancellationToken,
    rtmp_handle: Option<JoinHandle<()>>,
    /// The SRT listener of the cycle, when SRT is on. It stops with the RTMP
    /// server.
    srt_handle: Option<JoinHandle<()>>,
    forwarder_handle: Option<JoinHandle<()>>,
}

impl HubCycleTasks {
    fn new() -> Self {
        Self {
            rtmp_cancel_token: CancellationToken::new(),
            rtmp_handle: None,
            srt_handle: None,
            forwarder_handle: None,
        }
    }

    async fn replace(
        &mut self,
        rtmp_cancel_token: CancellationToken,
        rtmp_handle: JoinHandle<()>,
        srt_handle: Option<JoinHandle<()>>,
        forwarder_handle: JoinHandle<()>,
    ) {
        self.shutdown().await;
        self.rtmp_cancel_token = rtmp_cancel_token;
        self.rtmp_handle = Some(rtmp_handle);
        self.srt_handle = srt_handle;
        self.forwarder_handle = Some(forwarder_handle);
    }

    async fn shutdown(&mut self) {
        self.rtmp_cancel_token.cancel();
        if let Some(handle) = self.rtmp_handle.take() {
            let mut handle = handle;
            abort_and_log_join("hub cycle RTMP server", &mut handle).await;
        }
        if let Some(handle) = self.srt_handle.take() {
            let mut handle = handle;
            abort_and_log_join("hub cycle SRT server", &mut handle).await;
        }
        if let Some(handle) = self.forwarder_handle.take() {
            let mut handle = handle;
            abort_and_log_join("hub cycle broadcast forwarder", &mut handle).await;
        }
    }

    async fn shutdown_graceful(&mut self, budget: std::time::Duration) -> bool {
        self.rtmp_cancel_token.cancel();
        let deadline = tokio::time::Instant::now() + budget;
        let mut graceful = true;

        if let Some(mut handle) = self.rtmp_handle.take() {
            let _abort_on_drop = AbortOnDrop::new(&handle);
            match tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                &mut handle,
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    warn!(error = %error, "RTMP server exited with an error during shutdown");
                    graceful = false;
                }
                Err(_) => {
                    warn!("RTMP server exceeded the livestream shutdown budget; aborting");
                    handle.abort();
                    let _ = handle.await;
                    graceful = false;
                }
            }
        }

        if let Some(mut handle) = self.srt_handle.take() {
            let _abort_on_drop = AbortOnDrop::new(&handle);
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    warn!(error = %error, "SRT server exited with an error during shutdown");
                    graceful = false;
                }
                Err(_) => {
                    warn!("SRT server exceeded the livestream shutdown budget; aborting");
                    handle.abort();
                    let _ = handle.await;
                    graceful = false;
                }
            }
        }

        if let Some(mut handle) = self.forwarder_handle.take() {
            let _abort_on_drop = AbortOnDrop::new(&handle);
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    warn!(error = %error, "StreamHub forwarder exited with an error during shutdown");
                    graceful = false;
                }
                Err(_) => {
                    warn!("StreamHub forwarder exceeded the livestream shutdown budget; aborting");
                    handle.abort();
                    let _ = handle.await;
                    graceful = false;
                }
            }
        }

        graceful
    }
}

impl Drop for HubCycleTasks {
    fn drop(&mut self) {
        self.rtmp_cancel_token.cancel();
        if let Some(handle) = &self.rtmp_handle {
            handle.abort();
        }
        if let Some(handle) = &self.srt_handle {
            handle.abort();
        }
        if let Some(handle) = &self.forwarder_handle {
            handle.abort();
        }
    }
}

pub struct LivestreamConfig {
    pub rtmp_address: String,
    pub gop_cache_size: usize,
    pub node_id: String,
    pub cleanup_check_interval_seconds: u64,
    pub stream_timeout_seconds: u64,
    /// Whether multi-replica cluster runtime is enabled.
    pub distributed_enabled: bool,
    /// Cluster secret for authenticating gRPC HLS proxy calls
    pub cluster_secret: Option<String>,
    /// Maximum gRPC message size for cross-node HLS relay calls.
    pub grpc_max_message_size_bytes: usize,
    /// Whether cross-node HLS relay calls negotiate gzip compression.
    pub grpc_compression_enabled: bool,
    /// Maximum memory (in megabytes) for the GOP cache per stream.
    /// 0 means use the built-in default (500 MB).
    pub gop_cache_max_memory_mb: u64,
    /// Maximum FLV tag data size accepted from external HTTP-FLV sources.
    pub max_flv_tag_size_bytes: usize,
    /// Advertised cluster listener address of this node for cross-node proxying.
    /// Used by `PublisherManager` for re-registration after `StreamHub` restart.
    pub cluster_address: String,
    /// Maximum memory (in megabytes) for in-memory HLS segment storage.
    /// 0 means use the built-in default (512 MB).
    pub hls_memory_max_mb: u64,
    /// HLS segment storage backend.
    pub hls_storage_backend: HlsStorageBackend,
    /// Base path for file-backed HLS storage.
    pub hls_storage_path: String,
    /// S3-compatible object storage settings for the S3 backend.
    pub hls_s3: HlsS3Options,
    /// Global SSRF policy for outbound livestream pull requests.
    pub ssrf_guard: SsrfGuard,
    /// WHIP/WHEP peer and session limits.
    pub webrtc_session: WebRtcSessionConfig,
    /// The SRT listener, which takes publishers on one UDP socket. `None`
    /// keeps SRT off.
    pub srt: Option<synctv_xiu::srt::config::SrtConfig>,
    /// Live transcode settings (quality rungs), disabled by default.
    pub transcode: crate::livestream::transcode::TranscodeConfig,
}

fn build_hls_storage(config: &LivestreamConfig) -> StreamResult<Arc<dyn HlsStorage>> {
    match config.hls_storage_backend {
        HlsStorageBackend::File | HlsStorageBackend::SharedFile => {
            let path = config.hls_storage_path.trim();
            if path.is_empty() {
                return Err(crate::error::StreamError::InvalidState(
                    "hls_storage_backend=file/shared_file requires a non-empty hls_storage_path"
                        .to_string(),
                ));
            }

            info!(
                hls_storage_path = %path,
                hls_storage_backend = ?config.hls_storage_backend,
                "HLS storage backend: filesystem"
            );
            Ok(Arc::new(FileStorage::new(path)))
        }
        HlsStorageBackend::S3 => {
            let s3 = &config.hls_s3;
            let storage = S3Storage::new(S3Config {
                endpoint: s3.endpoint.clone(),
                access_key_id: s3.access_key_id.clone(),
                secret_access_key: s3.secret_access_key.clone(),
                bucket: s3.bucket.clone(),
                region: s3.region.clone(),
                base_path: s3.base_path.clone(),
                public_url_prefix: String::new(),
                presign_expires_in: 3600,
            })
            .map_err(|error| {
                crate::error::StreamError::InvalidState(format!(
                    "failed to initialize HLS S3 storage: {error}"
                ))
            })?;

            info!(
                endpoint = %s3.endpoint,
                bucket = %s3.bucket,
                base_path = %s3.base_path,
                "HLS storage backend: S3-compatible object storage"
            );
            Ok(Arc::new(storage))
        }
        HlsStorageBackend::Memory => {
            let storage: Arc<dyn HlsStorage> = if config.hls_memory_max_mb > 0 {
                let max_bytes_mb = usize::try_from(config.hls_memory_max_mb).map_err(|_| {
                    crate::error::StreamError::InvalidState(format!(
                        "hls_memory_max_mb={} exceeds platform usize",
                        config.hls_memory_max_mb
                    ))
                })?;
                let max_bytes = max_bytes_mb.checked_mul(1024 * 1024).ok_or_else(|| {
                    crate::error::StreamError::InvalidState(format!(
                        "hls_memory_max_mb={} overflows byte capacity",
                        config.hls_memory_max_mb
                    ))
                })?;
                info!(
                    "HLS memory storage max set to {} MB",
                    config.hls_memory_max_mb,
                );
                Arc::new(MemoryStorage::with_limits(max_bytes, 0))
            } else {
                Arc::new(MemoryStorage::new())
            };

            if config.distributed_enabled {
                warn!(
                    "HLS storage is using in-memory backend in cluster mode. \
                     Each segment request will require gRPC proxy to the publisher node. \
                     Use shared_file or S3 storage for production multi-replica HLS."
                );
            }

            Ok(storage)
        }
    }
}

/// Handle returned by [`LivestreamServer::start`].
///
/// Owns the spawned tasks (`StreamHub` event loop, RTMP server, HLS remuxer,
/// `PublisherManager`) and exposes the shared infrastructure components.
pub struct LivestreamHandle {
    pub infrastructure: Arc<LiveStreamingInfrastructure>,
    pub(crate) pull_manager: Arc<PullStreamManager>,
    hub_handle: JoinHandle<()>,
    hub_cycle_tasks: Arc<tokio::sync::Mutex<HubCycleTasks>>,
    hls_remuxer_handle: JoinHandle<()>,
    publisher_manager: Arc<PublisherManager>,
    publisher_manager_handle: JoinHandle<()>,
    /// Inner re-registration task spawned inside `publisher_manager_handle`.
    /// Must be tracked separately to prevent task leaks on shutdown.
    reregister_task_handle: JoinHandle<()>,
    /// Cancellation token for the inner re-registration task.
    reregister_cancel_token: CancellationToken,
    hls_shutdown_token: CancellationToken,
    /// HLS segment cleanup task handle.
    /// Must be tracked to prevent task leaks when `LivestreamHandle` is dropped.
    hls_cleanup_handle: JoinHandle<()>,
    #[cfg(test)]
    hub_failure_tx: mpsc::UnboundedSender<()>,
    #[cfg(test)]
    hub_restart_count: Arc<AtomicU32>,
}

impl LivestreamHandle {
    fn spawn_force_cleanup(&self) {
        let hub_cycle_tasks = Arc::clone(&self.hub_cycle_tasks);
        let pull_manager = Arc::clone(&self.pull_manager);
        let external_publish_manager = Arc::clone(&self.infrastructure.external_publish_manager);
        let webrtc_session_manager = Arc::clone(&self.infrastructure.webrtc_session_manager);
        let publisher_manager = Arc::clone(&self.publisher_manager);
        let registry = Arc::clone(&self.infrastructure.registry);
        let node_id = self.infrastructure.local_node_id.clone();
        if crate::util::try_spawn(async move {
            publisher_manager
                .shutdown_maintenance(std::time::Duration::from_millis(200))
                .await;
            hub_cycle_tasks.lock().await.shutdown().await;
            webrtc_session_manager.shutdown().await;
            pull_manager.stop_all().await;
            external_publish_manager.stop_all().await;
            if !node_id.is_empty()
                && let Err(error) = registry
                    .deactivate_all_generations_for_node_preserving_hls(&node_id)
                    .await
                {
                    warn!(node_id = %node_id, %error, "Failed to preserve local HLS generations during force shutdown");
                }
        })
        .is_none()
        {
            warn!("No Tokio runtime available for managed stream force cleanup");
        }
    }

    async fn cleanup_local_publishers_on_shutdown(&self) {
        if self.infrastructure.local_node_id.is_empty() {
            self.infrastructure.user_stream_tracker.clear();
            return;
        }

        match self
            .infrastructure
            .registry
            .deactivate_all_generations_for_node_preserving_hls(&self.infrastructure.local_node_id)
            .await
        {
            Err(e) => {
                warn!(
                    node_id = %self.infrastructure.local_node_id,
                    error = %e,
                    "Failed to cleanup local publisher registrations during shutdown"
                );
            }
            _ => {
                info!(
                    node_id = %self.infrastructure.local_node_id,
                    "Cleaned up local publisher registrations during shutdown"
                );
            }
        }

        self.infrastructure.user_stream_tracker.clear();
    }

    /// Abort all spawned tasks in reverse startup order.
    ///
    /// This is a fast shutdown that immediately aborts all tasks.
    /// For graceful shutdown that waits for tasks to complete, use `shutdown_graceful`.
    pub fn shutdown(&self) {
        self.spawn_force_cleanup();
        // Cancel the inner re-registration task first
        self.reregister_cancel_token.cancel();
        self.reregister_task_handle.abort();
        self.publisher_manager_handle.abort();
        if let Some(manager) = self.infrastructure.transcode_manager() {
            manager.stop();
        }
        // Cancel HLS tasks (remuxer and cleanup)
        self.hls_shutdown_token.cancel();
        self.hls_cleanup_handle.abort();
        self.hls_remuxer_handle.abort();
        self.hub_handle.abort();
        self.infrastructure.user_stream_tracker.clear();
    }

    /// Shutdown all spawned tasks.
    ///
    /// Tasks with cancellation tokens (HLS remuxer, re-registration task) are signaled
    /// gracefully first, then waited on with a timeout. Other tasks (cleanup loops,
    /// publisher manager event loop, `StreamHub`) are aborted directly since they lack
    /// graceful shutdown signals.
    ///
    /// # Arguments
    /// * `timeout_secs` - Maximum seconds to wait for graceful tasks to complete
    ///   before falling back to abort.
    ///
    /// # Returns
    /// `true` if all token-based tasks shut down within the timeout,
    /// `false` if any had to be force-aborted.
    pub async fn shutdown_graceful(&mut self, timeout_secs: u64) -> bool {
        use tokio::time::Duration;
        let timeout_duration = Duration::from_secs(timeout_secs);
        let shutdown_deadline = tokio::time::Instant::now() + timeout_duration;
        let mut all_graceful = true;

        // Stop admission and producers before retiring registry routes. HLS
        // handlers need the publication teardown event to flush their final
        // segment and emit ENDLIST.
        info!("Starting shutdown of livestream components...");

        // 1. Stop lease refresh before stopping any source.
        self.reregister_cancel_token.cancel();
        if join_task_with_deadline(
            "re-registration task",
            &mut self.reregister_task_handle,
            shutdown_deadline,
        )
        .await
        {
            info!("Re-registration task stopped gracefully");
        } else {
            all_graceful = false;
        }

        // 2. Stop RTMP sessions so direct publishers emit UnPublish while the
        // StreamHub and HLS remuxer are still alive.
        if !self
            .hub_cycle_tasks
            .lock()
            .await
            .shutdown_graceful(
                shutdown_deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await
        {
            all_graceful = false;
        }

        // 3. Stop all managed stream pools to prevent zombie streams.
        info!("Stopping all WebRTC sessions...");
        self.infrastructure.webrtc_session_manager.shutdown().await;
        info!("All WebRTC sessions stopped");

        info!("Stopping all managed pull streams...");
        self.pull_manager.stop_all().await;
        info!("All managed pull streams stopped");

        info!("Stopping all managed external publish streams...");
        self.infrastructure
            .external_publish_manager
            .stop_all()
            .await;
        info!("All managed external publish streams stopped");

        // 4. Stop the maintenance worker before aborting the broadcast loop.
        self.publisher_manager
            .shutdown_maintenance(
                shutdown_deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await;

        // 5. Abort publisher manager event loop after maintenance has stopped.
        abort_and_log_join("publisher manager", &mut self.publisher_manager_handle).await;
        info!("Publisher manager stopped");

        // Let transcode publishers release their registrations while the hub is live.
        if let Some(manager) = self.infrastructure.transcode_manager()
            && tokio::time::timeout_at(shutdown_deadline, manager.shutdown())
                .await
                .is_err()
        {
            warn!("Timed out waiting for transcode tasks");
            all_graceful = false;
        }

        // 6. Stop HLS tasks gracefully. The remuxer requests generation-aware
        // UnPublish events and waits for handlers to flush.
        self.hls_shutdown_token.cancel();
        if join_task_with_deadline(
            "HLS remuxer",
            &mut self.hls_remuxer_handle,
            shutdown_deadline,
        )
        .await
        {
            info!("HLS remuxer stopped gracefully");
        } else {
            all_graceful = false;
        }

        // Await HLS cleanup task during graceful shutdown.
        if join_task_with_deadline(
            "HLS cleanup task",
            &mut self.hls_cleanup_handle,
            shutdown_deadline,
        )
        .await
        {
            info!("HLS cleanup task stopped gracefully");
        } else {
            all_graceful = false;
        }

        // 7. Abort the StreamHub event loop after HLS has drained.
        abort_and_log_join("StreamHub", &mut self.hub_handle).await;
        info!("StreamHub stopped");

        // Keep ended generations routable for HLS grace-period readers. The
        // registry cleanup task removes them after the retained playlist window.
        self.cleanup_local_publishers_on_shutdown().await;

        if all_graceful {
            info!("Shutdown completed successfully");
        } else {
            warn!("Shutdown completed with some force-aborted tasks");
        }

        all_graceful
    }

    /// Force shutdown with a short, ordered drain window. This path is used when
    /// the process-wide graceful budget has already expired; it still gives HLS
    /// handlers a chance to consume UnPublish and mark the final playlist before
    /// aborting the remaining tasks.
    pub async fn shutdown_force(&mut self) {
        use tokio::time::{Duration, timeout};

        self.reregister_cancel_token.cancel();
        if timeout(Duration::from_millis(100), &mut self.reregister_task_handle)
            .await
            .is_err()
        {
            abort_and_log_join("re-registration task", &mut self.reregister_task_handle).await;
        }

        let hub_cycle_shutdown = async {
            self.hub_cycle_tasks.lock().await.shutdown().await;
        };
        let _ = timeout(Duration::from_millis(100), hub_cycle_shutdown).await;

        let pull_manager = Arc::clone(&self.pull_manager);
        let external_publish_manager = Arc::clone(&self.infrastructure.external_publish_manager);
        let webrtc_session_manager = Arc::clone(&self.infrastructure.webrtc_session_manager);
        let (webrtc_result, pull_result, external_result) = tokio::join!(
            timeout(
                Duration::from_millis(200),
                webrtc_session_manager.shutdown()
            ),
            timeout(Duration::from_millis(200), pull_manager.stop_all()),
            timeout(
                Duration::from_millis(200),
                external_publish_manager.stop_all()
            ),
        );
        if webrtc_result.is_err() {
            warn!("Force shutdown timed out stopping WebRTC sessions");
        }
        if pull_result.is_err() {
            warn!("Force shutdown timed out stopping managed pull streams");
        }
        if external_result.is_err() {
            warn!("Force shutdown timed out stopping managed external streams");
        }

        self.publisher_manager
            .shutdown_maintenance(Duration::from_millis(200))
            .await;
        abort_and_log_join("publisher manager", &mut self.publisher_manager_handle).await;
        if let Some(manager) = self.infrastructure.transcode_manager()
            && timeout(Duration::from_millis(200), manager.shutdown())
                .await
                .is_err()
        {
            warn!("Force shutdown timed out waiting for transcode tasks");
        }

        self.hls_shutdown_token.cancel();
        if timeout(Duration::from_millis(300), &mut self.hls_remuxer_handle)
            .await
            .is_err()
        {
            warn!("Force shutdown timed out waiting for HLS finalization");
            abort_and_log_join("HLS remuxer", &mut self.hls_remuxer_handle).await;
        }
        abort_and_log_join("HLS cleanup task", &mut self.hls_cleanup_handle).await;
        abort_and_log_join("StreamHub", &mut self.hub_handle).await;

        self.cleanup_local_publishers_on_shutdown().await;
    }
}

impl Drop for LivestreamHandle {
    /// Clean up all background tasks when the handle is dropped.
    ///
    /// This ensures that even if the caller forgets to call `shutdown()` or
    /// `shutdown_graceful()`, cancellation tokens are cancelled and background
    /// task handles are aborted.
    fn drop(&mut self) {
        self.spawn_force_cleanup();
        if let Some(manager) = self.infrastructure.transcode_manager() {
            manager.stop();
        }
        // Cancel all cancellation tokens to signal tasks to exit
        self.reregister_cancel_token.cancel();
        self.hls_shutdown_token.cancel();
        self.publisher_manager.cancel_maintenance();

        // Abort all task handles to ensure they terminate immediately
        // (in case they don't respond to cancellation tokens)
        self.reregister_task_handle.abort();
        self.publisher_manager_handle.abort();
        self.hls_cleanup_handle.abort();
        self.hls_remuxer_handle.abort();
        self.hub_handle.abort();
        self.infrastructure.user_stream_tracker.clear();
    }
}

pub struct LivestreamServer {
    config: LivestreamConfig,
    publisher_registry: Arc<dyn StreamRegistryTrait>,
    user_stream_tracker: Arc<StreamTracker>,
    auth: Option<Arc<dyn AuthCallback>>,
    hls_cleanup_leader: Arc<dyn LeaderCheck>,
    /// Pre-bound RTMP listener for early port conflict detection.
    rtmp_listener: Option<tokio::net::TcpListener>,
    /// Pre-bound SRT socket for early port conflict detection.
    srt_socket: Option<tokio::net::UdpSocket>,
    /// Shared flag to reject publications during StreamHub restart.
    /// Created early so it can be shared with auth callback before start().
    is_restarting_flag: Arc<AtomicBool>,
    lifecycle_tx: Option<mpsc::Sender<crate::relay::StreamLifecycleEvent>>,
    /// The verdicts of the cluster on its nodes: they let a source be pulled
    /// here again when the node that pulled it for the cluster went away.
    node_verdicts: Option<std::sync::Arc<dyn crate::relay::NodeVerdicts>>,
    publisher_control: PublisherControlHandle,
    publisher_maintenance_rx: mpsc::Receiver<PublisherMaintenanceCommand>,
}

impl LivestreamServer {
    pub fn new(
        config: LivestreamConfig,
        publisher_registry: Arc<dyn StreamRegistryTrait>,
        user_stream_tracker: Arc<StreamTracker>,
    ) -> Self {
        let (publisher_control, publisher_maintenance_rx) = PublisherControlHandle::channel();
        Self {
            config,
            publisher_registry,
            user_stream_tracker,
            auth: None,
            hls_cleanup_leader: Arc::new(synctv_core::service::AlwaysLeader),
            rtmp_listener: None,
            srt_socket: None,
            is_restarting_flag: Arc::new(AtomicBool::new(false)),
            lifecycle_tx: None,
            node_verdicts: None,
            publisher_control,
            publisher_maintenance_rx,
        }
    }

    /// Give the server what the cluster says about its nodes: a source that a
    /// node the cluster reports gone pulled for the cluster is pulled here
    /// when a viewer of this node asks for it.
    #[must_use]
    pub fn with_node_verdicts(
        mut self,
        verdicts: std::sync::Arc<dyn crate::relay::NodeVerdicts>,
    ) -> Self {
        self.node_verdicts = Some(verdicts);
        self
    }

    /// Use a pre-bound TCP listener for RTMP instead of binding internally.
    /// This allows early port conflict detection before spawning the server.
    #[must_use]
    pub fn with_rtmp_listener(mut self, listener: tokio::net::TcpListener) -> Self {
        self.rtmp_listener = Some(listener);
        self
    }

    /// Use a pre-bound UDP socket for SRT instead of binding internally.
    /// This allows early port conflict detection before spawning the server.
    #[must_use]
    pub fn with_srt_socket(mut self, socket: Option<tokio::net::UdpSocket>) -> Self {
        self.srt_socket = socket;
        self
    }

    /// Set RTMP auth callback
    #[must_use]
    pub fn with_auth(mut self, auth: Arc<dyn AuthCallback>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Deliver committed publisher readiness transitions to the application layer.
    #[must_use]
    pub fn with_lifecycle_sender(
        mut self,
        lifecycle_tx: mpsc::Sender<crate::relay::StreamLifecycleEvent>,
    ) -> Self {
        self.lifecycle_tx = Some(lifecycle_tx);
        self
    }

    /// Set the leader check used for shared HLS storage cleanup.
    ///
    /// Only `shared_file` and `s3` use this gate. Local `file` and `memory`
    /// backends still clean on every replica because their data is per-process
    /// or per-node.
    #[must_use]
    pub fn with_hls_cleanup_leader(mut self, leader_check: Arc<dyn LeaderCheck>) -> Self {
        self.hls_cleanup_leader = leader_check;
        self
    }

    /// Get a clone of the is_restarting flag for sharing with auth callback.
    /// This allows external auth implementations to check if StreamHub is restarting
    /// and reject new publications during the restart window.
    #[must_use]
    pub fn restarting_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_restarting_flag)
    }

    /// Return a reliable control handle for generation-fenced publisher stops.
    #[must_use]
    pub fn publisher_control_handle(&self) -> PublisherControlHandle {
        self.publisher_control.clone()
    }

    /// Start the entire livestream infrastructure.
    ///
    /// Creates `StreamHub`, RTMP server, HLS remuxer, `PullStreamManager`,
    /// `ExternalPublishManager`, `PublisherManager`, and `LiveStreamingInfrastructure`.
    /// Returns a handle with public components.
    pub fn start(self) -> StreamResult<LivestreamHandle> {
        let local_node_id = self.config.node_id.clone();
        if local_node_id.is_empty() {
            return Err(crate::error::StreamError::InvalidState(
                "livestream node_id is required: empty node_id causes stream ownership confusion. \
                 Set node_id in the livestream config."
                    .to_string(),
            ));
        }

        // Build all fallible local resources before spawning background tasks.
        // This keeps start() transactional: validation failures cannot leave an
        // RTMP/StreamHub/HLS task running without a returned handle to shut it down.
        let hls_storage = build_hls_storage(&self.config)?;

        // Fail fast on an invalid transcode section instead of discovering it
        // per stream at runtime.
        if self.config.transcode.enabled {
            let problems = self.config.transcode.validate();
            if !problems.is_empty() {
                return Err(crate::error::StreamError::InvalidState(format!(
                    "invalid livestream.transcode configuration: {}",
                    problems.join("; ")
                )));
            }
        }

        // 1. Create StreamHub channels and hub (bounded to prevent OOM under load)
        let (event_sender, event_receiver) =
            mpsc::channel(synctv_xiu::streamhub::define::STREAM_HUB_EVENT_CHANNEL_CAPACITY);
        let is_restarting_flag = Arc::clone(&self.is_restarting_flag);
        let mut publisher_manager = PublisherManager::with_restarting_flag_and_control(
            self.publisher_registry.clone(),
            self.config.node_id.clone(),
            event_sender.clone(),
            Arc::clone(&is_restarting_flag),
            self.publisher_control,
            self.publisher_maintenance_rx,
        )
        .with_cluster_address(self.config.cluster_address.clone());
        if let Some(lifecycle_tx) = self.lifecycle_tx {
            publisher_manager = publisher_manager.with_lifecycle_sender(lifecycle_tx);
        }
        let publisher_manager = Arc::new(publisher_manager);
        let activity_pm = Arc::clone(&publisher_manager);
        let activity_callback: synctv_xiu::streamhub::define::PublisherActivityCallback =
            Arc::new(move |room_id: &str, media_id: &str, generation_id| {
                activity_pm.record_publisher_activity(room_id, media_id, generation_id);
            });
        let mut streams_hub = StreamsHub::new(event_sender.clone(), event_receiver)
            .with_publisher_activity_callback(activity_callback);

        let external_publish_manager = Arc::new(
            ExternalPublishManager::with_timeouts(
                self.publisher_registry.clone(),
                local_node_id.clone(),
                self.config.cluster_address.clone(),
                event_sender.clone(),
                self.config.ssrf_guard.clone(),
                self.config.cleanup_check_interval_seconds,
                self.config.stream_timeout_seconds,
            )?
            .with_max_flv_tag_size_bytes(self.config.max_flv_tag_size_bytes)
            .with_webrtc_config(self.config.webrtc_session.peer.clone()),
        );
        let webrtc_session_manager = Arc::new(
            WebRtcSessionManager::new(
                event_sender.clone(),
                self.auth.clone(),
                self.config.webrtc_session.clone(),
            )
            .with_session_directory(
                self.publisher_registry.clone(),
                local_node_id.clone(),
                self.config.cluster_address.clone(),
            ),
        );

        // Create a shared gRPC connection pool for HlsProxy and PullStreamManager
        // to avoid redundant HTTP/2 connections to the same publisher nodes.
        let shared_grpc_pool = crate::grpc::GrpcConnectionPool::with_defaults();

        let hls_proxy =
            crate::grpc::HlsProxyClient::with_defaults(self.config.cluster_secret.clone())
                .with_grpc_max_message_size(self.config.grpc_max_message_size_bytes)
                .with_grpc_compression(self.config.grpc_compression_enabled)
                .with_connection_pool(shared_grpc_pool.clone());

        let webrtc_session_router =
            crate::grpc::WebRtcSessionRouter::with_defaults(self.config.cluster_secret.clone())
                .with_grpc_max_message_size(self.config.grpc_max_message_size_bytes)
                .with_grpc_compression(self.config.grpc_compression_enabled)
                .with_connection_pool(shared_grpc_pool.clone());

        let pull_manager = Arc::new(
            PullStreamManager::with_timeouts(
                self.publisher_registry.clone(),
                event_sender.clone(),
                self.config.cleanup_check_interval_seconds,
                self.config.stream_timeout_seconds,
            )
            .with_connection_pool(shared_grpc_pool.clone())
            .with_grpc_max_message_size(self.config.grpc_max_message_size_bytes)
            .with_grpc_compression(self.config.grpc_compression_enabled)
            .with_cluster_secret(self.config.cluster_secret.clone()),
        );

        // Create a long-lived external broadcast channel that survives StreamHub restarts.
        // The StreamHub's internal broadcast channel is recreated on each restart, which
        // would leave existing receivers (PublisherManager, HLS remuxer) stale.
        // Instead, we subscribe to the internal broadcast and forward events to this
        // external channel on each hub (re)start cycle.
        let (external_broadcast_tx, _) =
            tokio::sync::broadcast::channel::<synctv_xiu::streamhub::define::BroadcastEvent>(1000);
        // The hub supervision task below takes the sender; keep a clone for
        // late subscribers (transcode lifecycle watcher).
        let external_broadcast_tx_for_transcode = external_broadcast_tx.clone();
        let broadcast_receiver = external_broadcast_tx.subscribe();
        let hls_broadcast_receiver = external_broadcast_tx.subscribe();
        let hls_hub_event_sender = streams_hub.get_hub_event_sender();

        // Clone registry for cleanup on StreamHub restart
        let registry_for_cleanup = self.publisher_registry.clone();
        let node_id_for_cleanup = self.config.node_id.clone();
        // Clone user_stream_tracker for cleanup on StreamHub restart
        // This ensures stale local entries are cleared when Redis entries are cleaned
        let user_stream_tracker_for_cleanup = self.user_stream_tracker.clone();
        // Request channel used by the StreamHub restart loop to ask
        // PublisherManager to re-register tracked publishers. Each request
        // carries an ack so the restart loop owns the restarting flag lifetime.
        let (reregister_tx, mut reregister_rx) =
            mpsc::channel::<ReregisterRequest>(HUB_MAX_RESTARTS as usize);
        // Shared flag to suppress silent-publisher detection during StreamHub restart.
        // Set before cleanup begins, cleared after re-registration completes.
        // Also checked by auth callback (via restarting_flag()) to reject new publications.
        // Use the flag created in LivestreamServer::new so it can be shared with auth.
        // Mutex to serialize restart operations and prevent race conditions.
        // This ensures only one restart flow executes at a time, preventing:
        // - Corrupted state from parallel cleanup_all_generations_for_node calls
        // - Lost re-registration signals
        // - Inconsistent is_restarting flag state
        let restart_mutex = Arc::new(Mutex::new(()));
        // Compute per-stream GOP cache memory limit from config (0 means use default).
        let per_stream_max_bytes: Option<usize> = if self.config.gop_cache_max_memory_mb > 0 {
            let max_bytes_mb =
                usize::try_from(self.config.gop_cache_max_memory_mb).map_err(|_| {
                    crate::error::StreamError::InvalidState(format!(
                        "gop_cache_max_memory_mb={} exceeds platform usize",
                        self.config.gop_cache_max_memory_mb
                    ))
                })?;
            let max_bytes = max_bytes_mb.checked_mul(1024 * 1024).ok_or_else(|| {
                crate::error::StreamError::InvalidState(format!(
                    "gop_cache_max_memory_mb={} overflows byte capacity",
                    self.config.gop_cache_max_memory_mb
                ))
            })?;
            info!(
                "GOP cache max memory set to {} MB per stream",
                self.config.gop_cache_max_memory_mb,
            );
            Some(max_bytes)
        } else {
            None
        };

        // RTMP server config -- cloned into the hub restart loop so we can
        // recreate the RTMP server with a fresh CancellationToken on each cycle.
        let rtmp_address = self.config.rtmp_address.clone();
        let rtmp_gop_cache_size = self.config.gop_cache_size;
        let rtmp_auth = self.auth.clone();
        let rtmp_event_sender = event_sender.clone();
        let reregister_tx_for_hub = reregister_tx.clone();
        let is_restarting_for_hub = Arc::clone(&is_restarting_flag);
        let restart_mutex_for_hub = Arc::clone(&restart_mutex);
        let pull_manager_for_hub = Arc::clone(&pull_manager);
        let external_publish_manager_for_hub = Arc::clone(&external_publish_manager);
        // Pre-bound listener for first cycle (enables early port conflict detection)
        let rtmp_listener = self.rtmp_listener;
        let srt_config = self.config.srt.clone();
        let srt_gop_cache_size = self.config.gop_cache_size;
        let srt_socket = self.srt_socket;
        let hub_cycle_tasks = Arc::new(tokio::sync::Mutex::new(HubCycleTasks::new()));
        let hub_cycle_tasks_for_hub = Arc::clone(&hub_cycle_tasks);
        #[cfg(test)]
        let (hub_failure_tx, mut hub_failure_rx) = mpsc::unbounded_channel::<()>();
        #[cfg(test)]
        let hub_restart_count = Arc::new(AtomicU32::new(0));
        #[cfg(test)]
        let hub_restart_count_for_hub = Arc::clone(&hub_restart_count);

        // 2. Spawn StreamHub event loop with automatic recovery
        let hub_handle = tokio::spawn(async move {
            const INITIAL_BACKOFF_SECS: u64 = 1;
            const MAX_BACKOFF_SECS: u64 = 30;

            let mut restart_count: u32 = 0;
            // Pre-bound listener for first cycle only (enables early port conflict detection)
            let mut first_cycle_listener = rtmp_listener;
            let mut first_cycle_srt_socket = srt_socket;

            loop {
                // Subscribe to the hub's internal broadcast and forward to the
                // external channel. A new subscription is needed on each restart
                // because the hub recreates its internal broadcast::Sender.
                let mut internal_rx = streams_hub.get_client_event_consumer();
                let ext_tx = external_broadcast_tx.clone();
                // The forwarder shares the RTMP cycle token so it can be
                // joined before the StreamHub itself is aborted.
                let rtmp_session_token = CancellationToken::new();
                let forwarder_cancel = rtmp_session_token.clone();
                let forwarder_handle = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            biased;
                            () = forwarder_cancel.cancelled() => break,
                            event = internal_rx.recv() => match event {
                            Ok(event) => {
                                // Best-effort forward; if no external receivers, that's fine
                                if ext_tx.send(event).is_err() {
                                    tracing::debug!(
                                        "internal-to-external broadcast forwarder has no receivers"
                                    );
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                warn!(
                                    "Internal-to-external broadcast forwarder lagged by {n} events"
                                );
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                break;
                            }
                            }
                        }
                    }
                });

                // Create a fresh cancellation token and RTMP server for each cycle.
                // CancellationToken is single-use: once cancelled it stays cancelled,
                // so we must create a new one on every restart to keep the RTMP server
                // functional.
                let stream_callbacks = synctv_xiu::rtmp::callbacks::StreamEventCallbacks {
                    on_publisher_start: Some(Arc::new(|| {
                        synctv_core::metrics::livestream::LIVESTREAM_ACTIVE_PUBLISHERS.inc();
                    })),
                    on_publisher_stop: Some(Arc::new(|| {
                        synctv_core::metrics::livestream::LIVESTREAM_ACTIVE_PUBLISHERS.dec();
                    })),
                    on_viewer_join: Some(Arc::new(|| {
                        synctv_core::metrics::livestream::LIVESTREAM_ACTIVE_VIEWERS.inc();
                    })),
                    on_viewer_leave: Some(Arc::new(|| {
                        synctv_core::metrics::livestream::LIVESTREAM_ACTIVE_VIEWERS.dec();
                    })),
                };
                let mut rtmp_server = synctv_xiu::rtmp::server::RtmpServer::new(
                    rtmp_address.clone(),
                    rtmp_event_sender.clone(),
                    rtmp_gop_cache_size,
                    rtmp_auth.clone(),
                    per_stream_max_bytes,
                )
                .with_callbacks(stream_callbacks.clone())
                .with_cancellation_token(&rtmp_session_token.clone());

                // Use pre-bound listener on first cycle for early port conflict detection.
                // On subsequent cycles (after StreamHub restart), the RTMP server binds internally.
                if let Some(listener) = first_cycle_listener.take() {
                    rtmp_server = rtmp_server.with_listener(listener);
                }

                let rtmp_handle = tokio::spawn(async move {
                    if let Err(e) = rtmp_server.run().await {
                        error!("RTMP server error: {}", e);
                    }
                });

                // The SRT listener takes publishers through the same
                // authenticator and stops with the RTMP server of the cycle.
                let srt_handle = srt_config.clone().map(|config| {
                    let mut server = synctv_xiu::srt::server::SrtServer::new(
                        config,
                        rtmp_event_sender.clone(),
                        srt_gop_cache_size,
                        rtmp_auth.clone(),
                        per_stream_max_bytes,
                    )
                    .with_callbacks(stream_callbacks.clone())
                    .with_cancellation_token(&rtmp_session_token);
                    if let Some(socket) = first_cycle_srt_socket.take() {
                        server = server.with_socket(socket);
                    }
                    tokio::spawn(async move {
                        if let Err(e) = server.run().await {
                            error!("SRT server error: {}", e);
                        }
                    })
                });
                hub_cycle_tasks_for_hub
                    .lock()
                    .await
                    .replace(
                        rtmp_session_token.clone(),
                        rtmp_handle,
                        srt_handle,
                        forwarder_handle,
                    )
                    .await;

                info!("Starting StreamHub event loop...");
                #[cfg(test)]
                let run_result = tokio::select! {
                    result = streams_hub.run() => result,
                    Some(()) = hub_failure_rx.recv() => {
                        Err("injected StreamHub failure".to_string())
                    }
                };
                #[cfg(not(test))]
                let run_result = streams_hub.run().await;

                // Hub exited -- stop the RTMP server and forwarder for this cycle
                hub_cycle_tasks_for_hub.lock().await.shutdown().await;

                // Aborted sessions may not call their stop callbacks, leaving
                // gauges permanently inflated. Reset to 0 since all sessions
                // are terminated on restart.
                synctv_core::metrics::livestream::LIVESTREAM_ACTIVE_PUBLISHERS.set(0);
                synctv_core::metrics::livestream::LIVESTREAM_ACTIVE_VIEWERS.set(0);

                restart_count += 1;
                #[cfg(test)]
                hub_restart_count_for_hub.store(restart_count, Ordering::Release);

                // Record restart metrics with exit reason
                let reason = match &run_result {
                    Ok(()) => "channel_closed",
                    Err(_) => "panic",
                };
                synctv_core::metrics::streamhub::STREAMHUB_RESTARTS_TOTAL
                    .with_label_values(&[reason])
                    .inc();

                warn!(
                    restart_count,
                    max_restarts = HUB_MAX_RESTARTS,
                    reason,
                    "StreamHub event loop exited unexpectedly, cleaning up local state before restart..."
                );

                info!("Cancelled all active RTMP sessions due to StreamHub restart");

                // Acquire the restart mutex to serialize cleanup operations.
                // This prevents race conditions when multiple restarts happen in quick succession:
                // - Prevents parallel cleanup_all_generations_for_node calls
                // - Ensures is_restarting flag state is consistent
                // - Serializes re-registration notifications
                let _restart_guard = restart_mutex_for_hub.lock().await;

                // Set the restarting flag BEFORE cleanup to suppress silent-publisher
                // detection during the restart window. This prevents false cleanup of
                // publishers that are temporarily missing from Redis during the
                // cleanup -> re-register cycle.
                // Also checked by the application RTMP auth callback to reject new publications.
                is_restarting_for_hub.store(true, Ordering::Release);

                info!("StreamHub restart: stopping all managed pull streams...");
                pull_manager_for_hub.stop_all().await;
                info!("StreamHub restart: stopping all managed external publish streams...");
                external_publish_manager_for_hub.stop_all().await;
                info!("StreamHub restart: all managed streams stopped");

                // Clean up all local publisher registrations from Redis
                // This ensures stale state doesn't persist after restart
                if let Err(e) = registry_for_cleanup
                    .cleanup_all_generations_for_node(&node_id_for_cleanup)
                    .await
                {
                    error!("Failed to cleanup publishers on StreamHub restart: {}", e);
                }

                // Clear the local user_stream_tracker to remove stale entries
                // After Redis cleanup, the tracker entries no longer have corresponding
                // publishers in Redis, so they must be cleared to prevent incorrect lookups
                user_stream_tracker_for_cleanup.clear();

                // Re-register all active publishers immediately. The restart loop
                // waits for completion and then clears the shared restart guard,
                // so publication blocking is not owned by a detached background task.
                request_publisher_reregistration(
                    &reregister_tx_for_hub,
                    &is_restarting_for_hub,
                    std::time::Duration::from_secs(HUB_REREGISTER_TIMEOUT_SECS),
                )
                .await;

                if restart_count >= HUB_MAX_RESTARTS {
                    error!(
                        "StreamHub has restarted {} times, giving up to avoid infinite restart loop",
                        restart_count
                    );
                    break;
                }

                let backoff_secs = INITIAL_BACKOFF_SECS
                    .saturating_mul(1u64 << (restart_count - 1).min(16))
                    .min(MAX_BACKOFF_SECS);
                info!(
                    "Waiting {} seconds before restarting StreamHub...",
                    backoff_secs
                );
                tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;

                // Mutex guard is dropped here, allowing the next restart (if any) to proceed
            }
        });

        let mut segment_manager = SegmentManager::new(hls_storage, CleanupConfig::default());
        if matches!(
            self.config.hls_storage_backend,
            HlsStorageBackend::SharedFile | HlsStorageBackend::S3
        ) {
            info!(
                hls_storage_backend = ?self.config.hls_storage_backend,
                "HLS shared storage cleanup will run only on the cluster leader"
            );
            segment_manager = segment_manager.with_cleanup_authority(Arc::new(
                LeaderCleanupAuthority::new(self.hls_cleanup_leader.clone()),
            ));
        }
        let segment_manager = Arc::new(segment_manager);
        let stream_registry: StreamRegistry = Arc::new(DashMap::new());
        let hls_shutdown_token = CancellationToken::new();

        // Start segment cleanup background task and track the handle
        let hls_cleanup_handle = segment_manager
            .clone()
            .start_cleanup_task(hls_shutdown_token.clone());

        // Create active publishers source for post-lag reconciliation in the HLS remuxer.
        let reconcile_pm = Arc::clone(&publisher_manager);
        let active_publishers_source: synctv_xiu::hls::ActivePublishersSource =
            Arc::new(move || reconcile_pm.active_publisher_streams());

        // Start the HLS remuxer
        let hls_segment_manager = segment_manager.clone();
        let hls_stream_registry = stream_registry.clone();
        let hls_cancel = hls_shutdown_token.clone();
        let hls_remuxer_handle = tokio::spawn(async move {
            let mut remuxer = CustomHlsRemuxer::new(
                hls_broadcast_receiver,
                hls_hub_event_sender,
                hls_segment_manager,
                hls_stream_registry,
                hls_cancel,
            )
            .with_active_publishers_source(active_publishers_source);

            let _relay_metrics = synctv_core::metrics::stream::track_relay(
                synctv_core::metrics::stream::RelayProtocol::Hls,
            );

            if let Err(e) = remuxer.run().await {
                error!("HLS remuxer error: {}", e);

                synctv_core::metrics::stream::record_error(
                    synctv_core::metrics::stream::RelayProtocol::Hls,
                    &e.to_string(),
                );
            }
        });

        info!("HLS remuxer started (in-process, no standalone HTTP server)");

        // Create cancellation token for the re-registration task.
        // This allows graceful shutdown to prevent task leaks.
        let reregister_cancel_token = CancellationToken::new();
        let reregister_token_clone = reregister_cancel_token.clone();

        // Spawn the re-registration task as a separate top-level task.
        // This task listens for re-registration signals from StreamHub restart.
        // Previously, this was spawned inside the publisher_manager task, causing
        // a task leak because tokio::spawn detaches child tasks.
        let reregister_task_handle = {
            let pm_for_reregister = Arc::clone(&publisher_manager);
            tokio::spawn(async move {
                loop {
                    // Use tokio::select to respond to both signals and cancellation
                    tokio::select! {
                        () = reregister_token_clone.cancelled() => {
                            // Shutdown signal received - exit cleanly
                            info!("Re-registration task received shutdown signal");
                            break;
                        }
                        request = reregister_rx.recv() => {
                            let Some(done_tx) = request else {
                                break;
                            };
                            pm_for_reregister.reregister_all_publishers().await;
                            notify_oneshot(done_tx, "publisher re-registration completion");
                        }
                    }
                }
                info!("Re-registration task exited");
            })
        };

        let publisher_manager_handle = tokio::spawn({
            let pm = Arc::clone(&publisher_manager);
            async move {
                pm.start(broadcast_receiver).await;
            }
        });

        // 8. Wire HLS proxy client (created in step 5a) into infrastructure
        // 9. Create LiveStreamingInfrastructure with HLS components wired in
        let transcode_manager = self.config.transcode.enabled.then(|| {
            let workers: Vec<std::sync::Arc<dyn crate::livestream::transcode::TranscodeWorker>> =
                self.config
                    .transcode
                    .workers
                    .iter()
                    .map(|worker| {
                        let worker: std::sync::Arc<
                            dyn crate::livestream::transcode::TranscodeWorker,
                        > = match &worker.engine {
                            crate::livestream::transcode::WorkerEngine::Ffmpeg(ffmpeg) => {
                                crate::livestream::transcode::FfmpegWorker::new(ffmpeg)
                            }
                        };
                        worker
                    })
                    .collect();
            crate::livestream::transcode::TranscodeManager::new(
                self.config.transcode.clone(),
                workers,
                self.publisher_registry.clone(),
                event_sender.clone(),
                self.config.node_id.clone(),
                self.config.cluster_address.clone(),
            )
        });
        // Reset the transcode scheduler's per-source session state on hub
        // publish lifecycle events: encoders restart the stream (a fresh
        // RTMP session with fresh `onMetaData`) to change resolution, frame
        // rate, or bitrate, and rung eligibility must follow each session's
        // own metadata instead of the previous session's.
        if let Some(manager) = &transcode_manager {
            manager.spawn_lifecycle_watcher(external_broadcast_tx_for_transcode.subscribe());
            // The viewers of this node ask the owner of a source that publishes
            // elsewhere to bring a rung of it live for them.
            manager.set_rung_starter(Arc::new(
                crate::grpc::TranscodeRungClient::with_defaults(self.config.cluster_secret.clone())
                    .with_connection_pool(shared_grpc_pool),
            ));
        }
        let mut infrastructure = LiveStreamingInfrastructure::from_parts(
            self.publisher_registry,
            event_sender,
            pull_manager.clone(),
            external_publish_manager,
            self.user_stream_tracker,
            local_node_id,
        )
        .with_segment_manager(segment_manager)
        .with_hls_stream_registry(stream_registry)
        .with_hls_storage_backend(self.config.hls_storage_backend)
        .with_hls_proxy(hls_proxy)
        .with_webrtc_session_manager(webrtc_session_manager)
        .with_webrtc_session_router(webrtc_session_router)
        .with_transcode(transcode_manager);
        if let Some(verdicts) = self.node_verdicts.clone() {
            infrastructure = infrastructure.with_node_verdicts(verdicts);
        }
        let infrastructure = Arc::new(infrastructure);

        info!(
            "Livestream infrastructure initialized, RTMP server listening on rtmp://{}",
            self.config.rtmp_address,
        );

        Ok(LivestreamHandle {
            infrastructure,
            pull_manager,
            hub_handle,
            hub_cycle_tasks,
            hls_remuxer_handle,
            publisher_manager,
            publisher_manager_handle,
            reregister_task_handle,
            reregister_cancel_token,
            hls_shutdown_token,
            hls_cleanup_handle,
            #[cfg(test)]
            hub_failure_tx,
            #[cfg(test)]
            hub_restart_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tracker::StreamTracker;
    use crate::relay::TestStreamRegistry;
    use crate::util::TEST_GENERATION_ID;
    use bytes::Bytes;
    use synctv_core_testing::RtmpPublisher;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{Duration, timeout};

    type TestResult = anyhow::Result<()>;

    fn test_error(message: impl Into<String>) -> anyhow::Error {
        anyhow::anyhow!(message.into())
    }

    struct RegistryAuth {
        registry: Arc<TestStreamRegistry>,
        user_id: String,
        cluster_address: String,
    }

    #[async_trait::async_trait]
    impl AuthCallback for RegistryAuth {
        async fn on_publish(
            &self,
            generation_id: synctv_xiu::streamhub::utils::Uuid,
            app_name: &str,
            stream_name: &str,
            _query: Option<&str>,
        ) -> Result<
            Option<synctv_xiu::rtmp::auth::AuthPublishRewrite>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            let registered = self
                .registry
                .try_activate_generation(
                    app_name,
                    stream_name,
                    "test-node",
                    &self.user_id,
                    &self.cluster_address,
                    &generation_id.to_string(),
                )
                .await?;
            if !registered {
                return Err(anyhow::anyhow!("test publisher registration already exists").into());
            }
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

    fn test_config() -> LivestreamConfig {
        LivestreamConfig {
            rtmp_address: "127.0.0.1:0".to_string(),
            gop_cache_size: 1024 * 1024,
            node_id: "test-node".to_string(),
            cleanup_check_interval_seconds: 1,
            stream_timeout_seconds: 5,
            distributed_enabled: false,
            cluster_secret: None,
            grpc_max_message_size_bytes: 16 * 1024 * 1024,
            grpc_compression_enabled: true,
            gop_cache_max_memory_mb: 0,
            max_flv_tag_size_bytes: 10 * 1024 * 1024,
            cluster_address: "127.0.0.1:0".to_string(),
            hls_memory_max_mb: 0,
            hls_storage_backend: HlsStorageBackend::Memory,
            hls_storage_path: String::new(),
            hls_s3: HlsS3Options::default(),
            ssrf_guard: SsrfGuard::strict_policy(),
            webrtc_session: WebRtcSessionConfig::default(),
            srt: None,
            transcode: crate::livestream::transcode::TranscodeConfig::default(),
        }
    }

    async fn bind_local_listener() -> anyhow::Result<(tokio::net::TcpListener, std::net::SocketAddr)>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let local_addr = listener.local_addr()?;
        Ok((listener, local_addr))
    }

    fn config_for_rtmp_addr(local_addr: std::net::SocketAddr) -> LivestreamConfig {
        let mut config = test_config();
        config.rtmp_address = local_addr.to_string();
        config
    }

    async fn connect_rtmp_handshake(
        address: std::net::SocketAddr,
    ) -> anyhow::Result<tokio::net::TcpStream> {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        let mut c0c1 = vec![0_u8; 1 + synctv_xiu::rtmp::handshake::define::RTMP_HANDSHAKE_SIZE];
        c0c1[0] = synctv_xiu::rtmp::handshake::define::RTMP_VERSION;
        stream.write_all(&c0c1).await?;

        let mut s0s1s2 =
            vec![0_u8; 1 + 2 * synctv_xiu::rtmp::handshake::define::RTMP_HANDSHAKE_SIZE];
        stream.read_exact(&mut s0s1s2).await?;
        assert_eq!(s0s1s2[0], synctv_xiu::rtmp::handshake::define::RTMP_VERSION);

        stream
            .write_all(&s0s1s2[1..=synctv_xiu::rtmp::handshake::define::RTMP_HANDSHAKE_SIZE])
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(stream)
    }

    async fn wait_for_rtmp_handshake(
        address: std::net::SocketAddr,
        max_wait: Duration,
    ) -> anyhow::Result<tokio::net::TcpStream> {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            match connect_rtmp_handshake(address).await {
                Ok(stream) => return Ok(stream),
                Err(error) if tokio::time::Instant::now() < deadline => {
                    tracing::debug!(%error, "RTMP listener has not restarted yet");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn wait_for_session_eof(stream: &mut tokio::net::TcpStream) -> anyhow::Result<()> {
        timeout(Duration::from_secs(2), async {
            let mut buffer = [0_u8; 4096];
            loop {
                if stream.read(&mut buffer).await? == 0 {
                    return Ok::<(), std::io::Error>(());
                }
            }
        })
        .await
        .map_err(|_| test_error("active RTMP session remained open"))??;
        Ok(())
    }

    async fn wait_for_restart_cleanup(
        handle: &LivestreamHandle,
        registry: &TestStreamRegistry,
        tracker: &StreamTracker,
        room_id: &str,
        media_id: &str,
    ) -> TestResult {
        timeout(Duration::from_secs(2), async {
            loop {
                let restarted = handle.hub_restart_count.load(Ordering::Acquire) >= 1;
                let registry_clean = !registry.is_stream_active(room_id, media_id).await?;
                let tracker_clean = tracker.get_stream_user(room_id, media_id).is_none();
                if restarted && registry_clean && tracker_clean {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| test_error("StreamHub restart cleanup did not complete"))??;
        Ok(())
    }

    async fn publish_test_media(
        address: std::net::SocketAddr,
        room_id: &str,
        media_id: &str,
    ) -> anyhow::Result<RtmpPublisher> {
        let mut publisher = RtmpPublisher::connect(address, room_id, media_id).await?;
        publisher.send_video(0, true).await?;
        publisher.send_audio(0).await?;
        publisher.send_video(1, true).await?;
        publisher.send_audio(1).await?;
        publisher.send_video(10_001, true).await?;
        Ok(publisher)
    }

    async fn wait_for_hls_generation(
        handle: &LivestreamHandle,
        room_id: &str,
        media_id: &str,
        previous: Option<synctv_xiu::streamhub::utils::Uuid>,
    ) -> anyhow::Result<synctv_xiu::streamhub::utils::Uuid> {
        let registry = handle
            .infrastructure
            .hls_stream_registry
            .as_ref()
            .ok_or_else(|| test_error("HLS registry is unavailable"))?;
        let stream_label = format!("{room_id}/{media_id}");
        timeout(Duration::from_secs(3), async {
            loop {
                let generation = registry.iter().find_map(|entry| {
                    let state = entry.value().read();
                    (state.app_name == room_id
                        && state.stream_name == media_id
                        && !state.playlist.segments.is_empty()
                        && previous.is_none_or(|owner| owner != state.generation_id))
                    .then_some(state.generation_id)
                });
                if let Some(generation) = generation {
                    return generation;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            test_error(format!(
                "HLS generation {stream_label} did not produce a segment"
            ))
        })
    }

    #[tokio::test]
    async fn test_build_hls_storage_uses_memory_when_shared_storage_disabled() -> TestResult {
        let dir = tempdir()?;
        let mut config = test_config();
        config.hls_storage_path = dir.path().display().to_string();

        let storage = build_hls_storage(&config)?;
        storage
            .write("room1", "media1", "seg1", Bytes::from_static(b"segment"))
            .await?;

        assert!(
            !dir.path()
                .join("room1")
                .join("media1")
                .join("seg1")
                .exists(),
            "memory storage should not create files on disk"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reregister_request_clears_restart_flag_after_ack() -> TestResult {
        let is_restarting = AtomicBool::new(true);
        let (tx, mut rx) = mpsc::channel::<ReregisterRequest>(1);

        let request = request_publisher_reregistration(
            &tx,
            &is_restarting,
            std::time::Duration::from_secs(1),
        );
        tokio::pin!(request);

        let done_tx = tokio::select! {
            done_tx = rx.recv() => done_tx.ok_or_else(|| test_error("request should be queued"))?,
            () = &mut request => return Err(test_error("re-registration request completed before ack")),
        };
        assert!(
            is_restarting.load(Ordering::Acquire),
            "restart flag must remain set until re-registration is acknowledged"
        );
        notify_oneshot(done_tx, "test re-registration acknowledgement");

        (&mut request).await;
        assert!(
            !is_restarting.load(Ordering::Acquire),
            "restart flag must be cleared after acknowledged re-registration"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reregister_request_clears_restart_flag_when_channel_closed() {
        let is_restarting = AtomicBool::new(true);
        let (tx, rx) = mpsc::channel::<ReregisterRequest>(1);
        drop(rx);

        request_publisher_reregistration(&tx, &is_restarting, std::time::Duration::from_millis(10))
            .await;

        assert!(
            !is_restarting.load(Ordering::Acquire),
            "restart flag must not stay set forever when re-registration task is unavailable"
        );
    }

    #[tokio::test]
    async fn test_reregister_request_clears_restart_flag_when_channel_full() -> TestResult {
        let is_restarting = AtomicBool::new(true);
        let (tx, _rx) = mpsc::channel::<ReregisterRequest>(1);
        let (queued_tx, _queued_rx) = oneshot::channel::<()>();
        tx.try_send(queued_tx)
            .map_err(|_| test_error("test precondition: channel should accept first request"))?;

        request_publisher_reregistration(&tx, &is_restarting, std::time::Duration::from_millis(10))
            .await;

        assert!(
            !is_restarting.load(Ordering::Acquire),
            "restart flag must not stay set forever when re-registration queue is saturated"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_build_hls_storage_uses_shared_file_backend() -> TestResult {
        let dir = tempdir()?;
        let mut config = test_config();
        config.distributed_enabled = true;
        config.cluster_secret = Some("cluster-secret".to_string());
        config.hls_storage_backend = HlsStorageBackend::SharedFile;
        config.hls_storage_path = dir.path().display().to_string();

        let storage = build_hls_storage(&config)?;
        let bucket = synctv_core::SystemClock.now().timestamp() / 60;
        let segment = format!("{bucket}_seg1");
        storage
            .write("room1", "media1", &segment, Bytes::from_static(b"segment"))
            .await?;

        assert!(
            dir.path()
                .join("segments")
                .join(bucket.to_string())
                .join("room1")
                .join("media1")
                .join(segment)
                .exists(),
            "shared storage should persist HLS segments on disk"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_cluster_secret_alone_does_not_enable_cluster_hls_semantics() -> TestResult {
        let dir = tempdir()?;
        let mut config = test_config();
        config.cluster_secret = Some("cluster-secret".to_string());
        config.hls_storage_path = dir.path().display().to_string();

        let storage = build_hls_storage(&config)?;
        storage
            .write("room1", "media1", "seg1", Bytes::from_static(b"segment"))
            .await?;

        assert!(
            !dir.path()
                .join("room1")
                .join("media1")
                .join("seg1")
                .exists(),
            "cluster_secret without distributed_enabled must remain standalone memory storage"
        );
        Ok(())
    }

    fn test_tracker() -> Arc<StreamTracker> {
        Arc::new(StreamTracker::new())
    }

    #[tokio::test]
    async fn test_reregister_task_cleanup_on_shutdown() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let server = LivestreamServer::new(test_config(), registry, test_tracker());

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.shutdown();

        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            handle.publisher_manager_handle.is_finished(),
            "publisher_manager_handle should be finished after shutdown"
        );

        assert!(
            handle.reregister_task_handle.is_finished(),
            "reregister_task_handle should be finished after shutdown - task leak detected!"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reregister_task_respects_cancellation() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let server = LivestreamServer::new(test_config(), registry, test_tracker());

        let mut handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        let result = timeout(Duration::from_secs(2), handle.shutdown_graceful(1)).await;

        assert!(
            result.is_ok(),
            "shutdown_graceful should complete within timeout"
        );

        assert!(
            handle.publisher_manager_handle.is_finished(),
            "publisher_manager_handle should be finished after graceful shutdown"
        );

        assert!(
            handle.reregister_task_handle.is_finished(),
            "reregister_task_handle should be finished after graceful shutdown"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_shutdown_graceful_cleans_local_publishers_from_registry_and_tracker() -> TestResult
    {
        let registry = Arc::new(TestStreamRegistry::new());
        let tracker = test_tracker();

        let server = LivestreamServer::new(test_config(), registry.clone(), tracker.clone());
        let mut handle = server.start()?;

        registry
            .try_activate_generation(
                "room-shutdown",
                "media-shutdown",
                "test-node",
                "user-shutdown",
                "127.0.0.1:50051",
                TEST_GENERATION_ID,
            )
            .await?;
        tracker.insert(
            "user-shutdown".to_string(),
            "room-shutdown".to_string(),
            "media-shutdown".to_string(),
        );

        let result = timeout(Duration::from_secs(2), handle.shutdown_graceful(1)).await?;
        assert!(result, "shutdown_graceful should complete cleanly");

        assert!(
            !registry
                .is_stream_active("room-shutdown", "media-shutdown")
                .await?,
            "shutdown must remove local publisher registrations from the registry"
        );
        assert!(
            tracker.get_user_streams("user-shutdown").is_empty()
                && tracker.get_room_streams("room-shutdown").is_empty()
                && tracker
                    .get_stream_user("room-shutdown", "media-shutdown")
                    .is_none(),
            "shutdown must clear local publisher tracking entries"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reregister_task_no_background_leak() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let server = LivestreamServer::new(test_config(), registry.clone(), test_tracker());

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        let count_before = registry.register_call_count();

        handle.shutdown();

        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            handle.publisher_manager_handle.is_finished(),
            "publisher_manager_handle should be finished after shutdown"
        );
        assert!(
            handle.reregister_task_handle.is_finished(),
            "reregister_task_handle should be finished after shutdown"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let count_after = registry.register_call_count();

        assert_eq!(
            count_before, count_after,
            "No new register calls should happen after shutdown"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_drop_cleans_up_tasks() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let server = LivestreamServer::new(test_config(), registry, test_tracker());

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        let publisher_finished = handle.publisher_manager_handle.is_finished();
        let reregister_finished = handle.reregister_task_handle.is_finished();

        assert!(
            !publisher_finished,
            "publisher_manager_handle should be running before drop"
        );
        assert!(
            !reregister_finished,
            "reregister_task_handle should be running before drop"
        );
        drop(handle);
        Ok(())
    }

    #[tokio::test]
    async fn test_hls_cleanup_task_terminated_on_drop() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let server = LivestreamServer::new(test_config(), registry, test_tracker());

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(
            !handle.hls_shutdown_token.is_cancelled(),
            "hls_shutdown_token should not be cancelled before drop"
        );

        drop(handle);
        Ok(())
    }

    #[test]
    fn test_livestream_handle_drop_without_runtime_does_not_panic() -> TestResult {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let runtime = tokio::runtime::Runtime::new().map_err(|err| err.to_string())?;
            let handle = runtime.block_on(async {
                let registry = Arc::new(TestStreamRegistry::new());
                let server = LivestreamServer::new(test_config(), registry, test_tracker());
                server.start().map_err(|err| err.to_string())
            });

            drop(runtime);
            drop(handle?);
            Ok::<(), String>(())
        }));

        assert!(
            result
                .map_err(|_| test_error("drop should not panic"))?
                .is_ok(),
            "LivestreamHandle::drop must not panic when runtime is already gone"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_rtmp_pre_binding_works() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let (listener, local_addr) = bind_local_listener().await?;
        let config = config_for_rtmp_addr(local_addr);

        let server =
            LivestreamServer::new(config, registry, test_tracker()).with_rtmp_listener(listener);

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn test_start_failure_on_hls_storage_validation_does_not_spawn_rtmp() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let (listener, local_addr) = bind_local_listener().await?;

        let mut config = config_for_rtmp_addr(local_addr);
        config.hls_storage_backend = HlsStorageBackend::SharedFile;
        config.hls_storage_path = String::new();

        let server =
            LivestreamServer::new(config, registry, test_tracker()).with_rtmp_listener(listener);
        let err = match server.start() {
            Ok(handle) => {
                handle.shutdown();
                return Err(test_error(
                    "empty shared_file path should fail before spawning RTMP",
                ));
            }
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("hls_storage_path"),
            "unexpected error: {err}"
        );

        let rebound = tokio::net::TcpListener::bind(local_addr).await;
        assert!(
            rebound.is_ok(),
            "failed start must not leave an RTMP task bound to the prebound port: {rebound:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_start_failure_on_empty_node_id_does_not_spawn_rtmp() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let (listener, local_addr) = bind_local_listener().await?;

        let mut config = config_for_rtmp_addr(local_addr);
        config.node_id = String::new();

        let server =
            LivestreamServer::new(config, registry, test_tracker()).with_rtmp_listener(listener);
        let err = match server.start() {
            Ok(handle) => {
                handle.shutdown();
                return Err(test_error("empty node_id should fail before spawning RTMP"));
            }
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("node_id"),
            "unexpected error: {err}"
        );

        let rebound = tokio::net::TcpListener::bind(local_addr).await;
        assert!(
            rebound.is_ok(),
            "failed start must not leave an RTMP task bound to the prebound port: {rebound:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_shutdown_releases_rtmp_port_for_rebind() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let (listener, local_addr) = bind_local_listener().await?;
        let config = config_for_rtmp_addr(local_addr);

        let server =
            LivestreamServer::new(config, registry, test_tracker()).with_rtmp_listener(listener);

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let rebound = tokio::net::TcpListener::bind(local_addr).await;
        assert!(
            rebound.is_ok(),
            "shutdown must release the RTMP listener so the port can be rebound: {rebound:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_shutdown_graceful_releases_rtmp_port_for_rebind() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let (listener, local_addr) = bind_local_listener().await?;
        let config = config_for_rtmp_addr(local_addr);

        let server =
            LivestreamServer::new(config, registry, test_tracker()).with_rtmp_listener(listener);

        let mut handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        let result = timeout(Duration::from_secs(2), handle.shutdown_graceful(1)).await?;
        assert!(result, "shutdown_graceful should complete cleanly");

        let rebound = tokio::net::TcpListener::bind(local_addr).await;
        assert!(
            rebound.is_ok(),
            "shutdown_graceful must release the RTMP listener so the port can be rebound: {rebound:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_shutdown_graceful_closes_active_rtmp_session_and_hls_tasks() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let tracker = test_tracker();
        let (listener, local_addr) = bind_local_listener().await?;
        let server = LivestreamServer::new(
            config_for_rtmp_addr(local_addr),
            registry.clone(),
            tracker.clone(),
        )
        .with_rtmp_listener(listener);
        let mut handle = server.start()?;
        let mut session = connect_rtmp_handshake(local_addr).await?;

        registry
            .try_activate_generation(
                "room-active-shutdown",
                "media-active-shutdown",
                "test-node",
                "user-active-shutdown",
                "127.0.0.1:50051",
                TEST_GENERATION_ID,
            )
            .await?;
        tracker.insert(
            "user-active-shutdown".to_string(),
            "room-active-shutdown".to_string(),
            "media-active-shutdown".to_string(),
        );
        let publisher =
            publish_test_media(local_addr, "room-active-shutdown", "media-active-shutdown").await?;
        let generation = wait_for_hls_generation(
            &handle,
            "room-active-shutdown",
            "media-active-shutdown",
            None,
        )
        .await?;

        assert!(
            !handle.shutdown_graceful(1).await,
            "a one-second budget must report the forced RTMP fallback"
        );
        wait_for_session_eof(&mut session).await?;
        publisher.close();

        assert!(handle.hls_remuxer_handle.is_finished());
        assert!(handle.hls_cleanup_handle.is_finished());
        assert!(handle.publisher_manager_handle.is_finished());
        assert!(handle.reregister_task_handle.is_finished());
        assert!(
            !registry
                .is_stream_active("room-active-shutdown", "media-active-shutdown")
                .await?
        );
        assert!(
            tracker
                .get_stream_user("room-active-shutdown", "media-active-shutdown")
                .is_none()
        );
        let hls_registry = handle
            .infrastructure
            .hls_stream_registry
            .as_ref()
            .ok_or_else(|| test_error("HLS registry is unavailable"))?;
        let hls_key = synctv_xiu::hls::generation_registry_key(
            "room-active-shutdown",
            "media-active-shutdown",
            &generation.to_string(),
        );
        assert!(hls_registry.get(&hls_key).is_some_and(|state| {
            state
                .read()
                .generate_m3u8(|name, _| format!("/{name}.ts"))
                .contains("#EXT-X-ENDLIST")
        }));
        tokio::net::TcpListener::bind(local_addr).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_streamhub_failure_closes_sessions_cleans_state_and_accepts_reconnect()
    -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());
        let tracker = test_tracker();
        let (listener, local_addr) = bind_local_listener().await?;
        let server = LivestreamServer::new(
            config_for_rtmp_addr(local_addr),
            registry.clone(),
            tracker.clone(),
        )
        .with_rtmp_listener(listener);
        let mut handle = server.start()?;
        let mut old_session = connect_rtmp_handshake(local_addr).await?;

        registry
            .try_activate_generation(
                "room-restart",
                "media-restart",
                "test-node",
                "user-restart",
                "127.0.0.1:50051",
                TEST_GENERATION_ID,
            )
            .await?;
        tracker.insert(
            "user-restart".to_string(),
            "room-restart".to_string(),
            "media-restart".to_string(),
        );
        let old_publisher = publish_test_media(local_addr, "room-restart", "media-restart").await?;
        let old_generation =
            wait_for_hls_generation(&handle, "room-restart", "media-restart", None).await?;

        handle
            .hub_failure_tx
            .send(())
            .map_err(|_| test_error("StreamHub failure injector closed"))?;
        wait_for_session_eof(&mut old_session).await?;
        wait_for_restart_cleanup(
            &handle,
            registry.as_ref(),
            tracker.as_ref(),
            "room-restart",
            "media-restart",
        )
        .await?;
        old_publisher.close();

        assert!(!handle.hls_remuxer_handle.is_finished());
        assert!(!handle.hls_cleanup_handle.is_finished());

        let mut replacement = wait_for_rtmp_handshake(local_addr, Duration::from_secs(3)).await?;
        assert_eq!(handle.hub_restart_count.load(Ordering::Acquire), 1);
        assert!(
            registry
                .try_activate_generation(
                    "room-restart",
                    "media-restart",
                    "test-node",
                    "user-restart",
                    "127.0.0.1:50051",
                    "00000000-0000-4000-8000-000000000002",
                )
                .await?
        );
        tracker.insert(
            "user-restart".to_string(),
            "room-restart".to_string(),
            "media-restart".to_string(),
        );
        let replacement_publisher =
            publish_test_media(local_addr, "room-restart", "media-restart").await?;
        let replacement_generation = wait_for_hls_generation(
            &handle,
            "room-restart",
            "media-restart",
            Some(old_generation),
        )
        .await?;
        assert_ne!(replacement_generation, old_generation);

        assert!(!handle.shutdown_graceful(1).await);
        wait_for_session_eof(&mut replacement).await?;
        replacement_publisher.close();
        assert!(handle.hls_remuxer_handle.is_finished());
        assert!(handle.hls_cleanup_handle.is_finished());
        Ok(())
    }

    #[tokio::test]
    async fn test_kick_active_publisher_ends_hls_and_allows_same_key_republish() -> TestResult {
        const ROOM_ID: &str = "room-kick";
        const MEDIA_ID: &str = "media-kick";
        const USER_ID: &str = "user-kick";

        let registry = Arc::new(TestStreamRegistry::new());
        let tracker = test_tracker();
        let (listener, local_addr) = bind_local_listener().await?;
        let server = LivestreamServer::new(
            config_for_rtmp_addr(local_addr),
            registry.clone(),
            tracker.clone(),
        )
        .with_rtmp_listener(listener)
        .with_auth(Arc::new(RegistryAuth {
            registry: Arc::clone(&registry),
            user_id: USER_ID.to_string(),
            cluster_address: "127.0.0.1:50051".to_string(),
        }));
        let mut handle = server.start()?;

        // PublisherManager removes stale node registrations during startup;
        // let that one-time cleanup finish before installing the test owner.
        tokio::time::sleep(Duration::from_millis(50)).await;

        tracker.insert(
            USER_ID.to_string(),
            ROOM_ID.to_string(),
            MEDIA_ID.to_string(),
        );
        let mut publisher = publish_test_media(local_addr, ROOM_ID, MEDIA_ID).await?;
        let old_generation = wait_for_hls_generation(&handle, ROOM_ID, MEDIA_ID, None).await?;
        let old_state = handle
            .infrastructure
            .hls_stream_registry
            .as_ref()
            .and_then(|hls_registry| {
                hls_registry.get(&synctv_xiu::hls::generation_registry_key(
                    ROOM_ID,
                    MEDIA_ID,
                    &old_generation.to_string(),
                ))
            })
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| test_error("active HLS generation is missing"))?;

        handle.infrastructure.kick_stream(ROOM_ID, MEDIA_ID).await?;
        timeout(Duration::from_secs(3), async {
            loop {
                let inactive = !registry.is_stream_active(ROOM_ID, MEDIA_ID).await?;
                let ended = old_state
                    .read()
                    .generate_m3u8(|name, _| format!("/hls/{name}"))
                    .contains("#EXT-X-ENDLIST");
                if inactive && ended {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| test_error("kicked publisher did not finish cleanup"))??;

        timeout(Duration::from_secs(2), async {
            let mut timestamp = 20_000;
            loop {
                if publisher.send_video(timestamp, true).await.is_err() {
                    break;
                }
                timestamp += 1_000;
            }
        })
        .await
        .map_err(|_| test_error("kicked RTMP publisher connection remained writable"))?;
        publisher.close();

        let replacement = publish_test_media(local_addr, ROOM_ID, MEDIA_ID).await?;
        let replacement_generation =
            wait_for_hls_generation(&handle, ROOM_ID, MEDIA_ID, Some(old_generation)).await?;
        assert_ne!(replacement_generation, old_generation);

        assert!(!handle.shutdown_graceful(1).await);
        replacement.close();
        tokio::net::TcpListener::bind(local_addr).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_port_conflict_detected_early() -> TestResult {
        let (_listener1, bound_addr) = bind_local_listener().await?;

        let result = tokio::net::TcpListener::bind(bound_addr).await;

        assert!(
            result.is_err(),
            "Binding to an already-in-use port should fail"
        );

        let err = match result {
            Ok(listener) => {
                drop(listener);
                return Err(test_error("binding to an already-in-use port should fail"));
            }
            Err(err) => err,
        };
        assert!(
            err.kind() == std::io::ErrorKind::AddrInUse,
            "Error should be AddrInUse, got: {err:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_livestream_server_without_prebound_listener() -> TestResult {
        let registry = Arc::new(TestStreamRegistry::new());

        let server = LivestreamServer::new(test_config(), registry, test_tracker());

        let handle = server.start()?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.shutdown();
        Ok(())
    }

    /// Demand-driven transcode rung end to end: an RTMP source feeds the hub,
    /// a rung viewer's demand schedules the ffmpeg worker, and the rung is
    /// served through both the FLV session and the HLS generation paths under
    /// its `{mediaId}-{rung}` stream key. Requires a host `ffmpeg` binary.
    #[tokio::test]
    async fn transcode_rung_serves_flv_and_hls_from_live_source() -> TestResult {
        use crate::{
            FlvStreamingApi, HlsStreamingApi,
            livestream::transcode::{
                FfmpegWorkerConfig, TranscodePreset, WorkerConfig, WorkerEngine,
            },
        };

        const ROOM: &str = "room-tc";
        const MEDIA: &str = "1001";
        const RUNG: &str = "360p";

        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();

        anyhow::ensure!(
            std::process::Command::new("ffmpeg")
                .arg("-version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success()),
            "this test requires a host ffmpeg binary"
        );

        let registry = Arc::new(TestStreamRegistry::new());
        let (listener, local_addr) = bind_local_listener().await?;
        let mut config = config_for_rtmp_addr(local_addr);
        config.transcode = crate::livestream::transcode::TranscodeConfig {
            enabled: true,
            workers: vec![WorkerConfig {
                name: None,
                priority: 100,
                engine: WorkerEngine::Ffmpeg(FfmpegWorkerConfig {
                    max_concurrent: 1,
                    binary: "ffmpeg".to_string(),
                    x264_preset: Default::default(),
                }),
            }],
            presets: vec![TranscodePreset {
                name: RUNG.to_string(),
                height: 360,
                video_kbps: 400,
                audio_kbps: 64,
                max_fps: 24,
            }],
        };
        assert!(
            config.transcode.validate().is_empty(),
            "test transcode config must validate"
        );

        let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
            registry: Arc::clone(&registry),
            user_id: "user-tc".to_string(),
            cluster_address: "127.0.0.1:0".to_string(),
        });
        let server = LivestreamServer::new(config, registry.clone(), test_tracker())
            .with_auth(auth)
            .with_rtmp_listener(listener);
        let mut handle = server.start()?;
        let infrastructure = Arc::clone(&handle.infrastructure);

        // Publish a real, decodable source through the RTMP ingress with a
        // host ffmpeg: the tiny synthetic RTMP test frames are not decodable
        // by a real encoder, and transcode must decode its input.
        let mut publisher = tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1280x720:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "48",
                "-profile:v",
                "baseline",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "flv",
                &format!("rtmp://{local_addr}/{ROOM}/{MEDIA}"),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        // Wait until the RTMP ingress registered the source generation.
        timeout(Duration::from_secs(10), async {
            loop {
                if registry
                    .get_active_generation(ROOM, MEDIA)
                    .await
                    .is_ok_and(|generation| generation.is_some())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| test_error("source publisher did not register"))?;

        // Rung FLV: the demand schedules the worker and the session receives
        // the transcoded stream under the rung stream key.
        let rung_media_id = format!("{MEDIA}-{RUNG}");
        let flv_result = timeout(
            Duration::from_secs(20),
            FlvStreamingApi::create_session_with_pull(&infrastructure, ROOM, &rung_media_id, None),
        )
        .await
        .map_err(|_| test_error("rung FLV session did not start in time"))??;
        let (mut rung_flv, flv_guards) = flv_result;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut header = false;
        let mut audio = false;
        let mut video = false;
        while tokio::time::Instant::now() < deadline && !(header && audio && video) {
            let chunk = timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                rung_flv.recv(),
            )
            .await
            .map_err(|_| test_error("timed out waiting for rung FLV data"))?
            .ok_or_else(|| test_error("rung FLV stream ended early"))??;
            header |= chunk.starts_with(b"FLV");
            if matches!(chunk.first(), Some(8 | 9)) {
                anyhow::ensure!(chunk.len() >= 15, "rung FLV tag is truncated");
                let previous_tag_size = u32::from_be_bytes(
                    chunk[chunk.len() - 4..]
                        .try_into()
                        .expect("FLV previous-tag-size has four bytes"),
                );
                assert_eq!(
                    usize::try_from(previous_tag_size)?,
                    chunk.len() - 4,
                    "rung FLV previous-tag-size must cover tag header and payload"
                );
                audio |= chunk.first() == Some(&8);
                video |= chunk.first() == Some(&9);
            }
        }
        anyhow::ensure!(
            header && audio && video,
            "rung FLV lacked header or A/V tags"
        );

        // Rung HLS: master resolution, media playlist, and a TS segment all
        // address the rung stream key.
        let generation = timeout(Duration::from_secs(20), async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(19);
            loop {
                let generation = HlsStreamingApi::resolve_active_generation_with_pull(
                    &infrastructure,
                    ROOM,
                    &rung_media_id,
                    None,
                )
                .await
                .map_err(|error| anyhow::anyhow!("rung HLS resolve: {error}"))?;
                if let Some(generation) = generation {
                    return Ok::<_, anyhow::Error>(generation);
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "rung HLS generation did not activate"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| test_error("rung HLS generation did not activate in time"))??;

        let playlist = timeout(Duration::from_secs(20), async {
            loop {
                if let Some(playlist) = HlsStreamingApi::generate_playlist_simple(
                    &infrastructure,
                    ROOM,
                    &rung_media_id,
                    &generation.generation_id,
                    &format!("/rung-hls/{}/", generation.generation_id),
                )
                .await
                .map_err(|error| anyhow::anyhow!("rung HLS playlist: {error}"))?
                    && playlist.contains("#EXTINF:")
                {
                    return Ok::<_, anyhow::Error>(playlist);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| test_error("rung HLS playlist did not gain segments"))??;
        let segment_name = playlist
            .lines()
            .find_map(|line| (!line.starts_with('#')).then(|| line.to_string()))
            .ok_or_else(|| test_error("rung HLS playlist should name a segment"))?;
        let segment_name = segment_name
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".ts"))
            .ok_or_else(|| test_error("rung HLS playlist segment should be a .ts file"))?;
        let segment = timeout(
            Duration::from_secs(10),
            HlsStreamingApi::get_segment(
                &infrastructure,
                ROOM,
                &rung_media_id,
                &generation.generation_id,
                segment_name,
            ),
        )
        .await
        .map_err(|_| test_error("rung HLS segment did not load in time"))??;
        assert_eq!(segment.len() % 188, 0, "rung segment must be MPEG-TS");
        assert!(
            segment
                .as_chunks::<188>()
                .0
                .iter()
                .all(|packet| packet[0] == 0x47),
            "every rung MPEG-TS packet must start with the sync byte"
        );

        // An unconfigured rung is rejected instead of silently serving the
        // source quality.
        let unknown_rung = format!("{MEDIA}-1080p");
        let unknown =
            FlvStreamingApi::create_session_with_pull(&infrastructure, ROOM, &unknown_rung, None)
                .await;
        assert!(
            unknown.is_err(),
            "unconfigured rungs must not resolve to the source stream"
        );

        // Idle teardown: with every viewer gone, the rung stops by itself
        // after the idle grace even while the source keeps publishing.
        drop(flv_guards);
        drop(rung_flv);
        let rung_idled_out = timeout(Duration::from_secs(50), async {
            loop {
                let active = registry
                    .get_active_generation(ROOM, &rung_media_id)
                    .await
                    .is_ok_and(|generation| generation.is_some());
                if !active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .is_ok();
        assert!(
            rung_idled_out,
            "rung must stop after the idle grace with the source still live"
        );

        // Teardown: ending the source tears the rung down with it.
        let _ = publisher.start_kill();
        let _ = publisher.wait().await;
        let rung_absent = timeout(Duration::from_secs(10), async {
            loop {
                let active = registry
                    .get_active_generation(ROOM, &rung_media_id)
                    .await
                    .is_ok_and(|generation| generation.is_none());
                if active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();
        assert!(
            rung_absent,
            "rung generation must leave the registry after the source ends"
        );

        assert!(handle.shutdown_graceful(3).await);
        Ok(())
    }

    /// A publisher that changes resolution mid-connection (320x240 →
    /// 640x480 via an in-band SPS change, no reconnect — what ffmpeg-based
    /// pushers emit when their input changes size) must not kill the
    /// transcoded rung: ffmpeg reinitializes its decoder and keeps encoding
    /// at the session-start output size, and the rung keeps serving.
    #[tokio::test]
    async fn transcode_rung_survives_midstream_resolution_change() -> TestResult {
        use crate::{
            FlvStreamingApi,
            livestream::transcode::{
                FfmpegWorkerConfig, TranscodePreset, WorkerConfig, WorkerEngine,
            },
        };

        const ROOM: &str = "room-midstream";
        const MEDIA: &str = "1001";
        // Below both resolutions of the source: a rung at or above the
        // source's published height is withheld as a re-encode at its own
        // quality, now that the source's shape is read before the first rung.
        const RUNG: &str = "180p";

        anyhow::ensure!(
            std::process::Command::new("ffmpeg")
                .arg("-version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success()),
            "this test requires a host ffmpeg binary"
        );

        // Two real encodes at different resolutions, concatenated onto one
        // timeline: pushing the concatenation with `-c copy` changes the
        // SPS in-band on a single RTMP connection.
        let dir = tempdir()?;
        let raw_small = dir.path().join("small.264");
        let raw_large = dir.path().join("large.264");
        for (output, size) in [(&raw_small, "320x240"), (&raw_large, "640x480")] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size={size}:rate=24"),
                    "-t",
                    "3",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "24",
                    "-profile:v",
                    "baseline",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(output)
                .status()
                .await?;
            anyhow::ensure!(status.success(), "probe encode at {size} failed");
        }
        let mixed = dir.path().join("mixed.264");
        let mut concatenated = std::fs::read(&raw_small)?;
        concatenated.extend_from_slice(&std::fs::read(&raw_large)?);
        std::fs::write(&mixed, concatenated)?;

        let registry = Arc::new(TestStreamRegistry::new());
        let (listener, local_addr) = bind_local_listener().await?;
        let mut config = config_for_rtmp_addr(local_addr);
        config.transcode = crate::livestream::transcode::TranscodeConfig {
            enabled: true,
            workers: vec![WorkerConfig {
                name: None,
                priority: 100,
                engine: WorkerEngine::Ffmpeg(FfmpegWorkerConfig {
                    max_concurrent: 1,
                    binary: "ffmpeg".to_string(),
                    x264_preset: Default::default(),
                }),
            }],
            presets: vec![TranscodePreset {
                name: RUNG.to_string(),
                height: 180,
                video_kbps: 400,
                audio_kbps: 64,
                max_fps: 30,
            }],
        };
        assert!(
            config.transcode.validate().is_empty(),
            "test transcode config must validate"
        );

        let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
            registry: Arc::clone(&registry),
            user_id: "user-midstream".to_string(),
            cluster_address: "127.0.0.1:0".to_string(),
        });
        let server = LivestreamServer::new(config, registry.clone(), test_tracker())
            .with_auth(auth)
            .with_rtmp_listener(listener);
        let mut handle = server.start()?;
        let infrastructure = Arc::clone(&handle.infrastructure);

        let mut publisher = tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "h264",
                "-i",
                &mixed.display().to_string(),
                "-c",
                "copy",
                "-f",
                "flv",
                &format!("rtmp://{local_addr}/{ROOM}/{MEDIA}"),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        timeout(Duration::from_secs(10), async {
            loop {
                if registry
                    .get_active_generation(ROOM, MEDIA)
                    .await
                    .is_ok_and(|generation| generation.is_some())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| test_error("midstream source publisher did not register"))?;

        let rung_media_id = format!("{MEDIA}-{RUNG}");
        let flv_result = timeout(
            Duration::from_secs(20),
            FlvStreamingApi::create_session_with_pull(&infrastructure, ROOM, &rung_media_id, None),
        )
        .await
        .map_err(|_| test_error("rung FLV session did not start in time"))??;
        let (mut rung_flv, flv_guards) = flv_result;

        // Let the whole six seconds play out, then drain until the rung's
        // output ends with the source.
        let _ = timeout(Duration::from_secs(30), publisher.wait()).await;
        let mut saw_header = false;
        let mut video_timestamps_ms = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            let Ok(Some(Ok(chunk))) = timeout(Duration::from_secs(3), rung_flv.recv()).await else {
                break;
            };
            saw_header |= chunk.starts_with(b"FLV");
            if chunk.first() == Some(&9) && chunk.len() >= 11 {
                let timestamp_ms =
                    (u32::from(chunk[4]) << 16) | (u32::from(chunk[5]) << 8) | u32::from(chunk[6]);
                video_timestamps_ms.push(timestamp_ms);
            }
        }

        anyhow::ensure!(saw_header, "rung FLV stream lacked its header");
        anyhow::ensure!(
            video_timestamps_ms.len() >= 40,
            "rung emitted only {} video tags; the mid-stream resolution change killed it",
            video_timestamps_ms.len()
        );
        let post_switch = video_timestamps_ms.iter().filter(|ts| **ts >= 3000).count();
        anyhow::ensure!(
            post_switch >= 15,
            "only {post_switch} video tags after the 3s resolution switch; the rung stopped serving new content"
        );
        let last = video_timestamps_ms.last().copied().unwrap_or(0);
        anyhow::ensure!(
            last >= 4500,
            "rung output stopped at {last}ms of a 6s stream"
        );

        drop(flv_guards);
        drop(rung_flv);
        let _ = publisher.start_kill();
        let _ = publisher.wait().await;
        assert!(handle.shutdown_graceful(3).await);
        Ok(())
    }

    /// OBS changes resolution/frame rate by stopping the stream and
    /// restarting it (a fresh RTMP session with fresh `onMetaData`). A rung
    /// correctly withheld during a 720p24 session (1080p30 would only
    /// re-encode at the source's own quality) must become schedulable when
    /// the publisher returns as 1080p60: the new session's metadata
    /// replaces the previous session's instead of starving the demand.
    #[tokio::test]
    async fn transcode_rung_eligibility_resets_on_publisher_restart() -> TestResult {
        use crate::{
            FlvStreamingApi,
            livestream::transcode::{
                FfmpegWorkerConfig, TranscodePreset, WorkerConfig, WorkerEngine,
            },
        };

        async fn wait_registered(
            registry: &Arc<TestStreamRegistry>,
            room: &str,
            media: &str,
            want: bool,
        ) -> anyhow::Result<()> {
            timeout(Duration::from_secs(10), async {
                loop {
                    let registered = registry
                        .get_active_generation(room, media)
                        .await
                        .is_ok_and(|generation| generation.is_some());
                    if registered == want {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .map_err(|_| test_error("source registration state did not settle"))?;
            Ok(())
        }

        const ROOM: &str = "room-restart";
        const MEDIA: &str = "1001";

        anyhow::ensure!(
            std::process::Command::new("ffmpeg")
                .arg("-version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success()),
            "this test requires a host ffmpeg binary"
        );

        let registry = Arc::new(TestStreamRegistry::new());
        let (listener, local_addr) = bind_local_listener().await?;
        let mut config = config_for_rtmp_addr(local_addr);
        config.transcode = crate::livestream::transcode::TranscodeConfig {
            enabled: true,
            workers: vec![WorkerConfig {
                name: None,
                priority: 100,
                engine: WorkerEngine::Ffmpeg(FfmpegWorkerConfig {
                    max_concurrent: 1,
                    binary: "ffmpeg".to_string(),
                    x264_preset: Default::default(),
                }),
            }],
            presets: vec![
                TranscodePreset {
                    name: "1080p".to_string(),
                    height: 1080,
                    video_kbps: 2500,
                    audio_kbps: 64,
                    max_fps: 30,
                },
                TranscodePreset {
                    name: "480p".to_string(),
                    height: 480,
                    video_kbps: 600,
                    audio_kbps: 64,
                    max_fps: 30,
                },
            ],
        };
        assert!(
            config.transcode.validate().is_empty(),
            "test transcode config must validate"
        );

        let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
            registry: Arc::clone(&registry),
            user_id: "user-restart".to_string(),
            cluster_address: "127.0.0.1:0".to_string(),
        });
        let server = LivestreamServer::new(config, registry.clone(), test_tracker())
            .with_auth(auth)
            .with_rtmp_listener(listener);
        let mut handle = server.start()?;
        let infrastructure = Arc::clone(&handle.infrastructure);

        let spawn_publisher = |size: &str, rate: u32, seconds: &str| {
            tokio::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-re",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size={size}:rate={rate}"),
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=44100",
                    "-t",
                    seconds,
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "48",
                    "-profile:v",
                    "baseline",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                    "-f",
                    "flv",
                    &format!("rtmp://{local_addr}/{ROOM}/{MEDIA}"),
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        };

        // Session one: 720p24. Demanding the 480p rung forces a scheduler
        // pick, which records this session's metadata.
        let mut publisher = spawn_publisher("1280x720", 24, "5")?;
        wait_registered(&registry, ROOM, MEDIA, true).await?;

        let first = timeout(
            Duration::from_secs(20),
            FlvStreamingApi::create_session_with_pull(
                &infrastructure,
                ROOM,
                &format!("{MEDIA}-480p"),
                None,
            ),
        )
        .await
        .map_err(|_| test_error("first session 480p rung did not start"))??;
        let (first_flv, first_guards) = first;
        drop(first_guards);
        drop(first_flv);

        // End session one; the recorded 720p metadata is exactly the stale
        // state that used to starve the next session's rungs.
        let _ = publisher.start_kill();
        let _ = publisher.wait().await;
        wait_registered(&registry, ROOM, MEDIA, false).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Session two: OBS-style restart at 1080p60. The 1080p30 rung now
        // caps the frame rate and must come live.
        let mut publisher = spawn_publisher("1920x1080", 60, "10")?;
        wait_registered(&registry, ROOM, MEDIA, true).await?;

        let second = timeout(
            Duration::from_secs(30),
            FlvStreamingApi::create_session_with_pull(
                &infrastructure,
                ROOM,
                &format!("{MEDIA}-1080p"),
                None,
            ),
        )
        .await
        .map_err(|_| {
            test_error(
                "1080p rung never became schedulable after the publisher restarted at 1080p60",
            )
        })??;
        let (mut second_flv, second_guards) = second;

        let mut saw_header = false;
        let mut saw_video = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline && !(saw_header && saw_video) {
            let chunk = timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                second_flv.recv(),
            )
            .await
            .map_err(|_| test_error("timed out waiting for 1080p rung FLV data"))?
            .ok_or_else(|| test_error("1080p rung FLV stream ended early"))??;
            saw_header |= chunk.starts_with(b"FLV");
            saw_video |= chunk.first() == Some(&9);
        }
        anyhow::ensure!(
            saw_header && saw_video,
            "1080p rung FLV lacked header or video tags"
        );

        drop(second_guards);
        drop(second_flv);
        let _ = publisher.start_kill();
        let _ = publisher.wait().await;
        assert!(handle.shutdown_graceful(3).await);
        Ok(())
    }
}
