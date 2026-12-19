// Taking a stream over from a node of the cluster that went away.
//
// A node registers the streams it serves in the shared registry under a lease
// that outlasts short outages of the registry: a node that crashes, or that
// restarts under another node name, leaves its registrations behind until the
// lease expires, minutes later. A node asked to serve one of those streams
// does not wait for that: the verdict of the cluster on the node that
// registered it decides whether the registration is a leftover.

use tonic::async_trait;
use tracing::info;

use super::registry_trait::StreamRegistryTrait;
use crate::error::{StreamError, StreamResult};

/// The verdict of the cluster on one of its nodes, as this node knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeVerdict {
    Healthy,
    Degraded,
    Unhealthy,
}

/// What the cluster says about its nodes, as this node knows it.
#[async_trait]
pub trait NodeVerdicts: Send + Sync {
    /// The verdict on a node, or `None` when the node is not one of the
    /// cluster's nodes.
    async fn verdict_on(&self, node_id: &str) -> Option<NodeVerdict>;

    /// The verdict on a node once the cluster made sure it is current, by
    /// probing the node when it was not probed just now. The verdicts of the
    /// cluster lag a node that went away by as much as one round of probes;
    /// a node asked about a stream does not wait that round. Without the
    /// cluster's probes it is the verdict as this node knows it.
    async fn verdict_on_now(&self, node_id: &str) -> Option<NodeVerdict> {
        self.verdict_on(node_id).await
    }

    /// Whether the verdicts were read just now. Before the first reading they
    /// say nothing, and a stale reading repeats what was true when it was
    /// taken.
    fn are_current(&self) -> bool;
}

/// Whether the node `local_node_id` can register the stream
/// `room_id`/`media_id`, after removing the registration in its way when that
/// is a leftover.
///
/// The stream is held when this node registered it, or when a node the cluster
/// reports alive did. A node the cluster reports gone (unhealthy, or no longer
/// one of its nodes) left its registration behind: it is removed, and the
/// stream can be registered. Nothing is removed on verdicts that are not
/// current. The node that registered the stream is probed first when it was
/// not probed just now, so a node that went away moments ago is reported gone
/// by the first request that comes after, not by the next round of probes.
pub async fn release_stream_of_gone_node(
    registry: &dyn StreamRegistryTrait,
    verdicts: &dyn NodeVerdicts,
    local_node_id: &str,
    room_id: &str,
    media_id: &str,
) -> StreamResult<bool> {
    let current = registry
        .get_active_generation(room_id, media_id)
        .await
        .map_err(|error| {
            StreamError::RegistryError(format!(
                "Failed to read the registration of {room_id}/{media_id}: {error}"
            ))
        })?;
    let Some(current) = current else {
        return Ok(true);
    };
    if current.node_id == local_node_id || !verdicts.are_current() {
        return Ok(false);
    }
    let gone = !matches!(
        verdicts.verdict_on_now(&current.node_id).await,
        Some(NodeVerdict::Healthy | NodeVerdict::Degraded)
    );
    if !gone {
        return Ok(false);
    }
    info!(
        room_id,
        media_id,
        node_id = %current.node_id,
        "Releasing a stream from a node the cluster reports gone"
    );
    registry
        .deactivate_generation_if_lease_matches(
            room_id,
            media_id,
            &current.generation_id,
            current.lease_epoch,
        )
        .await
        .map_err(|error| {
            StreamError::RegistryError(format!(
                "Failed to remove the registration {room_id}/{media_id} was left with: {error}"
            ))
        })?;
    // Another node may have registered the stream in the meantime; the
    // registration that follows decides that.
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use synctv_xiu::streamhub::utils::Uuid;
    use tonic::async_trait;

    use super::{NodeVerdict, NodeVerdicts, release_stream_of_gone_node};
    use crate::relay::in_memory_registry::InMemoryStreamRegistry;
    use crate::relay::registry_trait::StreamRegistryTrait as _;

    /// The verdicts of a node of the cluster, as a test states them: as read
    /// at the last round, and as a probe asked for now would find them.
    struct ClusterVerdicts {
        verdicts: HashMap<&'static str, Option<NodeVerdict>>,
        /// What a probe asked for now finds, per node; the last reading
        /// otherwise.
        probed: HashMap<&'static str, Option<NodeVerdict>>,
        probes: std::sync::atomic::AtomicUsize,
        current: bool,
    }

    impl ClusterVerdicts {
        fn current(verdicts: &[(&'static str, Option<NodeVerdict>)]) -> Self {
            Self {
                verdicts: verdicts.iter().copied().collect(),
                probed: HashMap::new(),
                probes: std::sync::atomic::AtomicUsize::new(0),
                current: true,
            }
        }

        fn stale(verdicts: &[(&'static str, Option<NodeVerdict>)]) -> Self {
            Self {
                current: false,
                ..Self::current(verdicts)
            }
        }

        fn probes_asked(&self) -> usize {
            self.probes.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl NodeVerdicts for ClusterVerdicts {
        async fn verdict_on(&self, node_id: &str) -> Option<NodeVerdict> {
            self.verdicts.get(node_id).copied().flatten()
        }

        async fn verdict_on_now(&self, node_id: &str) -> Option<NodeVerdict> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.probed.get(node_id).copied() {
                Some(probed) => probed,
                None => self.verdict_on(node_id).await,
            }
        }

        fn are_current(&self) -> bool {
            self.current
        }
    }

    const GONE: &str = "node-that-went-away";
    const LOCAL: &str = "node";

    /// A registry in which `node` registered the stream.
    async fn registered_by(node: &str) -> anyhow::Result<InMemoryStreamRegistry> {
        let registry = InMemoryStreamRegistry::new();
        assert!(
            registry
                .try_activate_generation(
                    "room",
                    "media",
                    node,
                    "7",
                    "127.0.0.1:1935",
                    &Uuid::new().to_string(),
                )
                .await?,
            "the stream takes its key"
        );
        Ok(registry)
    }

    #[tokio::test]
    async fn a_stream_of_a_node_the_cluster_reports_unhealthy_is_released() -> anyhow::Result<()> {
        let registry = registered_by(GONE).await?;
        let verdicts = ClusterVerdicts::current(&[(GONE, Some(NodeVerdict::Unhealthy))]);

        let free =
            release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?;

        assert!(free, "the stream can be registered");
        assert!(
            registry
                .get_active_generation("room", "media")
                .await?
                .is_none(),
            "the registration of the node that went away is gone"
        );
        assert!(
            registry
                .try_activate_generation(
                    "room",
                    "media",
                    LOCAL,
                    "7",
                    "127.0.0.1:1935",
                    &Uuid::new().to_string(),
                )
                .await?,
            "the node that asks registers the stream"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_stream_of_a_node_the_cluster_no_longer_knows_is_released() -> anyhow::Result<()> {
        let registry = registered_by(GONE).await?;
        let verdicts = ClusterVerdicts::current(&[(GONE, None)]);

        assert!(
            release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?,
            "a node the cluster no longer lists went away"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_node_of_a_stream_is_probed_before_the_stream_is_held() -> anyhow::Result<()> {
        let registry = registered_by(GONE).await?;
        let mut verdicts = ClusterVerdicts::current(&[(GONE, Some(NodeVerdict::Healthy))]);
        // The node went away after the last round of probes: one asked for now
        // finds it gone.
        verdicts.probed.insert(GONE, Some(NodeVerdict::Unhealthy));

        let free =
            release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?;

        assert!(
            free,
            "the stream is released on what a probe finds now, not on what the last round found"
        );
        assert_eq!(verdicts.probes_asked(), 1);
        assert!(
            registry
                .get_active_generation("room", "media")
                .await?
                .is_none(),
            "the registration of the node that went away is gone"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_node_that_answers_the_probe_keeps_its_stream() -> anyhow::Result<()> {
        let registry = registered_by(GONE).await?;
        let mut verdicts = ClusterVerdicts::current(&[(GONE, Some(NodeVerdict::Degraded))]);
        verdicts.probed.insert(GONE, Some(NodeVerdict::Healthy));

        let free =
            release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?;

        assert!(!free, "a node that answers the probe holds its stream");
        assert!(
            registry
                .get_active_generation("room", "media")
                .await?
                .is_some(),
            "the registration of the node stays"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_stream_of_a_node_the_cluster_reports_alive_is_held() -> anyhow::Result<()> {
        for alive in [NodeVerdict::Healthy, NodeVerdict::Degraded] {
            let registry = registered_by(GONE).await?;
            let verdicts = ClusterVerdicts::current(&[(GONE, Some(alive))]);

            let free =
                release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?;

            assert!(!free, "the stream is held by a node reported {alive:?}");
            assert!(
                registry
                    .get_active_generation("room", "media")
                    .await?
                    .is_some(),
                "the registration of a node reported alive stays"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn nothing_is_released_on_verdicts_that_are_not_current() -> anyhow::Result<()> {
        for verdict in [Some(NodeVerdict::Unhealthy), None] {
            let registry = registered_by(GONE).await?;
            let verdicts = ClusterVerdicts::stale(&[(GONE, verdict)]);

            let free =
                release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?;

            assert!(
                !free,
                "a verdict of {verdict:?} read earlier decides nothing"
            );
            assert!(
                registry
                    .get_active_generation("room", "media")
                    .await?
                    .is_some(),
                "the registration stays while the verdicts are not current"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_stream_this_node_registered_is_held() -> anyhow::Result<()> {
        let registry = registered_by(LOCAL).await?;
        let verdicts = ClusterVerdicts::current(&[(LOCAL, Some(NodeVerdict::Unhealthy))]);

        assert!(
            !release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?,
            "this node releases none of its own registrations"
        );
        assert!(
            registry
                .get_active_generation("room", "media")
                .await?
                .is_some(),
            "the registration of this node stays"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_stream_nobody_registered_can_be_registered() -> anyhow::Result<()> {
        let registry = InMemoryStreamRegistry::new();
        let verdicts = ClusterVerdicts::stale(&[]);

        assert!(
            release_stream_of_gone_node(&registry, &verdicts, LOCAL, "room", "media").await?,
            "nothing is in the way"
        );
        Ok(())
    }
}
