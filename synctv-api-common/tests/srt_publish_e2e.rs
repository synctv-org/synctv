//! End-to-end coverage for SRT publishing: what a publisher sends over SRT
//! reaches the hub under the stream it asked for, and plays over HTTP-FLV
//! and HLS. Requires a host `ffmpeg` binary, which writes the transport
//! stream the publisher sends.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use synctv_api_common::api_runtime::LivestreamRuntimeSettings;
use synctv_api_common::playback_provider::common::{
    LiveFlvChunksRequest, LiveHlsMasterChunksRequest, LivePlaybackDeps, get_live_hls_master_chunks,
    stream_live_flv_chunks,
};
use synctv_api_common::proxy_signature::ProxySigningKey;
use synctv_common::ssrf::SsrfGuard;
use synctv_core::models::{MediaId, RoomId, UserId};
use synctv_livestream::{
    HlsS3Options, HlsStorageBackend, HlsStreamingApi, LivestreamConfig, LivestreamServer,
    StreamRegistryTrait, StreamTracker, TranscodeConfig, local_stream_registry,
};
use synctv_realtime::sync::{ConnectionLimits, ConnectionManager};
use synctv_xiu::rtmp::auth::{AuthCallback, AuthPublishRewrite, RtmpStreamMode};
use synctv_xiu::srt::config::SrtConfig;
use synctv_xiu::srt::conn::SrtConnection;
use synctv_xiu::srt::server::SrtServer;

/// The payload size SRT negotiates for a path over IPv4.
const PAYLOAD: usize = 1316;
/// How long the transport stream the publisher sends plays.
const SECONDS_OF_STREAM: u64 = 8;
const LATENCY_MS: u16 = 40;

struct RegistryAuth {
    registry: Arc<dyn StreamRegistryTrait>,
    node_id: String,
}

#[async_trait]
impl AuthCallback for RegistryAuth {
    async fn on_publish(
        &self,
        generation_id: synctv_xiu::streamhub::utils::Uuid,
        app_name: &str,
        stream_name: &str,
        _query: Option<&str>,
    ) -> Result<Option<AuthPublishRewrite>, Box<dyn std::error::Error + Send + Sync>> {
        let registered = self
            .registry
            .try_activate_generation(
                app_name,
                stream_name,
                &self.node_id,
                "srt-e2e-user",
                "127.0.0.1:0",
                &generation_id.to_string(),
            )
            .await?;
        if !registered {
            return Err(anyhow::anyhow!("test publisher registration already exists").into());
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
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
}

fn config(rtmp_address: std::net::SocketAddr, srt_port: u16) -> LivestreamConfig {
    LivestreamConfig {
        rtmp_address: rtmp_address.to_string(),
        gop_cache_size: 1024 * 1024,
        node_id: "srt-e2e-node".to_string(),
        cleanup_check_interval_seconds: 1,
        stream_timeout_seconds: 30,
        distributed_enabled: false,
        cluster_secret: None,
        grpc_max_message_size_bytes: 16 * 1024 * 1024,
        grpc_compression_enabled: true,
        gop_cache_max_memory_mb: 8,
        max_flv_tag_size_bytes: 10 * 1024 * 1024,
        cluster_address: "127.0.0.1:0".to_string(),
        hls_memory_max_mb: 64,
        hls_storage_backend: HlsStorageBackend::Memory,
        hls_storage_path: String::new(),
        hls_s3: HlsS3Options::default(),
        ssrf_guard: SsrfGuard::strict_policy(),
        webrtc_session: synctv_livestream::WebRtcSessionConfig::default(),
        srt: Some(SrtConfig {
            bind: "127.0.0.1".to_string(),
            port: srt_port,
            latency_ms: LATENCY_MS,
            ..SrtConfig::default()
        }),
        transcode: TranscodeConfig::default(),
    }
}

/// The transport stream of a test picture in H.264 and AAC, as ffmpeg writes
/// it for a publisher to send.
async fn transport_stream() -> anyhow::Result<Bytes> {
    let output = tokio::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            &SECONDS_OF_STREAM.to_string(),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "50",
            "-profile:v",
            "main",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success() && output.stdout.len() > 100 * PAYLOAD,
        "ffmpeg did not write a transport stream"
    );
    Ok(Bytes::from(output.stdout))
}

/// Publishes the transport stream over SRT the way a live source does, at
/// the pace it plays, and stays on the line until the task is dropped.
async fn publish(srt_address: std::net::SocketAddr, stream_id: String, stream: Bytes) {
    let conn = SrtConnection::connect(
        srt_address,
        LATENCY_MS,
        Some(stream_id),
        None as Option<(String, synctv_xiu::srt::crypto::KeySize)>,
    )
    .await
    .expect("the handshake completes");
    let pace = Duration::from_secs(SECONDS_OF_STREAM)
        / u32::try_from(stream.len() / PAYLOAD + 1).unwrap_or(1);
    let pace_us = u32::try_from(pace.as_micros()).unwrap_or(20_000);
    for (index, chunk) in stream.chunks(PAYLOAD).enumerate() {
        let time_us = u32::try_from(index).unwrap_or_default() * pace_us;
        conn.send_data(time_us, Bytes::copy_from_slice(chunk))
            .await
            .expect("the publisher sends");
        tokio::time::sleep(pace).await;
    }
    std::future::pending::<()>().await;
}

fn deps<'a>(
    signing_key: &'a ProxySigningKey,
    infrastructure: &'a Arc<synctv_livestream::LiveStreamingInfrastructure>,
    connection_manager: &'a ConnectionManager,
    livestream_config: &'a LivestreamRuntimeSettings,
) -> LivePlaybackDeps<'a> {
    LivePlaybackDeps {
        proxy_signing_key: signing_key,
        live_streaming_infrastructure: Some(infrastructure),
        connection_runtime: connection_manager,
        livestream_config,
        runtime_settings_store: None,
    }
}

/// Reads what the hub hands a viewer until `bytes` came by or the time runs
/// out.
async fn read_some(
    mut chunks: synctv_api_common::playback_provider::common::PlaybackProviderChunkStream,
    bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut read = Vec::new();
    while read.len() < bytes {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the stream went quiet"
        );
        let chunk = chunks
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("the stream ended early"))?
            .map_err(|error| anyhow::anyhow!("a chunk did not come: {error:?}"))?;
        read.extend_from_slice(&chunk.data);
    }
    Ok(read)
}

#[tokio::test]
async fn what_an_srt_publisher_sends_plays_over_http_flv_and_hls() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success()),
        "this test requires a host ffmpeg binary"
    );

    let stream = transport_stream().await?;
    let room_id = RoomId::new();
    let media_id = MediaId::new();
    let room = room_id.to_string();
    let media = media_id.to_string();
    let registry = local_stream_registry();

    let rtmp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let rtmp_address = rtmp_listener.local_addr()?;
    let srt_socket = SrtServer::bind("127.0.0.1:0".parse()?)?;
    let srt_address = srt_socket.local_addr()?;
    let auth: Arc<dyn AuthCallback> = Arc::new(RegistryAuth {
        registry: Arc::clone(&registry),
        node_id: "srt-e2e-node".to_string(),
    });
    let mut server = LivestreamServer::new(
        config(rtmp_address, srt_address.port()),
        registry,
        Arc::new(StreamTracker::new()),
    )
    .with_auth(auth)
    .with_rtmp_listener(rtmp_listener)
    .with_srt_socket(Some(srt_socket))
    .start()?;
    let infrastructure = Arc::clone(&server.infrastructure);

    // The secret of the StreamID is the query the authenticator reads.
    let publisher = tokio::spawn(publish(
        srt_address,
        format!("#!::r={room}/{media},m=publish,s=a-key"),
        stream,
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if infrastructure
            .find_publisher(&room, &media)
            .await?
            .is_some()
        {
            break;
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the SRT publisher did not register"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let signing_key =
        ProxySigningKey::try_derive_from(b"srt-e2e-secret").expect("derive signing key");
    let connection_manager = ConnectionManager::new(ConnectionLimits::default());
    let livestream_config = LivestreamRuntimeSettings {
        rtmp_port: rtmp_address.port(),
        public_rtmp_host: String::new(),
        public_webrtc_base_url: String::new(),
        flv_max_connection_duration_seconds: 86400,
        flv_write_timeout_seconds: 30,
        srt: Default::default(),
    };
    let expires_at = synctv_core::SystemClock.now().timestamp() + 1800;

    // HTTP-FLV starts with the header of the format and goes on to carry
    // what the publisher sends.
    let flv = tokio::time::timeout(
        Duration::from_secs(20),
        read_some(
            stream_live_flv_chunks(
                deps(
                    &signing_key,
                    &infrastructure,
                    &connection_manager,
                    &livestream_config,
                ),
                LiveFlvChunksRequest {
                    provider_name: synctv_core::provider::RtmpProvider::NAME.to_string(),
                    room_id,
                    media_id,
                    user_id: UserId::new(),
                    resource_owner_id: None,
                    expires_at,
                    external_source: None,
                    head: false,
                    rung: None,
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("FLV request failed: {error:?}"))?,
            256 * 1024,
        ),
    )
    .await??;
    assert!(flv.starts_with(b"FLV"), "an FLV stream");

    let master_playlist = tokio::time::timeout(Duration::from_secs(30), async {
        let mut chunks = get_live_hls_master_chunks(
            deps(
                &signing_key,
                &infrastructure,
                &connection_manager,
                &livestream_config,
            ),
            LiveHlsMasterChunksRequest {
                provider_name: synctv_core::provider::RtmpProvider::NAME.to_string(),
                room_id,
                media_id,
                version: "live-v1".to_string(),
                signature_user_id: "user-1".to_string(),
                signature_room_id: "room-1".to_string(),
                signature_expires_at: expires_at,
                route_provider: "live".to_string(),
                external_source: None,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("master request failed: {error:?}"))?;
        let chunk = chunks
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("master playlist stream ended without a chunk"))?
            .map_err(|error| anyhow::anyhow!("master chunk: {error:?}"))?;
        Ok::<_, anyhow::Error>(String::from_utf8(chunk.data.to_vec())?)
    })
    .await??;
    assert!(
        master_playlist.contains("#EXT-X-STREAM-INF"),
        "a master playlist:\n{master_playlist}"
    );
    let variant = master_playlist
        .lines()
        .find_map(|line| line.strip_prefix("/api/playback-providers/"))
        .expect("the master playlist names the variant playlist");
    let (variant_path, _) = variant.split_once('?').expect("the variant URL is signed");
    let generation_id = variant_path
        .trim_end_matches("/index.m3u8")
        .rsplit('/')
        .next()
        .expect("the variant playlist belongs to a generation")
        .to_string();

    // HLS cuts what the publisher sends into segments while it goes on.
    let playlist_deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    let playlist = loop {
        let playlist = HlsStreamingApi::generate_playlist_simple(
            &infrastructure,
            &room,
            &media,
            &generation_id,
            "/segments/",
        )
        .await?;
        let closed = playlist
            .iter()
            .flat_map(|playlist| playlist.lines())
            .filter(|line| line.ends_with(".ts"))
            .count();
        if closed > 0 {
            break playlist.expect("a playlist that lists a segment");
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < playlist_deadline,
            "the media playlist did not gain a segment: {playlist:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        playlist.lines().any(|line| line.ends_with(".ts")),
        "the playlist lists a segment:\n{playlist}"
    );

    publisher.abort();
    let absent_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if infrastructure
            .find_publisher(&room, &media)
            .await?
            .is_none()
        {
            break;
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < absent_deadline,
            "the stream must leave the registry after the publisher ends"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(server.shutdown_graceful(3).await);
    Ok(())
}
