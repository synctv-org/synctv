//! Health monitoring for cluster nodes
//!
//! Tracks node health via periodic heartbeats and active TCP health probes.
//!
//! **Reconnection resilience**: When the node registry (backed by Redis) becomes
//! unreachable, the monitoring loop applies exponential backoff (2x, 4x, up to 8x
//! the base check interval) to reduce log noise and wasted Redis round-trips.
//! Active TCP probes are also skipped while the registry is unreachable. Once the
//! registry recovers, the monitor resumes normal-interval checks.

use async_trait::async_trait;
use futures::{FutureExt as _, StreamExt as _, stream};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio::time::{MissedTickBehavior, interval, sleep};
use tokio_util::sync::CancellationToken;

use super::node_registry::ClusterMode;
use super::runtime::{ClusterHealthRuntime, ClusterNodeDirectory};
use crate::error::Result;

const NODE_PROBE_CONCURRENCY: usize = 16;

/// The least time between two probes a node's users asked for. A request that
/// comes meanwhile gets the status the last of them settled.
const ON_DEMAND_PROBE_MIN_INTERVAL: Duration = Duration::from_millis(750);

/// Probes one node: its cluster address, the timeout in seconds and the
/// cluster secret, to whether it answered.
type NodeProber = Arc<
    dyn Fn(String, u64, String) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

fn default_prober() -> NodeProber {
    Arc::new(|address, timeout_secs, secret| {
        async move { super::probe_cluster_node(&address, timeout_secs, &secret).await }.boxed()
    })
}

/// Health status of a node
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeHealth {
    Healthy,
    Degraded,
    Unhealthy,
}

/// Configuration for active health probes
#[derive(Debug, Clone)]
pub struct HealthProbeConfig {
    /// Timeout for gRPC health probe connections and RPCs
    pub probe_timeout_secs: u64,
    /// Number of consecutive probe failures before marking unhealthy
    pub failure_threshold: u32,
    /// Number of consecutive probe successes before marking healthy
    pub success_threshold: u32,
    /// Interval between active probes (separate from heartbeat checks)
    pub probe_interval_secs: u64,
    /// Cluster secret for authenticated gRPC probing.
    /// If empty, probes are sent without authentication.
    pub cluster_secret: String,
}

impl Default for HealthProbeConfig {
    fn default() -> Self {
        Self {
            probe_timeout_secs: 3,
            failure_threshold: 2,
            success_threshold: 1,
            probe_interval_secs: 5,
            cluster_secret: String::new(),
        }
    }
}

/// Probe health state for a single node
#[derive(Debug, Default)]
struct ProbeState {
    /// Consecutive successful probes
    success_count: AtomicU32,
    /// Consecutive failed probes
    failure_count: AtomicU32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistryRefreshState {
    Authoritative,
    LocalOnly,
    DegradedFallback,
}

const fn classify_registry_refresh(mode: ClusterMode) -> RegistryRefreshState {
    match mode {
        ClusterMode::Normal => RegistryRefreshState::Authoritative,
        ClusterMode::Degraded => RegistryRefreshState::DegradedFallback,
        ClusterMode::Standalone => RegistryRefreshState::LocalOnly,
    }
}

fn update_registry_failure_tracking(
    mode: ClusterMode,
    consecutive_registry_failures: &mut u32,
) -> RegistryRefreshState {
    let state = classify_registry_refresh(mode);
    match state {
        RegistryRefreshState::Authoritative | RegistryRefreshState::LocalOnly => {
            *consecutive_registry_failures = 0;
        }
        RegistryRefreshState::DegradedFallback => {
            *consecutive_registry_failures = consecutive_registry_failures.saturating_add(1);
        }
    }
    state
}

/// Health monitor for cluster nodes
///
/// Periodically checks node health via:
/// 1. Passive heartbeat monitoring (based on last_heartbeat timestamp)
/// 2. Active TCP health probes (connect to gRPC port)
pub struct HealthMonitor {
    node_registry: Arc<dyn ClusterNodeDirectory>,
    check_interval_secs: u64,
    pub health_status: Arc<RwLock<std::collections::HashMap<String, NodeHealth>>>,
    cancel_token: CancellationToken,
    /// Unix timestamp (seconds) of the last successful registry-backed health refresh.
    /// Load balancers use this to fail closed instead of routing on frozen status snapshots.
    last_successful_refresh_at: Arc<std::sync::atomic::AtomicU64>,
    /// Active probe configuration
    probe_config: HealthProbeConfig,
    /// Probe state per node
    probe_states: Arc<RwLock<std::collections::HashMap<String, ProbeState>>>,
    /// Probes the nodes; replaced in tests.
    prober: std::sync::RwLock<NodeProber>,
    /// Per node, when the last probe its users asked for ended. The guard of
    /// a node is held while that node is probed for them.
    on_demand_probes: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<Instant>>>>>,
    /// JoinHandle for the monitoring task, stored so it can be awaited during shutdown
    join_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Count one probe of `node_id` and return the status it settled, when it
/// settled one.
fn record_probe_result(
    states: &mut HashMap<String, ProbeState>,
    health: &mut HashMap<String, NodeHealth>,
    node_id: &str,
    answered: bool,
    probe_config: &HealthProbeConfig,
) -> Option<NodeHealth> {
    let state = states.entry(node_id.to_string()).or_default();

    let status = if answered {
        state.failure_count.store(0, Ordering::Relaxed);
        let successes = state.success_count.fetch_add(1, Ordering::Relaxed) + 1;

        (successes >= probe_config.success_threshold).then_some(NodeHealth::Healthy)
    } else {
        state.success_count.store(0, Ordering::Relaxed);
        let failures = state.failure_count.fetch_add(1, Ordering::Relaxed) + 1;

        if failures >= probe_config.failure_threshold {
            if failures == probe_config.failure_threshold {
                tracing::warn!(
                    node_id,
                    consecutive_failures = failures,
                    "Node marked as unhealthy after consecutive probe failures"
                );
            }
            Some(NodeHealth::Unhealthy)
        } else {
            Some(NodeHealth::Degraded)
        }
    };

    if let Some(status) = status {
        let old_status = health.get(node_id);

        if old_status != Some(&status) {
            match status {
                NodeHealth::Healthy => {
                    tracing::info!(node_id, "Node is healthy (probe)");
                }
                NodeHealth::Degraded => {
                    tracing::warn!(node_id, "Node is degraded (probe)");
                }
                NodeHealth::Unhealthy => {
                    tracing::warn!(node_id, "Node is unhealthy (probe)");
                }
            }
        }

        health.insert(node_id.to_string(), status);
    }
    status
}

impl HealthMonitor {
    /// Create a new health monitor with default probe config.
    ///
    /// Creates its own independent `CancellationToken`. For integration with an
    /// application-wide shutdown hierarchy, use [`with_cancellation_token`](Self::with_cancellation_token)
    /// instead.
    #[must_use]
    pub fn new<N>(node_registry: Arc<N>, check_interval_secs: u64) -> Self
    where
        N: ClusterNodeDirectory + 'static,
    {
        Self::from_runtime(node_registry, check_interval_secs)
    }

    #[must_use]
    pub fn from_runtime(
        node_registry: Arc<dyn ClusterNodeDirectory>,
        check_interval_secs: u64,
    ) -> Self {
        Self::with_parts(
            node_registry,
            check_interval_secs,
            CancellationToken::new(),
            HealthProbeConfig::default(),
        )
    }

    /// Create a new health monitor that participates in an external shutdown hierarchy.
    ///
    /// A **child token** of the provided `parent_token` is created internally.
    /// Cancelling the parent token will propagate to this monitor's loop, but
    /// calling [`shutdown`](Self::shutdown) only cancels the child and does not
    /// affect the parent or sibling tokens.
    #[must_use]
    pub fn with_cancellation_token<N>(
        node_registry: Arc<N>,
        check_interval_secs: u64,
        parent_token: &CancellationToken,
    ) -> Self
    where
        N: ClusterNodeDirectory + 'static,
    {
        Self::with_parts(
            node_registry,
            check_interval_secs,
            parent_token.child_token(),
            HealthProbeConfig::default(),
        )
    }

    /// Create a new health monitor that participates in an external shutdown hierarchy
    /// and uses a caller-supplied probe configuration.
    #[must_use]
    pub fn with_cancellation_token_and_probe_config<N>(
        node_registry: Arc<N>,
        check_interval_secs: u64,
        parent_token: &CancellationToken,
        probe_config: HealthProbeConfig,
    ) -> Self
    where
        N: ClusterNodeDirectory + 'static,
    {
        Self::with_runtime_cancellation_token_and_probe_config(
            node_registry,
            check_interval_secs,
            parent_token,
            probe_config,
        )
    }

    #[must_use]
    pub fn with_runtime_cancellation_token_and_probe_config(
        node_registry: Arc<dyn ClusterNodeDirectory>,
        check_interval_secs: u64,
        parent_token: &CancellationToken,
        probe_config: HealthProbeConfig,
    ) -> Self {
        Self::with_parts(
            node_registry,
            check_interval_secs,
            parent_token.child_token(),
            probe_config,
        )
    }

    fn with_parts(
        node_registry: Arc<dyn ClusterNodeDirectory>,
        check_interval_secs: u64,
        cancel_token: CancellationToken,
        probe_config: HealthProbeConfig,
    ) -> Self {
        Self {
            node_registry,
            check_interval_secs,
            health_status: Arc::new(RwLock::new(std::collections::HashMap::new())),
            cancel_token,
            last_successful_refresh_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            probe_config,
            probe_states: Arc::new(RwLock::new(std::collections::HashMap::new())),
            prober: std::sync::RwLock::new(default_prober()),
            on_demand_probes: std::sync::Mutex::new(HashMap::new()),
            join_handle: Mutex::new(None),
        }
    }

    /// Start health monitoring loop
    ///
    /// Use `shutdown()` to gracefully stop the monitoring loop.
    pub fn start(&self) -> Result<()> {
        let mut guard = self.join_handle.try_lock().map_err(|_| {
            crate::error::Error::Internal(anyhow::anyhow!(
                "health monitor startup is already in progress"
            ))
        })?;
        if guard.is_some() {
            return Err(crate::error::Error::Internal(anyhow::anyhow!(
                "health monitor is already running"
            )));
        }

        let registry = self.node_registry.clone();
        let health_status = self.health_status.clone();
        let cancel_token = self.cancel_token.clone();
        let last_successful_refresh_at = self.last_successful_refresh_at.clone();
        let probe_config = self.probe_config.clone();
        let probe_states = self.probe_states.clone();
        let prober = self.prober();
        let check_interval_secs = self.check_interval_secs;

        if check_interval_secs == 0 || probe_config.probe_interval_secs == 0 {
            return Err(crate::Error::Configuration(
                "Cluster health check and probe intervals must be positive".to_string(),
            ));
        }
        let mut probe_timer = interval(Duration::from_secs(probe_config.probe_interval_secs));
        probe_timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let heartbeat_timer = sleep(Duration::from_secs(check_interval_secs));

        let handle = tokio::spawn(async move {
            cancel_token
                .run_until_cancelled(async {
                    tokio::pin!(heartbeat_timer);
                    let mut consecutive_registry_failures: u32 = 0;
                    loop {
                        tokio::select! {
                            biased;
                            () = &mut heartbeat_timer => {
                                Self::refresh_heartbeats(
                                    registry.as_ref(),
                                    &health_status,
                                    &last_successful_refresh_at,
                                    &mut consecutive_registry_failures,
                                ).await;
                                let multiplier = 1 << consecutive_registry_failures.min(3);
                                heartbeat_timer.as_mut().set(sleep(Duration::from_secs(
                                    check_interval_secs.saturating_mul(multiplier),
                                )));
                            }
                            _ = probe_timer.tick(), if consecutive_registry_failures == 0 => {
                                Self::probe_nodes(
                                    &registry,
                                    &health_status,
                                    &probe_config,
                                    &probe_states,
                                    &prober,
                                )
                                .await;
                            }
                        }
                    }
                })
                .await;
            tracing::info!("Health monitor shutting down");
        });

        *guard = Some(handle);

        Ok(())
    }

    async fn refresh_heartbeats(
        registry: &dyn ClusterNodeDirectory,
        health_status: &Arc<RwLock<std::collections::HashMap<String, NodeHealth>>>,
        last_successful_refresh_at: &std::sync::atomic::AtomicU64,
        consecutive_registry_failures: &mut u32,
    ) {
        match registry.get_all_nodes().await {
            Ok(nodes) => {
                let previous_failures = *consecutive_registry_failures;
                let refresh_state = update_registry_failure_tracking(
                    registry.cluster_mode(),
                    consecutive_registry_failures,
                );
                match refresh_state {
                    RegistryRefreshState::Authoritative => {
                        if previous_failures > 0 {
                            tracing::info!(
                                previous_failures,
                                "Health monitor reconnected to registry"
                            );
                        }
                    }
                    RegistryRefreshState::LocalOnly => {
                        if previous_failures > 0 {
                            tracing::info!(
                                previous_failures,
                                "Health monitor using local-only registry"
                            );
                        }
                    }
                    RegistryRefreshState::DegradedFallback => {
                        tracing::warn!(
                            consecutive_failures = consecutive_registry_failures,
                            "Health monitor using degraded local node cache while registry is unavailable"
                        );
                    }
                }
                Self::process_heartbeats(health_status, &nodes, registry.heartbeat_timeout_secs())
                    .await;
                if refresh_state == RegistryRefreshState::Authoritative {
                    last_successful_refresh_at
                        .store(current_unix_timestamp_secs(), Ordering::Relaxed);
                }
            }
            Err(e) => {
                *consecutive_registry_failures = consecutive_registry_failures.saturating_add(1);
                if *consecutive_registry_failures <= 3 {
                    tracing::error!(
                        consecutive_failures = consecutive_registry_failures,
                        error = %e,
                        "Failed to get nodes for health check"
                    );
                } else {
                    tracing::debug!(
                        consecutive_failures = consecutive_registry_failures,
                        error = %e,
                        "Failed to get nodes for health check (backoff active)"
                    );
                }
            }
        }
    }

    /// Process heartbeat status for a set of nodes (passive check).
    ///
    /// The caller is responsible for fetching nodes from the registry and
    /// handling errors (with backoff). This function only processes results.
    pub async fn process_heartbeats(
        health_status: &Arc<RwLock<std::collections::HashMap<String, NodeHealth>>>,
        nodes: &[super::node_registry::NodeInfo],
        timeout_secs: i64,
    ) {
        let mut status = health_status.write().await;
        let node_ids: std::collections::HashSet<&str> =
            nodes.iter().map(|node| node.node_id.as_str()).collect();

        for node in nodes {
            // Only update to unhealthy based on heartbeat; probes may override
            let is_alive = !node.is_stale(timeout_secs);
            if !is_alive {
                // Heartbeat expired - mark unhealthy immediately
                let old_status = status.get(&node.node_id);
                if old_status != Some(&NodeHealth::Unhealthy) {
                    tracing::warn!(
                        node_id = %node.node_id,
                        last_heartbeat = ?node.last_heartbeat,
                        "Node marked unhealthy: heartbeat expired"
                    );
                }
                status.insert(node.node_id.clone(), NodeHealth::Unhealthy);
            } else if !status.contains_key(&node.node_id) {
                // Fresh heartbeat and no existing status - mark healthy so newly
                // discovered nodes start in a known-good state.
                status.insert(node.node_id.clone(), NodeHealth::Healthy);
            }
            // If heartbeat is alive and status already exists, don't override - let probes decide
        }

        // Remove nodes that are no longer in registry
        status.retain(|node_id, _| node_ids.contains(node_id.as_str()));
    }

    /// Perform active TCP probes on all nodes concurrently
    async fn probe_nodes(
        registry: &Arc<dyn ClusterNodeDirectory>,
        health_status: &Arc<RwLock<std::collections::HashMap<String, NodeHealth>>>,
        probe_config: &HealthProbeConfig,
        probe_states: &Arc<RwLock<std::collections::HashMap<String, ProbeState>>>,
        prober: &NodeProber,
    ) {
        let nodes = match registry.get_all_nodes().await {
            Ok(n) => n,
            Err(e) => {
                tracing::error!("Failed to get nodes for probe: {}", e);
                return;
            }
        };

        // Filter nodes to probe (skip those unhealthy with stale heartbeats)
        let heartbeat_timeout = registry.heartbeat_timeout_secs();
        let nodes_to_probe: Vec<_> = {
            let hs = health_status.read().await;
            nodes
                .into_iter()
                .filter(|node| {
                    let current_status = hs.get(&node.node_id).copied();
                    if current_status == Some(NodeHealth::Unhealthy) {
                        // Only probe if heartbeat has recovered
                        !node.is_stale(heartbeat_timeout)
                    } else {
                        true
                    }
                })
                .collect()
        };

        // Probe all nodes concurrently via gRPC GetNodes
        let probe_timeout = probe_config.probe_timeout_secs;
        let secret = probe_config.cluster_secret.clone();
        let probe_results: Vec<_> = stream::iter(0..nodes_to_probe.len())
            .map(|index| {
                let node = &nodes_to_probe[index];
                let addr = node.cluster_address.clone();
                let secret = secret.clone();
                let prober = Arc::clone(prober);
                async move { prober(addr, probe_timeout, secret).await }
            })
            .buffered(NODE_PROBE_CONCURRENCY)
            .collect()
            .await;

        // Process results
        let mut states = probe_states.write().await;
        let mut hs = health_status.write().await;
        let active_node_ids: std::collections::HashSet<&str> = nodes_to_probe
            .iter()
            .map(|node| node.node_id.as_str())
            .collect();

        for (node, probe_success) in nodes_to_probe.iter().zip(probe_results) {
            record_probe_result(
                &mut states,
                &mut hs,
                &node.node_id,
                probe_success,
                probe_config,
            );
        }

        // Prune probe_states for nodes no longer in the registry
        states.retain(|node_id, _| active_node_ids.contains(node_id.as_str()));
    }

    /// The status of `node_id` after making sure the node was probed just now,
    /// or `None` when it is not one of the cluster's nodes.
    ///
    /// A node is asked about when a stream it registered is wanted and it does
    /// not answer, or when its answer stopped: waiting for the next round of
    /// probes would keep viewers on an error for as long as a round lasts. The
    /// probe counts like one of the round. One that fails is followed by a
    /// second when the node is not unhealthy yet, so one lost probe does not
    /// make a node gone. A node probed for less than
    /// [`ON_DEMAND_PROBE_MIN_INTERVAL`] ago is not probed again: the status
    /// the last probe settled is returned, and requests that come while one is
    /// under way wait for it.
    pub async fn status_probed_now(&self, node_id: &str) -> Option<NodeHealth> {
        let probe_gate = {
            let mut gates = self
                .on_demand_probes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                gates
                    .entry(node_id.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None))),
            )
        };
        let mut last_probe = probe_gate.lock().await;
        if last_probe.is_some_and(|probed| probed.elapsed() < ON_DEMAND_PROBE_MIN_INTERVAL) {
            return self.get_node_status(node_id).await;
        }
        *last_probe = Some(Instant::now());
        let nodes = self.node_registry.get_all_nodes().await.ok()?;
        let node = nodes.into_iter().find(|node| node.node_id == node_id)?;
        let prober = self.prober();
        let probe_config = self.probe_config.clone();
        let mut status = None;
        for _ in 0..2 {
            let answered = prober(
                node.cluster_address.clone(),
                probe_config.probe_timeout_secs,
                probe_config.cluster_secret.clone(),
            )
            .await;
            let mut states = self.probe_states.write().await;
            let mut health = self.health_status.write().await;
            status =
                record_probe_result(&mut states, &mut health, node_id, answered, &probe_config);
            if answered || status == Some(NodeHealth::Unhealthy) {
                break;
            }
        }
        *last_probe = Some(Instant::now());
        status
    }

    /// Gracefully shut down the health monitoring loop.
    ///
    /// Cancels the monitoring task and awaits its completion (with a timeout).
    pub async fn shutdown(&self) {
        self.cancel_token.cancel();
        let handle = self.join_handle.lock().await.take();
        if let Some(mut handle) = handle {
            match tokio::time::timeout(Duration::from_secs(5), &mut handle).await {
                Ok(Ok(())) => tracing::info!("Health monitor task completed"),
                Ok(Err(e)) => tracing::warn!("Health monitor task panicked: {}", e),
                Err(_) => {
                    tracing::warn!(
                        "Health monitor task did not finish within 5s timeout, aborting"
                    );
                    handle.abort();
                    match handle.await {
                        Ok(()) => tracing::info!("Health monitor task aborted cleanly"),
                        Err(e) if e.is_cancelled() => {
                            tracing::info!("Health monitor task aborted");
                        }
                        Err(e) => tracing::warn!("Health monitor task failed after abort: {}", e),
                    }
                }
            }
        }
    }

    /// Get health status of all nodes
    pub async fn get_all_status(&self) -> std::collections::HashMap<String, NodeHealth> {
        let status = self.health_status.read().await;
        status.clone()
    }

    /// Get health status of a specific node
    pub async fn get_node_status(&self, node_id: &str) -> Option<NodeHealth> {
        let status = self.health_status.read().await;
        status.get(node_id).copied()
    }

    /// Whether the last successful health snapshot is too old to be used for routing.
    ///
    /// Before the monitor has completed its first successful registry-backed refresh,
    /// there is no stale snapshot yet; callers should treat the monitor as
    /// uninitialized rather than expired.
    #[must_use]
    pub fn is_snapshot_stale(&self) -> bool {
        let last = self.last_successful_refresh_at.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }

        let now = current_unix_timestamp_secs();
        let stale_after_secs = self.check_interval_secs.max(1);
        now.saturating_sub(last) > stale_after_secs
    }

    /// Whether the node statuses were read from the registry-backed node list
    /// just now: the monitor refreshed them at least once, and the last
    /// refresh is not stale.
    ///
    /// A decision that reads a node's absence or failure status as a fact
    /// wants this: before the first refresh the statuses say nothing, and a
    /// stale snapshot repeats what was true when it was taken.
    #[must_use]
    pub fn has_current_snapshot(&self) -> bool {
        self.last_successful_refresh_at.load(Ordering::Relaxed) != 0 && !self.is_snapshot_stale()
    }

    /// The prober the monitor probes with.
    fn prober(&self) -> NodeProber {
        let prober = self
            .prober
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&*prober)
    }

    #[doc(hidden)]
    #[cfg(test)]
    pub fn test_set_prober(&self, prober: NodeProber) {
        *self
            .prober
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = prober;
    }

    #[doc(hidden)]
    #[cfg(test)]
    pub fn test_set_last_successful_refresh_at(&self, unix_secs: u64) {
        self.last_successful_refresh_at
            .store(unix_secs, Ordering::Relaxed);
    }
}

#[async_trait]
impl ClusterHealthRuntime for HealthMonitor {
    fn start(&self) -> Result<()> {
        Self::start(self)
    }

    async fn shutdown(&self) {
        Self::shutdown(self).await;
    }

    async fn get_all_status(&self) -> std::collections::HashMap<String, NodeHealth> {
        Self::get_all_status(self).await
    }

    async fn get_node_status(&self, node_id: &str) -> Option<NodeHealth> {
        Self::get_node_status(self, node_id).await
    }

    fn is_snapshot_stale(&self) -> bool {
        Self::is_snapshot_stale(self)
    }

    fn has_current_snapshot(&self) -> bool {
        Self::has_current_snapshot(self)
    }

    async fn status_probed_now(&self, node_id: &str) -> Option<NodeHealth> {
        Self::status_probed_now(self, node_id).await
    }
}

fn current_unix_timestamp_secs() -> u64 {
    u64::try_from(synctv_core::SystemClock.now().timestamp()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::super::node_registry::NodeInfo;
    use super::super::node_registry::NodeRegistry;
    use super::*;
    use std::collections::HashMap;

    fn make_registry() -> Result<Arc<NodeRegistry>> {
        let client = redis::Client::open("redis://127.0.0.1:1")
            .map_err(|error| crate::Error::Redis(error.to_string()))?;
        Ok(Arc::new(NodeRegistry::new(
            synctv_core::coordination_runtime_from_client(client),
            "self".to_string(),
            30,
            "test:",
        )?))
    }

    #[tokio::test]
    async fn test_health_monitor_with_probe_config() -> Result<()> {
        let registry = make_registry()?;
        let config = HealthProbeConfig {
            probe_timeout_secs: 1,
            failure_threshold: 5,
            success_threshold: 3,
            probe_interval_secs: 30,
            cluster_secret: String::new(),
        };
        let monitor = HealthMonitor::with_cancellation_token_and_probe_config(
            registry,
            10,
            &CancellationToken::new(),
            config,
        );
        assert_eq!(monitor.probe_config.failure_threshold, 5);
        assert_eq!(monitor.probe_config.success_threshold, 3);
        Ok(())
    }

    #[tokio::test]
    async fn test_get_node_status_returns_none_for_unknown() -> Result<()> {
        let registry = make_registry()?;
        let monitor = HealthMonitor::new(registry, 10);
        assert_eq!(monitor.get_node_status("nonexistent").await, None);
        Ok(())
    }

    #[tokio::test]
    async fn test_process_heartbeats_does_not_mark_fresh_nodes() -> Result<()> {
        let registry = make_registry()?;
        registry
            .test_insert_local(NodeInfo::new(
                "self".to_string(),
                "localhost:50051".to_string(),
            ))
            .await;

        let health_status = Arc::new(RwLock::new(HashMap::new()));
        let nodes = registry.get_all_nodes_local().await;
        HealthMonitor::process_heartbeats(&health_status, &nodes, 30).await;

        let status = health_status.read().await;
        // Fresh node should not be marked unhealthy
        let self_status = status.get("self");
        assert!(!matches!(self_status, Some(NodeHealth::Unhealthy)));
        Ok(())
    }

    #[tokio::test]
    async fn test_process_heartbeats_prunes_removed_nodes() -> Result<()> {
        let registry = make_registry()?;
        registry
            .test_insert_local(NodeInfo::new(
                "self".to_string(),
                "localhost:50051".to_string(),
            ))
            .await;

        let health_status = Arc::new(RwLock::new(HashMap::new()));
        // Pre-populate with a node that no longer exists
        {
            let mut status = health_status.write().await;
            status.insert("ghost-node".to_string(), NodeHealth::Healthy);
        }

        let nodes = registry.get_all_nodes_local().await;
        HealthMonitor::process_heartbeats(&health_status, &nodes, 30).await;

        let status = health_status.read().await;
        assert!(
            !status.contains_key("ghost-node"),
            "Removed node should be pruned"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_probe_cluster_node_invalid_address() {
        // Invalid address should return false
        assert!(!super::super::probe_cluster_node("not-an-address", 1, "").await);
    }

    #[tokio::test]
    async fn test_probe_cluster_node_unreachable() {
        // Unreachable address should return false (timeout)
        assert!(!super::super::probe_cluster_node("192.0.2.1:12345", 1, "").await);
    }

    #[tokio::test]
    async fn test_probe_cluster_node_no_port() {
        assert!(!super::super::probe_cluster_node("localhost", 1, "").await);
    }

    #[tokio::test]
    async fn test_probe_cluster_node_invalid_port() {
        assert!(!super::super::probe_cluster_node("localhost:abc", 1, "").await);
    }

    #[tokio::test]
    async fn test_health_monitor_start_and_shutdown() -> Result<()> {
        let registry = make_registry()?;
        let monitor = HealthMonitor::new(registry, 60);
        monitor.start()?;

        // Let it run briefly
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Shutdown should complete without error
        monitor.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_health_monitor_shutdown_completes_when_monitor_is_running() -> Result<()> {
        let registry = make_registry()?;
        let monitor = HealthMonitor::new(registry, 60);
        monitor.start()?;

        let shutdown = tokio::time::timeout(Duration::from_secs(6), monitor.shutdown()).await;
        assert!(
            shutdown.is_ok(),
            "shutdown should stop a running health monitor task"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_probe_failure_threshold() {
        // Test that probe_states track consecutive failures
        let state = ProbeState::default();

        // Simulate 3 failures
        for _ in 0..3 {
            state.success_count.store(0, Ordering::Relaxed);
            let failures = state.failure_count.fetch_add(1, Ordering::Relaxed) + 1;
            assert!(failures <= 3);
        }

        assert_eq!(state.failure_count.load(Ordering::Relaxed), 3);
        assert_eq!(state.success_count.load(Ordering::Relaxed), 0);

        // Simulate one success resetting failures
        state.failure_count.store(0, Ordering::Relaxed);
        state.success_count.fetch_add(1, Ordering::Relaxed);

        assert_eq!(state.failure_count.load(Ordering::Relaxed), 0);
        assert_eq!(state.success_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_with_cancellation_token_parent_cancel_stops_monitor() -> Result<()> {
        let registry = make_registry()?;
        let parent = CancellationToken::new();
        let monitor = HealthMonitor::with_cancellation_token(registry, 60, &parent);
        monitor.start()?;

        // Let it run briefly
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Cancel the parent token — the child should propagate
        parent.cancel();

        // The monitor should shut down within a reasonable time
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = monitor.get_all_status().await;
        // No assertion on status content, just verify it doesn't hang
        drop(status);
        Ok(())
    }

    #[tokio::test]
    async fn test_with_cancellation_token_child_cancel_does_not_affect_parent() -> Result<()> {
        let parent = CancellationToken::new();
        let registry = make_registry()?;
        let monitor = HealthMonitor::with_cancellation_token(registry, 60, &parent);

        // Shutdown only cancels the child token
        monitor.shutdown().await;

        // Parent should NOT be cancelled
        assert!(
            !parent.is_cancelled(),
            "Parent token should not be cancelled by child shutdown"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_degraded_local_cache_refresh_does_not_mark_snapshot_fresh() -> Result<()> {
        let registry = make_registry()?;
        registry.test_set_cluster_mode(super::super::node_registry::ClusterMode::Degraded);
        registry
            .test_insert_local(NodeInfo::new(
                "self".to_string(),
                "127.0.0.1:50051".to_string(),
            ))
            .await;

        let monitor = HealthMonitor::new(registry, 1);
        monitor.test_set_last_successful_refresh_at(current_unix_timestamp_secs());
        monitor.start()?;

        tokio::time::sleep(Duration::from_millis(2300)).await;

        assert!(
            monitor.is_snapshot_stale(),
            "degraded local-cache reads must not refresh the last successful registry-backed snapshot"
        );

        monitor.shutdown().await;
        Ok(())
    }

    #[test]
    fn test_with_cancellation_token_and_probe_config_preserves_secret() -> Result<()> {
        let registry = make_registry()?;
        let parent = CancellationToken::new();
        let monitor = HealthMonitor::with_cancellation_token_and_probe_config(
            registry,
            15,
            &parent,
            HealthProbeConfig {
                probe_timeout_secs: 5,
                failure_threshold: 3,
                success_threshold: 2,
                probe_interval_secs: 11,
                cluster_secret: "cluster-secret".to_string(),
            },
        );

        assert_eq!(monitor.check_interval_secs, 15);
        assert_eq!(monitor.probe_config.probe_timeout_secs, 5);
        assert_eq!(monitor.probe_config.failure_threshold, 3);
        assert_eq!(monitor.probe_config.success_threshold, 2);
        assert_eq!(monitor.probe_config.probe_interval_secs, 11);
        assert_eq!(monitor.probe_config.cluster_secret, "cluster-secret");
        assert!(
            !parent.is_cancelled(),
            "Constructing the child monitor must not cancel the parent token"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn probe_ticks_preserve_heartbeat_and_backoff_deadlines() -> Result<()> {
        let registry = Arc::new(NodeRegistry::new_local_only("self".into(), 30, "test:")?);
        registry.test_set_cluster_mode(ClusterMode::Degraded);
        let monitor = HealthMonitor::with_cancellation_token_and_probe_config(
            registry,
            3,
            &CancellationToken::new(),
            HealthProbeConfig {
                probe_interval_secs: 1,
                ..Default::default()
            },
        );
        monitor
            .health_status
            .write()
            .await
            .insert("departed".into(), NodeHealth::Healthy);
        monitor.start()?;
        tokio::task::yield_now().await;
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(monitor.get_node_status("departed").await, None);
        monitor
            .health_status
            .write()
            .await
            .insert("departed".into(), NodeHealth::Healthy);
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            monitor.get_node_status("departed").await,
            Some(NodeHealth::Healthy)
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(monitor.get_node_status("departed").await, None);
        monitor.shutdown().await;
        Ok(())
    }

    #[test]
    fn test_snapshot_stale_after_successful_refresh_ages_out() -> Result<()> {
        let registry = make_registry()?;
        let monitor = HealthMonitor::new(registry, 10);

        monitor.last_successful_refresh_at.store(
            current_unix_timestamp_secs().saturating_sub(11),
            Ordering::Relaxed,
        );

        assert!(
            monitor.is_snapshot_stale(),
            "health snapshot should be stale after exceeding one monitor interval"
        );
        Ok(())
    }

    #[test]
    fn test_snapshot_is_current_only_after_a_fresh_successful_refresh() -> Result<()> {
        let registry = make_registry()?;
        let monitor = HealthMonitor::new(registry, 10);

        assert!(
            !monitor.has_current_snapshot(),
            "before the first refresh the statuses say nothing"
        );

        monitor
            .last_successful_refresh_at
            .store(current_unix_timestamp_secs(), Ordering::Relaxed);
        assert!(
            monitor.has_current_snapshot(),
            "statuses read within one monitor interval are current"
        );

        monitor.last_successful_refresh_at.store(
            current_unix_timestamp_secs().saturating_sub(11),
            Ordering::Relaxed,
        );
        assert!(
            !monitor.has_current_snapshot(),
            "statuses older than one monitor interval are not current"
        );
        Ok(())
    }

    /// A cluster that consists of this node only.
    fn local_cluster() -> Result<Arc<NodeRegistry>> {
        Ok(Arc::new(NodeRegistry::new_local_only(
            "self".into(),
            30,
            "test:",
        )?))
    }

    /// Adds the peer the tests ask about; its address is one nothing listens on.
    async fn one_peer(registry: &NodeRegistry) {
        registry
            .test_insert_local(NodeInfo::new(
                "peer".to_string(),
                "192.0.2.1:50052".to_string(),
            ))
            .await;
    }

    #[tokio::test]
    async fn a_node_asked_about_is_probed_at_once_and_confirmed_gone() -> Result<()> {
        let registry = local_cluster()?;
        one_peer(registry.as_ref()).await;
        let monitor = HealthMonitor::new(Arc::clone(&registry), 15);
        let probes = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&probes);
        monitor.test_set_prober(Arc::new(move |_, _, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { false })
        }));

        assert_eq!(
            monitor.status_probed_now("peer").await,
            Some(NodeHealth::Unhealthy),
            "a node that does not answer is probed again at once, and two lost probes make it gone"
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(
            monitor.get_node_status("peer").await,
            Some(NodeHealth::Unhealthy)
        );

        // A request that comes right after gets that verdict without another probe.
        assert_eq!(
            monitor.status_probed_now("peer").await,
            Some(NodeHealth::Unhealthy)
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_node_that_answers_the_second_probe_stays() -> Result<()> {
        let registry = local_cluster()?;
        one_peer(registry.as_ref()).await;
        let monitor = HealthMonitor::new(Arc::clone(&registry), 15);

        // A lost probe is confirmed by a second: one that answers it keeps the
        // node in the cluster.
        let probes = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&probes);
        monitor.test_set_prober(Arc::new(move |_, _, _| {
            let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move { !first })
        }));
        assert_eq!(
            monitor.status_probed_now("peer").await,
            Some(NodeHealth::Healthy),
            "a node is not reported gone on one lost probe"
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_node_outside_the_cluster_has_no_verdict() -> Result<()> {
        let registry = local_cluster()?;
        let monitor = HealthMonitor::new(registry, 15);
        let probes = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&probes);
        monitor.test_set_prober(Arc::new(move |_, _, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { false })
        }));

        assert_eq!(monitor.status_probed_now("stranger").await, None);
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn requests_during_a_probe_wait_for_its_verdict() -> Result<()> {
        let registry = local_cluster()?;
        one_peer(registry.as_ref()).await;
        let monitor = Arc::new(HealthMonitor::new(Arc::clone(&registry), 15));
        let probes = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&probes);
        monitor.test_set_prober(Arc::new(move |_, _, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                false
            })
        }));

        let asked: Vec<_> = futures::future::join_all((0..8).map(|_| {
            let monitor = Arc::clone(&monitor);
            async move { monitor.status_probed_now("peer").await }
        }))
        .await;
        assert!(
            asked
                .iter()
                .all(|status| *status == Some(NodeHealth::Unhealthy)),
            "every request learns the node is gone: {asked:?}"
        );
        assert_eq!(
            probes.load(Ordering::SeqCst),
            2,
            "the requests share one probe and its confirmation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_node_is_probed_over_the_network_and_reported_gone_once_it_stops_answering()
    -> Result<()> {
        use crate::grpc::{ClusterServer, ClusterServiceServer};

        let registry = local_cluster()?;
        let probe_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = probe_listener.local_addr()?;
        drop(probe_listener);
        registry
            .test_insert_local(NodeInfo::new("peer".to_string(), address.to_string()))
            .await;
        let monitor = HealthMonitor::with_runtime_cancellation_token_and_probe_config(
            Arc::clone(&registry) as Arc<dyn ClusterNodeDirectory>,
            15,
            &CancellationToken::new(),
            HealthProbeConfig {
                cluster_secret: "cluster-secret".to_string(),
                ..HealthProbeConfig::default()
            },
        );
        let serving = CancellationToken::new();
        let service_registry = Arc::clone(&registry) as Arc<dyn ClusterNodeDirectory>;
        let stop_serving = serving.clone();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(ClusterServiceServer::new(
                    ClusterServer::from_runtime(service_registry)
                        .with_cluster_secret("cluster-secret".to_string()),
                ))
                .serve_with_shutdown(address, stop_serving.cancelled_owned())
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while tokio::net::TcpStream::connect(address).await.is_err() {
            if Instant::now() >= deadline {
                return Err(crate::Error::Internal(anyhow::anyhow!(
                    "the probed node did not start listening"
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert_eq!(
            monitor.status_probed_now("peer").await,
            Some(NodeHealth::Healthy),
            "a node that answers the probe is healthy"
        );

        // The node goes away without a word: the next request that asks about
        // it finds it gone.
        serving.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(
            monitor.status_probed_now("peer").await,
            Some(NodeHealth::Unhealthy),
            "a node that does not answer is probed again at once and reported gone"
        );
        Ok(())
    }

    #[test]
    fn test_degraded_registry_refresh_counts_as_failure_for_backoff() {
        let mut failures = 0;

        assert_eq!(
            update_registry_failure_tracking(
                super::super::node_registry::ClusterMode::Degraded,
                &mut failures,
            ),
            RegistryRefreshState::DegradedFallback
        );
        assert_eq!(
            failures, 1,
            "degraded local-cache fallback must keep registry failure backoff active"
        );

        assert_eq!(
            update_registry_failure_tracking(
                super::super::node_registry::ClusterMode::Degraded,
                &mut failures,
            ),
            RegistryRefreshState::DegradedFallback
        );
        assert_eq!(failures, 2);
    }

    #[test]
    fn test_normal_registry_refresh_clears_degraded_backoff() {
        let mut failures = 3;

        assert_eq!(
            update_registry_failure_tracking(
                super::super::node_registry::ClusterMode::Normal,
                &mut failures,
            ),
            RegistryRefreshState::Authoritative
        );
        assert_eq!(failures, 0);
    }

    #[test]
    fn test_standalone_registry_refresh_is_local_only_not_failure() {
        let mut failures = 2;

        assert_eq!(
            update_registry_failure_tracking(
                super::super::node_registry::ClusterMode::Standalone,
                &mut failures,
            ),
            RegistryRefreshState::LocalOnly
        );
        assert_eq!(
            failures, 0,
            "local-only deployments should not inherit degraded Redis backoff"
        );
    }
}
