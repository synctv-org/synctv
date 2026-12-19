#![allow(clippy::unwrap_used)]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use bytes::Bytes;
use redis::aio::ConnectionManager;
use synctv_common::ssrf::SsrfGuard;
use synctv_core_testing::RtmpPublisher;
use synctv_xiu::rtmp::auth::{AuthCallback, AuthPublishRewrite, RtmpStreamMode};
use synctv_xiu::storage::{FileStorage, HlsStorage, S3Config, S3Storage};
use tokio::{
    net::TcpListener,
    sync::{RwLock, mpsc},
};
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::{codec::CompressionEncoding, transport::Server};

use crate::{
    FlvStreamingApi, HlsS3Options, HlsStorageBackend, HlsStreamingApi, LivestreamConfig,
    LivestreamServer, RegistryConnectionRuntime, StreamRegistryTrait, StreamRelayServiceServer,
    StreamTracker, shared_stream_registry,
};

const ROOM: &str = "cluster-room";
const MEDIA: &str = "cluster-media";
/// Rung stream keys are `{mediaId}-{rung}` with numeric media ids; the
/// cluster rung test publishes under a numeric id so the rung routing
/// engages on both nodes.
const RUNG_SOURCE_MEDIA: &str = "2001";
const CLUSTER_SECRET: &str = "cluster-test-secret";

struct RedisRuntime {
    manager: RwLock<ConnectionManager>,
}

#[async_trait]
impl RegistryConnectionRuntime for RedisRuntime {
    async fn snapshot(&self) -> redis::RedisResult<ConnectionManager> {
        Ok(self.manager.read().await.clone())
    }
}

fn shared_registry(manager: ConnectionManager, key_prefix: &str) -> Arc<dyn StreamRegistryTrait> {
    shared_stream_registry(
        Arc::new(RedisRuntime {
            manager: RwLock::new(manager),
        }),
        key_prefix.to_string(),
    )
}

struct RegistryAuth {
    registry: Arc<dyn StreamRegistryTrait>,
    node_id: String,
    cluster_address: String,
    /// What the cluster says about its nodes, as a node of a cluster has it:
    /// a publisher that finds its stream registered by a node the cluster
    /// reports gone takes the stream over.
    verdicts: Option<Arc<dyn crate::relay::NodeVerdicts>>,
}

#[async_trait]
impl AuthCallback for RegistryAuth {
    async fn on_publish(
        &self,
        generation_id: synctv_xiu::streamhub::utils::Uuid,
        app_name: &str,
        stream_name: &str,
        _query: Option<&str>,
    ) -> std::result::Result<Option<AuthPublishRewrite>, Box<dyn std::error::Error + Send + Sync>>
    {
        if app_name != ROOM {
            return Err(anyhow::anyhow!("unexpected RTMP app").into());
        }
        if stream_name != MEDIA && stream_name != RUNG_SOURCE_MEDIA {
            return Err(anyhow::anyhow!("unexpected RTMP stream").into());
        }
        let mut registered = self
            .registry
            .try_activate_generation(
                app_name,
                stream_name,
                &self.node_id,
                "cluster-user",
                &self.cluster_address,
                &generation_id.to_string(),
            )
            .await?;
        // A node that went away leaves its registration behind until its
        // lease expires, minutes later. When the cluster reports that node
        // gone, its registration gives way to this attempt.
        if !registered && let Some(verdicts) = &self.verdicts {
            registered = crate::relay::release_stream_of_gone_node(
                self.registry.as_ref(),
                verdicts.as_ref(),
                &self.node_id,
                app_name,
                stream_name,
            )
            .await?
                && self
                    .registry
                    .try_activate_generation(
                        app_name,
                        stream_name,
                        &self.node_id,
                        "cluster-user",
                        &self.cluster_address,
                        &generation_id.to_string(),
                    )
                    .await?;
        }
        if !registered {
            return Err(anyhow::anyhow!("publisher key is already registered").into());
        }
        Ok(Some(AuthPublishRewrite {
            app_name: app_name.to_string(),
            stream_name: stream_name.to_string(),
            media_mode: RtmpStreamMode::Default,
        }))
    }

    async fn on_play(
        &self,
        _app_name: &str,
        _stream_name: &str,
        _query: Option<&str>,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn on_publish_rollback(
        &self,
        generation_id: synctv_xiu::streamhub::utils::Uuid,
        app_name: &str,
        stream_name: &str,
        _query: Option<&str>,
    ) {
        let Ok(Some(publisher)) = self
            .registry
            .get_active_generation(app_name, stream_name)
            .await
        else {
            return;
        };
        if publisher.generation_id == generation_id.to_string() {
            let _ = self
                .registry
                .deactivate_generation_if_lease_matches(
                    app_name,
                    stream_name,
                    &publisher.generation_id,
                    publisher.lease_epoch,
                )
                .await;
        }
    }
}

fn config(
    node_id: &str,
    rtmp_address: std::net::SocketAddr,
    cluster_address: std::net::SocketAddr,
) -> LivestreamConfig {
    LivestreamConfig {
        rtmp_address: rtmp_address.to_string(),
        gop_cache_size: 1024 * 1024,
        node_id: node_id.to_string(),
        cleanup_check_interval_seconds: 1,
        stream_timeout_seconds: 30,
        distributed_enabled: true,
        cluster_secret: Some(CLUSTER_SECRET.to_string()),
        grpc_max_message_size_bytes: 16 * 1024 * 1024,
        grpc_compression_enabled: true,
        gop_cache_max_memory_mb: 8,
        max_flv_tag_size_bytes: 10 * 1024 * 1024,
        cluster_address: cluster_address.to_string(),
        hls_memory_max_mb: 64,
        hls_storage_backend: HlsStorageBackend::Memory,
        hls_storage_path: String::new(),
        hls_s3: HlsS3Options::default(),
        ssrf_guard: SsrfGuard::strict_policy(),
        webrtc_session: crate::WebRtcSessionConfig::default(),
        srt: None,
        transcode: Default::default(),
    }
}

async fn expect_flv_av(
    receiver: &mut mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut header = false;
    let mut audio = false;
    let mut video = false;
    while Instant::now() < deadline && !(header && audio && video) {
        let chunk = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            receiver.recv(),
        )
        .await
        .context("timed out waiting for cross-node FLV")?
        .context("cross-node FLV response closed")??;
        header |= chunk.starts_with(b"FLV");
        if matches!(chunk.first(), Some(8 | 9)) {
            anyhow::ensure!(chunk.len() >= 15, "cross-node FLV tag is truncated");
            let previous_tag_size = u32::from_be_bytes(
                chunk[chunk.len() - 4..]
                    .try_into()
                    .expect("FLV previous-tag-size has four bytes"),
            );
            assert_eq!(
                usize::try_from(previous_tag_size)?,
                chunk.len() - 4,
                "FLV previous-tag-size must cover tag header and payload"
            );
            audio |= chunk.first() == Some(&8);
            video |= chunk.first() == Some(&9);
        }
    }
    anyhow::ensure!(
        header && audio && video,
        "cross-node FLV lacked header or A/V tags"
    );
    Ok(())
}

async fn expect_flv_timestamp(
    receiver: &mut mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>,
    minimum_timestamp: u32,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut audio = false;
    let mut video = false;
    while Instant::now() < deadline && !(audio && video) {
        let chunk = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            receiver.recv(),
        )
        .await
        .context("timed out waiting for live cross-node FLV frame")?
        .context("cross-node FLV response closed during live relay")??;
        if chunk.len() < 8 || !matches!(chunk.first(), Some(8 | 9)) {
            continue;
        }
        let timestamp = u32::from(chunk[4]) << 16
            | u32::from(chunk[5]) << 8
            | u32::from(chunk[6])
            | u32::from(chunk[7]) << 24;
        if timestamp >= minimum_timestamp {
            audio |= chunk.first() == Some(&8);
            video |= chunk.first() == Some(&9);
        }
    }
    anyhow::ensure!(audio && video, "both live A/V tags must cross the relay");
    Ok(())
}

async fn wait_for_publisher(
    infrastructure: &crate::LiveStreamingInfrastructure,
    media: &str,
) -> Result<crate::StreamGeneration> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(publisher) = infrastructure.find_publisher(ROOM, media).await? {
            return Ok(publisher);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "publisher did not reach Redis registry"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_remote_playlist_until<F>(
    infrastructure: &crate::LiveStreamingInfrastructure,
    media: &str,
    generation_id: &str,
    ready: F,
    timeout_message: &str,
) -> Result<String>
where
    F: Fn(&str) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(5);
    let segment_url_base = format!("/cluster-hls/{generation_id}/");
    loop {
        if let Some(playlist) = HlsStreamingApi::generate_playlist_simple(
            infrastructure,
            ROOM,
            media,
            generation_id,
            &segment_url_base,
        )
        .await?
            && ready(&playlist)
        {
            return Ok(playlist);
        }
        anyhow::ensure!(Instant::now() < deadline, "{timeout_message}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_remote_playlist(
    infrastructure: &crate::LiveStreamingInfrastructure,
    media: &str,
    generation_id: &str,
) -> Result<String> {
    wait_for_remote_playlist_until(
        infrastructure,
        media,
        generation_id,
        |playlist| playlist.contains("#EXTINF:"),
        "remote HLS playlist was not generated",
    )
    .await
}

async fn wait_for_remote_endlist(
    infrastructure: &crate::LiveStreamingInfrastructure,
    media: &str,
    generation_id: &str,
) -> Result<String> {
    wait_for_remote_playlist_until(
        infrastructure,
        media,
        generation_id,
        |playlist| playlist.contains("#EXT-X-ENDLIST"),
        "remote HLS playlist did not expose EXT-X-ENDLIST after unregister",
    )
    .await
}

async fn wait_for_registry_absent(
    infrastructure: &crate::LiveStreamingInfrastructure,
    media: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if infrastructure.find_publisher(ROOM, media).await?.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "publisher ownership remained in Redis after disconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_local_endlist(
    infrastructure: &crate::LiveStreamingInfrastructure,
    generation_id: &str,
) -> Result<()> {
    let registry = infrastructure
        .hls_stream_registry
        .as_ref()
        .context("node A HLS registry missing")?;
    let stream_key = synctv_xiu::hls::generation_registry_key(ROOM, MEDIA, generation_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if registry.get(&stream_key).is_some_and(|state| {
            state
                .read()
                .generate_m3u8(|name, _| format!("/cluster-hls/{name}.ts"))
                .contains("#EXT-X-ENDLIST")
        }) {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "publisher disconnect did not finish the HLS playlist"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
#[ignore = "Requires Docker (testcontainers)"]
async fn two_real_livestream_nodes_relay_rtmp_to_flv_and_proxy_memory_hls() -> Result<()> {
    let (_redis, _client, manager) =
        synctv_core_testing::start_redis_client_manager_with_label("livestream-cluster-e2e").await;
    let prefix = synctv_core_testing::test_redis_key_prefix("livestream-cluster-e2e");
    let registry_a = shared_registry(manager.clone(), &prefix);
    let registry_b = shared_registry(manager, &prefix);

    let rtmp_listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address_a = rtmp_listener_a.local_addr()?;
    let rtmp_listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address_b = rtmp_listener_b.local_addr()?;
    let relay_listener = TcpListener::bind("127.0.0.1:0").await?;
    let relay_address = relay_listener.local_addr()?;

    let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
        registry: Arc::clone(&registry_a),
        node_id: "node-a".to_string(),
        cluster_address: relay_address.to_string(),
        verdicts: None,
    });
    let mut node_a = LivestreamServer::new(
        config("node-a", rtmp_address_a, relay_address),
        registry_a,
        Arc::new(StreamTracker::new()),
    )
    .with_auth(auth)
    .with_rtmp_listener(rtmp_listener_a)
    .start()?;
    let auth_b: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
        registry: Arc::clone(&registry_b),
        node_id: "node-b".to_string(),
        cluster_address: rtmp_address_b.to_string(),
        verdicts: None,
    });
    let mut node_b = LivestreamServer::new(
        config("node-b", rtmp_address_b, rtmp_address_b),
        registry_b,
        Arc::new(StreamTracker::new()),
    )
    .with_auth(auth_b)
    .with_rtmp_listener(rtmp_listener_b)
    .start()?;

    let relay_cancel = CancellationToken::new();
    let relay_service = StreamRelayServiceServer::new(node_a.infrastructure.relay_service(
        "node-a".to_string(),
        CLUSTER_SECRET.to_string(),
        relay_cancel.clone(),
    ))
    .accept_compressed(CompressionEncoding::Gzip)
    .send_compressed(CompressionEncoding::Gzip);
    let relay_cancel_for_server = relay_cancel.clone();
    let relay_task = tokio::spawn(async move {
        Server::builder()
            .add_service(relay_service)
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(relay_listener),
                relay_cancel_for_server.cancelled_owned(),
            )
            .await
    });

    let mut publisher = RtmpPublisher::connect(rtmp_address_a, ROOM, MEDIA).await?;
    let publisher_info = wait_for_publisher(&node_b.infrastructure, MEDIA).await?;
    assert_eq!(publisher_info.node_id, "node-a");
    assert_eq!(publisher_info.cluster_address, relay_address.to_string());
    assert!(
        !publisher_info.supports_rtp,
        "ordinary RTMP publishers must not advertise WHEP/RTP support"
    );
    let first_master_generation = HlsStreamingApi::resolve_active_generation_with_pull(
        &node_b.infrastructure,
        ROOM,
        MEDIA,
        None,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("HLS master should resolve the first active generation"))?;
    assert_eq!(
        first_master_generation.generation_id,
        publisher_info.generation_id
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    publisher.send_video(0, true).await?;
    publisher.send_audio(0).await?;
    publisher.send_video(1, true).await?;
    publisher.send_audio(1).await?;
    publisher.send_video(5_001, false).await?;
    publisher.send_audio(5_001).await?;
    publisher.send_video(10_001, true).await?;
    publisher.send_audio(10_001).await?;
    publisher.send_video(15_001, false).await?;
    publisher.send_audio(15_001).await?;
    publisher.send_video(20_001, true).await?;
    publisher.send_audio(20_001).await?;

    let (first_result, second_result) = tokio::join!(
        FlvStreamingApi::create_session_with_pull(&node_b.infrastructure, ROOM, MEDIA, None),
        FlvStreamingApi::create_session_with_pull(&node_b.infrastructure, ROOM, MEDIA, None),
    );
    let (mut first_flv, first_guard) = first_result?;
    let (mut second_flv, second_guard) = second_result?;
    expect_flv_av(&mut first_flv).await?;
    expect_flv_av(&mut second_flv).await?;

    publisher.send_video(25_001, false).await?;
    publisher.send_audio(25_001).await?;
    expect_flv_timestamp(&mut first_flv, 25_001).await?;
    expect_flv_timestamp(&mut second_flv, 25_001).await?;

    let playlist =
        wait_for_remote_playlist(&node_b.infrastructure, MEDIA, &publisher_info.generation_id)
            .await?;
    let segment_names = playlist
        .lines()
        .filter_map(|line| {
            (!line.starts_with('#'))
                .then(|| line.rsplit('/').next())
                .flatten()
                .and_then(|name| name.strip_suffix(".ts"))
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    anyhow::ensure!(
        segment_names.len() >= 2,
        "proxied HLS playlist must expose two segments for uncached old-generation routing"
    );
    let segment = HlsStreamingApi::get_segment(
        &node_b.infrastructure,
        ROOM,
        MEDIA,
        &publisher_info.generation_id,
        &segment_names[0],
    )
    .await?;
    assert_eq!(segment.len() % 188, 0);
    assert!(
        segment
            .as_chunks::<188>()
            .0
            .iter()
            .all(|packet| packet[0] == 0x47),
        "every proxied MPEG-TS packet must start with the sync byte"
    );

    drop(first_guard);
    drop(second_guard);
    drop(first_flv);
    drop(second_flv);
    publisher.close();
    wait_for_local_endlist(&node_a.infrastructure, &publisher_info.generation_id).await?;
    wait_for_registry_absent(&node_b.infrastructure, MEDIA, Duration::from_secs(5)).await?;
    let ended_playlist =
        wait_for_remote_endlist(&node_b.infrastructure, MEDIA, &publisher_info.generation_id)
            .await?;
    assert!(ended_playlist.contains("#EXT-X-ENDLIST"));

    let mut replacement = RtmpPublisher::connect(rtmp_address_b, ROOM, MEDIA).await?;
    let replacement_info = wait_for_publisher(&node_b.infrastructure, MEDIA).await?;
    assert!(
        replacement_info.lease_epoch > publisher_info.lease_epoch,
        "same-key replacement must receive a newer fencing lease_epoch"
    );
    assert_eq!(replacement_info.node_id, "node-b");
    assert!(
        !replacement_info.supports_rtp,
        "replacement RTMP publishers must preserve frame-only capability"
    );
    let replacement_master_generation = HlsStreamingApi::resolve_active_generation_with_pull(
        &node_b.infrastructure,
        ROOM,
        MEDIA,
        None,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("HLS master should resolve the replacement generation"))?;
    assert_eq!(
        replacement_master_generation.generation_id,
        replacement_info.generation_id
    );
    assert_ne!(
        replacement_master_generation.generation_id,
        publisher_info.generation_id
    );
    replacement.send_video(0, true).await?;
    replacement.send_audio(0).await?;
    replacement.send_video(1, true).await?;
    replacement.send_audio(1).await?;
    replacement.send_video(5_001, false).await?;
    replacement.send_audio(5_001).await?;
    replacement.send_video(10_001, true).await?;
    replacement.send_audio(10_001).await?;

    let replacement_playlist = wait_for_remote_playlist(
        &node_b.infrastructure,
        MEDIA,
        &replacement_info.generation_id,
    )
    .await?;
    assert!(replacement_playlist.contains(&replacement_info.generation_id));
    assert!(!replacement_playlist.contains(&publisher_info.generation_id));

    // A player that holds the playlists of the first generation follows the
    // stream: the playlist it is served names the replacement's generation.
    assert_eq!(
        HlsStreamingApi::source_generation_of(
            &node_b.infrastructure,
            ROOM,
            MEDIA,
            &publisher_info.generation_id
        )
        .await?,
        replacement_info.generation_id
    );

    let old_uncached_segment = HlsStreamingApi::get_segment(
        &node_b.infrastructure,
        ROOM,
        MEDIA,
        &publisher_info.generation_id,
        &segment_names[1],
    )
    .await?;
    assert_eq!(old_uncached_segment.len() % 188, 0);
    assert!(
        old_uncached_segment
            .as_chunks::<188>()
            .0
            .iter()
            .all(|packet| packet[0] == 0x47),
        "old generation segment must still come from node A after node B takes ownership"
    );

    replacement.close();
    wait_for_registry_absent(&node_b.infrastructure, MEDIA, Duration::from_secs(5)).await?;

    assert!(node_b.shutdown_graceful(3).await);
    relay_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), relay_task)
        .await
        .context("relay server did not shut down")???;
    assert!(node_a.shutdown_graceful(3).await);
    Ok(())
}

/// The transcode ladder across two nodes, end to end: the node that owns the
/// source is the only one that transcodes, and the viewers of any node get
/// the same qualities. A quality list on another node is the owner's, answered
/// at once and starting nothing; an HLS master playlist has the owner warm the
/// best rung worth running; a viewer there naming a rung has the owner start
/// it, taking the slot of a rung nobody watches, and a pick nothing can serve
/// fails at once; a rung the source does not need is refused at once; and the
/// rung serves FLV and HLS through the relay. Requires Docker and a host
/// `ffmpeg`.
#[tokio::test]
#[ignore = "Requires Docker (testcontainers) and a host ffmpeg binary"]
async fn two_nodes_share_the_transcode_ladder_of_the_source_owner() -> Result<()> {
    use crate::livestream::transcode::{
        FfmpegWorkerConfig, RUNG_IDLE_GRACE, TranscodeConfig, TranscodePreset, WorkerConfig,
        WorkerEngine,
    };

    /// Best-first ladder: `720p` only re-encodes the 720p source at its own
    /// quality, `480p` is the best rung worth running, `360p` the next.
    const WARMED_RUNG: &str = "480p";
    const DEMANDED_RUNG: &str = "360p";
    const POINTLESS_RUNG: &str = "720p";
    const LADDER_WAIT: Duration = Duration::from_secs(25);

    /// A real, decodable 720p source published over RTMP to `address`.
    fn source_publisher(address: &str) -> tokio::process::Command {
        let publish_url = format!("rtmp://{address}/{ROOM}/{RUNG_SOURCE_MEDIA}");
        let mut command = tokio::process::Command::new("ffmpeg");
        command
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
                &publish_url,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command
    }

    let _ = tracing_subscriber::fmt().with_test_writer().try_init();

    anyhow::ensure!(
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success()),
        "this test requires a host ffmpeg binary"
    );

    let (_redis, _client, manager) =
        synctv_core_testing::start_redis_client_manager_with_label("livestream-cluster-rung-e2e")
            .await;
    let prefix = synctv_core_testing::test_redis_key_prefix("livestream-cluster-rung-e2e");
    let registry_a = shared_registry(manager.clone(), &prefix);
    let registry_b = shared_registry(manager, &prefix);

    let rtmp_listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address_a = rtmp_listener_a.local_addr()?;
    let rtmp_listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address_b = rtmp_listener_b.local_addr()?;
    let relay_listener = TcpListener::bind("127.0.0.1:0").await?;
    let relay_address = relay_listener.local_addr()?;

    // Both nodes carry the same transcode configuration: the rung key must
    // be recognized wherever a viewer connects, yet only the source-owning
    // node may schedule a worker. One slot: a second rung can only start by
    // taking the slot of a rung nobody watches.
    let transcode = TranscodeConfig {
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
                name: POINTLESS_RUNG.to_string(),
                height: 720,
                video_kbps: 2500,
                audio_kbps: 64,
                max_fps: 24,
            },
            TranscodePreset {
                name: WARMED_RUNG.to_string(),
                height: 480,
                video_kbps: 900,
                audio_kbps: 64,
                max_fps: 24,
            },
            TranscodePreset {
                name: DEMANDED_RUNG.to_string(),
                height: 360,
                video_kbps: 500,
                audio_kbps: 64,
                max_fps: 24,
            },
        ],
    };
    assert!(
        transcode.validate().is_empty(),
        "cluster rung test transcode config must validate"
    );

    let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
        registry: Arc::clone(&registry_a),
        node_id: "node-a".to_string(),
        cluster_address: relay_address.to_string(),
        verdicts: None,
    });
    let mut config_a = config("node-a", rtmp_address_a, relay_address);
    config_a.transcode = transcode.clone();
    let mut node_a = LivestreamServer::new(config_a, registry_a, Arc::new(StreamTracker::new()))
        .with_auth(auth)
        .with_rtmp_listener(rtmp_listener_a)
        .start()?;

    let auth_b: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
        registry: Arc::clone(&registry_b),
        node_id: "node-b".to_string(),
        cluster_address: rtmp_address_b.to_string(),
        verdicts: None,
    });
    let mut config_b = config("node-b", rtmp_address_b, rtmp_address_b);
    config_b.transcode = transcode;
    let mut node_b = LivestreamServer::new(config_b, registry_b, Arc::new(StreamTracker::new()))
        .with_auth(auth_b)
        .with_rtmp_listener(rtmp_listener_b)
        .start()?;

    let relay_cancel = CancellationToken::new();
    let relay_service = StreamRelayServiceServer::new(node_a.infrastructure.relay_service(
        "node-a".to_string(),
        CLUSTER_SECRET.to_string(),
        relay_cancel.clone(),
    ))
    .accept_compressed(CompressionEncoding::Gzip)
    .send_compressed(CompressionEncoding::Gzip);
    let relay_cancel_for_server = relay_cancel.clone();
    let relay_task = tokio::spawn(async move {
        Server::builder()
            .add_service(relay_service)
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(relay_listener),
                relay_cancel_for_server.cancelled_owned(),
            )
            .await
    });

    // A real, decodable 720p source published to the owning node.
    let mut publisher = source_publisher(&rtmp_address_a.to_string()).spawn()?;
    let source_info = wait_for_publisher(&node_b.infrastructure, RUNG_SOURCE_MEDIA).await?;
    assert_eq!(source_info.node_id, "node-a");
    let ladder_of_b = node_b
        .infrastructure
        .transcode_manager()
        .context("node-b runs the transcode manager")?;
    let warmed_media_id = crate::rung_stream_name(RUNG_SOURCE_MEDIA, WARMED_RUNG);
    let demanded_media_id = crate::rung_stream_name(RUNG_SOURCE_MEDIA, DEMANDED_RUNG);

    // The qualities asked on node-b are the owner's, answered at once: every
    // rung the 720p source needs, transcoding or not, without the one it does
    // not need. Asking for them starts nothing.
    let offered_started_at = Instant::now();
    let offered = ladder_of_b
        .offered(ROOM, RUNG_SOURCE_MEDIA)
        .await
        .context("the qualities of node-b did not resolve")?;
    assert_eq!(
        offered,
        [WARMED_RUNG, DEMANDED_RUNG],
        "the owner offers every rung the source needs, live or not"
    );
    assert!(
        offered_started_at.elapsed() < Duration::from_secs(5),
        "the quality list waits for no rung: {:?}",
        offered_started_at.elapsed()
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for media_id in [&warmed_media_id, &demanded_media_id] {
        assert!(
            node_b
                .infrastructure
                .registry
                .get_active_generation(ROOM, media_id)
                .await?
                .is_none(),
            "asking for the qualities started the rung {media_id}"
        );
    }

    // An HLS master playlist is read once per session: building it has the
    // owner bring the best rung the 720p source needs live, and it lists no
    // other.
    let ladder = ladder_of_b
        .ladder(ROOM, RUNG_SOURCE_MEDIA, LADDER_WAIT)
        .await
        .context("the ladder of node-b did not resolve")?;
    assert_eq!(
        ladder,
        [WARMED_RUNG],
        "the owner warms the best rung worth running"
    );

    // A further ladder request lists the same rung and warms nothing else:
    // the single slot is taken, and a ladder request never evicts a rung.
    let again_started_at = Instant::now();
    let ladder_again = ladder_of_b
        .ladder(ROOM, RUNG_SOURCE_MEDIA, LADDER_WAIT)
        .await
        .context("the ladder of node-b did not resolve")?;
    assert_eq!(ladder_again, [WARMED_RUNG], "the live rung stays listed");
    assert!(
        again_started_at.elapsed() < Duration::from_secs(5),
        "a ladder request does not wait for a rung that cannot start: {:?}",
        again_started_at.elapsed()
    );

    // A variant URL names the generation the ladder listed. The rung stops
    // and starts again with new generations, so its playlist is served from
    // the rung's current generation under that URL.
    let live_warmed = node_b
        .infrastructure
        .registry
        .get_active_generation(ROOM, &warmed_media_id)
        .await?
        .context("the warmed rung is registered")?;
    let served_generation = HlsStreamingApi::rung_generation(
        &node_b.infrastructure,
        ROOM,
        RUNG_SOURCE_MEDIA,
        WARMED_RUNG,
        "a-generation-of-an-earlier-run",
    )
    .await?;
    assert_eq!(served_generation, live_warmed.generation_id);

    // A viewer on node-b naming a rung nobody started has the owner start
    // it. The single slot belongs to the warmed rung, which nobody watches.
    let (mut remote_flv, remote_guards) = tokio::time::timeout(
        LADDER_WAIT,
        FlvStreamingApi::create_session_with_pull(
            &node_b.infrastructure,
            ROOM,
            &demanded_media_id,
            None,
        ),
    )
    .await
    .context("the owner did not bring the demanded rung live in time")??;
    expect_flv_av(&mut remote_flv).await?;
    // The viewer stays across the steps below, which take longer than the
    // patience of a reader that stalls: it keeps reading, as a player does,
    // until it leaves.
    let remote_viewer = tokio::spawn(async move { while remote_flv.recv().await.is_some() {} });
    wait_for_registry_absent(
        &node_b.infrastructure,
        &warmed_media_id,
        Duration::from_secs(10),
    )
    .await?;

    // The qualities still list the stopped rung, but the single slot now
    // belongs to the rung the viewer watches: picking it fails at once with
    // the owner's reason, instead of waiting out the timeout.
    assert_eq!(
        ladder_of_b
            .offered(ROOM, RUNG_SOURCE_MEDIA)
            .await
            .context("the qualities of node-b did not resolve")?,
        [WARMED_RUNG, DEMANDED_RUNG],
        "the qualities do not change with what is live"
    );
    let busy_started_at = Instant::now();
    let busy = FlvStreamingApi::create_session_with_pull(
        &node_b.infrastructure,
        ROOM,
        &warmed_media_id,
        None,
    )
    .await;
    let busy_elapsed = busy_started_at.elapsed();
    let Err(busy_reason) = busy else {
        anyhow::bail!("the single slot belongs to a rung a viewer watches");
    };
    assert!(
        busy_reason
            .to_string()
            .contains("every transcode worker is busy"),
        "the reason of the owner reaches the viewer: {busy_reason}"
    );
    assert!(
        busy_elapsed < Duration::from_secs(5),
        "a pick nothing can serve fails at once, took {busy_elapsed:?}"
    );

    // A rung the source does not need is refused at once, with the owner's
    // reason; an unconfigured rung never resolves.
    let refused_started_at = Instant::now();
    let refused = FlvStreamingApi::create_session_with_pull(
        &node_b.infrastructure,
        ROOM,
        &crate::rung_stream_name(RUNG_SOURCE_MEDIA, POINTLESS_RUNG),
        None,
    )
    .await;
    let refused_elapsed = refused_started_at.elapsed();
    let Err(refused_reason) = refused else {
        anyhow::bail!("the owner refuses a rung the source does not need");
    };
    assert!(
        refused_reason.to_string().contains("would only re-encode"),
        "the reason of the owner reaches the viewer: {refused_reason}"
    );
    assert!(
        refused_elapsed < Duration::from_secs(5),
        "the refusal must not wait for a rung, took {refused_elapsed:?}"
    );
    let unknown = FlvStreamingApi::create_session_with_pull(
        &node_b.infrastructure,
        ROOM,
        &crate::rung_stream_name(RUNG_SOURCE_MEDIA, "1080p"),
        None,
    )
    .await;
    assert!(unknown.is_err(), "unconfigured rungs must not resolve");

    // Remote rung HLS: the generation, playlist, and a TS segment all
    // address the rung stream key through the relay.
    let rung_generation = HlsStreamingApi::resolve_active_generation_with_pull(
        &node_b.infrastructure,
        ROOM,
        &demanded_media_id,
        None,
    )
    .await?
    .context("remote rung HLS generation did not resolve")?;
    assert_ne!(
        rung_generation.generation_id, source_info.generation_id,
        "the rung generation must be distinct from the source generation"
    );
    let playlist = wait_for_remote_playlist(
        &node_b.infrastructure,
        &demanded_media_id,
        &rung_generation.generation_id,
    )
    .await?;
    let segment_name = playlist_segment_name(&playlist)?.to_string();
    let segment = HlsStreamingApi::get_segment(
        &node_b.infrastructure,
        ROOM,
        &demanded_media_id,
        &rung_generation.generation_id,
        &segment_name,
    )
    .await?;
    assert_mpeg_ts(&segment);

    // The viewer on node-b leaves. Its node ends its relay pull of the rung
    // with it, so the owner counts the rung as watched by nobody from that
    // moment: the rung stops once its idle grace is over, instead of staying
    // with the slot while the relay pull lingers, and the single slot then
    // goes to the quality the next viewer picks.
    drop(remote_guards);
    remote_viewer.abort();
    let _ = remote_viewer.await;
    let unwatched_at = Instant::now();
    wait_for_registry_absent(
        &node_b.infrastructure,
        &demanded_media_id,
        RUNG_IDLE_GRACE + Duration::from_secs(15),
    )
    .await?;
    assert!(
        unwatched_at.elapsed() >= RUNG_IDLE_GRACE,
        "a rung somebody watched keeps its slot for its idle grace"
    );
    let (mut next_flv, next_guards) = tokio::time::timeout(
        LADDER_WAIT,
        FlvStreamingApi::create_session_with_pull(
            &node_b.infrastructure,
            ROOM,
            &warmed_media_id,
            None,
        ),
    )
    .await
    .context("the slot of the quality nobody watches goes to the next viewer")??;
    expect_flv_av(&mut next_flv).await?;

    // Ending the source tears the rung down everywhere it is visible.
    drop(next_guards);
    drop(next_flv);
    let _ = publisher.start_kill();
    let _ = publisher.wait().await;
    wait_for_registry_absent(
        &node_b.infrastructure,
        RUNG_SOURCE_MEDIA,
        Duration::from_secs(10),
    )
    .await?;
    wait_for_registry_absent(
        &node_b.infrastructure,
        &demanded_media_id,
        Duration::from_secs(10),
    )
    .await?;

    assert!(node_a.shutdown_graceful(3).await);
    relay_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), relay_task)
        .await
        .context("relay server did not shut down")???;

    // The owner went away leaving a quality registered. The node the stream
    // is published to next takes the quality over: it is no longer the
    // vanished owner's, and a pick starts it on the new owner.
    let leftover = synctv_xiu::streamhub::utils::Uuid::new().to_string();
    assert!(
        node_b
            .infrastructure
            .registry
            .try_activate_generation(
                ROOM,
                &warmed_media_id,
                "node-a",
                "7",
                &relay_address.to_string(),
                &leftover,
            )
            .await?,
        "the leftover quality takes its stream key"
    );
    let mut moved_publisher = source_publisher(&rtmp_address_b.to_string()).spawn()?;
    let moved_info = wait_for_publisher(&node_b.infrastructure, RUNG_SOURCE_MEDIA).await?;
    assert_eq!(moved_info.node_id, "node-b");
    wait_for_registry_absent(
        &node_b.infrastructure,
        &warmed_media_id,
        Duration::from_secs(10),
    )
    .await?;
    let (mut moved_flv, moved_guards) = tokio::time::timeout(
        LADDER_WAIT,
        FlvStreamingApi::create_session_with_pull(
            &node_b.infrastructure,
            ROOM,
            &warmed_media_id,
            None,
        ),
    )
    .await
    .context("a pick starts the quality its earlier owner left")??;
    expect_flv_av(&mut moved_flv).await?;
    let moved_rung = node_b
        .infrastructure
        .registry
        .get_active_generation(ROOM, &warmed_media_id)
        .await?
        .context("the quality is live on its new owner")?;
    assert_eq!(moved_rung.node_id, "node-b");
    assert_ne!(moved_rung.generation_id, leftover);

    drop(moved_guards);
    drop(moved_flv);
    let _ = moved_publisher.start_kill();
    let _ = moved_publisher.wait().await;
    assert!(node_b.shutdown_graceful(3).await);
    Ok(())
}

#[derive(Clone)]
struct SharedStorageConfig {
    backend: HlsStorageBackend,
    path: String,
    s3: HlsS3Options,
}

impl SharedStorageConfig {
    fn apply(&self, config: &mut LivestreamConfig) {
        config.hls_storage_backend = self.backend;
        config.hls_storage_path.clone_from(&self.path);
        config.hls_s3 = self.s3.clone();
    }
}

fn playlist_segment_name(playlist: &str) -> Result<&str> {
    playlist
        .lines()
        .find_map(|line| {
            (!line.starts_with('#'))
                .then(|| line.rsplit('/').next())
                .flatten()
                .and_then(|name| name.strip_suffix(".ts"))
        })
        .context("proxied HLS playlist lacked a TS segment")
}

fn assert_mpeg_ts(segment: &Bytes) {
    assert_eq!(segment.len() % 188, 0);
    assert!(
        segment
            .as_chunks::<188>()
            .0
            .iter()
            .all(|packet| packet[0] == 0x47),
        "every shared MPEG-TS packet must start with the sync byte"
    );
}

async fn exercise_shared_storage_cluster(
    label: &str,
    storage_config: SharedStorageConfig,
    neighbor_storage: Arc<dyn HlsStorage>,
) -> Result<()> {
    let (_redis, _client, manager) =
        synctv_core_testing::start_redis_client_manager_with_label(label).await;
    let prefix = synctv_core_testing::test_redis_key_prefix(label);
    let registry_a = shared_registry(manager.clone(), &prefix);
    let registry_b = shared_registry(manager, &prefix);

    let rtmp_listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address_a = rtmp_listener_a.local_addr()?;
    let rtmp_listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address_b = rtmp_listener_b.local_addr()?;
    let relay_listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let relay_address_a = relay_listener_a.local_addr()?;
    let relay_listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let relay_address_b = relay_listener_b.local_addr()?;

    let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
        registry: Arc::clone(&registry_a),
        node_id: "node-a".to_string(),
        cluster_address: relay_address_a.to_string(),
        verdicts: None,
    });
    let mut config_a = config("node-a", rtmp_address_a, relay_address_a);
    storage_config.apply(&mut config_a);
    let mut node_a = LivestreamServer::new(config_a, registry_a, Arc::new(StreamTracker::new()))
        .with_auth(auth)
        .with_rtmp_listener(rtmp_listener_a)
        .start()?;

    let mut config_b = config("node-b", rtmp_address_b, relay_address_b);
    storage_config.apply(&mut config_b);
    let mut node_b = LivestreamServer::new(config_b, registry_b, Arc::new(StreamTracker::new()))
        .with_rtmp_listener(rtmp_listener_b)
        .start()?;

    let relay_cancel = CancellationToken::new();
    let relay_service = StreamRelayServiceServer::new(node_a.infrastructure.relay_service(
        "node-a".to_string(),
        CLUSTER_SECRET.to_string(),
        relay_cancel.clone(),
    ))
    .accept_compressed(CompressionEncoding::Gzip)
    .send_compressed(CompressionEncoding::Gzip);
    let relay_cancel_for_server = relay_cancel.clone();
    let relay_task = tokio::spawn(async move {
        Server::builder()
            .add_service(relay_service)
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(relay_listener_a),
                relay_cancel_for_server.cancelled_owned(),
            )
            .await
    });

    let mut publisher = RtmpPublisher::connect(rtmp_address_a, ROOM, MEDIA).await?;
    let publisher_info = wait_for_publisher(&node_b.infrastructure, MEDIA).await?;
    assert_eq!(publisher_info.node_id, "node-a");

    tokio::time::sleep(Duration::from_millis(100)).await;
    publisher.send_video(0, true).await?;
    publisher.send_audio(0).await?;
    publisher.send_video(1, true).await?;
    publisher.send_audio(1).await?;
    publisher.send_video(5_001, false).await?;
    publisher.send_audio(5_001).await?;
    publisher.send_video(10_001, true).await?;
    publisher.send_audio(10_001).await?;
    publisher.send_video(15_001, false).await?;
    publisher.send_audio(15_001).await?;
    publisher.send_video(20_001, true).await?;
    publisher.send_audio(20_001).await?;

    let playlist =
        wait_for_remote_playlist(&node_b.infrastructure, MEDIA, &publisher_info.generation_id)
            .await?;
    assert!(playlist.contains("#EXTINF:"));
    assert!(
        node_b
            .infrastructure
            .hls_stream_registry
            .as_ref()
            .is_none_or(|registry| registry.is_empty())
    );
    let segment_name = playlist_segment_name(&playlist)?.to_string();

    neighbor_storage
        .write(
            ROOM,
            MEDIA,
            &segment_name,
            Bytes::from_static(b"neighbor-prefix"),
        )
        .await?;

    relay_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), relay_task)
        .await
        .context("publisher relay did not shut down")???;

    let segment = HlsStreamingApi::get_segment(
        &node_b.infrastructure,
        ROOM,
        MEDIA,
        &publisher_info.generation_id,
        &segment_name,
    )
    .await?;
    assert_mpeg_ts(&segment);
    assert_eq!(
        neighbor_storage.read(ROOM, MEDIA, &segment_name).await?,
        Bytes::from_static(b"neighbor-prefix")
    );

    publisher.close();
    wait_for_local_endlist(&node_a.infrastructure, &publisher_info.generation_id).await?;
    wait_for_registry_absent(&node_b.infrastructure, MEDIA, Duration::from_secs(5)).await?;

    drop(relay_listener_b);
    assert!(node_b.shutdown_graceful(3).await);
    assert!(node_a.shutdown_graceful(3).await);
    Ok(())
}

#[tokio::test]
#[ignore = "Requires Docker Redis (testcontainers)"]
async fn two_nodes_proxy_playlist_and_read_shared_file_segment_directly() -> Result<()> {
    let shared = tempfile::tempdir()?;
    let neighbor = tempfile::tempdir()?;
    let neighbor_storage: Arc<dyn HlsStorage> = Arc::new(FileStorage::new(neighbor.path()));
    exercise_shared_storage_cluster(
        "livestream-cluster-shared-file-e2e",
        SharedStorageConfig {
            backend: HlsStorageBackend::SharedFile,
            path: shared.path().to_string_lossy().into_owned(),
            s3: HlsS3Options::default(),
        },
        neighbor_storage,
    )
    .await
}

#[tokio::test]
#[ignore = "Requires Docker Redis and RustFS (testcontainers)"]
async fn two_nodes_proxy_playlist_and_read_rustfs_segment_directly() -> Result<()> {
    let (_rustfs, s3) = synctv_core_testing::start_rustfs().await;
    let base_path = synctv_core_testing::test_rustfs_base_path("livestream-cluster-s3-e2e");
    let neighbor_base_path =
        synctv_core_testing::test_rustfs_base_path("livestream-cluster-s3-neighbor");
    let neighbor_storage: Arc<dyn HlsStorage> = Arc::new(S3Storage::new(S3Config {
        endpoint: s3.endpoint.clone(),
        access_key_id: s3.access_key_id.clone(),
        secret_access_key: s3.secret_access_key.clone(),
        bucket: s3.bucket.clone(),
        region: Some(s3.region.clone()),
        base_path: neighbor_base_path,
        public_url_prefix: String::new(),
        presign_expires_in: 60,
    })?);

    exercise_shared_storage_cluster(
        "livestream-cluster-s3-e2e",
        SharedStorageConfig {
            backend: HlsStorageBackend::S3,
            path: String::new(),
            s3: HlsS3Options {
                endpoint: s3.endpoint,
                access_key_id: s3.access_key_id,
                secret_access_key: s3.secret_access_key,
                bucket: s3.bucket,
                region: Some(s3.region),
                base_path,
            },
        },
        neighbor_storage,
    )
    .await
}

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

/// A WHEP offer of a viewer that receives AV1 video and Opus audio. AV1 states no
/// format parameters.
fn whep_av1_offer() -> String {
    WHEP_VIEWER_OFFER
        .replace("H264/90000", "AV1/90000")
        .replace(
            "a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n",
            "",
        )
}

/// The lines of the media section of a description that is of a kind, from its
/// `m=` line to the next one.
fn media_section_of<'a>(description: &'a str, kind: &str) -> Result<&'a str> {
    let start = description
        .find(&format!("m={kind} ")[..])
        .with_context(|| format!("the answer has no {kind} section: {description}"))?;
    let rest = &description[start..];
    let end = rest[1..].find("\nm=").map_or(rest.len(), |end| end + 1);
    Ok(&rest[..end])
}

/// Serves the relay service of a node until the cluster stops.
fn serve_relay(
    node: &crate::LivestreamHandle,
    node_id: &str,
    listener: TcpListener,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let relay_service = StreamRelayServiceServer::new(node.infrastructure.relay_service(
        node_id.to_string(),
        CLUSTER_SECRET.to_string(),
        cancel.clone(),
    ))
    .accept_compressed(CompressionEncoding::Gzip)
    .send_compressed(CompressionEncoding::Gzip);
    tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(relay_service)
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(listener),
                cancel.cancelled_owned(),
            )
            .await;
    })
}

/// Two livestream nodes of one cluster. Each serves the relay service on the
/// address it advertises to the registry.
struct Cluster {
    _redis: synctv_core_testing::RedisContainer,
    registry_a: Arc<dyn StreamRegistryTrait>,
    node_a: crate::LivestreamHandle,
    node_b: crate::LivestreamHandle,
    rtmp_address_a: std::net::SocketAddr,
    relay_address_a: std::net::SocketAddr,
    relay_cancel: CancellationToken,
    relay_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Cluster {
    async fn start(label: &str) -> Result<Self> {
        let (redis, _client, manager) =
            synctv_core_testing::start_redis_client_manager_with_label(label).await;
        let prefix = synctv_core_testing::test_redis_key_prefix(label);
        let registry_a = shared_registry(manager.clone(), &prefix);
        let registry_b = shared_registry(manager, &prefix);

        let rtmp_listener_a = TcpListener::bind("127.0.0.1:0").await?;
        let rtmp_listener_b = TcpListener::bind("127.0.0.1:0").await?;
        let relay_listener_a = TcpListener::bind("127.0.0.1:0").await?;
        let relay_listener_b = TcpListener::bind("127.0.0.1:0").await?;
        let rtmp_address_a = rtmp_listener_a.local_addr()?;
        let rtmp_address_b = rtmp_listener_b.local_addr()?;
        let relay_address_a = relay_listener_a.local_addr()?;
        let relay_address_b = relay_listener_b.local_addr()?;

        let server_a = LivestreamServer::new(
            config("node-a", rtmp_address_a, relay_address_a),
            Arc::clone(&registry_a),
            Arc::new(StreamTracker::new()),
        )
        .with_auth(Arc::new(RegistryAuth {
            registry: Arc::clone(&registry_a),
            node_id: "node-a".to_string(),
            cluster_address: relay_address_a.to_string(),
            verdicts: None,
        }))
        .with_rtmp_listener(rtmp_listener_a);
        let control_a = server_a.publisher_control_handle();
        let node_a = server_a.start()?;
        let server_b = LivestreamServer::new(
            config("node-b", rtmp_address_b, relay_address_b),
            Arc::clone(&registry_b),
            Arc::new(StreamTracker::new()),
        )
        .with_auth(Arc::new(RegistryAuth {
            registry: Arc::clone(&registry_b),
            node_id: "node-b".to_string(),
            cluster_address: relay_address_b.to_string(),
            verdicts: None,
        }))
        .with_rtmp_listener(rtmp_listener_b);
        let control_b = server_b.publisher_control_handle();
        let node_b = server_b.start()?;
        wait_for_node_start(&control_a).await?;
        wait_for_node_start(&control_b).await?;

        let relay_cancel = CancellationToken::new();
        let relay_tasks = vec![
            serve_relay(&node_a, "node-a", relay_listener_a, relay_cancel.clone()),
            serve_relay(&node_b, "node-b", relay_listener_b, relay_cancel.clone()),
        ];

        Ok(Self {
            _redis: redis,
            registry_a,
            node_a,
            node_b,
            rtmp_address_a,
            relay_address_a,
            relay_cancel,
            relay_tasks,
        })
    }

    async fn stop(mut self) -> Result<()> {
        assert!(self.node_b.shutdown_graceful(3).await);
        self.relay_cancel.cancel();
        for task in self.relay_tasks.drain(..) {
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .context("relay server did not shut down")??;
        }
        assert!(self.node_a.shutdown_graceful(3).await);
        Ok(())
    }
}

/// Waits for a node to finish starting. A node removes the registrations a previous
/// process of it left behind while it starts, which takes the registration of a
/// publisher that is registered before that is done. The node handles no maintenance
/// before then, so a request through its control channel returns once it is done.
async fn wait_for_node_start(control: &crate::PublisherControlHandle) -> Result<()> {
    let probe = crate::PublisherStopRequest::new("startup-probe", "startup-probe", "none", 0);
    control
        .stop_publisher(probe)
        .await
        .context("a node starts maintaining its publishers")
        .map(|_| ())
}

/// A viewer on a node asks for a WebRTC session for a stream another node owns.
async fn play_whep_on(
    infrastructure: &crate::LiveStreamingInfrastructure,
    offer: &str,
) -> Result<crate::WebRtcAnswer> {
    let guard = infrastructure.ensure_pull_stream(ROOM, MEDIA, None).await?;
    infrastructure
        .webrtc_session_manager()
        .play_whep(ROOM, MEDIA, offer, "192.0.2.1:1000", guard)
        .await
        .map_err(anyhow::Error::msg)
}

/// A publisher of RTP packets, as one that publishes over WHIP: it states the video
/// codec of its stream and is registered as one viewers can be served the packets of.
/// Both of its channels stay open while the returned senders are alive.
async fn publish_packets(
    cluster: &Cluster,
    vcodec: synctv_xiu::streamhub::define::VideoCodecType,
) -> Result<(
    synctv_xiu::streamhub::define::FrameDataSender,
    synctv_xiu::streamhub::define::PacketDataSender,
)> {
    use synctv_xiu::{
        rtmp::session::common::RtmpStreamHandler,
        streamhub::{
            define::{
                FrameData, MediaInfo, NotifyInfo, PubDataType, PublishType, PublisherInfo,
                StreamHubEvent,
            },
            send_event_with_backpressure_timeout_for,
            stream::StreamIdentifier,
            utils::Uuid,
        },
    };

    let generation_id = Uuid::new();
    let registered = cluster
        .registry_a
        .try_activate_generation_with_capabilities(
            crate::StreamGenerationRegistration::new(
                ROOM,
                MEDIA,
                "node-a",
                "cluster-user",
                &cluster.relay_address_a.to_string(),
                &generation_id.to_string(),
            )
            .with_rtp_support(true),
        )
        .await?;
    anyhow::ensure!(registered, "the packet publication takes its stream key");
    let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
    send_event_with_backpressure_timeout_for(
        &cluster.node_a.infrastructure.stream_hub_event_sender,
        StreamHubEvent::Publish {
            identifier: StreamIdentifier::Rtmp {
                app_name: ROOM.to_string(),
                stream_name: MEDIA.to_string(),
            },
            info: PublisherInfo {
                id: generation_id,
                pub_type: PublishType::WhipPush,
                pub_data_type: PubDataType::Both,
                notify_info: NotifyInfo {
                    request_url: format!("whip://{ROOM}/{MEDIA}"),
                    remote_addr: "192.0.2.2:2000".to_string(),
                },
            },
            stream_handler: Arc::new(RtmpStreamHandler::new()),
            result_sender,
        },
        Duration::from_secs(5),
    )
    .await
    .map_err(|error| anyhow::anyhow!("the hub takes the publish event: {error}"))?;
    let (frames, packets, _) = result_receiver
        .await
        .context("the hub answers the publish event")?
        .context("the hub publishes the stream")?;
    let frames = frames.context("a publisher of packets gets a frame sender")?;
    let packets = packets.context("a publisher of packets gets a packet sender")?;
    frames
        .send(FrameData::MediaInfo {
            media_info: MediaInfo {
                audio_clock_rate: 48_000,
                video_clock_rate: 90_000,
                vcodec,
            },
        })
        .await
        .map_err(|error| anyhow::anyhow!("the hub takes the media info: {error:?}"))?;
    Ok((frames, packets))
}

#[tokio::test]
#[ignore = "Requires Docker (testcontainers)"]
async fn whep_viewers_on_another_node_watch_a_stream_published_over_rtmp() -> Result<()> {
    let cluster = Cluster::start("livestream-cluster-whep-frames").await?;
    let mut publisher = RtmpPublisher::connect(cluster.rtmp_address_a, ROOM, MEDIA).await?;
    let publisher_info = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(publisher_info.node_id, "node-a");
    publisher.send_video(0, true).await?;
    publisher.send_audio(0).await?;
    for timestamp in [40_u32, 80, 120, 160, 200] {
        publisher.send_video(timestamp, false).await?;
        publisher.send_audio(timestamp).await?;
    }

    let answer = play_whep_on(&cluster.node_b.infrastructure, WHEP_VIEWER_OFFER).await?;
    let video = media_section_of(&answer.answer_sdp, "video")?;
    anyhow::ensure!(
        video.contains("a=sendonly") && video.contains("H264/90000"),
        "the viewer is promised the video of the stream: {video}"
    );
    let audio = media_section_of(&answer.answer_sdp, "audio")?;
    anyhow::ensure!(
        audio.contains("a=sendonly") && audio.contains("opus/48000/2"),
        "the audio of the stream reaches the viewer as Opus: {audio}"
    );

    // The ICE candidates and the deletion of the session reach its owner when
    // the viewer's requests land on the node that does not own it.
    let fragment = "a=candidate:1387637174 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag 8zhY network-id 1\r\n\
a=end-of-candidates\r\n";
    let routed = cluster
        .node_a
        .infrastructure
        .add_whep_ice_candidates(&answer.session_id, ROOM, MEDIA, fragment)
        .await?;
    assert_eq!(routed, crate::IceCandidateOutcome::Added);
    assert!(
        cluster
            .node_a
            .infrastructure
            .delete_whep_session(&answer.session_id, ROOM, MEDIA)
            .await?
    );
    assert!(
        !cluster
            .node_b
            .infrastructure
            .delete_whep_session(&answer.session_id, ROOM, MEDIA)
            .await?,
        "a session is deleted once"
    );

    drop(publisher);
    cluster.stop().await
}

#[tokio::test]
#[ignore = "Requires Docker (testcontainers)"]
async fn whep_viewers_on_another_node_watch_the_packets_of_a_stream() -> Result<()> {
    use synctv_xiu::streamhub::define::{PacketData, VideoCodecType};

    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let cluster = Cluster::start("livestream-cluster-whep-packets").await?;
    let (frames, packets) = publish_packets(&cluster, VideoCodecType::AV1).await?;
    // A key frame and the frames after it reach the owner before anyone relays the
    // stream.
    let mut index = 0_u32;
    for _ in 0..8 {
        send_packets(&packets, index, index == 0).await?;
        index += 1;
    }
    let publisher_info = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert!(
        publisher_info.supports_rtp,
        "a publisher of packets lets the other nodes relay them"
    );

    // The stream keeps flowing, without another key frame, while the other node relays it.
    let (stop_live, mut stopped) = tokio::sync::watch::channel(false);
    let live = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            if send_packets(&packets, index, false).await.is_err() {
                break;
            }
            index += 1;
        }
    });

    // The codec the publisher stated travels with its packets. The relaying node
    // learns it from the first packets it relays, and the viewer waits for that.
    let answer = play_whep_on(&cluster.node_b.infrastructure, &whep_av1_offer()).await?;
    let video = media_section_of(&answer.answer_sdp, "video")?;
    anyhow::ensure!(
        video.contains("a=sendonly") && video.contains("AV1/90000"),
        "the viewer is promised the packets of the stream as AV1: {video}"
    );
    assert!(
        cluster
            .node_a
            .infrastructure
            .delete_whep_session(&answer.session_id, ROOM, MEDIA)
            .await?
    );

    // The relaying node holds the key frame the owner holds, so its viewers start
    // from it instead of waiting for the next one.
    let start = whep_start_on(&cluster.node_b.infrastructure).await;
    let _ = stop_live.send(true);
    live.await.context("the live publisher task panicked")?;
    let start = start?;
    let first_is_the_first_key_frame = matches!(
        start.front(),
        Some(PacketData::Video {
            timestamp: 0,
            keyframe: true,
            ..
        })
    );
    anyhow::ensure!(
        first_is_the_first_key_frame,
        "the relaying node must start its viewers from the key frame the owner held, but holds {} packets since another one",
        start.len()
    );

    drop(frames);

    cluster.stop().await
}

/// Sends a video frame of the packet stream and the audio that goes with it.
async fn send_packets(
    packets: &synctv_xiu::streamhub::define::PacketDataSender,
    index: u32,
    keyframe: bool,
) -> Result<()> {
    use synctv_xiu::streamhub::define::PacketData;

    packets
        .send(PacketData::Video {
            timestamp: index * 3_000,
            data: Bytes::from_static(&[0x12, 0x80, 0x10]),
            keyframe,
        })
        .await
        .map_err(|error| anyhow::anyhow!("the hub takes the video packet: {error}"))?;
    packets
        .send(PacketData::Audio {
            timestamp: index * 960,
            data: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
        })
        .await
        .map_err(|error| anyhow::anyhow!("the hub takes the audio packet: {error}"))?;
    Ok(())
}

/// What a WebRTC viewer that connects to a node is sent first: the video packets since
/// the key frame the node holds. Waits for the node to hold one.
async fn whep_start_on(
    infrastructure: &crate::LiveStreamingInfrastructure,
) -> Result<std::collections::VecDeque<synctv_xiu::streamhub::define::PacketData>> {
    use synctv_xiu::streamhub::{
        define::{NotifyInfo, StreamHubEvent, SubDataType, SubscribeType, SubscriberInfo},
        send_event_with_backpressure_timeout_for,
        stream::StreamIdentifier,
        utils::Uuid,
    };

    let identifier = StreamIdentifier::Rtmp {
        app_name: ROOM.to_string(),
        stream_name: MEDIA.to_string(),
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        let subscriber = SubscriberInfo {
            id: Uuid::new(),
            sub_type: SubscribeType::WhepPull,
            sub_data_type: SubDataType::Packet,
            notify_info: NotifyInfo {
                request_url: format!("whep://{ROOM}/{MEDIA}"),
                remote_addr: "192.0.2.1:1000".to_string(),
            },
        };
        send_event_with_backpressure_timeout_for(
            &infrastructure.stream_hub_event_sender,
            StreamHubEvent::Subscribe {
                identifier: identifier.clone(),
                info: subscriber.clone(),
                result_sender,
            },
            Duration::from_secs(5),
        )
        .await
        .map_err(|error| anyhow::anyhow!("the hub takes the subscribe event: {error}"))?;
        let (mut receiver, _) = result_receiver
            .await
            .context("the hub answers the subscribe event")?
            .map_err(|error| anyhow::anyhow!("the hub takes the subscriber: {error}"))?;
        let packets = receiver
            .packet_start
            .context("a viewer of a stream of packets starts from a key frame")?
            .start(
                receiver
                    .packet_receiver
                    .as_mut()
                    .context("the viewer receives packets")?,
            )
            .await;
        send_event_with_backpressure_timeout_for(
            &infrastructure.stream_hub_event_sender,
            StreamHubEvent::UnSubscribe {
                identifier: identifier.clone(),
                info: subscriber,
            },
            Duration::from_secs(5),
        )
        .await
        .map_err(|error| anyhow::anyhow!("the hub takes the unsubscribe event: {error}"))?;
        let holds_key_frame = packets.front().is_some_and(|packet| {
            matches!(
                packet,
                synctv_xiu::streamhub::define::PacketData::Video { keyframe: true, .. }
            )
        });
        if holds_key_frame || Instant::now() >= deadline {
            return Ok(packets);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What a test's cluster says about its nodes, found as the health monitor
/// finds it: by asking the node over the network. A node is gone once the
/// process serving it stops answering, whether it closed its connections or
/// went on holding them without a word.
struct ProbingVerdicts {
    address: std::net::SocketAddr,
    probes: std::sync::atomic::AtomicUsize,
}

impl ProbingVerdicts {
    fn probes(&self) -> usize {
        self.probes.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl crate::relay::NodeVerdicts for ProbingVerdicts {
    /// What the last round of probes found: the node answering.
    async fn verdict_on(&self, _node_id: &str) -> Option<crate::relay::NodeVerdict> {
        Some(crate::relay::NodeVerdict::Healthy)
    }

    /// Asks the node, as the health monitor does: a probe that fails is
    /// followed by a second, so that one lost probe does not make a node gone.
    async fn verdict_on_now(&self, _node_id: &str) -> Option<crate::relay::NodeVerdict> {
        let mut answered = false;
        for _ in 0..2 {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            answered |= answers_rtmp_handshake(self.address).await;
            if answered {
                break;
            }
        }
        Some(if answered {
            crate::relay::NodeVerdict::Healthy
        } else {
            crate::relay::NodeVerdict::Unhealthy
        })
    }

    fn are_current(&self) -> bool {
        true
    }
}

/// Whether the process serving `address` answers, which takes the first step
/// of an RTMP handshake.
async fn answers_rtmp_handshake(address: std::net::SocketAddr) -> bool {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const WAIT: Duration = Duration::from_millis(500);
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(WAIT, tokio::net::TcpStream::connect(address)).await
    else {
        return false;
    };
    // The version byte and the 1536 bytes of the first handshake message.
    let mut hello = vec![0_u8; 1 + 1_536];
    hello[0] = 3;
    let answered = async {
        stream.write_all(&hello).await?;
        let mut version = [0_u8; 1];
        stream.read_exact(&mut version).await
    };
    tokio::time::timeout(WAIT, answered)
        .await
        .is_ok_and(|answered| answered.is_ok())
}

/// What a test has a node on its own thread do.
enum NodeCommand {
    /// Hold every connection and answer nothing, as a replica does whose
    /// machine stops. The next word on the other line lets it answer again.
    FallSilent,
    /// Pull a source from its origin for the cluster, and keep pulling it.
    Pull {
        source: synctv_core::models::LiveProxyMediaSourceConfig,
        pulled: tokio::sync::oneshot::Sender<Result<()>>,
    },
}

/// A node on a runtime of its own thread, so that a test can have it go away
/// the way a replica does: at once, or without a word.
struct NodeOnItsOwnThread {
    rtmp_address: std::net::SocketAddr,
    _control: crate::PublisherControlHandle,
    command: Option<tokio::sync::mpsc::UnboundedSender<NodeCommand>>,
    answer_again: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Result<()>>>,
}

impl NodeOnItsOwnThread {
    /// Serves the node on the listeners given, from a registry it connects
    /// to itself. A node that pulls sources may pull them from anywhere,
    /// an origin of the test included.
    async fn start(
        node_id: &'static str,
        pulls_sources: bool,
        redis: redis::Client,
        key_prefix: String,
        rtmp_listener: TcpListener,
        relay_listener: TcpListener,
    ) -> Result<Self> {
        let rtmp_address = rtmp_listener.local_addr()?;
        let relay_address = relay_listener.local_addr()?;
        let (ready, started) = tokio::sync::oneshot::channel();
        let (command, mut commands) = tokio::sync::mpsc::unbounded_channel::<NodeCommand>();
        let (answer_again, answered) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("cluster-test-node".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let served = runtime.block_on(async {
                    let registry =
                        shared_registry(redis.get_connection_manager().await?, &key_prefix);
                    let mut node_config = config(node_id, rtmp_address, relay_address);
                    if pulls_sources {
                        node_config.ssrf_guard = SsrfGuard::disabled();
                    }
                    let server = LivestreamServer::new(
                        node_config,
                        Arc::clone(&registry),
                        Arc::new(StreamTracker::new()),
                    )
                    .with_auth(Arc::new(RegistryAuth {
                        registry,
                        node_id: node_id.to_string(),
                        cluster_address: relay_address.to_string(),
                        verdicts: None,
                    }))
                    .with_rtmp_listener(rtmp_listener);
                    let control = server.publisher_control_handle();
                    let node = server.start()?;
                    let relay_cancel = CancellationToken::new();
                    let _relay = serve_relay(&node, node_id, relay_listener, relay_cancel);
                    let _ = ready.send(control);
                    // What the node pulls stays pulled for as long as it runs.
                    let mut pulls = Vec::new();
                    loop {
                        match commands.recv().await {
                            Some(NodeCommand::FallSilent) => {
                                let _ = answered.recv();
                            }
                            Some(NodeCommand::Pull { source, pulled }) => {
                                let _ = pulled.send(
                                    node.infrastructure
                                        .ensure_external_pull_stream(ROOM, MEDIA, &source)
                                        .await
                                        .map(|pull| pulls.push(pull)),
                                );
                            }
                            None => break,
                        }
                    }
                    drop(pulls);
                    Ok(())
                });
                // Every task of the node ends here, as a process's do when it
                // dies: what it held is left as it is, connections included.
                drop(runtime);
                served
            })?;
        let control = started.await.context("the node did not start")?;
        wait_for_node_start(&control).await?;
        Ok(Self {
            rtmp_address,
            _control: control,
            command: Some(command),
            answer_again: Some(answer_again),
            thread: Some(thread),
        })
    }

    /// The node goes on holding its connections and answers nothing.
    fn fall_silent(&self) -> Result<()> {
        self.command
            .as_ref()
            .context("the node is gone")?
            .send(NodeCommand::FallSilent)
            .context("the node is gone")?;
        Ok(())
    }

    /// The node pulls a source from its origin for the cluster from now on,
    /// as the first viewer to ask it has it do.
    async fn pull(&self, source: synctv_core::models::LiveProxyMediaSourceConfig) -> Result<()> {
        let (pulled, pulled_result) = tokio::sync::oneshot::channel();
        self.command
            .as_ref()
            .context("the node is gone")?
            .send(NodeCommand::Pull { source, pulled })
            .context("the node is gone")?;
        tokio::time::timeout(Duration::from_secs(10), pulled_result)
            .await
            .context("the node did not answer about the pull")?
            .context("the node is gone")?
    }

    /// A node that fell silent answers again.
    fn answer_again(&self) {
        if let Some(answer_again) = &self.answer_again {
            let _ = answer_again.send(());
        }
    }

    /// The node ends without unregistering anything, as a crash or a kill
    /// leaves it.
    fn crash(&mut self) {
        self.answer_again();
        self.command.take();
    }

    /// Ends the node, and waits for it to be gone.
    async fn finish(mut self) -> Result<()> {
        self.crash();
        let thread = self.thread.take().context("the node is gone")?;
        tokio::task::spawn_blocking(move || thread.join())
            .await
            .context("the thread of the node ended")?
            .map_err(|_| anyhow::anyhow!("the node panicked"))?
    }
}

/// Two nodes of one cluster. One is on its own thread, so that it can go
/// away; the other is on the runtime of the test and holds what the cluster
/// says about the nodes, so that it lets go of what it relays from the first
/// once that node goes away.
struct ClusterWithAnAwayNode {
    _redis: synctv_core_testing::RedisContainer,
    node_a: NodeOnItsOwnThread,
    verdicts: Arc<ProbingVerdicts>,
    node_b: crate::LivestreamHandle,
    rtmp_address_b: std::net::SocketAddr,
    relay_cancel: CancellationToken,
    relay_task: tokio::task::JoinHandle<()>,
}

impl ClusterWithAnAwayNode {
    /// Starts the two nodes. Nodes that pull sources may pull them from
    /// anywhere, an origin of the test included.
    async fn start(label: &str, pulls_sources: bool) -> Result<Self> {
        let (redis, client, manager) =
            synctv_core_testing::start_redis_client_manager_with_label(label).await;
        let prefix = synctv_core_testing::test_redis_key_prefix(label);
        let registry_b = shared_registry(manager, &prefix);
        let node_a = NodeOnItsOwnThread::start(
            "node-a",
            pulls_sources,
            client,
            prefix,
            TcpListener::bind("127.0.0.1:0").await?,
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        let verdicts = Arc::new(ProbingVerdicts {
            address: node_a.rtmp_address,
            probes: std::sync::atomic::AtomicUsize::new(0),
        });
        let rtmp_listener_b = TcpListener::bind("127.0.0.1:0").await?;
        let relay_listener_b = TcpListener::bind("127.0.0.1:0").await?;
        let rtmp_address_b = rtmp_listener_b.local_addr()?;
        let relay_address_b = relay_listener_b.local_addr()?;
        let mut node_b_config = config("node-b", rtmp_address_b, relay_address_b);
        if pulls_sources {
            node_b_config.ssrf_guard = SsrfGuard::disabled();
        }
        let server_b = LivestreamServer::new(
            node_b_config,
            Arc::clone(&registry_b),
            Arc::new(StreamTracker::new()),
        )
        .with_auth(Arc::new(RegistryAuth {
            registry: registry_b,
            node_id: "node-b".to_string(),
            cluster_address: relay_address_b.to_string(),
            verdicts: Some(Arc::clone(&verdicts) as Arc<dyn crate::relay::NodeVerdicts>),
        }))
        .with_node_verdicts(Arc::clone(&verdicts) as Arc<dyn crate::relay::NodeVerdicts>)
        .with_rtmp_listener(rtmp_listener_b);
        let control_b = server_b.publisher_control_handle();
        let node_b = server_b.start()?;
        wait_for_node_start(&control_b).await?;
        let relay_cancel = CancellationToken::new();
        let relay_task = serve_relay(&node_b, "node-b", relay_listener_b, relay_cancel.clone());
        Ok(Self {
            _redis: redis,
            node_a,
            verdicts,
            node_b,
            rtmp_address_b,
            relay_cancel,
            relay_task,
        })
    }

    async fn stop(self) -> Result<()> {
        let Self {
            _redis,
            node_a,
            mut node_b,
            relay_cancel,
            relay_task,
            ..
        } = self;
        assert!(node_b.shutdown_graceful(3).await);
        relay_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(3), relay_task)
            .await
            .context("relay server did not shut down")??;
        node_a.finish().await
    }
}

/// How long the session of a viewer took to end, counted from the moment
/// the test asks.
async fn until_the_session_ends(
    flv: &mut mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>,
    within: Duration,
) -> Result<Duration> {
    let asked = Instant::now();
    let deadline = asked + within;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, flv.recv()).await {
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_)) | None) => return Ok(asked.elapsed()),
            Err(_) => anyhow::bail!("the session of the viewer went on for {within:?}"),
        }
    }
}

/// A viewer on a node watching a stream through a relay of the node that
/// serves it is let go as soon as that node goes away without unregistering
/// its stream, as a crash or a kill leaves it: its session ends at once. An
/// encoder that reconnects to the viewer's node is admitted at once, and a
/// player that holds the playlists of the earlier generation is served the
/// stream as it is registered then. Requires Docker (testcontainers).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Requires Docker (testcontainers)"]
async fn a_node_that_goes_away_takes_no_viewer_with_it() -> Result<()> {
    let mut cluster = ClusterWithAnAwayNode::start("livestream-cluster-node-away", false).await?;
    let mut publisher = RtmpPublisher::connect(cluster.node_a.rtmp_address, ROOM, MEDIA).await?;
    let first = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(first.node_id, "node-a");
    publisher.send_video(0, true).await?;
    publisher.send_audio(0).await?;
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        None,
    )
    .await?;
    expect_flv_av(&mut flv).await?;

    cluster.node_a.crash();
    let let_go_after = until_the_session_ends(&mut flv, Duration::from_secs(5)).await?;
    eprintln!(
        "a viewer relaying a stream was let go {let_go_after:?} after the node of the stream went away"
    );
    assert!(
        let_go_after < Duration::from_secs(2),
        "a viewer relaying a stream was let go {let_go_after:?} after the node of the stream went away"
    );
    assert!(
        cluster.verdicts.probes() >= 1,
        "the cluster was asked about the node of the stream"
    );
    let left = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(
        left.node_id, "node-a",
        "a node that went away unregisters nothing"
    );

    let reconnected = Instant::now();
    let mut again = RtmpPublisher::connect(cluster.rtmp_address_b, ROOM, MEDIA).await?;
    let admitted_after = reconnected.elapsed();
    let second = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(second.node_id, "node-b");
    eprintln!(
        "an encoder reconnecting to another node was admitted {admitted_after:?} after it reached it"
    );
    assert!(
        admitted_after < Duration::from_secs(2),
        "an encoder reconnecting to another node was admitted {admitted_after:?} after it reached it"
    );
    again.send_video(0, true).await?;
    again.send_audio(0).await?;
    again.send_video(1, true).await?;
    again.send_audio(1).await?;
    again.send_video(5_001, false).await?;
    again.send_audio(5_001).await?;
    again.send_video(10_001, true).await?;
    again.send_audio(10_001).await?;
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        None,
    )
    .await?;
    expect_flv_av(&mut flv).await?;

    // A player that holds the playlists of the earlier generation is served
    // the stream as it is registered now.
    let followed = HlsStreamingApi::source_generation_of(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        &first.generation_id,
    )
    .await?;
    assert_eq!(
        followed, second.generation_id,
        "a player that holds the playlists of the earlier generation is served the stream as it is registered now"
    );
    let followed =
        wait_for_remote_playlist(&cluster.node_b.infrastructure, MEDIA, &followed).await?;
    assert!(
        !followed.contains("#EXT-X-ENDLIST"),
        "the playlist served under the earlier generation is the live one: {followed}"
    );

    again.close();
    cluster.stop().await
}

/// A node that goes on holding its connections and answers nothing, as one
/// whose machine stops or loses its network does, takes no viewer with it
/// either: some seconds into the silence the sessions of a relay of its
/// stream end. While it answers again, its stream stays its own. Requires
/// Docker (testcontainers).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Requires Docker (testcontainers)"]
async fn a_node_that_falls_silent_takes_no_viewer_with_it() -> Result<()> {
    let cluster = ClusterWithAnAwayNode::start("livestream-cluster-node-silent", false).await?;
    let mut publisher = RtmpPublisher::connect(cluster.node_a.rtmp_address, ROOM, MEDIA).await?;
    let first = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(first.node_id, "node-a");
    publisher.send_video(0, true).await?;
    publisher.send_audio(0).await?;
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        None,
    )
    .await?;
    expect_flv_av(&mut flv).await?;

    cluster.node_a.fall_silent()?;
    let let_go_after = until_the_session_ends(&mut flv, Duration::from_secs(15)).await?;
    eprintln!(
        "a viewer relaying a stream was let go {let_go_after:?} after the node of the stream fell silent"
    );
    assert!(
        let_go_after >= Duration::from_secs(3) && let_go_after < Duration::from_secs(8),
        "a viewer relaying a stream was let go {let_go_after:?} after the node of the stream fell silent"
    );
    assert!(
        cluster.verdicts.probes() >= 1,
        "the cluster was asked about the node of the stream"
    );

    // A node that answers again keeps its stream.
    cluster.node_a.answer_again();
    let refused = RtmpPublisher::connect(cluster.rtmp_address_b, ROOM, MEDIA).await;
    assert!(
        refused.is_err(),
        "a stream of a node that answers is not taken over"
    );
    publisher.close();
    cluster.stop().await
}

/// An origin that serves a live stream over HTTP-FLV to whoever asks, for as
/// long as they read: an encoder of the test.
async fn spawn_http_flv_origin() -> Result<(std::net::SocketAddr, CancellationToken)> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let serving = cancel.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = serving.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(_) => break,
                },
            };
            let serving = serving.clone();
            tokio::spawn(async move {
                let mut stream = accepted;
                // A request ends with an empty line.
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 || request.len() > 16 * 1024 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                // The answer, then the file header with its audio and video
                // flags and the leading tag size of zero.
                let head = [
                    &b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n"[..],
                    &b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00"[..],
                ]
                .concat();
                if stream.write_all(&head).await.is_err() {
                    return;
                }
                let mut timestamp = 0_u32;
                loop {
                    if serving.is_cancelled() {
                        let _ = stream.shutdown().await;
                        return;
                    }
                    let video =
                        synctv_core_testing::avc_test_tag(timestamp, timestamp % 2_000 == 0);
                    let audio = synctv_core_testing::aac_test_tag(timestamp);
                    for (kind, payload) in [(9_u8, video), (8, audio)] {
                        let size =
                            u32::try_from(payload.len()).expect("a tag of the test is small");
                        let mut tag = vec![
                            kind,
                            u8::try_from(size >> 16).expect("a tag of the test is small"),
                            u8::try_from(size >> 8).expect("a tag of the test is small"),
                            u8::try_from(size).expect("a tag of the test is small"),
                            u8::try_from(timestamp >> 16).expect("a timestamp fits"),
                            u8::try_from(timestamp >> 8).expect("a timestamp fits"),
                            u8::try_from(timestamp & 0xff).expect("a timestamp fits"),
                            u8::try_from(timestamp >> 24).expect("a timestamp fits"),
                            0,
                            0,
                            0,
                        ];
                        tag.extend_from_slice(&payload);
                        tag.extend_from_slice(&(size + 11).to_be_bytes());
                        if stream.write_all(&tag).await.is_err() {
                            let _ = stream.shutdown().await;
                            return;
                        }
                    }
                    timestamp = timestamp.wrapping_add(40);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            });
        }
    });
    Ok((address, cancel))
}

/// A source of the test, pulled over HTTP-FLV from an origin of the test.
fn pulled_source(origin: std::net::SocketAddr) -> synctv_core::models::LiveProxyMediaSourceConfig {
    synctv_core::models::LiveProxyMediaSourceConfig {
        source: synctv_core::models::ExternalLiveSourceConfig::HttpFlv {
            url: format!("http://{origin}/live.flv"),
        },
    }
}

/// A source a replica pulls from its origin for the cluster is pulled by the
/// replica a viewer asks once the replica that pulled it goes away without
/// unregistering it: the viewer's session through the relay ends at once, and
/// their next session is served from a pull on their own replica. Requires
/// Docker (testcontainers).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Requires Docker (testcontainers)"]
async fn a_pulled_source_moves_to_the_viewers_node_once_the_node_pulling_it_goes_away() -> Result<()>
{
    let (origin, origin_cancel) = spawn_http_flv_origin().await?;
    let source = pulled_source(origin);
    let mut cluster = ClusterWithAnAwayNode::start("livestream-cluster-source-away", true).await?;
    cluster.node_a.pull(source.clone()).await?;
    let first = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(first.node_id, "node-a");
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        Some(&source),
    )
    .await?;
    expect_flv_av(&mut flv).await?;

    cluster.node_a.crash();
    let let_go_after = until_the_session_ends(&mut flv, Duration::from_secs(5)).await?;
    eprintln!(
        "a viewer of a source another node pulls was let go {let_go_after:?} after that node went away"
    );
    assert!(
        let_go_after < Duration::from_secs(2),
        "a viewer of a source another node pulls was let go {let_go_after:?} after that node went away"
    );

    // The viewer asks again, on their own replica: the source is pulled there.
    let asked = Instant::now();
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        Some(&source),
    )
    .await?;
    expect_flv_av(&mut flv).await?;
    let served_after = asked.elapsed();
    let holder = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(
        holder.node_id, "node-b",
        "the source is pulled on the node the viewer asks"
    );
    eprintln!(
        "a viewer asking again was served from a pull on their own node {served_after:?} after asking"
    );
    assert!(
        served_after < Duration::from_secs(5),
        "a viewer asking again was served {served_after:?} after asking"
    );

    origin_cancel.cancel();
    cluster.stop().await
}

/// A viewer who asks while the replica that pulls the source of their stream
/// answers nothing, as one whose machine stops does, is served from a pull on
/// their own replica: that replica is asked about at once, so the viewer does
/// not wait for the silence to count as a failure. Requires Docker
/// (testcontainers).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Requires Docker (testcontainers)"]
async fn a_pulled_source_is_served_while_the_node_pulling_it_answers_nothing() -> Result<()> {
    let (origin, origin_cancel) = spawn_http_flv_origin().await?;
    let source = pulled_source(origin);
    let cluster = ClusterWithAnAwayNode::start("livestream-cluster-source-silent", true).await?;
    cluster.node_a.pull(source.clone()).await?;
    let first = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(first.node_id, "node-a");
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        Some(&source),
    )
    .await?;
    expect_flv_av(&mut flv).await?;

    cluster.node_a.fall_silent()?;
    let asked = Instant::now();
    let (mut flv, _guard) = FlvStreamingApi::create_session_with_pull(
        &cluster.node_b.infrastructure,
        ROOM,
        MEDIA,
        Some(&source),
    )
    .await?;
    expect_flv_av(&mut flv).await?;
    let served_after = asked.elapsed();
    let holder = wait_for_publisher(&cluster.node_b.infrastructure, MEDIA).await?;
    assert_eq!(
        holder.node_id, "node-b",
        "the source is pulled on the node the viewer asks"
    );
    eprintln!(
        "a viewer asking while the node of their source answers nothing was served {served_after:?} after asking"
    );
    assert!(
        served_after < Duration::from_secs(3),
        "a viewer asking while the node of their source answers nothing waited {served_after:?}"
    );

    origin_cancel.cancel();
    cluster.stop().await
}
