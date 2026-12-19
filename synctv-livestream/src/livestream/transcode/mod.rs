//! Live transcode orchestration.
//!
//! The manager runs on the node that receives the source stream (the node
//! owning the source generation) and exposes quality rungs as additional
//! local streams keyed `room / {mediaId}-{rung}`. Rungs are ordinary StreamHub
//! publications plus registry entries, so HTTP-FLV, HLS, and the
//! multi-replica relay serve them through the existing machinery with no
//! special-casing.
//!
//! Scheduling is demand driven: a viewer asking for a rung that is not live
//! registers demand; the scheduler repeatedly submits the job with the most
//! waiting viewers to the configured [`TranscodeWorker`] and reacts to the
//! worker's structured capacity rejection by backing off and re-evaluating,
//! which may select a different job by then. The scheduler never reads
//! worker-internal settings such as local capacity.
//!
//! Every node of a cluster runs the manager, and only the owner of a source
//! schedules its rungs. The other nodes offer the same rungs as the owner,
//! serve the ones that are live, and hand the demand of their viewers to the
//! owner.
//!
//! A playback list names every rung a viewer may pick
//! ([`TranscodeManager::offered`]), transcoding or not, and starts nothing.
//! Picking one is the demand that starts it
//! ([`TranscodeManager::ensure_rung_stream`]): the owner brings the rung live
//! and stops it again once nobody watches it. An HLS player reads its master
//! playlist once per session, so building one is the demand for one more rung
//! ([`TranscodeManager::ladder`]). Demand lives exactly as long as the request
//! that made it waits, so nothing is encoded for a request nobody waits for.
//! A viewer naming a rung outranks such a warm-up: a rung nobody has watched
//! yet gives up its slot for one a viewer is waiting for.

mod config;
mod ffmpeg;
mod publisher;
mod worker;

pub use config::{
    FfmpegWorkerConfig, TranscodeConfig, TranscodePreset, WorkerConfig, WorkerEngine,
};
pub use ffmpeg::FfmpegWorker;
pub use worker::{
    TranscodeError, TranscodeInput, TranscodeJob, TranscodeJobHandle, TranscodeOutputReceiver,
    TranscodeWorker,
};

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use synctv_xiu::streamhub::{
    define::{FrameData, StreamHubEvent, StreamHubEventSender},
    send_event_with_backpressure_timeout_for,
    stream::StreamIdentifier,
    utils::Uuid,
};
use tokio::sync::Notify;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, info, warn};

use crate::error::{StreamError, StreamResult};
use crate::relay::registry::StreamGeneration;
use crate::relay::registry_trait::StreamRegistryTrait;

/// How long a viewer naming a rung waits for it to come live before the
/// request fails and the viewer picks another quality.
pub(crate) const RUNG_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a rung stays up after its last viewer leaves.
pub(crate) const RUNG_IDLE_GRACE: Duration = Duration::from_secs(30);
/// Backoff after the worker reports [`TranscodeError::CapacityExhausted`] and
/// no rung can yield its slot.
const CAPACITY_BACKOFF: Duration = Duration::from_secs(2);
/// How long the scheduler waits for a yielding rung to release its slot.
const SLOT_RELEASE_WAIT: Duration = Duration::from_secs(2);
/// Cooldown before a failed rung may be scheduled again.
const RUNG_FAILURE_COOLDOWN: Duration = Duration::from_secs(30);
const STREAMHUB_EVENT_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval while waiting for a rung to become ready.
const RUNG_READY_POLL: Duration = Duration::from_millis(200);
/// How long a request waits for the source's `onMetaData`, which decides which
/// rungs are worth running.
const SOURCE_METADATA_WAIT: Duration = Duration::from_secs(1);
/// How long the read a publish triggers waits for the first video frame of the
/// source before audio frames and no video frame mean it has no video. Long
/// enough for an encoder that holds its first frames back in lookahead.
const SOURCE_VIDEO_WAIT: Duration = Duration::from_secs(3);
/// Cadence of the scheduler's periodic housekeeping tick.
const SCHEDULER_TICK: Duration = Duration::from_secs(1);

/// Separator between the numeric source media id and the rung preset inside a
/// rung stream name. Stream identifiers must not contain `:`, so the rung key
/// keeps to characters the registry and relay validators accept.
const RUNG_SEPARATOR: char = '-';

/// Stream name of a rung inside StreamHub and the cluster registry:
/// `{mediaId}-{preset}`.
#[must_use]
pub fn rung_stream_name(media_id: &str, rung: &str) -> String {
    format!("{media_id}{RUNG_SEPARATOR}{rung}")
}

/// Split a rung stream name back into `(media_id, rung)`.
///
/// Only a numeric base counts: source media ids are numeric, so the first
/// separator after a digit run is unambiguous and no hand-picked stream name
/// can be mistaken for a rung of another stream.
#[must_use]
pub fn split_rung_stream_name(stream_name: &str) -> Option<(&str, &str)> {
    let (media, rung) = stream_name.split_once(RUNG_SEPARATOR)?;
    let is_rung_key =
        !media.is_empty() && !rung.is_empty() && media.bytes().all(|byte| byte.is_ascii_digit());
    is_rung_key.then_some((media, rung))
}

type SourceKey = (String, String);

/// The answer of the owner of a stream to a request to bring a rung of it live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RungStart {
    /// The rung is registered, and every node can serve it.
    Live,
    /// The owner answered that the rung cannot run, and why.
    Refused(String),
}

/// The rungs of a stream as its owner answers for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RungLadder {
    /// The names of the rungs a viewer may pick, best first: the live ones
    /// and the ones the owner starts when a viewer picks one.
    pub offered: Vec<String>,
    /// The names of the rungs that are live, best first.
    pub live: Vec<String>,
}

/// Reaches the owner of a stream this node does not own, for its rungs.
#[async_trait::async_trait]
pub(crate) trait RungStarter: Send + Sync {
    /// Brings a rung of the owner's stream live, for a viewer on this node.
    async fn start_rung(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        rung: &str,
    ) -> StreamResult<RungStart>;

    /// The ladder of the owner's stream, once the owner brought the best rung
    /// that is not live yet live and waited for it for at most `wait`. A wait
    /// of zero brings no rung live.
    async fn ladder(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        wait: Duration,
    ) -> StreamResult<RungLadder>;
}

#[derive(Default)]
struct RungState {
    /// Viewers waiting for this rung to come live.
    waiting_viewers: u32,
    /// Of those, the viewers naming the rung in a request of their own. They
    /// chose this quality; ladder requests only offer it.
    waiting_sessions: u32,
    /// Viewers currently watching this rung (local sessions plus relay
    /// subscriptions served by this node as the rung owner).
    subscribers: u32,
    /// Set when the worker reported this rung can never run for this source.
    unsupported: Option<String>,
    last_failure: Option<std::time::Instant>,
    running: Option<RunningRung>,
}

struct RunningRung {
    cancel: tokio_util::sync::CancellationToken,
    /// Instant since which the rung has had no viewers at all.
    idle_since: Option<std::time::Instant>,
    /// Set once a viewer watched this rung since it started. A rung nobody
    /// has watched yields its slot to a viewer waiting for another one.
    watched: bool,
}

impl RungState {
    /// Whether the rung failed lately and its cooldown outlasts `deadline`, so
    /// that a viewer waiting for it until then would not see it come live.
    fn cooling_down_past(&self, deadline: std::time::Instant) -> bool {
        self.last_failure
            .map(|failed_at| RUNG_FAILURE_COOLDOWN.saturating_sub(failed_at.elapsed()))
            .is_some_and(|left| std::time::Instant::now() + left > deadline)
    }

    /// Whether the rung is running and nobody ever watched it, so that it
    /// gives up its slot for a viewer waiting for another rung.
    fn is_unwatched(&self) -> bool {
        self.running.as_ref().is_some_and(|running| {
            !running.watched
                && !running.cancel.is_cancelled()
                && self.subscribers == 0
                && self.waiting_viewers == 0
        })
    }

    /// Whether the rung was told to stop and its worker has not let go of its
    /// slot yet. A rung that stops has already left the registry, so this is
    /// the only sign that a slot is about to be free.
    fn is_stopping(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.cancel.is_cancelled())
    }
}

#[derive(Default)]
struct SourceState {
    rungs: HashMap<String, RungState>,
    /// `width`/`height` observed in the source `onMetaData`, when seen.
    source_resolution: Option<(u32, u32)>,
    /// `framerate` observed in the source `onMetaData`, when published.
    source_frame_rate: Option<f64>,
    /// `videodatarate` observed in the source `onMetaData`, when published.
    source_video_bitrate_kbps: Option<u32>,
    /// The source's `onMetaData` was read for this session: the fields left
    /// `None` above are ones it does not publish.
    metadata_checked: bool,
    /// The source carries no video, so there is nothing a rung could
    /// transcode: its `onMetaData` says so, or it sent audio and no video
    /// frame while its shape was read.
    source_has_no_video: bool,
    /// The qualities an earlier owner of the source left registered were
    /// taken back since the source last started on this node, or this node
    /// was found not to own the source. A new state has not checked yet.
    leftovers_taken_back: bool,
}

struct ManagerInner {
    config: TranscodeConfig,
    /// Workers in submission order: priority descending, list order on ties.
    workers: Vec<WorkerSlot>,
    registry: Arc<dyn StreamRegistryTrait>,
    stream_hub_event_sender: StreamHubEventSender,
    local_node_id: String,
    local_cluster_address: String,
    /// Reaches the owner of a source this node does not own, to bring a rung of
    /// it live for a viewer here.
    rung_starter: OnceLock<Arc<dyn RungStarter>>,
    state: Mutex<HashMap<SourceKey, SourceState>>,
    schedule_wake: Notify,
    /// When a placement last found every worker at capacity with no rung able
    /// to yield its slot, and no job has started or ended since. Requests read
    /// it to answer at once instead of waiting for a rung that cannot start.
    capacity_saturated: Mutex<Option<std::time::Instant>>,
    /// Jobs of sources that ended on this node which were told to stop and
    /// have not let go of their slot yet. Their rungs left the state with
    /// their source, so they are counted here to stay visible to the
    /// scheduler.
    ended_source_jobs: Mutex<usize>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
}

struct WorkerSlot {
    label: String,
    worker: Arc<dyn TranscodeWorker>,
}

/// What a [`RungViewerGuard`] counts against while held.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewerRole {
    /// A viewer naming the rung in a request, waiting for it to come live;
    /// drives scheduling priority.
    WaitingSession,
    /// A ladder request waiting for the rung it brings live.
    Warming,
    /// Actively watching; keeps the rung from idling out.
    Subscribed,
}

/// Keeps one viewer's rung demand registered until dropped. Held by the
/// serving layer for the lifetime of the viewer's session.
#[must_use = "hold the guard for the viewer's session to keep demand for the rung registered"]
pub struct RungViewerGuard {
    inner: Option<Arc<ManagerInner>>,
    key: SourceKey,
    rung: String,
    role: ViewerRole,
}

impl RungViewerGuard {
    fn release(&mut self) {
        if let Some(inner) = self.inner.take() {
            let now = std::time::Instant::now();
            let mut state = inner.state.lock().expect("transcode state poisoned");
            if let Some(rung_state) = state
                .get_mut(&self.key)
                .and_then(|source| source.rungs.get_mut(&self.rung))
            {
                match self.role {
                    ViewerRole::WaitingSession => {
                        rung_state.waiting_viewers = rung_state.waiting_viewers.saturating_sub(1);
                        rung_state.waiting_sessions = rung_state.waiting_sessions.saturating_sub(1);
                    }
                    ViewerRole::Warming => {
                        rung_state.waiting_viewers = rung_state.waiting_viewers.saturating_sub(1);
                    }
                    ViewerRole::Subscribed => {
                        rung_state.subscribers = rung_state.subscribers.saturating_sub(1);
                    }
                }
                if rung_state.waiting_viewers == 0
                    && rung_state.subscribers == 0
                    && let Some(running) = rung_state.running.as_mut()
                {
                    running.idle_since.get_or_insert(now);
                }
            }
            prune_source(&mut state, &self.key);
            drop(state);
            inner.schedule_wake.notify_one();
        }
    }
}

impl Drop for RungViewerGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Drop rung entries that no longer carry information: no viewers, no
/// running job, no verdict that still counts.
fn prune_source(state: &mut HashMap<SourceKey, SourceState>, key: &SourceKey) {
    let Some(source) = state.get_mut(key) else {
        return;
    };
    source.rungs.retain(|_, rung_state| {
        rung_state.running.is_some()
            || rung_state.waiting_viewers > 0
            || rung_state.subscribers > 0
            || rung_state.unsupported.is_some()
            || rung_state
                .last_failure
                .is_some_and(|failed_at| failed_at.elapsed() < RUNG_FAILURE_COOLDOWN)
    });
    if source.rungs.is_empty()
        && !source.metadata_checked
        && source.source_resolution.is_none()
        && source.source_frame_rate.is_none()
        && source.source_video_bitrate_kbps.is_none()
    {
        state.remove(key);
    }
}

/// The error of a request for a rung of a stream that is not live. It is the
/// error of the stream itself, so a viewer is told the stream is unavailable.
fn rung_of_ended_stream(room_id: &str, media_id: &str, rung: &str) -> StreamError {
    StreamError::NoPublisher(format!("{room_id}/{media_id} (rung '{rung}')"))
}

pub struct TranscodeManager {
    inner: Arc<ManagerInner>,
}

impl Drop for TranscodeManager {
    fn drop(&mut self) {
        self.stop();
    }
}

impl TranscodeManager {
    /// How long the answer to a ladder request waits for the rung the request
    /// brings live, so that a rung that starts in time is among the ones
    /// offered.
    pub const LADDER_WARM_WAIT: Duration = Duration::from_secs(10);

    /// Construct the manager and start its scheduler. The configuration must
    /// already be validated (see [`TranscodeConfig::validate`]).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: TranscodeConfig,
        workers: Vec<Arc<dyn TranscodeWorker>>,
        registry: Arc<dyn StreamRegistryTrait>,
        stream_hub_event_sender: StreamHubEventSender,
        local_node_id: String,
        local_cluster_address: String,
    ) -> Arc<Self> {
        assert!(
            config.validate().is_empty(),
            "transcode configuration must be validated before constructing the manager"
        );
        assert_eq!(
            config.workers.len(),
            workers.len(),
            "one engine instance must be built per configured worker"
        );
        // Priority descending; `sort_by_key` is stable, so list order breaks
        // ties and the default worker stays first when untouched.
        let mut slots: Vec<(u32, WorkerSlot)> = config
            .workers
            .iter()
            .enumerate()
            .zip(workers)
            .map(|((index, worker_config), worker)| {
                let priority = worker_config.priority;
                (
                    priority,
                    WorkerSlot {
                        label: worker_config.label(index),
                        worker,
                    },
                )
            })
            .collect();
        slots.sort_by_key(|(priority, _)| std::cmp::Reverse(*priority));
        let workers = slots.into_iter().map(|(_, slot)| slot).collect();
        let inner = Arc::new(ManagerInner {
            config,
            workers,
            registry,
            stream_hub_event_sender,
            local_node_id,
            local_cluster_address,
            rung_starter: OnceLock::new(),
            state: Mutex::new(HashMap::new()),
            schedule_wake: Notify::new(),
            capacity_saturated: Mutex::new(None),
            ended_source_jobs: Mutex::new(0),
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        let manager = Arc::new(Self { inner });
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let scheduler = Arc::clone(&manager.inner);
                manager.inner.tasks.spawn_on(
                    manager
                        .inner
                        .shutdown
                        .clone()
                        .run_until_cancelled_owned(scheduler_loop(scheduler)),
                    &handle,
                );
            }
            _ => {
                warn!("No Tokio runtime; transcode scheduler not started");
            }
        }
        manager
    }

    pub(crate) fn stop(&self) {
        self.inner.shutdown.cancel();
        self.inner.tasks.close();
    }

    pub(crate) async fn shutdown(&self) {
        self.stop();
        self.inner.tasks.wait().await;
    }

    /// The configured quality rungs, best-first.
    #[must_use]
    pub fn presets(&self) -> &[TranscodePreset] {
        &self.inner.config.presets
    }

    /// The configured rungs worth offering for one source, best-first:
    /// without rungs that would only re-encode at the source's own quality
    /// (no resolution step-down and no frame-rate cap) once the source
    /// metadata is known, and without rungs this node already knows the
    /// source cannot provide (a verdict from an earlier scheduling attempt
    /// on this node).
    #[must_use]
    pub fn eligible_presets(&self, room_id: &str, media_id: &str) -> Vec<&TranscodePreset> {
        let state = self.inner.state.lock().expect("transcode state poisoned");
        eligible_presets_for(
            &self.inner.config.presets,
            state.get(&(room_id.to_string(), media_id.to_string())),
        )
    }

    /// The names of the transcode rungs of a stream that are live right now,
    /// best first.
    ///
    /// An HLS player reads its master playlist once per session, so the
    /// playlist is the only place it learns of a rung. Asking for the ladder
    /// is therefore the demand for the best rung that is not live yet: the
    /// owner of the stream brings it live, and the answer waits up to `wait`,
    /// so that a rung that starts in time is among the ones listed. A stream
    /// that is not live has no rungs.
    pub async fn ladder(
        self: &Arc<Self>,
        room_id: &str,
        media_id: &str,
        wait: Duration,
    ) -> StreamResult<Vec<String>> {
        Ok(self.ladder_for(room_id, media_id, wait).await?.live)
    }

    /// The names of the transcode rungs of a stream a viewer may pick, best
    /// first: the ones transcoding and the ones the owner starts when a viewer
    /// picks one. Left out are rungs that would only re-encode at the source's
    /// own quality, rungs the owner found it cannot provide, and rungs cooling
    /// down after a failure. A stream that is not live has none.
    ///
    /// The answer comes at once and starts nothing: a viewer starts a rung by
    /// picking it ([`Self::ensure_rung_stream`]).
    pub async fn offered(
        self: &Arc<Self>,
        room_id: &str,
        media_id: &str,
    ) -> StreamResult<Vec<String>> {
        Ok(self
            .ladder_for(room_id, media_id, Duration::ZERO)
            .await?
            .offered)
    }

    /// The ladder of a stream: the rungs a viewer may pick and the ones that
    /// are live. The owner brings the best rung that is not live yet live and
    /// waits for it for at most `warm_wait` first; a wait of zero starts
    /// nothing.
    pub(crate) async fn ladder_for(
        self: &Arc<Self>,
        room_id: &str,
        media_id: &str,
        warm_wait: Duration,
    ) -> StreamResult<RungLadder> {
        let publisher = self
            .inner
            .registry
            .get_active_generation(room_id, media_id)
            .await
            .map_err(|error| {
                StreamError::RegistryError(format!(
                    "Failed to look up publisher for {room_id}/{media_id}: {error}"
                ))
            })?;
        let Some(publisher) = publisher else {
            return Ok(RungLadder::default());
        };
        if publisher.node_id != self.inner.local_node_id {
            // Only the owner knows which rungs it can start. When it cannot be
            // asked, the rungs that are live are the ones a viewer can pick.
            if let Some(starter) = self.inner.rung_starter.get() {
                match starter
                    .ladder(&publisher, room_id, media_id, warm_wait)
                    .await
                {
                    Ok(ladder) => return Ok(ladder),
                    Err(error) => debug!(
                        room_id,
                        media_id,
                        %error,
                        "The owner did not answer for the ladder; listing the rungs that are live"
                    ),
                }
            }
            let live = self.live_rungs(room_id, media_id).await?;
            return Ok(RungLadder {
                offered: live.clone(),
                live,
            });
        }

        // A quality an earlier owner left registered is not one this node can
        // serve: it is taken back before the ladder is read, so that none is
        // listed or mistaken for one that needs no starting.
        self.take_back_leftover_rungs(room_id, media_id).await;

        if !warm_wait.is_zero() {
            self.warm_best_rung(room_id, media_id, warm_wait).await;
        }
        self.learn_source_metadata(room_id, media_id, false).await;
        let live = self.live_rungs(room_id, media_id).await?;
        let offered = self.offered_rungs(room_id, media_id, &live);
        Ok(RungLadder { offered, live })
    }

    /// The rungs of a stream of this node a viewer may pick, in ladder order:
    /// the live ones whatever their state, and otherwise the eligible ones a
    /// pick would not be refused on account of a failure cooldown.
    fn offered_rungs(&self, room_id: &str, media_id: &str, live: &[String]) -> Vec<String> {
        let deadline = std::time::Instant::now() + RUNG_READY_TIMEOUT;
        let state = self.inner.state.lock().expect("transcode state poisoned");
        let source = state.get(&(room_id.to_string(), media_id.to_string()));
        let eligible: Vec<&str> = eligible_presets_for(&self.inner.config.presets, source)
            .iter()
            .map(|preset| preset.name.as_str())
            .collect();
        self.inner
            .config
            .presets
            .iter()
            .filter(|preset| {
                live.contains(&preset.name)
                    || (eligible.contains(&preset.name.as_str())
                        && !source
                            .and_then(|source| source.rungs.get(&preset.name))
                            .is_some_and(|rung| rung.cooling_down_past(deadline)))
            })
            .map(|preset| preset.name.clone())
            .collect()
    }

    /// Brings the best rung of a stream of this node that is not live yet
    /// live, and waits up to `wait` for it. The demand lasts exactly as long
    /// as this wait: a ladder request that stops waiting, because the rung
    /// cannot start now or took too long, leaves no rung to encode behind it.
    async fn warm_best_rung(self: &Arc<Self>, room_id: &str, media_id: &str, wait: Duration) {
        if self.inner.capacity_saturated() {
            return;
        }
        self.learn_source_metadata(room_id, media_id, false).await;

        let key = (room_id.to_string(), media_id.to_string());
        let deadline = tokio::time::Instant::now() + wait;
        let mut best_cold = None;
        for preset in self.eligible_presets(room_id, media_id) {
            if self
                .rung_is_registered(room_id, &rung_stream_name(media_id, &preset.name))
                .await
            {
                continue;
            }
            // A rung that cannot come live within the wait (it is in its
            // failure cooldown) is left to a later request.
            if self
                .inner
                .waiting_refusal(
                    &key,
                    &preset.name,
                    &self.inner.config.presets,
                    deadline.into_std(),
                )
                .is_some()
            {
                continue;
            }
            best_cold = Some(preset.name.clone());
            break;
        }
        let Some(rung) = best_cold else {
            return;
        };
        let rung_key = rung_stream_name(media_id, &rung);

        self.inner
            .add_viewer(room_id, media_id, &rung, ViewerRole::Warming);
        let guard = RungViewerGuard {
            inner: Some(Arc::clone(&self.inner)),
            key,
            rung: rung.clone(),
            role: ViewerRole::Warming,
        };
        loop {
            if self.rung_is_registered(room_id, &rung_key).await {
                break;
            }
            if self
                .inner
                .waiting_refusal(
                    &guard.key,
                    &rung,
                    &self.inner.config.presets,
                    deadline.into_std(),
                )
                .is_some()
            {
                break;
            }
            if self.inner.capacity_saturated() || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(RUNG_READY_POLL).await;
        }
        drop(guard);
    }

    /// Reads the shape of a source from this node's hub while it is unknown,
    /// so that the rungs worth offering for a stream are known before anyone
    /// asks: the presets that would only re-encode at the source's own quality
    /// are left out.
    ///
    /// Nothing is learned from a stream that is not in this node's hub, and a
    /// stream that publishes no metadata is read once per session. A request
    /// stops at the metadata. The read a publish triggers also waits for the
    /// first video frame: encoders state that a stream carries no video by
    /// publishing no video fields and sending no video frame, so audio frames
    /// and [`SOURCE_VIDEO_WAIT`] without a video frame settle it. A stream that
    /// ends during that wait says nothing about the session that follows.
    async fn learn_source_metadata(
        self: &Arc<Self>,
        room_id: &str,
        media_id: &str,
        watch_for_video: bool,
    ) {
        let key = (room_id.to_string(), media_id.to_string());
        if !watch_for_video && {
            let state = self.inner.state.lock().expect("transcode state poisoned");
            state
                .get(&key)
                .is_some_and(|source| source.metadata_checked)
        } {
            return;
        }
        let Some(input) = subscribe_source_frames(&self.inner, room_id, media_id).await else {
            return;
        };
        let TranscodeInput {
            mut frames,
            source_resolution: _,
            source_frame_rate: _,
            source_video_bitrate_kbps: _,
        } = input;
        let deadline = tokio::time::Instant::now()
            + if watch_for_video {
                SOURCE_VIDEO_WAIT
            } else {
                SOURCE_METADATA_WAIT
            };
        let mut metadata = None;
        let mut states_no_video = false;
        let mut saw_video = false;
        let mut saw_audio = false;
        let stream_ended = loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break false,
                frame = frames.recv() => match frame {
                    Some(FrameData::MetaData { data, .. }) => {
                        if metadata.is_none() {
                            metadata = Some(parse_source_metadata(&data));
                            states_no_video = source_metadata_states_no_video(&data);
                        }
                        if !watch_for_video || states_no_video || saw_video {
                            break false;
                        }
                    }
                    Some(FrameData::Video { .. }) => {
                        saw_video = true;
                        if watch_for_video && metadata.is_some() {
                            break false;
                        }
                    }
                    Some(FrameData::Audio { .. }) => saw_audio = true,
                    Some(_) => {}
                    None => break true,
                },
            }
        };
        drop(frames);

        let mut state = self.inner.state.lock().expect("transcode state poisoned");
        let source = state.entry(key).or_default();
        if let Some(metadata) = metadata {
            source.source_resolution = source.source_resolution.or(metadata.resolution);
            source.source_frame_rate = source.source_frame_rate.or(metadata.frame_rate);
            source.source_video_bitrate_kbps = source
                .source_video_bitrate_kbps
                .or(metadata.video_bitrate_kbps);
            source.source_has_no_video = source.source_has_no_video || states_no_video;
        }
        source.metadata_checked = true;
        if watch_for_video && !stream_ended && saw_audio && !saw_video {
            source.source_has_no_video = true;
        }
    }

    /// The names of the configured rungs of a stream that are registered, in
    /// ladder order.
    async fn live_rungs(&self, room_id: &str, media_id: &str) -> StreamResult<Vec<String>> {
        let mut live = Vec::new();
        for preset in &self.inner.config.presets {
            match self
                .inner
                .registry
                .get_active_generation(room_id, &rung_stream_name(media_id, &preset.name))
                .await
            {
                Ok(Some(_)) => live.push(preset.name.clone()),
                Ok(None) => {}
                Err(error) => {
                    return Err(StreamError::RegistryError(format!(
                        "Failed to look up the rungs of {room_id}/{media_id}: {error}"
                    )));
                }
            }
        }
        Ok(live)
    }

    /// Ensure the rung `rung` of `media_id` is servable from this node:
    ///
    /// * a rung registered by any node resolves immediately (this node's
    ///   serving path relays it when the owner is remote);
    /// * otherwise the rung is brought live on the node that owns the source
    ///   (by this node when it owns the source, or by the owner when this node
    ///   asks it for a viewer of its own), and this call waits until the rung
    ///   is registered.
    ///
    /// The request fails with the reason when the owner cannot provide the
    ///   rung or it did not come live in time; the viewer then picks another
    ///   quality.
    ///
    /// The returned guard keeps the rung non-idle for the viewer's session
    /// and must be held by the serving layer.
    pub async fn ensure_rung_stream(
        self: &Arc<Self>,
        room_id: &str,
        media_id: &str,
        rung: &str,
    ) -> StreamResult<RungViewerGuard> {
        if !self.inner.config.presets.iter().any(|p| p.name == rung) {
            return Err(StreamError::InvalidStreamKey(format!(
                "unknown transcode rung '{rung}'"
            )));
        }
        let rung_key = rung_stream_name(media_id, rung);

        // A quality an earlier owner of the source left registered is taken
        // back first, when this node owns the source: picking it must start
        // it here, not fail on the leftover.
        self.take_back_leftover_rungs(room_id, media_id).await;

        // A rung that any node already registered needs no scheduling; the
        // normal serving/relay paths resolve it.
        if self.rung_is_registered(room_id, &rung_key).await {
            return Ok(self.attach_rung_viewer(room_id, media_id, rung));
        }

        // Only the owner of a source schedules its rungs. A viewer on another
        // node asks the owner to bring the rung live, and picks another
        // quality when the owner refuses or cannot be asked.
        match self
            .inner
            .registry
            .get_active_generation(room_id, media_id)
            .await
        {
            Ok(Some(info)) if info.node_id != self.inner.local_node_id => {
                if let Err(reason) = self
                    .start_rung_elsewhere(&info, room_id, media_id, rung)
                    .await
                {
                    return Err(StreamError::ResourceExhausted(format!(
                        "transcode rung '{rung}' for {room_id}/{media_id} is not available: {reason}"
                    )));
                }
                return self
                    .wait_for_registered_rung(room_id, media_id, rung, &rung_key)
                    .await;
            }
            // No rung of a stream that is not live.
            Ok(None) => return Err(rung_of_ended_stream(room_id, media_id, rung)),
            Ok(Some(_)) => {}
            Err(error) => {
                return Err(StreamError::RegistryError(format!(
                    "Failed to look up publisher for {room_id}/{media_id}: {error}"
                )));
            }
        }

        self.learn_source_metadata(room_id, media_id, false).await;
        // A capacity verdict from before this viewer arrived says nothing
        // about its demand: the scheduler has to weigh the demand first.
        let arrived = std::time::Instant::now();
        self.inner
            .add_viewer(room_id, media_id, rung, ViewerRole::WaitingSession);
        let mut guard = RungViewerGuard {
            inner: Some(Arc::clone(&self.inner)),
            key: (room_id.to_string(), media_id.to_string()),
            rung: rung.to_string(),
            role: ViewerRole::WaitingSession,
        };

        let deadline = tokio::time::Instant::now() + RUNG_READY_TIMEOUT;
        loop {
            if self.rung_is_registered(room_id, &rung_key).await {
                // Upgrade the guard from waiting to subscribed: release()
                // decrements by its current role, so move the count across
                // before flipping the role. Leaving the waiting count behind
                // would block the idle timeout forever.
                let mut state = self.inner.state.lock().expect("transcode state poisoned");
                if let Some(rung_state) = state
                    .get_mut(&guard.key)
                    .and_then(|source| source.rungs.get_mut(&guard.rung))
                {
                    rung_state.waiting_viewers = rung_state.waiting_viewers.saturating_sub(1);
                    rung_state.waiting_sessions = rung_state.waiting_sessions.saturating_sub(1);
                    rung_state.subscribers = rung_state.subscribers.saturating_add(1);
                    if let Some(running) = rung_state.running.as_mut() {
                        running.idle_since = None;
                        running.watched = true;
                    }
                    drop(state);
                    guard.role = ViewerRole::Subscribed;
                    return Ok(guard);
                }
                // The entry vanished (source ended); fail below on this
                // iteration's verdict.
            }

            if let Some(error) = self.inner.waiting_refusal(
                &guard.key,
                rung,
                &self.inner.config.presets,
                deadline.into_std(),
            ) {
                guard.release();
                info!(room_id, media_id, rung, %error, "A viewer's pick of a quality is refused");
                return Err(error);
            }

            // No worker has a free slot and no rung would give one up: only a
            // viewer leaving a rung changes that, and waiting does not bring
            // it about.
            if self.inner.no_capacity_for_viewer(arrived) {
                guard.release();
                info!(
                    room_id,
                    media_id,
                    rung,
                    "A viewer's pick of a quality is refused: every transcode worker is busy with a quality other viewers watch"
                );
                return Err(StreamError::ResourceExhausted(format!(
                    "transcode rung '{rung}' for {room_id}/{media_id} is not available: every transcode worker is busy with a quality other viewers watch"
                )));
            }

            if tokio::time::Instant::now() >= deadline {
                warn!(
                    room_id,
                    media_id, rung, "A viewer's pick of a quality did not come live in time"
                );
                return Err(StreamError::ResourceExhausted(format!(
                    "transcode rung '{rung}' for {room_id}/{media_id} did not become ready in time"
                )));
            }
            tokio::time::sleep(RUNG_READY_POLL).await;
        }
    }

    /// Gives the manager the way to the owners of the sources this node does
    /// not own. A viewer here then asks the owner of a stream to bring a rung
    /// of it live.
    pub(crate) fn set_rung_starter(&self, starter: Arc<dyn RungStarter>) {
        let _ = self.inner.rung_starter.set(starter);
    }

    /// Asks the owner of a stream to bring one of its rungs live, and fails
    /// with the owner's reason when it does not.
    async fn start_rung_elsewhere(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        rung: &str,
    ) -> Result<(), String> {
        let Some(starter) = self.inner.rung_starter.get() else {
            return Err("this node has no way to the owner of the stream".to_string());
        };
        match starter.start_rung(owner, room_id, media_id, rung).await {
            Ok(RungStart::Live) => Ok(()),
            Ok(RungStart::Refused(reason)) => Err(reason),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Waits until a rung another node brought live is registered, which it
    /// is as a rule once the owner has answered. This node registers no demand
    /// for the rung: it schedules no rung of a source it does not own, although
    /// it relays the source.
    async fn wait_for_registered_rung(
        &self,
        room_id: &str,
        media_id: &str,
        rung: &str,
        rung_key: &str,
    ) -> StreamResult<RungViewerGuard> {
        let deadline = std::time::Instant::now() + RUNG_READY_TIMEOUT;
        loop {
            if self.rung_is_registered(room_id, rung_key).await {
                return Ok(self.attach_rung_viewer(room_id, media_id, rung));
            }
            if std::time::Instant::now() >= deadline {
                return Err(StreamError::ResourceExhausted(format!(
                    "transcode rung '{rung}' for {room_id}/{media_id} did not become ready in time"
                )));
            }
            tokio::time::sleep(RUNG_READY_POLL).await;
        }
    }

    /// Register an already-live rung viewer (local session or relay
    /// subscription served by this node) without the waiting phase.
    pub fn attach_rung_viewer(&self, room_id: &str, media_id: &str, rung: &str) -> RungViewerGuard {
        self.inner
            .add_viewer(room_id, media_id, rung, ViewerRole::Subscribed);
        RungViewerGuard {
            inner: Some(Arc::clone(&self.inner)),
            key: (room_id.to_string(), media_id.to_string()),
            rung: rung.to_string(),
            role: ViewerRole::Subscribed,
        }
    }

    /// Refresh viewer accounting for a rung-addressed stream key. Returns
    /// `None` when the key is not a rung of a configured preset.
    #[must_use]
    pub fn attach_rung_viewer_for_stream_key(
        &self,
        room_id: &str,
        stream_name: &str,
    ) -> Option<RungViewerGuard> {
        let (base, rung) = split_rung_stream_name(stream_name)?;
        self.inner
            .config
            .presets
            .iter()
            .any(|preset| preset.name == rung)
            .then(|| self.attach_rung_viewer(room_id, base, rung))
    }

    async fn rung_is_registered(&self, room_id: &str, rung_key: &str) -> bool {
        matches!(
            self.inner
                .registry
                .get_active_generation(room_id, rung_key)
                .await,
            Ok(Some(_))
        )
    }

    /// Marks a rung as one this node runs, for a test that registers a live
    /// rung behind the manager's back: a registration of this node that it
    /// does not run is one an earlier process of it left, and is taken back
    /// when relied on.
    #[cfg(test)]
    pub(crate) fn note_rung_running(&self, room_id: &str, media_id: &str, rung: &str) {
        let mut state = self.inner.state.lock().expect("transcode state poisoned");
        let rung_state = state
            .entry((room_id.to_string(), media_id.to_string()))
            .or_default()
            .rungs
            .entry(rung.to_string())
            .or_default();
        *rung_state = RungState {
            running: Some(RunningRung {
                cancel: tokio_util::sync::CancellationToken::new(),
                idle_since: None,
                watched: true,
            }),
            ..RungState::default()
        };
    }

    /// Record that a source stream has ended on this node: cancel all its
    /// rungs and drop the bookkeeping.
    pub fn note_source_ended(&self, room_id: &str, media_id: &str) {
        self.inner.clear_source(room_id, media_id);
    }

    /// Record that a source stream has started publishing on this node:
    /// drop the previous session's metadata while keeping rung demand, so
    /// eligibility is decided from this session's `onMetaData` and not from
    /// whatever an earlier publish negotiated. Encoders restart the stream
    /// (new RTMP session, new metadata) to change output parameters; a
    /// shorter stream at 720p followed by a longer one at 1080p60 must not
    /// have its rungs judged against the 720p session forever.
    pub fn note_source_started(&self, room_id: &str, media_id: &str) {
        let mut state = self.inner.state.lock().expect("transcode state poisoned");
        if let Some(source) = state.get_mut(&(room_id.to_string(), media_id.to_string())) {
            source.source_resolution = None;
            source.source_frame_rate = None;
            source.source_video_bitrate_kbps = None;
            source.source_has_no_video = false;
            source.metadata_checked = false;
            source.leftovers_taken_back = false;
        }
        drop(state);
        self.inner.schedule_wake.notify_one();
    }

    /// Read the shape of a source of this node as soon as it publishes, so
    /// that the first request for its qualities is answered with the right
    /// rungs and no request waits for the probe.
    fn learn_source_metadata_soon(self: &Arc<Self>, room_id: &str, media_id: &str) {
        let manager = Arc::clone(self);
        let (room_id, media_id) = (room_id.to_string(), media_id.to_string());
        self.inner.tasks.spawn(
            self.inner
                .shutdown
                .clone()
                .run_until_cancelled_owned(async move {
                    manager
                        .learn_source_metadata(&room_id, &media_id, true)
                        .await;
                }),
        );
    }

    /// Take the qualities of a source back for this node as it publishes the
    /// source, in the background.
    fn reclaim_rungs(self: &Arc<Self>, room_id: &str, media_id: &str) {
        let manager = Arc::clone(self);
        let (room_id, media_id) = (room_id.to_string(), media_id.to_string());
        self.inner.tasks.spawn(
            self.inner
                .shutdown
                .clone()
                .run_until_cancelled_owned(async move {
                    manager.take_back_leftover_rungs(&room_id, &media_id).await;
                }),
        );
    }

    /// Take the qualities an earlier owner of the source left registered back
    /// before they are relied on: listed, picked, or asked for by playlist.
    ///
    /// A puller publishes a source into this node's hub before this node
    /// registers as its owner, so the word of the publish can come too early
    /// for the owner to be known. The check is kept until it has run with the
    /// owner known, and runs again each time the source starts on this node;
    /// in between it costs nothing.
    pub async fn take_back_leftover_rungs(&self, room_id: &str, media_id: &str) {
        if !self.inner.leftovers_pending(room_id, media_id) {
            return;
        }
        if self.reclaim_leftover_rungs(room_id, media_id).await {
            self.inner.note_leftovers_taken_back(room_id, media_id);
        }
    }

    /// Take the qualities of a source back for the node the registry names
    /// its owner. Only the owner of a source runs its qualities, so a
    /// registration of one of them that this node does not run was left by an
    /// owner that went away without unregistering it, under its own node name
    /// or under this node's from an earlier process of it. Listed as live,
    /// such a quality refused every pick until the registration's lease
    /// expired, which can be a heartbeat later than the source's own.
    ///
    /// Returns whether the owner is known, which settles the question for this
    /// source: another node's qualities are its own to run.
    async fn reclaim_leftover_rungs(&self, room_id: &str, media_id: &str) -> bool {
        // A relay pull publishes a source of another node into this node's
        // hub as well: the node the registry names is the one to act.
        let owner = match self
            .inner
            .registry
            .get_active_generation(room_id, media_id)
            .await
        {
            Ok(Some(owner)) => owner,
            Ok(None) => return false,
            Err(error) => {
                debug!(
                    room_id,
                    media_id,
                    %error,
                    "The owner of a source is unknown; its leftover qualities are left alone"
                );
                return false;
            }
        };
        if owner.node_id != self.inner.local_node_id {
            return true;
        }
        for preset in &self.inner.config.presets {
            let rung_key = rung_stream_name(media_id, &preset.name);
            let rung = match self
                .inner
                .registry
                .get_active_generation(room_id, &rung_key)
                .await
            {
                Ok(Some(rung)) => rung,
                Ok(None) => continue,
                Err(error) => {
                    debug!(
                        room_id,
                        media_id,
                        rung = %preset.name,
                        %error,
                        "A quality of a source was not found in the registry"
                    );
                    continue;
                }
            };
            let run_here = {
                let state = self.inner.state.lock().expect("transcode state poisoned");
                state
                    .get(&(room_id.to_string(), media_id.to_string()))
                    .and_then(|source| source.rungs.get(&preset.name))
                    .is_some_and(|rung_state| rung_state.running.is_some())
            };
            if rung.node_id == self.inner.local_node_id && run_here {
                continue;
            }
            info!(
                room_id,
                media_id,
                rung = %preset.name,
                "Taking back a quality an earlier owner of the stream left registered"
            );
            if let Err(error) = self
                .inner
                .registry
                .deactivate_generation_if_lease_matches(
                    room_id,
                    &rung_key,
                    &rung.generation_id,
                    rung.lease_epoch,
                )
                .await
            {
                warn!(
                    room_id,
                    media_id,
                    rung = %preset.name,
                    %error,
                    "Failed to take back a quality an earlier owner of the stream left registered"
                );
            }
        }
        true
    }

    /// Consume hub publish lifecycle events to keep per-source session state
    /// honest. A source end cancels its rungs and drops its bookkeeping; a
    /// source start clears stale metadata from a previous session, reads the
    /// new session's, and takes back the qualities an earlier owner left
    /// registered. Rung publications carry the rung stream name, which
    /// never matches a source's `(room, media)` key, so they land as harmless
    /// no-ops.
    pub fn spawn_lifecycle_watcher(
        self: &Arc<Self>,
        mut events: synctv_xiu::streamhub::define::BroadcastEventReceiver,
    ) -> tokio::task::JoinHandle<()> {
        use synctv_xiu::streamhub::define::BroadcastEvent;

        let manager = Arc::downgrade(self);
        let shutdown = self.inner.shutdown.clone();
        self.inner.tasks.spawn(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    event = events.recv() => event,
                };
                let Some(manager) = manager.upgrade() else { break };
                match event {
                    Ok(BroadcastEvent::Publish { identifier, .. }) => {
                        let StreamIdentifier::Rtmp {
                            app_name,
                            stream_name,
                        } = identifier;
                        manager.note_source_started(&app_name, &stream_name);
                        if split_rung_stream_name(&stream_name).is_none() {
                            manager.learn_source_metadata_soon(&app_name, &stream_name);
                            manager.reclaim_rungs(&app_name, &stream_name);
                        }
                    }
                    Ok(BroadcastEvent::UnPublish { identifier, .. }) => {
                        let StreamIdentifier::Rtmp {
                            app_name,
                            stream_name,
                        } = identifier;
                        manager.note_source_ended(&app_name, &stream_name);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        warn!(
                            count,
                            "Transcode lifecycle watcher lagged; stale source metadata may persist until the next pick refreshes it"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }
}

impl ManagerInner {
    /// Whether the last placement found every worker at capacity and no job
    /// has started or ended since.
    fn capacity_saturated(&self) -> bool {
        self.capacity_saturated
            .lock()
            .expect("transcode capacity poisoned")
            .is_some()
    }

    /// Whether no rung can start for a viewer who arrived at `arrived`: a
    /// placement since then found every worker at capacity, no job has started
    /// or ended since, and no slot is being or about to be given up for a
    /// viewer.
    fn no_capacity_for_viewer(&self, arrived: std::time::Instant) -> bool {
        let saturated = self
            .capacity_saturated
            .lock()
            .expect("transcode capacity poisoned")
            .is_some_and(|since| since >= arrived);
        if !saturated || self.slot_releasing() {
            return false;
        }
        let state = self.state.lock().expect("transcode state poisoned");
        !state
            .values()
            .flat_map(|source| source.rungs.values())
            .any(RungState::is_unwatched)
    }

    /// Record that a placement found every worker at capacity and no rung
    /// gave up its slot.
    fn note_capacity_saturated(&self) {
        *self
            .capacity_saturated
            .lock()
            .expect("transcode capacity poisoned") = Some(std::time::Instant::now());
    }

    /// Record that a job started or ended, so a worker may have a free slot.
    fn note_capacity_free(&self) {
        *self
            .capacity_saturated
            .lock()
            .expect("transcode capacity poisoned") = None;
    }

    /// Why a viewer waiting for `rung` of a stream of this node will not see
    /// it come live before `deadline`, when that is already known: the source
    /// ended or carries no video, the rung is unsupported for it or would only
    /// re-encode at the source's own quality, or its failure cooldown outlasts
    /// the deadline.
    fn waiting_refusal(
        &self,
        key: &SourceKey,
        rung: &str,
        presets: &[TranscodePreset],
        deadline: std::time::Instant,
    ) -> Option<StreamError> {
        let (room_id, media_id) = (&key.0, &key.1);
        let state = self.state.lock().expect("transcode state poisoned");
        let Some(source) = state.get(key) else {
            // The source ended while something waited for one of its rungs.
            return Some(rung_of_ended_stream(room_id, media_id, rung));
        };
        let rung_state = source.rungs.get(rung)?;
        if let Some(reason) = &rung_state.unsupported {
            return Some(StreamError::InvalidState(format!(
                "transcode rung '{rung}' for {room_id}/{media_id}: {reason}"
            )));
        }
        if source.source_has_no_video {
            return Some(StreamError::InvalidState(format!(
                "transcode rung '{rung}' for {room_id}/{media_id}: the source has no video"
            )));
        }
        if presets
            .iter()
            .find(|preset| preset.name == rung)
            .is_some_and(|preset| rung_reencodes_same_quality(preset, source))
        {
            return Some(StreamError::InvalidState(format!(
                "transcode rung '{rung}' for {room_id}/{media_id} would only re-encode at the source's own quality"
            )));
        }
        // A rung that failed lately is not scheduled until its cooldown is
        // over.
        if rung_state.cooling_down_past(deadline) {
            return Some(StreamError::ResourceExhausted(format!(
                "transcode rung '{rung}' for {room_id}/{media_id} is not available: it failed lately and cools down"
            )));
        }
        None
    }

    /// Stop a rung nobody has watched yet to free its slot for a viewer
    /// waiting for another one, and return the rung stopped.
    fn yield_unwatched_rung(&self) -> Option<(SourceKey, String)> {
        let state = self.state.lock().expect("transcode state poisoned");
        let viewer_waits = state.values().any(|source| {
            source
                .rungs
                .values()
                .any(|rung| rung.running.is_none() && rung.waiting_sessions > 0)
        });
        if !viewer_waits {
            return None;
        }
        let stopped = state.iter().find_map(|(key, source)| {
            source.rungs.iter().find_map(|(rung, rung_state)| {
                let running = rung_state.running.as_ref()?;
                rung_state
                    .is_unwatched()
                    .then(|| (key.clone(), rung.clone(), running.cancel.clone()))
            })
        });
        if let Some((key, rung, cancel)) = &stopped {
            info!(
                room_id = %key.0,
                media_id = %key.1,
                rung = %rung,
                "Stopping a transcode rung nobody watches for a viewer waiting for another one"
            );
            cancel.cancel();
        }
        stopped.map(|(key, rung, _)| (key, rung))
    }

    /// Whether a worker is letting go of the slot of a job it was told to
    /// stop: a rung that is stopping, or a job of a source that just ended on
    /// this node and took its rungs out of the state with it.
    fn slot_releasing(&self) -> bool {
        if *self
            .ended_source_jobs
            .lock()
            .expect("transcode state poisoned")
            > 0
        {
            return true;
        }
        self.state
            .lock()
            .expect("transcode state poisoned")
            .values()
            .flat_map(|source| source.rungs.values())
            .any(RungState::is_stopping)
    }

    fn add_viewer(&self, room_id: &str, media_id: &str, rung: &str, role: ViewerRole) {
        let mut state = self.state.lock().expect("transcode state poisoned");
        let source = state
            .entry((room_id.to_string(), media_id.to_string()))
            .or_default();
        let rung_state = source.rungs.entry(rung.to_string()).or_default();
        match role {
            ViewerRole::WaitingSession => {
                rung_state.waiting_viewers = rung_state.waiting_viewers.saturating_add(1);
                rung_state.waiting_sessions = rung_state.waiting_sessions.saturating_add(1);
            }
            ViewerRole::Warming => {
                rung_state.waiting_viewers = rung_state.waiting_viewers.saturating_add(1);
            }
            ViewerRole::Subscribed => {
                rung_state.subscribers = rung_state.subscribers.saturating_add(1);
                if let Some(running) = rung_state.running.as_mut() {
                    running.idle_since = None;
                    running.watched = true;
                }
            }
        }
        drop(state);
        self.schedule_wake.notify_one();
    }

    /// Cancel every rung of a source and remove its state. Called when the
    /// source stops publishing on this node.
    fn clear_source(&self, room_id: &str, media_id: &str) {
        let cancels = {
            let mut state = self.state.lock().expect("transcode state poisoned");
            state
                .remove(&(room_id.to_string(), media_id.to_string()))
                .map_or_else(Vec::new, |source| {
                    source
                        .rungs
                        .into_values()
                        .filter_map(|rung_state| rung_state.running.map(|running| running.cancel))
                        .collect::<Vec<_>>()
                })
        };
        // The jobs keep their slots until they stop, and no longer show in
        // the state: count them until they do.
        if !cancels.is_empty() {
            *self
                .ended_source_jobs
                .lock()
                .expect("transcode state poisoned") += cancels.len();
        }
        for cancel in cancels {
            cancel.cancel();
        }
        self.schedule_wake.notify_one();
    }

    /// Whether the qualities an earlier owner of the source left registered
    /// still have to be taken back. A source without state here has not been
    /// checked in its session.
    fn leftovers_pending(&self, room_id: &str, media_id: &str) -> bool {
        self.state
            .lock()
            .expect("transcode state poisoned")
            .get(&(room_id.to_string(), media_id.to_string()))
            .is_none_or(|source| !source.leftovers_taken_back)
    }

    /// Record that the qualities of the source were taken back, or that there
    /// are none this node could take back.
    fn note_leftovers_taken_back(&self, room_id: &str, media_id: &str) {
        self.state
            .lock()
            .expect("transcode state poisoned")
            .entry((room_id.to_string(), media_id.to_string()))
            .or_default()
            .leftovers_taken_back = true;
    }

    /// Record a submission rejection (`job` is absent) or the outcome of
    /// the specific running job. A previous session may finish after a restart.
    fn note_rung_finished(
        &self,
        room_id: &str,
        media_id: &str,
        rung: &str,
        job: Option<&CancellationToken>,
        outcome: &Result<(), TranscodeError>,
    ) {
        let mut wake = false;
        // Whether the source of the job ended meanwhile and its state went
        // with it: the job was then counted as one still holding a slot.
        let source_ended = {
            let mut state = self.state.lock().expect("transcode state poisoned");
            let now = std::time::Instant::now();
            let key = (room_id.to_string(), media_id.to_string());
            let recorded = state
                .get_mut(&key)
                .and_then(|source| source.rungs.get_mut(rung))
                .filter(|rung_state| {
                    rung_state.running.as_ref().map(|running| &running.cancel) == job
                });
            let mut source_ended = false;
            if let Some(rung_state) = recorded {
                rung_state.running = None;
                wake = true;
                match outcome {
                    Ok(()) => {
                        debug!(room_id, media_id, rung, "Transcode rung ended");
                    }
                    Err(TranscodeError::Unsupported(reason)) => {
                        warn!(
                            room_id,
                            media_id, rung, reason, "Transcode rung permanently unsupported"
                        );
                        rung_state.unsupported = Some(reason.clone());
                    }
                    Err(error) => {
                        warn!(room_id, media_id, rung, %error, "Transcode rung failed");
                        rung_state.last_failure = Some(now);
                    }
                }
            } else {
                source_ended = job.is_some();
            }
            prune_source(&mut state, &key);
            source_ended
        };
        if source_ended {
            let mut ending = self
                .ended_source_jobs
                .lock()
                .expect("transcode state poisoned");
            *ending = ending.saturating_sub(1);
        }
        // A slot this job held is free again, whatever became of the
        // bookkeeping of its stream: the source may have ended meanwhile.
        if job.is_some() {
            self.note_capacity_free();
        }
        if wake {
            self.schedule_wake.notify_one();
        }
    }
}

async fn scheduler_loop(inner: Arc<ManagerInner>) {
    loop {
        tokio::select! {
            () = inner.schedule_wake.notified() => {}
            () = tokio::time::sleep(SCHEDULER_TICK) => {}
        }
        scheduler_tick(&inner).await;
    }
}

/// One scheduling round. Locks are only held for synchronous bookkeeping;
/// every `.await` happens on owned data.
async fn scheduler_tick(inner: &Arc<ManagerInner>) {
    let now = std::time::Instant::now();

    // Stop rungs idle past the grace period. One already told to stop is
    // leaving on its own.
    let idle_stops = {
        let state = inner.state.lock().expect("transcode state poisoned");
        state
            .iter()
            .flat_map(|((room_id, media_id), source)| {
                source.rungs.iter().filter_map(move |(rung, rung_state)| {
                    let running = rung_state.running.as_ref()?;
                    (!running.cancel.is_cancelled()
                        && running.idle_since.is_some_and(|idle_since| {
                            now.duration_since(idle_since) >= RUNG_IDLE_GRACE
                        }))
                    .then(|| {
                        (
                            (room_id.clone(), media_id.clone()),
                            rung.clone(),
                            running.cancel.clone(),
                        )
                    })
                })
            })
            .collect::<Vec<_>>()
    };
    for ((room_id, media_id), rung, cancel) in idle_stops {
        info!(
            room_id = %room_id,
            media_id = %media_id,
            rung = %rung,
            "Stopping idle transcode rung"
        );
        cancel.cancel();
    }

    // Pick the most-demanded schedulable rung.
    let picked = {
        let state = inner.state.lock().expect("transcode state poisoned");
        pick_most_demanded(&state, &inner.config.presets, now).map(
            |((room_id, media_id), rung, demand)| {
                (room_id.clone(), media_id.clone(), rung.to_string(), demand)
            },
        )
    };

    let Some((room_id, media_id, rung, demand)) = picked else {
        return;
    };
    let Some(preset) = inner.config.presets.iter().find(|p| p.name == rung) else {
        return;
    };
    let preset = preset.clone();
    let job = TranscodeJob {
        room_id: room_id.clone(),
        media_id: media_id.clone(),
        preset,
    };

    // Subscribe to the source before submitting so the job never races the
    // stream disappearing mid-startup.
    let Some(input) = subscribe_source_frames(inner, &room_id, &media_id).await else {
        info!(
            room_id,
            media_id, rung, "Source gone before transcode submission; dropping demand"
        );
        inner.clear_source(&room_id, &media_id);
        return;
    };
    // Only the supervisor of an accepted job polls these slots. A rejected
    // input or a finished publisher has no worker left to supply metadata.
    let cancel = inner.shutdown.child_token();
    let observe_metadata = {
        let inner = Arc::clone(inner);
        let key = (room_id.clone(), media_id.clone());
        let rung = rung.clone();
        let job_cancel = cancel.clone();
        let resolution_slot = Arc::clone(&input.source_resolution);
        let frame_rate_slot = Arc::clone(&input.source_frame_rate);
        let video_bitrate_slot = Arc::clone(&input.source_video_bitrate_kbps);
        async move {
            loop {
                let (resolution, frame_rate, video_bitrate) = {
                    let resolution = *resolution_slot.lock().expect("resolution slot poisoned");
                    let frame_rate = *frame_rate_slot.lock().expect("frame-rate slot poisoned");
                    let video_bitrate = *video_bitrate_slot.lock().expect("bitrate slot poisoned");
                    (resolution, frame_rate, video_bitrate)
                };
                if resolution.is_some() || frame_rate.is_some() || video_bitrate.is_some() {
                    let mut state = inner.state.lock().expect("transcode state poisoned");
                    if let Some(source) = state.get_mut(&key)
                        && source
                            .rungs
                            .get(&rung)
                            .and_then(|state| state.running.as_ref())
                            .is_some_and(|running| running.cancel == job_cancel)
                    {
                        if let Some(resolution) = resolution {
                            source.source_resolution = Some(resolution);
                        }
                        if let Some(frame_rate) = frame_rate {
                            source.source_frame_rate = Some(frame_rate);
                        }
                        if let Some(video_bitrate) = video_bitrate {
                            source.source_video_bitrate_kbps = Some(video_bitrate);
                        }
                    }
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };

    info!(room_id, media_id, rung, demand, "Submitting transcode job");
    // Offer the job to the workers in priority order; rejections return the
    // input untouched so the next worker can take it.
    let mut input = input;
    let mut started: Option<(TranscodeJobHandle, TranscodeOutputReceiver, String)> = None;
    let mut at_capacity = false;
    let mut unsupported: Option<String> = None;
    let mut failed: Option<String> = None;
    for slot in &inner.workers {
        match slot.worker.start(job.clone(), input) {
            Ok((handle, output)) => {
                started = Some((handle, output, slot.label.clone()));
                break;
            }
            Err((error, returned_input)) => {
                input = returned_input;
                match error {
                    TranscodeError::CapacityExhausted => {
                        at_capacity = true;
                        debug!(
                            room_id, media_id, rung,
                            worker = %slot.label,
                            "Transcode worker at capacity; trying the next worker"
                        );
                    }
                    TranscodeError::Unsupported(reason) => {
                        warn!(
                            room_id, media_id, rung,
                            worker = %slot.label,
                            reason,
                            "Transcode worker cannot run this job"
                        );
                        unsupported = unsupported.or(Some(reason));
                    }
                    TranscodeError::Failed(reason) => {
                        warn!(
                            room_id, media_id, rung,
                            worker = %slot.label,
                            reason,
                            "Transcode worker failed to start the job"
                        );
                        failed = failed.or(Some(reason));
                    }
                }
            }
        }
    }

    let Some((handle, output, worker_label)) = started else {
        if at_capacity {
            // A rung nobody watches gives up its slot for the waiting viewer.
            // A job that is stopping gives it up in a moment, whether its rung
            // idled out or its source just ended. Either way the job is placed
            // again once the slot is released, rather than after the capacity
            // backoff.
            let yielded = inner.yield_unwatched_rung().is_some();
            if yielded || inner.slot_releasing() {
                let deadline = tokio::time::Instant::now() + SLOT_RELEASE_WAIT;
                while inner.slot_releasing() {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(RUNG_READY_POLL).await;
                }
                inner.schedule_wake.notify_one();
                return;
            }
            inner.note_capacity_saturated();
            debug!(
                room_id,
                media_id, rung, "A transcode worker is at capacity; backing off"
            );
            tokio::time::sleep(CAPACITY_BACKOFF).await;
            inner.schedule_wake.notify_one();
        } else if let Some(reason) = failed {
            inner.note_rung_finished(
                &room_id,
                &media_id,
                &rung,
                None,
                &Err(TranscodeError::Failed(reason)),
            );
        } else if let Some(reason) = unsupported {
            // Permanent only when every worker rejected this source as unsupported.
            inner.note_rung_finished(
                &room_id,
                &media_id,
                &rung,
                None,
                &Err(TranscodeError::Unsupported(reason)),
            );
        }
        return;
    };

    {
        let mut state = inner.state.lock().expect("transcode state poisoned");
        let rung_state = state
            .get_mut(&(room_id.clone(), media_id.clone()))
            .and_then(|source| source.rungs.get_mut(&rung));
        // The entry may have vanished if the source ended in between.
        if let Some(rung_state) = rung_state {
            // Whoever asked for the rung may have stopped waiting while the
            // job was placed: such a rung starts idle.
            let unwatched = rung_state.waiting_viewers == 0 && rung_state.subscribers == 0;
            rung_state.running = Some(RunningRung {
                cancel: cancel.clone(),
                idle_since: unwatched.then(std::time::Instant::now),
                watched: false,
            });
        } else {
            cancel.cancel();
            handle.cancel.cancel();
            return;
        }
    }
    inner.note_capacity_free();
    info!(
        room_id, media_id, rung,
        worker = %worker_label,
        "Transcode job started"
    );

    let supervisor_inner = Arc::clone(inner);
    let (supervisor_room, supervisor_media, supervisor_rung) =
        (room_id.clone(), media_id.clone(), rung.clone());
    let publisher = publisher::RungPublisher {
        room_id: room_id.clone(),
        rung_stream_name: job.rung_stream_name(),
        generation_id: Uuid::new(),
    };
    let registry = Arc::clone(&inner.registry);
    let hub_sender = inner.stream_hub_event_sender.clone();
    let node_id = inner.local_node_id.clone();
    let cluster_address = inner.local_cluster_address.clone();
    inner.tasks.spawn(async move {
        let publishing = publisher::run(
            &publisher,
            output,
            registry,
            hub_sender,
            &node_id,
            &cluster_address,
            &cancel,
        );
        tokio::pin!(publishing);
        let publisher_result = tokio::select! {
            biased;
            () = observe_metadata => publishing.await,
            result = &mut publishing => result,
        };
        // End the worker side if it is still running (it usually
        // ended on its own and closed the output channel).
        handle.cancel.cancel();
        let worker_result = tokio::time::timeout(Duration::from_secs(5), handle.done).await;
        // A publisher failure carries the more precise cause; a
        // worker failure alone still means the rung ended badly.
        let outcome = match (publisher_result, worker_result) {
            (Err(error), _) | (Ok(()), Ok(Ok(Err(error)))) => Err(error),
            (Ok(()), _) => Ok(()),
        };
        supervisor_inner.note_rung_finished(
            &supervisor_room,
            &supervisor_media,
            &supervisor_rung,
            Some(&cancel),
            &outcome,
        );
    });
}

/// The presets worth offering for one source, best-first: strictly below
/// the source resolution once it is known, and without rungs a previous
/// scheduling attempt on this node proved the source cannot provide.
/// A source with no local state yet offers the full ladder.
fn eligible_presets_for<'a>(
    presets: &'a [TranscodePreset],
    source: Option<&SourceState>,
) -> Vec<&'a TranscodePreset> {
    let Some(source) = source else {
        return presets.iter().collect();
    };
    presets
        .iter()
        .filter(|preset| !rung_reencodes_same_quality(preset, source))
        .filter(|preset| {
            source
                .rungs
                .get(&preset.name)
                .is_none_or(|rung| rung.unsupported.is_none())
        })
        .collect()
}

/// The tier's video bitrate adjusted to the actual output shape.
///
/// `video_kbps` is the reference for the tier's height at 16:9 and at the
/// `max_fps` ceiling (matching common published ladders, which are quoted
/// per resolution and frame rate). The factor scales with the actual output
/// pixel count and with the output frame rate relative to the ceiling. This
/// is what the ffmpeg worker passes as `-maxrate`/`-bufsize` and what the
/// scheduler's bitrate gate compares against the source's own published
/// bitrate.
pub(crate) fn effective_video_kbps(preset: &TranscodePreset, metadata: &SourceMetadata) -> u32 {
    let mut factor = 1.0_f64;

    if let Some((source_width, source_height)) = metadata.resolution {
        let output_height = f64::from(preset.height.min(source_height));
        let output_width = output_height * f64::from(source_width) / f64::from(source_height);
        let reference = f64::from(preset.height) * f64::from(preset.height) * 16.0 / 9.0;
        let pixel_ratio = output_width * output_height / reference;
        factor *= pixel_ratio.clamp(0.25, 2.0);
    }

    if let Some(frame_rate) = metadata
        .frame_rate
        .filter(|rate| rate.is_finite() && *rate > 0.0)
    {
        let capped = frame_rate.round().min(f64::from(preset.max_fps));
        let fps_ratio = capped / f64::from(preset.max_fps);
        factor *= fps_ratio.clamp(0.5, 1.0);
    }

    // Range-checked by the clamp; the tier itself is validated to
    // 1..=100000 kbps and the factor is clamped to [0.125, 2].
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        ((f64::from(preset.video_kbps) * factor)
            .round()
            .clamp(64.0, 100_000.0)) as u32
    }
}

/// True when the rung has nothing to give a viewer over the source: the
/// source carries no video, or its effective bitrate is not below the source's
/// published bitrate, or (when no bitrate is published) its height does not
/// step below the source height and its frame-rate ceiling does not cap a
/// higher source frame rate. Any one genuine improvement alone makes the rung
/// worth running: a same-height rung can still halve the frame rate of a
/// 1080p60 source.
fn rung_reencodes_same_quality(preset: &TranscodePreset, source: &SourceState) -> bool {
    if source.source_has_no_video {
        return true;
    }
    // Bitrate gate (when the source publishes one): a rung exists to reduce
    // the data rate. A rung whose effective bitrate is not strictly below
    // the source's cannot improve on the original - re-encoding only adds
    // generation loss - and up-transcoding a starved source (e.g. a
    // high-resolution, high-framerate, near-zero-bitrate stream) would
    // amplify it into every rung at full ladder bitrates, which is exactly
    // the shape an abusive publish takes.
    if let Some(source_kbps) = source.source_video_bitrate_kbps {
        let effective = effective_video_kbps(
            preset,
            &SourceMetadata {
                resolution: source.source_resolution,
                frame_rate: source.source_frame_rate,
                video_bitrate_kbps: None,
            },
        );
        if effective >= source_kbps {
            return true;
        }
    }

    let height_pointless = source
        .source_resolution
        .is_some_and(|(_, height)| preset.height >= height);
    // An unknown source frame rate is treated as already within the ceiling;
    // fractional rates (29.97, 59.94) round to their nominal values.
    let fps_pointless = source.source_frame_rate.is_none_or(|fps| {
        let nominal = fps.round();
        nominal.is_finite() && nominal <= f64::from(preset.max_fps)
    });
    height_pointless && fps_pointless
}

/// Choose the rung with the most waiting viewers among the schedulable
/// ones: not already running, not permanently unsupported, not in the
/// failure cooldown, and not one that would only re-encode at the source's
/// own quality. Viewers naming the rung in a request outrank ladder requests
/// offering it, however many of those wait.
fn pick_most_demanded<'a>(
    sources: &'a HashMap<SourceKey, SourceState>,
    presets: &[TranscodePreset],
    now: std::time::Instant,
) -> Option<(&'a SourceKey, &'a str, u32)> {
    let mut best: Option<(&'a SourceKey, &'a str, (u32, u32))> = None;
    for (key, source) in sources {
        for (rung, rung_state) in &source.rungs {
            if rung_state.running.is_some()
                || rung_state.unsupported.is_some()
                || rung_state.waiting_viewers == 0
            {
                continue;
            }
            if rung_state
                .last_failure
                .is_some_and(|at| now.duration_since(at) < RUNG_FAILURE_COOLDOWN)
            {
                continue;
            }
            let Some(preset) = presets.iter().find(|p| &p.name == rung) else {
                continue;
            };
            if rung_reencodes_same_quality(preset, source) {
                continue;
            }
            let demand = (rung_state.waiting_sessions, rung_state.waiting_viewers);
            if best
                .as_ref()
                .is_none_or(|(_, _, best_demand)| demand > *best_demand)
            {
                best = Some((key, rung, demand));
            }
        }
    }
    best.map(|(key, rung, (_, demand))| (key, rung, demand))
}

/// Subscribe to the source stream's FLV-format frames. Returns `None` when
/// the source is not publishing on this node.
async fn subscribe_source_frames(
    inner: &Arc<ManagerInner>,
    room_id: &str,
    media_id: &str,
) -> Option<TranscodeInput> {
    use synctv_xiu::streamhub::define::{
        DataReceiver, NotifyInfo, SubDataType, SubscribeType, SubscriberInfo,
    };

    let identifier = StreamIdentifier::Rtmp {
        app_name: room_id.to_string(),
        stream_name: media_id.to_string(),
    };
    let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
    let event = StreamHubEvent::Subscribe {
        identifier,
        info: SubscriberInfo {
            id: Uuid::new(),
            sub_type: SubscribeType::RtmpPull,
            notify_info: NotifyInfo {
                request_url: format!("transcode://{room_id}/{media_id}"),
                remote_addr: String::new(),
            },
            sub_data_type: SubDataType::Frame,
        },
        result_sender,
    };
    if send_event_with_backpressure_timeout_for(
        &inner.stream_hub_event_sender,
        event,
        STREAMHUB_EVENT_SEND_TIMEOUT,
    )
    .await
    .is_err()
    {
        return None;
    }
    let Ok(Ok((data_receiver, _statistics))) = result_receiver.await else {
        return None;
    };
    let DataReceiver { frame_receiver, .. } = data_receiver;
    let frames = frame_receiver?;
    Some(TranscodeInput {
        frames,
        source_resolution: Arc::new(std::sync::Mutex::new(None)),
        source_frame_rate: Arc::new(std::sync::Mutex::new(None)),
        source_video_bitrate_kbps: Arc::new(std::sync::Mutex::new(None)),
    })
}

/// Fields of interest parsed out of an `onMetaData` FLV script tag body.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct SourceMetadata {
    pub resolution: Option<(u32, u32)>,
    pub frame_rate: Option<f64>,
    pub video_bitrate_kbps: Option<u32>,
}

/// Parse `width`/`height`/`framerate` out of an `onMetaData` FLV script tag
/// body. Each field is optional on its own; encoders publish the frame rate
/// under either the `framerate` or `frame_rate` key.
#[must_use]
pub(crate) fn parse_source_metadata(data: &[u8]) -> SourceMetadata {
    let number = |key: &str| metadata_number(data, key);
    let resolution = match (number("width"), number("height")) {
        (Some(width), Some(height))
            if (1.0..=f64::from(u32::MAX)).contains(&width)
                && (1.0..=f64::from(u32::MAX)).contains(&height) =>
        {
            // Range-checked above; fractional metadata floors.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some((width as u32, height as u32))
        }
        _ => None,
    };
    // Sensible frame-rate envelope; rejects junk like 0 or -1 metadata.
    let frame_rate = number("framerate")
        .or_else(|| number("frame_rate"))
        .filter(|fps| (0.0..=240.0).contains(fps) && *fps > 0.0);
    // `videodatarate` is the RTMP/OBS convention for the source's video
    // bitrate in kbps; bounded to the same envelope the preset validator
    // uses.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let video_bitrate_kbps = number("videodatarate")
        .filter(|kbps| (1.0..=100_000.0).contains(kbps))
        .map(|kbps| kbps.round() as u32);
    SourceMetadata {
        resolution,
        frame_rate,
        video_bitrate_kbps,
    }
}

/// Whether the source's `onMetaData` states that the stream carries no video:
/// encoders publish `videocodecid` 0 for a stream without a video track.
#[must_use]
pub(crate) fn source_metadata_states_no_video(data: &[u8]) -> bool {
    metadata_number(data, "videocodecid") == Some(0.0)
}

/// A field of the source's `onMetaData` published as a number.
fn metadata_number(data: &[u8], key: &str) -> Option<f64> {
    use synctv_xiu::bytesio::bytes_reader::BytesReader;
    use synctv_xiu::flv::amf0::{Amf0ValueType, amf0_reader::Amf0Reader};

    let values = Amf0Reader::new(BytesReader::new(bytes::BytesMut::from(data)))
        .read_all()
        .ok()?;
    let map = values.iter().find_map(|value| match value {
        Amf0ValueType::EcmaArray(map) | Amf0ValueType::Object(map) => Some(map),
        _ => None,
    })?;
    match map.get(key)? {
        Amf0ValueType::Number(value) => Some(*value),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
