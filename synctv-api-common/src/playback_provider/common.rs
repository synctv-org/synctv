use std::pin::Pin;
use std::sync::Arc;

use crate::proxy_signature::{ProxySigningKey, ProxyUrlClaims};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use synctv_core::models::{MediaId, RoomId, UserId};
use synctv_core::provider::ExecutionControl;
use synctv_core::provider::ProviderStoreExt;
use synctv_core::provider::{LiveFlvAccess, PlaybackTransportAction, PlaybackTransportServices};
use synctv_core::service::UserService;
use synctv_proto::playback_provider::common::StreamChunk;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::impls::ApiError;
use crate::proxy_signature::ProxySigningKeyQueryExt;
use base64::Engine as _;

pub struct PlaybackProviderAccessDeps<'a> {
    pub proxy_signing_key: &'a ProxySigningKey,
    pub public_id_codec: &'a synctv_adapter::PublicIdCodec,
    pub provider_stores: &'a dyn synctv_core::provider::ProviderStoreResolver,
    pub user_service: &'a UserService,
    pub playback_transport_services: &'a PlaybackTransportServices,
}

struct PlaybackProviderAccessValidator<'a> {
    user_service: &'a UserService,
    playback_transport_services: &'a PlaybackTransportServices,
}

impl PlaybackProviderAccessValidator<'_> {
    async fn validate_fresh_access(
        &self,
        room_id: &RoomId,
        user_id: &UserId,
    ) -> Result<(), ApiError> {
        let (user, room) = tokio::join!(
            self.user_service.get_user(user_id),
            self.playback_transport_services
                .room_service
                .get_room(room_id),
        );
        let user = user.map_err(ApiError::from)?;
        if user.status != synctv_core::models::UserStatus::Active || user.deleted_at.is_some() {
            return Err(ApiError::Authorization(
                synctv_common::messages::STALE_PROXY_ACCESS.to_string(),
            ));
        }

        let room = room.map_err(ApiError::from)?;
        if room.is_banned || !room.status.is_active() {
            return Err(ApiError::Authorization(
                "Playback provider URL is no longer valid for this room".to_string(),
            ));
        }

        self.playback_transport_services
            .room_service
            .check_membership_with_room(&room, user_id)
            .await
            .map_err(map_playback_provider_membership_probe_error)
    }

    async fn validate_playback_generation(
        &self,
        provider_stores: &dyn synctv_core::provider::ProviderStoreResolver,
        provider_name: &str,
        version: &str,
        room_id: &RoomId,
    ) -> Result<(), ApiError> {
        let store = provider_stores.load(provider_name);
        let versioned = store
            .get::<synctv_core::provider::VersionedPlayback>(&format!("v:{version}"))
            .await
            .map_err(|error| {
                ApiError::ServiceUnavailable(format!(
                    "Playback provider state is temporarily unavailable: {error}"
                ))
            })?;
        let Some(context) = versioned.and_then(|playback| playback.playback_context) else {
            return Ok(());
        };
        if context.room_id != *room_id {
            return Err(ApiError::Authorization(
                synctv_common::messages::STALE_PROXY_ACCESS.to_string(),
            ));
        }
        if let Some(resource_owner_id) = context.resource_owner_id {
            let available = self
                .playback_transport_services
                .permission_service
                .available_resource_creator_pairs(&[(*room_id, resource_owner_id)])
                .await
                .map_err(ApiError::from)?;
            if !available.contains(&(*room_id, resource_owner_id)) {
                return Err(ApiError::Authorization(
                    synctv_common::messages::STALE_PROXY_ACCESS.to_string(),
                ));
            }
        }
        let state = self
            .playback_transport_services
            .room_service
            .get_playback_state(room_id)
            .await
            .map_err(ApiError::from)?;
        if state.playback_generation != context.playback_generation {
            return Err(ApiError::Authorization(
                synctv_common::messages::STALE_PROXY_ACCESS.to_string(),
            ));
        }
        Ok(())
    }
}

impl PlaybackProviderAccessDeps<'_> {
    pub async fn validate_fresh_access(
        &self,
        room_id: &RoomId,
        user_id: &UserId,
    ) -> Result<(), ApiError> {
        PlaybackProviderAccessValidator {
            user_service: self.user_service,
            playback_transport_services: self.playback_transport_services,
        }
        .validate_fresh_access(room_id, user_id)
        .await
    }

    pub async fn validate_resource_owner_access(
        &self,
        room_id: &RoomId,
        resource_owner_id: &UserId,
    ) -> Result<(), ApiError> {
        let available = self
            .playback_transport_services
            .permission_service
            .available_resource_creator_pairs(&[(*room_id, *resource_owner_id)])
            .await
            .map_err(ApiError::from)?;
        if available.contains(&(*room_id, *resource_owner_id)) {
            Ok(())
        } else {
            Err(ApiError::Authorization(
                synctv_common::messages::STALE_PROXY_ACCESS.to_string(),
            ))
        }
    }
}

#[derive(Clone, Copy)]
pub struct PlaybackProviderApiRuntime<'a> {
    pub proxy_signing_key: &'a ProxySigningKey,
    pub public_id_codec: &'a synctv_adapter::PublicIdCodec,
    pub provider_stores: &'a dyn synctv_core::provider::ProviderStoreResolver,
    pub user_service: &'a UserService,
    pub playback_transport_services: &'a PlaybackTransportServices,
    pub proxy_http_client: &'a reqwest::Client,
    pub ssrf_guard: &'a synctv_common::ssrf::SsrfGuard,
    pub proxy_slice_cache: &'a synctv_proxy::slice_cache::SliceCache,
}

pub struct PlaybackProviderAccessRequest<'a> {
    pub version: &'a str,
    pub resource: String,
    pub signature: &'a str,
    pub user_id: &'a str,
    pub room_id: &'a str,
    pub expires_at: i64,
    pub target_url: Option<&'a str>,
}

/// Macro to implement HasPlaybackProviderAccessFields for provider types
/// that have matching field names.
#[macro_export]
macro_rules! impl_has_playback_provider_access_fields {
    ($type:ty) => {
        impl<'a> $crate::playback_provider::common::HasPlaybackProviderAccessFields<'a> for $type {
            fn proxy_signing_key(&self) -> &'a $crate::proxy_signature::ProxySigningKey {
                self.runtime.proxy_signing_key
            }
            fn public_id_codec(&self) -> &'a synctv_adapter::PublicIdCodec {
                self.runtime.public_id_codec
            }
            fn provider_stores(&self) -> &'a dyn synctv_core::provider::ProviderStoreResolver {
                self.runtime.provider_stores
            }
            fn user_service(&self) -> &'a synctv_core::service::UserService {
                self.runtime.user_service
            }
            fn playback_transport_services(
                &self,
            ) -> &'a synctv_core::provider::PlaybackTransportServices {
                self.runtime.playback_transport_services
            }
        }
    };
}

pub trait HasPlaybackProviderAccessFields<'a> {
    fn proxy_signing_key(&self) -> &'a ProxySigningKey;
    fn public_id_codec(&self) -> &'a synctv_adapter::PublicIdCodec;
    fn provider_stores(&self) -> &'a dyn synctv_core::provider::ProviderStoreResolver;
    fn user_service(&self) -> &'a UserService;
    fn playback_transport_services(&self) -> &'a PlaybackTransportServices;

    fn access_deps(&self) -> PlaybackProviderAccessDeps<'a> {
        PlaybackProviderAccessDeps {
            proxy_signing_key: self.proxy_signing_key(),
            public_id_codec: self.public_id_codec(),
            provider_stores: self.provider_stores(),
            user_service: self.user_service(),
            playback_transport_services: self.playback_transport_services(),
        }
    }
}

pub async fn verify_playback_provider_access_with_deps(
    deps: &PlaybackProviderAccessDeps<'_>,
    provider_name: &'static str,
    request: PlaybackProviderAccessRequest<'_>,
) -> Result<
    (
        Arc<dyn synctv_core::provider::ProviderStore>,
        ProxyUrlClaims,
    ),
    ApiError,
> {
    let claims = verify_playback_resource_access_with_deps(deps, provider_name, request).await?;
    Ok((deps.provider_stores.load(provider_name), claims))
}

pub async fn verify_playback_resource_access_with_deps(
    deps: &PlaybackProviderAccessDeps<'_>,
    provider_name: &'static str,
    request: PlaybackProviderAccessRequest<'_>,
) -> Result<ProxyUrlClaims, ApiError> {
    verify_playback_provider_http_access(deps, provider_name, request).await
}

pub fn decode_playback_resource_owner(
    public_id_codec: &synctv_adapter::PublicIdCodec,
    credential_owner_id: &str,
) -> Result<UserId, ApiError> {
    public_id_codec
        .decode::<UserId>(credential_owner_id)
        .map_err(|error| ApiError::InvalidInput(format!("Invalid credential_owner_id: {error}")))
}

pub fn live_flv_access_from_claims(
    public_id_codec: &synctv_adapter::PublicIdCodec,
    claims: &ProxyUrlClaims,
) -> Result<LiveFlvAccess, ApiError> {
    let user_id = public_id_codec
        .decode_user_id(&claims.user_id)
        .map_err(|error| ApiError::InvalidInput(format!("Invalid uid: {error}")))?;
    Ok(LiveFlvAccess {
        user_id,
        expires_at: claims.expires_at,
    })
}

const MAX_MANIFEST_CONTENT_LENGTH: u64 = 10 * 1024 * 1024;
const MAX_MANIFEST_SIZE: usize = 10 * 1024 * 1024;
const MAX_CONSECUTIVE_FLV_DROPS: u32 = 100;
const HLS_ROLLING_RESOURCE_SIGNATURE_TTL_SECONDS: i64 = 120;
const HLS_MANIFEST_CACHE_CONTROL: &str = "no-store";

pub type PlaybackProviderChunkStream =
    Pin<Box<dyn Stream<Item = Result<StreamChunk, ApiError>> + Send + 'static>>;

#[derive(Clone, Copy)]
pub struct PlaybackTransportExecutorDeps<'a> {
    pub proxy_signing_key: &'a ProxySigningKey,
    pub proxy_http_client: &'a reqwest::Client,
    pub ssrf_guard: &'a synctv_common::ssrf::SsrfGuard,
    pub proxy_slice_cache: &'a synctv_proxy::slice_cache::SliceCache,
    pub request_control: Option<&'a ExecutionControl>,
    pub hls_rewrite: Option<HlsRewriteSigning<'a>>,
}

#[derive(Clone, Copy)]
pub struct HlsRewriteSigning<'a> {
    pub segment_base: &'a str,
    pub claims: &'a ProxyUrlClaims,
    /// A trailing `/*` enables typed child routes (`manifest` and `media`).
    pub resource: &'a str,
}

#[derive(Clone, Copy)]
pub struct DashRewriteSigning<'a> {
    pub resource_base: &'a str,
    pub resource_prefix: &'a str,
    pub claims: &'a ProxyUrlClaims,
}

pub struct LivePlaybackDeps<'a> {
    pub proxy_signing_key: &'a ProxySigningKey,
    pub live_streaming_infrastructure:
        Option<&'a Arc<synctv_livestream::LiveStreamingInfrastructure>>,
    pub connection_runtime: &'a dyn synctv_realtime::sync::ConnectionRuntime,
    pub livestream_config: &'a crate::api_runtime::LivestreamRuntimeSettings,
    pub runtime_settings_store: Option<&'a synctv_core::service::RuntimeSettingsStore>,
}

#[derive(Clone, Copy)]
pub struct LivePlaybackApiRuntime<'a> {
    pub proxy_signing_key: &'a ProxySigningKey,
    pub live_streaming_infrastructure:
        Option<&'a Arc<synctv_livestream::LiveStreamingInfrastructure>>,
    pub connection_runtime: &'a dyn synctv_realtime::sync::ConnectionRuntime,
    pub livestream_config: &'a crate::api_runtime::LivestreamRuntimeSettings,
    pub runtime_settings_store: Option<&'a synctv_core::service::RuntimeSettingsStore>,
}

/// Macro to implement HasLivePlaybackFields for provider types
/// that have matching field names.
#[macro_export]
macro_rules! impl_has_live_playback_fields {
    ($type:ty) => {
        impl<'a> $crate::playback_provider::common::HasLivePlaybackFields<'a> for $type {
            fn proxy_signing_key(&self) -> &'a $crate::proxy_signature::ProxySigningKey {
                self.live_runtime.proxy_signing_key
            }
            fn live_streaming_infrastructure(
                &self,
            ) -> Option<&'a std::sync::Arc<synctv_livestream::LiveStreamingInfrastructure>> {
                self.live_runtime.live_streaming_infrastructure
            }
            fn connection_runtime(&self) -> &'a dyn synctv_realtime::sync::ConnectionRuntime {
                self.live_runtime.connection_runtime
            }
            fn livestream_config(&self) -> &'a $crate::api_runtime::LivestreamRuntimeSettings {
                self.live_runtime.livestream_config
            }
            fn runtime_settings_store(
                &self,
            ) -> Option<&'a synctv_core::service::RuntimeSettingsStore> {
                self.live_runtime.runtime_settings_store
            }
        }
    };
}

pub trait HasLivePlaybackFields<'a> {
    fn proxy_signing_key(&self) -> &'a ProxySigningKey;
    fn live_streaming_infrastructure(
        &self,
    ) -> Option<&'a Arc<synctv_livestream::LiveStreamingInfrastructure>>;
    fn connection_runtime(&self) -> &'a dyn synctv_realtime::sync::ConnectionRuntime;
    fn livestream_config(&self) -> &'a crate::api_runtime::LivestreamRuntimeSettings;
    fn runtime_settings_store(&self) -> Option<&'a synctv_core::service::RuntimeSettingsStore>;

    fn live_deps(&self) -> LivePlaybackDeps<'a> {
        LivePlaybackDeps {
            proxy_signing_key: self.proxy_signing_key(),
            live_streaming_infrastructure: self.live_streaming_infrastructure(),
            connection_runtime: self.connection_runtime(),
            livestream_config: self.livestream_config(),
            runtime_settings_store: self.runtime_settings_store(),
        }
    }
}

pub struct LiveFlvChunksRequest {
    pub provider_name: String,
    pub room_id: RoomId,
    pub media_id: MediaId,
    pub user_id: UserId,
    pub resource_owner_id: Option<UserId>,
    pub expires_at: i64,
    pub external_source: Option<synctv_core::models::LiveProxyMediaSourceConfig>,
    pub head: bool,
    /// Transcode rung preset; `None` streams the source quality.
    pub rung: Option<String>,
}

pub struct LiveHlsMasterChunksRequest {
    pub provider_name: String,
    pub room_id: RoomId,
    pub media_id: MediaId,
    pub version: String,
    pub signature_user_id: String,
    pub signature_room_id: String,
    pub signature_expires_at: i64,
    pub route_provider: String,
    pub external_source: Option<synctv_core::models::LiveProxyMediaSourceConfig>,
}

/// Tells where a live stream is pulled from, for a media playlist request
/// that finds the node holding the stream gone. It is asked only then: the
/// answer costs a lookup of the media.
pub type LiveSourceResolver = Box<
    dyn Fn() -> futures::future::BoxFuture<
            'static,
            Option<synctv_core::models::LiveProxyMediaSourceConfig>,
        > + Send
        + Sync,
>;

pub struct LiveHlsPlaylistChunksRequest {
    pub provider_name: String,
    pub room_id: RoomId,
    pub media_id: MediaId,
    pub version: String,
    pub generation_id: String,
    pub signature_user_id: String,
    pub signature_room_id: String,
    pub signature_expires_at: i64,
    pub route_provider: String,
    /// Transcode rung preset; `None` addresses the source quality.
    pub rung: Option<String>,
    /// Where the stream is pulled from when it has to be pulled on this
    /// node; `None` for a stream that is pushed to a replica.
    pub source: Option<LiveSourceResolver>,
}

pub struct LiveHlsSegmentChunksRequest {
    pub room_id: RoomId,
    pub media_id: MediaId,
    pub generation_id: String,
    pub segment_name: String,
    pub head: bool,
    /// Transcode rung preset; `None` addresses the source quality.
    pub rung: Option<String>,
}

/// Normalize a protocol rung field into `Option`: empty means the source.
pub(crate) fn optional_rung(rung: &str) -> Option<String> {
    if rung.is_empty() {
        None
    } else {
        Some(rung.to_string())
    }
}

/// Stream key of a live request: rung requests address the rung's own stream
/// (`{mediaId}-{rung}`), which is how the hub, registry, and HLS storage
/// identify transcoded output.
pub(crate) fn live_stream_key(media_id: &str, rung: Option<&str>) -> String {
    match rung {
        Some(rung) => synctv_livestream::rung_stream_name(media_id, rung),
        None => media_id.to_string(),
    }
}

/// Signed resource for a rung-addressable single-segment live endpoint
/// (`flv-stream`): the rung appends a sub-resource so a signature cannot
/// be replayed across qualities.
pub(crate) fn rung_scoped_resource(prefix: &str, rung: Option<&str>) -> String {
    match rung {
        Some(rung) => format!("{prefix}/{rung}"),
        None => prefix.to_string(),
    }
}

/// Signed resource for a live HLS media playlist.
pub(crate) fn hls_playlist_resource(generation_id: &str, rung: Option<&str>) -> String {
    match rung {
        Some(rung) => format!("hls/{generation_id}/{rung}/index.m3u8"),
        None => format!("hls/{generation_id}/index.m3u8"),
    }
}

/// Signed resource for the segments of a live HLS generation.
///
/// One resource covers every segment of the generation. A replica that
/// relays the stream signs a single URL with a placeholder in place of the
/// segment name and has the node that holds the stream write the names into
/// the playlist, so the signature cannot depend on a name the replica does
/// not know when it signs.
pub(crate) fn hls_segment_resource(generation_id: &str, rung: Option<&str>) -> String {
    match rung {
        Some(rung) => format!("hls/{generation_id}/{rung}/segments"),
        None => format!("hls/{generation_id}/segments"),
    }
}

/// Where a live HLS playlist is served: the parts of its URL the signature
/// does not cover.
#[derive(Clone, Copy)]
struct LiveHlsSegmentRoute<'a> {
    room_id: &'a str,
    route_provider: &'a str,
    generation_id: &'a str,
    rung: Option<&'a str>,
}

/// The URL of one part of a live HLS playlist, signed with `claims` for the
/// segments of its generation.
fn live_hls_part_url(
    signing_key: &ProxySigningKey,
    claims: &ProxyUrlClaims,
    route: LiveHlsSegmentRoute<'_>,
    part_name: &str,
    extension: &str,
) -> String {
    let segment_name = format!("{part_name}.{extension}");
    let signed_query = signing_key.build_signed_playback_query(claims);
    build_hls_segment_path(
        route.room_id,
        route.route_provider,
        &claims.version,
        route.generation_id,
        &segment_name,
        route.rung,
        &signed_query,
    )
}

/// Total bitrate advertised for a rung in an HLS master playlist, taken from
/// the preset the local transcode manager serves. Falls back to the source
/// default when the preset is unknown here (for example on a relay node).
pub(crate) fn rung_hls_bandwidth(
    infrastructure: &synctv_livestream::LiveStreamingInfrastructure,
    rung: Option<&str>,
) -> u64 {
    const SOURCE_BANDWIDTH: u64 = 8_000_000;
    let Some(rung) = rung else {
        return SOURCE_BANDWIDTH;
    };
    infrastructure
        .transcode_manager()
        .and_then(|manager| {
            manager
                .presets()
                .iter()
                .find(|preset| preset.name == rung)
                .map(|preset| u64::from(preset.video_kbps + preset.audio_kbps) * 1000)
        })
        .unwrap_or(SOURCE_BANDWIDTH)
}

pub async fn stream_live_flv_chunks(
    deps: LivePlaybackDeps<'_>,
    req: LiveFlvChunksRequest,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    if req.head {
        return Ok(Box::pin(futures::stream::once(async {
            Ok(StreamChunk {
                status: 200,
                content_type: Some("video/x-flv".to_string()),
                cache_control: Some("no-cache".to_string()),
                ..Default::default()
            })
        })));
    }

    let room_id_key = req.room_id.to_string();
    let media_id_key = req.media_id.to_string();
    tracing::info!(
        room_id = %req.room_id,
        media_id = %req.media_id,
        provider = %req.provider_name,
        "FLV streaming request"
    );

    let infrastructure = deps.live_streaming_infrastructure.ok_or_else(|| {
        ApiError::ServiceUnavailable("Live streaming service is unavailable".to_string())
    })?;
    let stream_media_id = live_stream_key(&media_id_key, req.rung.as_deref());
    let (rx, stream_guards) = synctv_livestream::FlvStreamingApi::create_session_with_pull(
        infrastructure,
        &room_id_key,
        &stream_media_id,
        req.external_source.as_ref(),
    )
    .await
    .map_err(|error| crate::impls::map_livestream_backend_error(error.as_ref()))?;

    let mut disconnect_rx = deps.connection_runtime.subscribe_disconnect();
    let max_connection_duration =
        std::time::Duration::from_secs(deps.livestream_config.flv_max_connection_duration_seconds);
    let write_timeout =
        std::time::Duration::from_secs(deps.livestream_config.flv_write_timeout_seconds);
    let room_id = req.room_id;
    let user_id = req.user_id;
    let resource_owner_id = req.resource_owner_id;
    let expires_at = req.expires_at;

    let (tx, rx_wrapped) = mpsc::channel::<Result<StreamChunk, ApiError>>(512);
    tokio::spawn(async move {
        let _guards = stream_guards;
        let mut rx = rx;
        let mut consecutive_drops: u32 = 0;
        let start_time = std::time::Instant::now();
        let mut lifecycle_tick = tokio::time::interval(std::time::Duration::from_secs(1));
        lifecycle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let metadata = StreamChunk {
            status: 200,
            content_type: Some("video/x-flv".to_string()),
            cache_control: Some("no-cache".to_string()),
            ..Default::default()
        };
        if tx.send(Ok(metadata)).await.is_err() {
            return;
        }

        loop {
            tokio::select! {
                _ = lifecycle_tick.tick() => {
                    if synctv_core::SystemClock.now().timestamp() >= expires_at {
                        tracing::info!(room_id = %room_id, expires_at, "FLV stream terminated: proxy signature expired");
                        break;
                    }

                    if max_connection_duration.as_secs() > 0
                        && start_time.elapsed() >= max_connection_duration
                    {
                        tracing::info!(
                            room_id = %room_id,
                            max_duration_secs = max_connection_duration.as_secs(),
                            "FLV stream terminated: max connection duration exceeded"
                        );
                        break;
                    }
                }
                data = rx.recv() => {
                    let Some(chunk) = data else {
                        break;
                    };
                    match send_flv_chunk(&tx, chunk, write_timeout).await {
                        FlvChunkSendResult::Delivered => {
                            consecutive_drops = 0;
                        }
                        FlvChunkSendResult::Backpressured => {
                            consecutive_drops += 1;
                            if consecutive_drops >= MAX_CONSECUTIVE_FLV_DROPS {
                                crate::observability::metrics::LIVESTREAM_FLV_SLOW_CLIENT_TERMINATIONS_TOTAL.inc();
                                break;
                            }
                        }
                        FlvChunkSendResult::Closed => {
                            tracing::info!(room_id = %room_id, "FLV stream terminated: client response channel closed");
                            break;
                        }
                    }
                }
                disconnect = disconnect_rx.recv() => {
                    let Ok(event) = disconnect else {
                        break;
                    };
                    if disconnect_applies_to_live_stream(
                        &event,
                        &room_id,
                        &user_id,
                        resource_owner_id.as_ref(),
                    ) {
                        break;
                    }
                }
            }
        }
    });

    Ok(Box::pin(ReceiverStream::new(rx_wrapped)))
}

/// One quality variant of a live HLS master playlist: the source itself or
/// a live transcode rung of it.
struct MasterPlaylistVariant {
    name: Option<String>,
    bandwidth: u64,
    url: String,
}

pub async fn get_live_hls_master_chunks(
    deps: LivePlaybackDeps<'_>,
    req: LiveHlsMasterChunksRequest,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    let room_id_key = req.room_id.to_string();
    let media_id_key = req.media_id.to_string();
    tracing::info!(
        room_id = %req.room_id,
        media_id = %req.media_id,
        provider = req.provider_name,
        "HLS master playlist request"
    );

    let infrastructure = deps.live_streaming_infrastructure.ok_or_else(|| {
        ApiError::ServiceUnavailable("Live streaming service is unavailable".to_string())
    })?;
    let generation = synctv_livestream::HlsStreamingApi::resolve_active_generation_with_pull(
        infrastructure,
        &room_id_key,
        &media_id_key,
        req.external_source.as_ref(),
    )
    .await
    .map_err(|error| crate::impls::map_livestream_backend_error(error.as_ref()))?;

    let Some(generation) = generation else {
        return Err(ApiError::NotFound(
            "Live stream is not currently available".to_string(),
        ));
    };
    let claims = ProxyUrlClaims {
        provider: req.provider_name.clone(),
        version: req.version.clone(),
        resource: hls_playlist_resource(&generation.generation_id, None),
        room_id: req.signature_room_id.clone(),
        user_id: req.signature_user_id.clone(),
        expires_at: req.signature_expires_at,
        target_url: None,
    };
    let signed_query = deps.proxy_signing_key.build_signed_playback_query(&claims);
    let source_url = build_hls_playlist_path(
        &claims.room_id,
        &req.route_provider,
        &req.version,
        &generation.generation_id,
        None,
        &signed_query,
    );
    let variants = std::iter::once(MasterPlaylistVariant {
        name: None,
        bandwidth: rung_hls_bandwidth(infrastructure, None),
        url: source_url,
    })
    .chain(live_rung_variants(infrastructure, deps.proxy_signing_key, &req).await)
    .collect::<Vec<_>>();

    let content = build_hls_master_playlist(&variants);
    Ok(hls_manifest_chunk_stream(content, 200, false))
}

/// The transcode rungs of the requested source that are live right now,
/// each as a signed master-playlist variant. A master request is the HLS
/// viewer's only chance to see the quality ladder, so it is also the demand
/// for the best rung that is not live yet: the node that owns the stream
/// brings it live, and the answer waits (bounded) for it.
async fn live_rung_variants(
    infrastructure: &Arc<synctv_livestream::LiveStreamingInfrastructure>,
    proxy_signing_key: &ProxySigningKey,
    req: &LiveHlsMasterChunksRequest,
) -> Vec<MasterPlaylistVariant> {
    let room_id_key = req.room_id.to_string();
    let media_id_key = req.media_id.to_string();
    let Some(manager) = infrastructure.transcode_manager() else {
        return Vec::new();
    };
    let live = manager
        .ladder(
            &room_id_key,
            &media_id_key,
            synctv_livestream::TranscodeManager::LADDER_WARM_WAIT,
        )
        .await
        .unwrap_or_default();

    let mut variants = Vec::new();
    for rung in live {
        let rung_key = synctv_livestream::rung_stream_name(&media_id_key, &rung);
        let Ok(Some(rung_generation)) =
            infrastructure.find_publisher(&room_id_key, &rung_key).await
        else {
            continue;
        };
        let claims = ProxyUrlClaims {
            provider: req.provider_name.clone(),
            version: req.version.clone(),
            resource: hls_playlist_resource(&rung_generation.generation_id, Some(&rung)),
            room_id: req.signature_room_id.clone(),
            user_id: req.signature_user_id.clone(),
            expires_at: req.signature_expires_at,
            target_url: None,
        };
        let signed_query = proxy_signing_key.build_signed_playback_query(&claims);
        let url = build_hls_playlist_path(
            &claims.room_id,
            &req.route_provider,
            &req.version,
            &rung_generation.generation_id,
            Some(&rung),
            &signed_query,
        );
        variants.push(MasterPlaylistVariant {
            name: Some(rung.clone()),
            bandwidth: rung_hls_bandwidth(infrastructure, Some(&rung)),
            url,
        });
    }
    variants
}

/// Multi-variant live master playlist: the source quality first, then the
/// transcode rungs in ladder order, so players can adapt between them.
fn build_hls_master_playlist(variants: &[MasterPlaylistVariant]) -> String {
    let mut content = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    for variant in variants {
        content.push_str("#EXT-X-STREAM-INF:BANDWIDTH=");
        content.push_str(&variant.bandwidth.to_string());
        if let Some(name) = &variant.name {
            content.push_str(",NAME=\"");
            content.push_str(name);
            content.push('"');
        }
        content.push('\n');
        content.push_str(&variant.url);
        content.push('\n');
    }
    content
}

pub async fn get_live_hls_playlist_chunks(
    deps: LivePlaybackDeps<'_>,
    req: LiveHlsPlaylistChunksRequest,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    let infrastructure = deps.live_streaming_infrastructure.ok_or_else(|| {
        ApiError::ServiceUnavailable("Live streaming service is unavailable".to_string())
    })?;
    let segment_disguised_as_png = live_segments_disguised_as_png(deps.runtime_settings_store)?;
    let generation_id = req.generation_id.clone();
    let media_expires_at = req.signature_expires_at.min(
        synctv_core::SystemClock
            .now()
            .timestamp()
            .saturating_add(HLS_ROLLING_RESOURCE_SIGNATURE_TTL_SECONDS),
    );
    let rung = req.rung.clone();
    // The playlist of a rung is served from the rung's current generation: a
    // rung that is not live is brought live for it.
    let generation_id = if let Some(rung) = rung.as_deref() {
        synctv_livestream::HlsStreamingApi::rung_generation(
            infrastructure,
            &req.room_id.to_string(),
            &req.media_id.to_string(),
            rung,
            &generation_id,
        )
        .await
        .map_err(|error| crate::impls::map_livestream_backend_error(error.as_ref()))?
    } else {
        source_playlist_generation(
            infrastructure,
            &req.room_id.to_string(),
            &req.media_id.to_string(),
            &generation_id,
            req.source.as_ref(),
        )
        .await?
    };
    let segment_claims = ProxyUrlClaims {
        provider: req.provider_name.clone(),
        version: req.version.clone(),
        resource: hls_segment_resource(&generation_id, rung.as_deref()),
        room_id: req.signature_room_id.clone(),
        user_id: req.signature_user_id.clone(),
        expires_at: media_expires_at,
        target_url: None,
    };
    let segment_route = LiveHlsSegmentRoute {
        room_id: &req.signature_room_id,
        route_provider: &req.route_provider,
        generation_id: &generation_id,
        rung: rung.as_deref(),
    };
    let playlist = synctv_livestream::HlsStreamingApi::generate_playlist(
        infrastructure,
        &req.room_id.to_string(),
        &live_stream_key(&req.media_id.to_string(), rung.as_deref()),
        &generation_id,
        |part_name, part| {
            let extension = if segment_disguised_as_png {
                "png"
            } else {
                part.extension()
            };
            live_hls_part_url(
                deps.proxy_signing_key,
                &segment_claims,
                segment_route,
                part_name,
                extension,
            )
        },
    )
    .await
    .map_err(|error| crate::impls::map_livestream_backend_error(error.as_ref()))?;

    let Some(content) = playlist else {
        return Err(ApiError::NotFound(
            "HLS generation is unavailable".to_string(),
        ));
    };

    Ok(hls_manifest_chunk_stream(content, 200, false))
}

/// The generation the media playlist of the source quality of a stream comes
/// from.
///
/// A stream is registered again under a new generation whenever its encoder
/// reconnects or another replica takes it over; the playlist is the one of
/// the generation the stream is registered under, so that a player follows
/// the stream under the URLs it holds. A source is pulled here for the
/// request as it is for a master playlist: when the stream is registered
/// nowhere, or when the node that holds it is gone. Only a media that has a
/// source is asked about the node holding its stream, and where the stream
/// is pulled from is looked up only once it is to be pulled here.
async fn source_playlist_generation(
    infrastructure: &Arc<synctv_livestream::LiveStreamingInfrastructure>,
    room_id: &str,
    media_id: &str,
    listed_generation_id: &str,
    source: Option<&LiveSourceResolver>,
) -> Result<String, ApiError> {
    async fn current(
        infrastructure: &Arc<synctv_livestream::LiveStreamingInfrastructure>,
        room_id: &str,
        media_id: &str,
        listed_generation_id: &str,
    ) -> Result<String, ApiError> {
        synctv_livestream::HlsStreamingApi::source_generation_of(
            infrastructure,
            room_id,
            media_id,
            listed_generation_id,
        )
        .await
        .map_err(|error| crate::impls::map_livestream_backend_error(error.as_ref()))
    }
    let backend_error =
        |error: anyhow::Error| crate::impls::map_livestream_backend_error(error.as_ref());
    let Some(resolve) = source else {
        return current(infrastructure, room_id, media_id, listed_generation_id).await;
    };
    let pull_here = synctv_livestream::HlsStreamingApi::source_is_to_be_pulled_here(
        infrastructure,
        room_id,
        media_id,
    )
    .await
    .map_err(backend_error)?;
    if !pull_here {
        return current(infrastructure, room_id, media_id, listed_generation_id).await;
    }
    if let Some(source) = resolve().await {
        synctv_livestream::HlsStreamingApi::source_generation(
            infrastructure,
            room_id,
            media_id,
            listed_generation_id,
            &source,
        )
        .await
        .map_err(backend_error)
    } else {
        // A stream nobody pulls from an origin comes back when its
        // publisher reconnects.
        Ok(listed_generation_id.to_string())
    }
}

pub async fn get_live_hls_segment_chunks(
    deps: LivePlaybackDeps<'_>,
    req: LiveHlsSegmentChunksRequest,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    let kind = LiveSegmentKind::of(&req.segment_name);
    let validated_name = normalize_hls_segment_name(&req.segment_name, kind)?;
    if req.head {
        return Ok(Box::pin(futures::stream::once(async move {
            Ok(StreamChunk {
                status: 200,
                content_type: Some(kind.content_type().to_string()),
                cache_control: Some("public, max-age=90".to_string()),
                accept_ranges: Some("bytes".to_string()),
                ..Default::default()
            })
        })));
    }

    let infrastructure = deps.live_streaming_infrastructure.ok_or_else(|| {
        ApiError::ServiceUnavailable("Live streaming service is unavailable".to_string())
    })?;
    let ts_data = synctv_livestream::HlsStreamingApi::get_segment(
        infrastructure,
        &req.room_id.to_string(),
        &live_stream_key(&req.media_id.to_string(), req.rung.as_deref()),
        &req.generation_id,
        validated_name,
    )
    .await
    .map_err(|error| crate::impls::map_livestream_backend_error(error.as_ref()))?;

    Ok(direct_chunk_stream(
        ts_data,
        kind.content_type(),
        200,
        false,
    ))
}

pub fn map_playback_provider_membership_probe_error(err: synctv_core::Error) -> ApiError {
    match err {
        synctv_core::Error::KickCooldownDenied => {
            ApiError::Authorization(synctv_core::Error::kick_cooldown_denied_message().to_string())
        }
        synctv_core::Error::Authorization(_) => {
            ApiError::Authorization(synctv_common::messages::NOT_A_MEMBER_OF_THIS_ROOM.to_string())
        }
        other => ApiError::from(other),
    }
}

pub async fn verify_playback_provider_http_access(
    deps: &PlaybackProviderAccessDeps<'_>,
    provider_name: &'static str,
    request: PlaybackProviderAccessRequest<'_>,
) -> Result<ProxyUrlClaims, ApiError> {
    if request.version.trim().is_empty() {
        return Err(ApiError::InvalidInput(
            "playback provider path must include a version".to_string(),
        ));
    }
    let claims = ProxyUrlClaims {
        provider: provider_name.to_string(),
        version: request.version.to_string(),
        resource: request.resource,
        room_id: request.room_id.to_string(),
        user_id: request.user_id.to_string(),
        expires_at: request.expires_at,
        target_url: request.target_url.map(ToString::to_string),
    };
    deps.proxy_signing_key
        .verify(&claims, request.signature)
        .map_err(|error| {
            tracing::warn!(
                error = %error,
                message = synctv_common::messages::INVALID_PROXY_SIGNATURE,
                "Playback provider signature validation failed"
            );
            ApiError::Authentication(synctv_common::messages::INVALID_PROXY_SIGNATURE.to_string())
        })?;
    let user_id = deps
        .public_id_codec
        .decode::<UserId>(&claims.user_id)
        .map_err(|error| ApiError::InvalidInput(format!("Invalid {error} in user_id")))?;
    let room_id = deps
        .public_id_codec
        .decode::<RoomId>(&claims.room_id)
        .map_err(|error| ApiError::InvalidInput(format!("Invalid {error} in room_id")))?;
    deps.validate_fresh_access(&room_id, &user_id).await?;
    PlaybackProviderAccessValidator {
        user_service: deps.user_service,
        playback_transport_services: deps.playback_transport_services,
    }
    .validate_playback_generation(
        deps.provider_stores,
        provider_name,
        &claims.version,
        &room_id,
    )
    .await?;
    Ok(claims)
}

pub async fn playback_transport_action_to_chunk_stream(
    deps: PlaybackTransportExecutorDeps<'_>,
    action: PlaybackTransportAction,
    head: bool,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    match action {
        PlaybackTransportAction::FetchAndForward {
            url,
            headers,
            range_header,
            proxy_strategy,
        } => {
            let strategy = match proxy_strategy {
                synctv_core::provider::PlaybackResourceProxyStrategy::SliceCache => {
                    synctv_proxy::slice_cache::SliceCacheProxyStrategy::Slice {
                        range_probe_fallback: None,
                    }
                }
                synctv_core::provider::PlaybackResourceProxyStrategy::FullResponseCache => {
                    synctv_proxy::slice_cache::SliceCacheProxyStrategy::FullResponse
                }
                synctv_core::provider::PlaybackResourceProxyStrategy::Stream => {
                    synctv_proxy::slice_cache::SliceCacheProxyStrategy::Stream
                }
            };
            let response = deps
                .proxy_slice_cache
                .proxy(synctv_proxy::slice_cache::SliceCacheProxyRequest {
                    method: if head {
                        synctv_proxy::slice_cache::SliceCacheProxyMethod::Head
                    } else {
                        synctv_proxy::slice_cache::SliceCacheProxyMethod::Get
                    },
                    strategy,
                    cache_enabled: deps.proxy_slice_cache.config().enabled,
                    url: &url,
                    provider_headers: &headers,
                    range_header: range_header.as_deref(),
                    request_control: deps.request_control,
                    upstream_header_timeout: Some(synctv_proxy::DEFAULT_UPSTREAM_HEADER_TIMEOUT),
                })
                .await
                .map_err(|error| map_proxy_execution_error(&error))?;
            Ok(axum_response_to_chunk_stream(response))
        }
        PlaybackTransportAction::FetchAndForwardCandidates {
            urls,
            headers,
            range_header,
        } => {
            fetch_and_forward_candidates_to_chunk_stream(deps, urls, headers, range_header, head)
                .await
        }
        PlaybackTransportAction::M3u8Rewrite { url, headers } => {
            m3u8_rewrite_to_chunk_stream(deps, url, headers, None, head).await
        }
        PlaybackTransportAction::M3u8RewriteWithSource {
            url,
            headers,
            source_url,
        } => m3u8_rewrite_to_chunk_stream(deps, url, headers, Some(source_url), head).await,
        PlaybackTransportAction::M3u8BodyRewrite { body } => {
            if body.len() > MAX_MANIFEST_SIZE {
                return Err(ApiError::ServiceUnavailable(
                    "M3U8 manifest exceeded size limit".to_string(),
                ));
            }
            let manifest = std::str::from_utf8(&body)
                .map_err(|_| ApiError::InvalidInput("M3U8 manifest is not UTF-8".to_string()))?;
            let playlist_kind = synctv_proxy::classify_hls_playlist(manifest);
            let hls_rewrite = deps.hls_rewrite.ok_or_else(|| {
                ApiError::Internal(
                    "HLS rewrite action requires API route signing context".to_string(),
                )
            })?;
            let rewritten = synctv_proxy::rewrite_m3u8_with_typed_url_mapper(
                manifest,
                "https://synctv.invalid/bilibili-durl.m3u8",
                hls_rewrite.segment_base,
                move |segment_base, target_url, kind| {
                    build_hls_resource_url(
                        deps.proxy_signing_key,
                        hls_rewrite,
                        segment_base,
                        target_url,
                        kind,
                        playlist_kind,
                    )
                },
            )
            .map_err(|error| ApiError::ServiceUnavailable(error.to_string()))?;
            Ok(hls_manifest_chunk_stream(rewritten, 200, head))
        }
        PlaybackTransportAction::M3u8DirectBody { body } => {
            if body.len() > MAX_MANIFEST_SIZE {
                return Err(ApiError::ServiceUnavailable(
                    "M3U8 manifest exceeded size limit".to_string(),
                ));
            }
            Ok(hls_manifest_chunk_stream(body, 200, head))
        }
        PlaybackTransportAction::MpdRewrite { .. }
        | PlaybackTransportAction::MpdBodyRewrite { .. } => Err(ApiError::Internal(
            "MPD rewrite action requires DASH route signing context".to_string(),
        )),
        PlaybackTransportAction::DirectBody {
            body,
            content_type,
            status,
        } => Ok(direct_chunk_stream(body, &content_type, status, head)),
        PlaybackTransportAction::LiveFlv { .. }
        | PlaybackTransportAction::LiveHlsMaster { .. }
        | PlaybackTransportAction::LiveHlsPlaylist { .. }
        | PlaybackTransportAction::LiveHlsSegment { .. } => Err(ApiError::Internal(
            "live stream actions are executed by RTMP and LiveProxy playback provider impls"
                .to_string(),
        )),
    }
}

async fn m3u8_rewrite_to_chunk_stream(
    deps: PlaybackTransportExecutorDeps<'_>,
    url: String,
    headers: std::collections::HashMap<String, String>,
    source_url: Option<String>,
    head: bool,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    if head {
        let response =
            send_playback_provider_request(&deps, reqwest::Method::HEAD, &url, &headers, None)
                .await
                .map_err(|error| map_proxy_execution_error(&error))?;
        return Ok(response_to_chunk_stream_with_cache_control(
            response,
            true,
            HLS_MANIFEST_CACHE_CONTROL,
        ));
    }
    let response =
        send_playback_provider_request(&deps, reqwest::Method::GET, &url, &headers, None)
            .await
            .map_err(|error| map_proxy_execution_error(&error))?;
    let status = response.status();
    if !status.is_success() {
        if matches!(status.as_u16(), 401 | 403) {
            return Err(ApiError::Authentication(format!(
                "Remote M3U8 returned status {status}"
            )));
        }
        return Err(ApiError::ServiceUnavailable(format!(
            "Remote M3U8 returned status {status}"
        )));
    }
    let manifest_fetch_url = response.url().to_string();
    let manifest_source_url = source_url.unwrap_or_else(|| manifest_fetch_url.clone());
    let content_length = response.content_length();
    if content_length.is_some_and(|size| size > MAX_MANIFEST_CONTENT_LENGTH) {
        return Err(ApiError::ServiceUnavailable(
            "M3U8 manifest exceeded size limit".to_string(),
        ));
    }
    let initial_capacity = content_length
        .and_then(|size| usize::try_from(size).ok())
        .unwrap_or(8192)
        .min(MAX_MANIFEST_SIZE);
    let mut body = bytes::BytesMut::with_capacity(initial_capacity);
    let mut stream = response.bytes_stream();
    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(|error| map_reqwest_error(&error))?;
        if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_SIZE {
            return Err(ApiError::ServiceUnavailable(
                "M3U8 manifest exceeded size limit during streaming read".to_string(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let manifest = std::str::from_utf8(&body)
        .map_err(|_| ApiError::InvalidInput("M3U8 manifest is not UTF-8".to_string()))?;
    let playlist_kind = synctv_proxy::classify_hls_playlist(manifest);
    let hls_rewrite = deps.hls_rewrite.ok_or_else(|| {
        ApiError::Internal("HLS rewrite action requires API route signing context".to_string())
    })?;
    let rewrite_fetch_url = manifest_fetch_url.clone();
    let rewrite_source_url = manifest_source_url.clone();
    let rewritten = synctv_proxy::rewrite_m3u8_with_typed_url_mapper(
        manifest,
        &manifest_source_url,
        hls_rewrite.segment_base,
        move |segment_base, target_url, kind| {
            let target_url =
                stable_hls_rewrite_target(&rewrite_fetch_url, &rewrite_source_url, target_url);
            build_hls_resource_url(
                deps.proxy_signing_key,
                hls_rewrite,
                segment_base,
                &target_url,
                kind,
                playlist_kind,
            )
        },
    )
    .map_err(|error| ApiError::ServiceUnavailable(error.to_string()))?;
    Ok(hls_manifest_chunk_stream(rewritten, 200, false))
}

fn stable_hls_rewrite_target(
    manifest_fetch_url: &str,
    manifest_source_url: &str,
    target_url: &str,
) -> String {
    let (Ok(fetch), Ok(source), Ok(target)) = (
        url::Url::parse(manifest_fetch_url),
        url::Url::parse(manifest_source_url),
        url::Url::parse(target_url),
    ) else {
        return target_url.to_string();
    };
    if fetch.origin().ascii_serialization() != target.origin().ascii_serialization() {
        return target_url.to_string();
    }
    fetch
        .make_relative(&target)
        .and_then(|relative| source.join(&relative).ok())
        .map_or_else(|| target_url.to_string(), |stable| stable.to_string())
}

async fn fetch_and_forward_candidates_to_chunk_stream(
    deps: PlaybackTransportExecutorDeps<'_>,
    urls: Vec<String>,
    headers: std::collections::HashMap<String, String>,
    range_header: Option<String>,
    head: bool,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    if urls.is_empty() {
        return Err(ApiError::InvalidInput(
            "playback transport candidate URLs must not be empty".to_string(),
        ));
    }

    let candidate_count = urls.len();
    for (candidate_index, url) in urls.into_iter().enumerate() {
        let response = deps
            .proxy_slice_cache
            .proxy(synctv_proxy::slice_cache::SliceCacheProxyRequest {
                method: if head {
                    synctv_proxy::slice_cache::SliceCacheProxyMethod::Head
                } else {
                    synctv_proxy::slice_cache::SliceCacheProxyMethod::Get
                },
                strategy: synctv_proxy::slice_cache::SliceCacheProxyStrategy::Slice {
                    range_probe_fallback: None,
                },
                cache_enabled: deps.proxy_slice_cache.config().enabled,
                url: &url,
                provider_headers: &headers,
                range_header: range_header.as_deref(),
                request_control: deps.request_control,
                upstream_header_timeout: Some(synctv_proxy::DEFAULT_UPSTREAM_HEADER_TIMEOUT),
            })
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                if candidate_index + 1 < candidate_count
                    && proxy_candidate_error_allows_failover(&error)
                {
                    tracing::warn!(
                        candidate_index,
                        candidate_count,
                        error_kind = ?synctv_proxy::proxy_error_kind(&error),
                        "Playback upstream candidate failed before response commit"
                    );
                    continue;
                }
                return Err(map_proxy_execution_error(&error));
            }
        };

        if !response.status().is_success() && candidate_index + 1 < candidate_count {
            tracing::warn!(
                candidate_index,
                candidate_count,
                status = %response.status(),
                "Playback upstream candidate returned an unsuccessful status"
            );
            continue;
        }
        if head || !response.status().is_success() {
            return Ok(axum_response_to_chunk_stream(response));
        }

        let status = response.status().as_u16();
        let metadata = stream_metadata_from_headers(response.headers());
        let mut body_stream = response.into_body().into_data_stream();
        let first_body =
            tokio::time::timeout(synctv_proxy::DEFAULT_UPSTREAM_HEADER_TIMEOUT, async {
                loop {
                    match body_stream.next().await {
                        Some(Ok(data)) if data.is_empty() => {}
                        result => return result,
                    }
                }
            })
            .await;
        match first_body {
            Ok(Some(Ok(data))) => {
                return Ok(prefetched_axum_body_to_chunk_stream(
                    status,
                    metadata,
                    Some(data),
                    body_stream,
                ));
            }
            Ok(None) => {
                if candidate_index + 1 < candidate_count {
                    tracing::warn!(
                        candidate_index,
                        candidate_count,
                        "Playback upstream candidate ended before first body data"
                    );
                    continue;
                }
                return Ok(prefetched_axum_body_to_chunk_stream(
                    status,
                    metadata,
                    None,
                    body_stream,
                ));
            }
            Ok(Some(Err(error))) => {
                if candidate_index + 1 < candidate_count
                    && !deps
                        .request_control
                        .is_some_and(ExecutionControl::is_cancelled)
                {
                    tracing::warn!(
                        candidate_index,
                        candidate_count,
                        "Playback upstream candidate body failed before response commit"
                    );
                    continue;
                }
                return Err(map_axum_body_error(error));
            }
            Err(_) if candidate_index + 1 < candidate_count => {
                tracing::warn!(
                    candidate_index,
                    candidate_count,
                    "Playback upstream candidate timed out before first body data"
                );
            }
            Err(_) => {
                return Err(ApiError::Timeout(
                    "Playback upstream timed out before first body data".to_string(),
                ));
            }
        }
    }

    Err(ApiError::ServiceUnavailable(
        "All playback upstream candidates failed".to_string(),
    ))
}

fn proxy_candidate_error_allows_failover(error: &anyhow::Error) -> bool {
    !matches!(
        synctv_proxy::proxy_error_kind(error),
        Some(
            synctv_proxy::ProxyErrorKind::Cancelled
                | synctv_proxy::ProxyErrorKind::Ssrf
                | synctv_proxy::ProxyErrorKind::RangeNotSatisfiable
                | synctv_proxy::ProxyErrorKind::InvalidRequest
        )
    )
}

fn build_hls_resource_url(
    signing_key: &ProxySigningKey,
    rewrite: HlsRewriteSigning<'_>,
    segment_base: &str,
    target_url: &str,
    kind: synctv_proxy::HlsResourceKind,
    playlist_kind: synctv_proxy::HlsPlaylistKind,
) -> String {
    let mut claims = rewrite.claims.clone();
    if playlist_kind == synctv_proxy::HlsPlaylistKind::LiveMedia
        && matches!(
            kind,
            synctv_proxy::HlsResourceKind::Segment | synctv_proxy::HlsResourceKind::Part
        )
    {
        claims.expires_at = claims.expires_at.min(
            synctv_core::SystemClock
                .now()
                .timestamp()
                .saturating_add(HLS_ROLLING_RESOURCE_SIGNATURE_TTL_SECONDS),
        );
    }
    let Some(resource_prefix) = rewrite.resource.strip_suffix("/*") else {
        let signed_query = signing_key.build_signed_playback_query_with_target_url(
            &claims,
            rewrite.resource,
            target_url,
        );
        return format!("{segment_base}?{signed_query}");
    };
    let kind = match kind {
        synctv_proxy::HlsResourceKind::Manifest => "manifest",
        synctv_proxy::HlsResourceKind::Segment
        | synctv_proxy::HlsResourceKind::Part
        | synctv_proxy::HlsResourceKind::Key
        | synctv_proxy::HlsResourceKind::Init
        | synctv_proxy::HlsResourceKind::Auxiliary => "media",
    };
    let signed_query = signing_key.build_signed_playback_query_with_target_url(
        &claims,
        &format!("{resource_prefix}/{kind}"),
        target_url,
    );
    format!("{segment_base}/{kind}?{signed_query}")
}

pub async fn dash_transport_action_to_chunk_stream(
    deps: PlaybackTransportExecutorDeps<'_>,
    action: PlaybackTransportAction,
    signing: DashRewriteSigning<'_>,
    head: bool,
) -> Result<PlaybackProviderChunkStream, ApiError> {
    let (body, url) = match action {
        PlaybackTransportAction::MpdRewrite { url, headers } => {
            if head {
                let response = send_playback_provider_request(
                    &deps,
                    reqwest::Method::HEAD,
                    &url,
                    &headers,
                    None,
                )
                .await
                .map_err(|error| map_proxy_execution_error(&error))?;
                return Ok(response_to_chunk_stream(response, true));
            }
            let response =
                send_playback_provider_request(&deps, reqwest::Method::GET, &url, &headers, None)
                    .await
                    .map_err(|error| map_proxy_execution_error(&error))?;
            let status = response.status();
            if !status.is_success() {
                return Err(ApiError::ServiceUnavailable(format!(
                    "Remote MPD returned status {status}"
                )));
            }
            if response
                .content_length()
                .is_some_and(|size| size > MAX_MANIFEST_CONTENT_LENGTH)
            {
                return Err(ApiError::ServiceUnavailable(
                    "MPD manifest exceeded size limit".to_string(),
                ));
            }
            let mut body = bytes::BytesMut::with_capacity(
                response
                    .content_length()
                    .and_then(|size| usize::try_from(size).ok())
                    .unwrap_or(8192)
                    .min(MAX_MANIFEST_SIZE),
            );
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| map_reqwest_error(&error))?;
                if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_SIZE {
                    return Err(ApiError::ServiceUnavailable(
                        "MPD manifest exceeded size limit during streaming read".to_string(),
                    ));
                }
                body.extend_from_slice(&chunk);
            }
            (body.freeze(), url)
        }
        PlaybackTransportAction::MpdBodyRewrite { body, source_url } => {
            if body.len() > MAX_MANIFEST_SIZE {
                return Err(ApiError::ServiceUnavailable(
                    "MPD manifest exceeded size limit".to_string(),
                ));
            }
            (bytes::Bytes::from(body), source_url)
        }
        action => return playback_transport_action_to_chunk_stream(deps, action, head).await,
    };
    let manifest = std::str::from_utf8(&body)
        .map_err(|_| ApiError::InvalidInput("MPD manifest is not UTF-8".to_string()))?;
    let rewritten = synctv_proxy::rewrite_mpd_with_url_mapper(manifest, &url, |scope_url, kind| {
        build_dash_scope_url(&deps, signing, scope_url, kind)
    })
    .map_err(|error| ApiError::ServiceUnavailable(error.to_string()))?;
    Ok(direct_chunk_stream(
        rewritten,
        "application/dash+xml",
        200,
        false,
    ))
}

fn build_dash_scope_url(
    deps: &PlaybackTransportExecutorDeps<'_>,
    signing: DashRewriteSigning<'_>,
    scope_url: &str,
    kind: synctv_proxy::MpdResourceKind,
) -> String {
    let kind = match kind {
        synctv_proxy::MpdResourceKind::Media => "media",
        synctv_proxy::MpdResourceKind::Manifest => "manifest",
    };
    let mut claims = signing.claims.clone();
    claims.resource = format!("{}/{kind}", signing.resource_prefix);
    claims.target_url = Some(scope_url.to_string());
    let signature = deps.proxy_signing_key.sign(&claims);
    let scope = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(scope_url);
    let user_id = urlencoding::encode(&claims.user_id);
    format!(
        "{}/{kind}/{scope}/{user_id}/{}/{signature}",
        signing.resource_base, claims.expires_at
    )
}

fn live_segments_disguised_as_png(
    runtime_settings_store: Option<&synctv_core::service::RuntimeSettingsStore>,
) -> Result<bool, ApiError> {
    let Some(registry) = runtime_settings_store else {
        return Ok(false);
    };
    registry.rtmp.ts_disguised_as_png.get().map_err(|error| {
        tracing::error!(
            error = %error,
            "Failed to read rtmp.ts_disguised_as_png setting"
        );
        ApiError::Internal("Failed to read live streaming settings".to_string())
    })
}

fn build_hls_playlist_path(
    room_id: &str,
    route_provider: &str,
    version: &str,
    generation_id: &str,
    rung: Option<&str>,
    signed_query: &str,
) -> String {
    let mut path =
        format!("/api/playback-providers/{room_id}/{route_provider}/{version}/hls/{generation_id}");
    if let Some(rung) = rung {
        path.push('/');
        path.push_str(rung);
    }
    path.push_str("/index.m3u8");
    path.push_str(&hls_query_suffix(signed_query));
    path
}

fn build_hls_segment_path(
    room_id: &str,
    route_provider: &str,
    version: &str,
    generation_id: &str,
    segment_name: &str,
    rung: Option<&str>,
    signed_query: &str,
) -> String {
    let mut path =
        format!("/api/playback-providers/{room_id}/{route_provider}/{version}/hls/{generation_id}");
    if let Some(rung) = rung {
        path.push('/');
        path.push_str(rung);
    }
    path.push('/');
    path.push_str(segment_name);
    path.push_str(&hls_query_suffix(signed_query));
    path
}

fn hls_query_suffix(signed_query: &str) -> String {
    if signed_query.is_empty() {
        String::new()
    } else {
        format!("?{signed_query}")
    }
}

/// What a live segment is asked for as: a MPEG-TS segment, a part of a
/// fragmented MP4 stream, or either of them under the name of a picture.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveSegmentKind {
    TransportStream,
    FragmentedMp4,
    Disguised,
}

impl LiveSegmentKind {
    /// The kind a segment name with its extension asks for.
    fn of(segment_name: &str) -> Self {
        if segment_name.ends_with(".png") {
            Self::Disguised
        } else if segment_name.ends_with(".mp4") {
            Self::FragmentedMp4
        } else {
            Self::TransportStream
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Disguised => ".png",
            Self::FragmentedMp4 => ".mp4",
            Self::TransportStream => ".ts",
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Disguised => "image/png",
            Self::FragmentedMp4 => "video/mp4",
            Self::TransportStream => "video/mp2t",
        }
    }
}

fn normalize_hls_segment_name(segment_name: &str, kind: LiveSegmentKind) -> Result<&str, ApiError> {
    let extension = kind.extension();
    let normalized = segment_name
        .strip_suffix(extension)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::InvalidInput("Invalid segment name".to_string()))?;

    if let Err(error) = synctv_livestream::validate_hls_segment_name(normalized) {
        tracing::warn!(
            segment = %normalized,
            error = %error,
            "HLS segment name failed validation"
        );
        return Err(ApiError::InvalidInput("Invalid segment name".to_string()));
    }

    Ok(normalized)
}

async fn send_flv_chunk(
    tx: &mpsc::Sender<Result<StreamChunk, ApiError>>,
    chunk: Result<Bytes, std::io::Error>,
    write_timeout: std::time::Duration,
) -> FlvChunkSendResult {
    let chunk = chunk
        .map(|data| StreamChunk {
            data,
            status: 0,
            ..Default::default()
        })
        .map_err(|error| ApiError::ServiceUnavailable(error.to_string()));
    if write_timeout.is_zero() {
        match tx.send(chunk).await {
            Ok(()) => FlvChunkSendResult::Delivered,
            Err(_) => FlvChunkSendResult::Closed,
        }
    } else {
        match tokio::time::timeout(write_timeout, tx.send(chunk)).await {
            Ok(Ok(())) => FlvChunkSendResult::Delivered,
            Ok(Err(_)) => FlvChunkSendResult::Closed,
            Err(_) => FlvChunkSendResult::Backpressured,
        }
    }
}

fn disconnect_applies_to_live_stream(
    event: &synctv_realtime::sync::DisconnectSignal,
    room_id: &RoomId,
    user_id: &UserId,
    resource_owner_id: Option<&UserId>,
) -> bool {
    match event {
        synctv_realtime::sync::DisconnectSignal::User(uid) => {
            uid == user_id || resource_owner_id == Some(uid)
        }
        synctv_realtime::sync::DisconnectSignal::Room { room_id: rid, .. } => rid == room_id,
        synctv_realtime::sync::DisconnectSignal::UserFromRoom {
            user_id: uid,
            room_id: rid,
        } => (uid == user_id || resource_owner_id == Some(uid)) && rid == room_id,
        synctv_realtime::sync::DisconnectSignal::Connection(_) => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlvChunkSendResult {
    Delivered,
    Backpressured,
    Closed,
}

async fn send_playback_provider_request(
    deps: &PlaybackTransportExecutorDeps<'_>,
    method: reqwest::Method,
    url: &str,
    provider_headers: &std::collections::HashMap<String, String>,
    range_header: Option<&str>,
) -> Result<reqwest::Response, anyhow::Error> {
    validate_playback_provider_url(url, deps.ssrf_guard)?;
    let request = deps.proxy_http_client.request(method, url);
    let mut request = synctv_proxy::apply_provider_headers(request, url, provider_headers)?;
    if let Some(range_header) = range_header {
        request = request.header(reqwest::header::RANGE, range_header);
    }
    let proxy_response = synctv_proxy::send_with_redirect_validation_with_control_and_timeout(
        deps.proxy_http_client,
        request,
        deps.ssrf_guard,
        deps.request_control,
        Some(synctv_proxy::DEFAULT_UPSTREAM_HEADER_TIMEOUT),
    )
    .await?;
    Ok(proxy_response.response)
}

fn validate_playback_provider_url(
    raw_url: &str,
    guard: &synctv_common::ssrf::SsrfGuard,
) -> Result<(), anyhow::Error> {
    let parsed = url::Url::parse(raw_url)
        .map_err(|error| anyhow::anyhow!("invalid playback provider URL: {error}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(anyhow::anyhow!(
            "playback provider URL has disallowed scheme: {scheme}"
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("playback provider URL host is required"))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("playback provider URL port could not be determined"))?;

    guard
        .validate_url_target(host, port)
        .map_err(|error| anyhow::anyhow!("playback provider URL target is invalid: {error}"))
}

fn response_to_chunk_stream(
    response: reqwest::Response,
    head: bool,
) -> PlaybackProviderChunkStream {
    response_to_chunk_stream_with_cache_control_override(response, head, None)
}

fn response_to_chunk_stream_with_cache_control(
    response: reqwest::Response,
    head: bool,
    cache_control: &str,
) -> PlaybackProviderChunkStream {
    response_to_chunk_stream_with_cache_control_override(response, head, Some(cache_control))
}

fn response_to_chunk_stream_with_cache_control_override(
    response: reqwest::Response,
    head: bool,
    cache_control: Option<&str>,
) -> PlaybackProviderChunkStream {
    let status = response.status().as_u16();
    let mut metadata = stream_metadata_from_headers(response.headers());
    if let Some(cache_control) = cache_control {
        metadata.cache_control = Some(cache_control.to_string());
    }
    let first = futures::stream::once(async move { Ok(metadata_chunk(status, metadata)) });
    if head {
        return Box::pin(first);
    }
    let body_stream = response.bytes_stream().map(|chunk| match chunk {
        Ok(data) => Ok(StreamChunk {
            data,
            status: 0,
            ..Default::default()
        }),
        Err(error) => Err(map_reqwest_error(&error)),
    });
    Box::pin(first.chain(body_stream))
}

fn axum_response_to_chunk_stream(
    response: axum::response::Response,
) -> PlaybackProviderChunkStream {
    let status = response.status().as_u16();
    let metadata = stream_metadata_from_headers(response.headers());
    let first = futures::stream::once(async move { Ok(metadata_chunk(status, metadata)) });
    let body_stream = response
        .into_body()
        .into_data_stream()
        .map(|chunk| match chunk {
            Ok(data) => Ok(StreamChunk {
                data,
                status: 0,
                ..Default::default()
            }),
            Err(error) => Err(map_axum_body_error(error)),
        });
    Box::pin(first.chain(body_stream))
}

fn prefetched_axum_body_to_chunk_stream(
    status: u16,
    metadata: StreamResponseMetadata,
    prefetched: Option<Bytes>,
    body_stream: axum::body::BodyDataStream,
) -> PlaybackProviderChunkStream {
    let metadata_stream =
        futures::stream::once(async move { Ok(metadata_chunk(status, metadata)) });
    let prefetched_stream = futures::stream::iter(prefetched).map(|data| {
        Ok(StreamChunk {
            data,
            status: 0,
            ..Default::default()
        })
    });
    let body_stream = body_stream.map(|chunk| match chunk {
        Ok(data) => Ok(StreamChunk {
            data,
            status: 0,
            ..Default::default()
        }),
        Err(error) => Err(map_axum_body_error(error)),
    });
    Box::pin(metadata_stream.chain(prefetched_stream).chain(body_stream))
}

fn direct_chunk_stream(
    body: impl Into<Bytes>,
    content_type: &str,
    status: u16,
    head: bool,
) -> PlaybackProviderChunkStream {
    let body = body.into();
    let content_type = content_type.to_string();
    Box::pin(futures::stream::once(async move {
        Ok(StreamChunk {
            data: if head { Bytes::new() } else { body },
            status: status.into(),
            content_type: Some(content_type),
            ..Default::default()
        })
    }))
}

fn hls_manifest_chunk_stream(
    body: impl Into<Bytes>,
    status: u16,
    head: bool,
) -> PlaybackProviderChunkStream {
    let body = body.into();
    Box::pin(futures::stream::once(async move {
        Ok(StreamChunk {
            data: if head { Bytes::new() } else { body },
            status: status.into(),
            content_type: Some("application/vnd.apple.mpegurl".to_string()),
            cache_control: Some(HLS_MANIFEST_CACHE_CONTROL.to_string()),
            ..Default::default()
        })
    }))
}

#[derive(Default)]
struct StreamResponseMetadata {
    content_type: Option<String>,
    content_encoding: Option<String>,
    content_length: Option<u64>,
    content_range: Option<String>,
    accept_ranges: Option<String>,
    cache_control: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    expires: Option<String>,
    content_disposition: Option<String>,
    location: Option<String>,
}

fn stream_metadata_from_headers(headers: &axum::http::HeaderMap) -> StreamResponseMetadata {
    StreamResponseMetadata {
        content_type: header_string(headers, axum::http::header::CONTENT_TYPE),
        content_encoding: header_string(headers, axum::http::header::CONTENT_ENCODING),
        content_length: header_string(headers, axum::http::header::CONTENT_LENGTH)
            .and_then(|value| value.parse::<u64>().ok()),
        content_range: header_string(headers, axum::http::header::CONTENT_RANGE),
        accept_ranges: header_string(headers, axum::http::header::ACCEPT_RANGES),
        cache_control: header_string(headers, axum::http::header::CACHE_CONTROL),
        etag: header_string(headers, axum::http::header::ETAG),
        last_modified: header_string(headers, axum::http::header::LAST_MODIFIED),
        expires: header_string(headers, axum::http::header::EXPIRES),
        content_disposition: header_string(headers, axum::http::header::CONTENT_DISPOSITION),
        location: header_string(headers, axum::http::header::LOCATION),
    }
}

fn header_string(headers: &axum::http::HeaderMap, name: axum::http::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string)
}

fn map_reqwest_error(error: &reqwest::Error) -> ApiError {
    if error.is_timeout() {
        ApiError::Timeout(error.to_string())
    } else {
        ApiError::ServiceUnavailable(error.to_string())
    }
}

#[allow(clippy::needless_pass_by_value)]
fn map_axum_body_error(error: axum::Error) -> ApiError {
    if let Some(kind) = synctv_proxy::proxy_error_kind_from_std_error(&error) {
        match kind {
            synctv_proxy::ProxyErrorKind::Cancelled | synctv_proxy::ProxyErrorKind::Timeout => {
                return ApiError::Timeout(error.to_string());
            }
            synctv_proxy::ProxyErrorKind::Ssrf => {
                return ApiError::Authorization(
                    "Proxy target is not allowed by SSRF policy".to_string(),
                );
            }
            synctv_proxy::ProxyErrorKind::RangeNotSatisfiable => {
                return ApiError::RangeNotSatisfiable { total_size: 0 };
            }
            synctv_proxy::ProxyErrorKind::InvalidRequest => {
                return ApiError::InvalidInput(error.to_string());
            }
            synctv_proxy::ProxyErrorKind::Connection | synctv_proxy::ProxyErrorKind::Upstream => {}
        }
    }
    ApiError::ServiceUnavailable(error.to_string())
}

fn map_proxy_execution_error(err: &anyhow::Error) -> ApiError {
    match synctv_proxy::proxy_error_kind(err) {
        Some(synctv_proxy::ProxyErrorKind::Cancelled | synctv_proxy::ProxyErrorKind::Timeout) => {
            ApiError::Timeout(err.to_string())
        }
        Some(synctv_proxy::ProxyErrorKind::Ssrf) => {
            ApiError::Authorization("Proxy target is not allowed by SSRF policy".to_string())
        }
        Some(synctv_proxy::ProxyErrorKind::RangeNotSatisfiable) => ApiError::RangeNotSatisfiable {
            total_size: synctv_proxy::proxy_range_not_satisfiable_total_size(err).unwrap_or(0),
        },
        Some(synctv_proxy::ProxyErrorKind::InvalidRequest) => {
            ApiError::InvalidInput(err.to_string())
        }
        Some(synctv_proxy::ProxyErrorKind::Connection | synctv_proxy::ProxyErrorKind::Upstream)
        | None => ApiError::ServiceUnavailable(err.to_string()),
    }
}

pub fn playback_provider_route_base(
    room_id: &str,
    route_provider: &str,
    version: &str,
    resource: &str,
) -> String {
    let encoded_version: String =
        url::form_urlencoded::byte_serialize(version.as_bytes()).collect();
    format!("/api/playback-providers/{room_id}/{route_provider}/{encoded_version}/{resource}")
}

fn metadata_chunk(status: u16, metadata: StreamResponseMetadata) -> StreamChunk {
    StreamChunk {
        data: Bytes::new(),
        status: status.into(),
        content_type: metadata.content_type,
        content_encoding: metadata.content_encoding,
        content_length: metadata.content_length,
        content_range: metadata.content_range,
        accept_ranges: metadata.accept_ranges,
        cache_control: metadata.cache_control,
        etag: metadata.etag,
        last_modified: metadata.last_modified,
        expires: metadata.expires,
        content_disposition: metadata.content_disposition,
        location: metadata.location,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use synctv_realtime::sync::DisconnectSignal;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn master_playlist_lists_source_first_then_named_rungs() {
        let content = build_hls_master_playlist(&[
            MasterPlaylistVariant {
                name: None,
                bandwidth: 8_000_000,
                url: "/source/index.m3u8?sig=1".to_string(),
            },
            MasterPlaylistVariant {
                name: Some("720p".to_string()),
                bandwidth: 2_596_000,
                url: "/source/720p/index.m3u8?sig=2".to_string(),
            },
        ]);
        let lines = content.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], "#EXTM3U");
        assert_eq!(lines[1], "#EXT-X-VERSION:3");
        // Source variant is unadorned; rung variants carry a NAME players
        // can surface in their quality menus.
        assert_eq!(lines[2], "#EXT-X-STREAM-INF:BANDWIDTH=8000000");
        assert_eq!(lines[3], "/source/index.m3u8?sig=1");
        assert_eq!(
            lines[4],
            "#EXT-X-STREAM-INF:BANDWIDTH=2596000,NAME=\"720p\""
        );
        assert_eq!(lines[5], "/source/720p/index.m3u8?sig=2");

        // A source-only ladder is a valid single-variant master.
        let solo = build_hls_master_playlist(&[MasterPlaylistVariant {
            name: None,
            bandwidth: 8_000_000,
            url: "/source/index.m3u8?sig=1".to_string(),
        }]);
        assert_eq!(
            solo,
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\n/source/index.m3u8?sig=1\n"
        );
    }

    #[test]
    fn rung_helpers_scope_resources_and_stream_keys() {
        assert_eq!(optional_rung(""), None);
        assert_eq!(optional_rung("720p").as_deref(), Some("720p"));

        assert_eq!(live_stream_key("123", None), "123");
        assert_eq!(live_stream_key("123", Some("720p")), "123-720p");

        assert_eq!(
            rung_scoped_resource("flv-stream", None),
            "flv-stream".to_string()
        );
        assert_eq!(
            rung_scoped_resource("flv-stream", Some("720p")),
            "flv-stream/720p".to_string()
        );

        assert_eq!(
            hls_playlist_resource("gen1", None),
            "hls/gen1/index.m3u8".to_string()
        );
        assert_eq!(
            hls_playlist_resource("gen1", Some("480p")),
            "hls/gen1/480p/index.m3u8".to_string()
        );

        assert_eq!(
            hls_segment_resource("gen1", None),
            "hls/gen1/segments".to_string()
        );
        assert_eq!(
            hls_segment_resource("gen1", Some("360p")),
            "hls/gen1/360p/segments".to_string()
        );
    }

    /// A replica that relays a live stream signs one URL with a placeholder in
    /// place of the segment name and has the node that holds the stream write
    /// the names into the playlist: every segment URL of that playlist has to
    /// verify on the replica, and only for the generation it was signed for.
    #[test]
    fn a_relayed_live_playlist_signs_every_segment_of_its_generation() -> anyhow::Result<()> {
        use crate::proxy_signature::ProxySigningKeyQueryExt as _;

        let signing_key =
            ProxySigningKey::try_derive_from(b"test-secret-key-for-relayed-live-segments")?;
        let expires_at = synctv_core::SystemClock.now().timestamp() + 120;
        for (generation_id, rung) in [("gen1", None), ("gen2", Some("360p"))] {
            let resource = hls_segment_resource(generation_id, rung);
            let claims = ProxyUrlClaims {
                provider: "live-proxy".to_string(),
                version: "v1".to_string(),
                resource: resource.clone(),
                room_id: "room-1".to_string(),
                user_id: "user-1".to_string(),
                expires_at,
                target_url: None,
            };
            let route = LiveHlsSegmentRoute {
                room_id: "room-1",
                route_provider: "live-proxy",
                generation_id,
                rung,
            };

            // What the relaying replica hands the node that holds the stream.
            let template = live_hls_part_url(&signing_key, &claims, route, "__PLACEHOLDER__", "ts");
            let (base, suffix) = template
                .rsplit_once("__PLACEHOLDER__")
                .expect("the template names where the segment name goes");

            // What that node writes into the playlist, once per segment.
            for name in ["1719380012_Ab3Cd4", "1719380014_Ef5Gh6"] {
                let url = format!("{base}{name}{suffix}");
                let (path, query) = url.split_once('?').expect("the URL is signed");
                assert!(path.ends_with(&format!("/{name}.ts")), "{path}");
                signing_key
                    .parse_and_verify_playback_query(query, "live-proxy", "v1", &resource, "room-1")
                    .unwrap_or_else(|error| {
                        panic!("a segment URL of {generation_id} verifies on the replica: {error}")
                    });
                let other = hls_segment_resource("another-generation", rung);
                assert!(
                    signing_key
                        .parse_and_verify_playback_query(
                            query,
                            "live-proxy",
                            "v1",
                            &other,
                            "room-1"
                        )
                        .is_err(),
                    "a segment URL does not open another generation"
                );
            }
        }
        Ok(())
    }

    async fn start_mock_server() -> MockServer {
        MockServer::start().await
    }

    fn mock_public_url(mock_server: &MockServer, path: &str) -> String {
        format!(
            "http://cdn.example.com:{}{path}",
            mock_server.address().port()
        )
    }

    fn mock_proxy_client(mock_server: &MockServer) -> anyhow::Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("cdn.example.com", *mock_server.address())
            .build()?)
    }

    fn test_ssrf_guard() -> synctv_common::ssrf::SsrfGuard {
        synctv_common::ssrf::SsrfGuard::builder()
            .extra_allowed_host("cdn.example.com".to_string())
            .build()
    }

    #[test]
    fn live_flv_disconnect_stops_resource_owner_and_viewer() {
        let room_id = RoomId::new();
        let viewer = UserId::new();
        let owner = UserId::new();
        let room_kick = |user_id| DisconnectSignal::UserFromRoom { user_id, room_id };

        assert!(disconnect_applies_to_live_stream(
            &DisconnectSignal::User(viewer),
            &room_id,
            &viewer,
            Some(&owner),
        ));
        assert!(disconnect_applies_to_live_stream(
            &DisconnectSignal::User(owner),
            &room_id,
            &viewer,
            Some(&owner),
        ));
        assert!(disconnect_applies_to_live_stream(
            &room_kick(owner),
            &room_id,
            &viewer,
            Some(&owner),
        ));
        assert!(!disconnect_applies_to_live_stream(
            &DisconnectSignal::User(UserId::new()),
            &room_id,
            &viewer,
            Some(&owner),
        ));
    }

    async fn rewrite_test_hls_body(
        signing_key: &ProxySigningKey,
        client: &reqwest::Client,
        ssrf_guard: &synctv_common::ssrf::SsrfGuard,
        proxy_slice_cache: &synctv_proxy::slice_cache::SliceCache,
        claims: &ProxyUrlClaims,
        body: &str,
    ) -> anyhow::Result<StreamChunk> {
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: signing_key,
            proxy_http_client: client,
            ssrf_guard,
            proxy_slice_cache,
            request_control: None,
            hls_rewrite: Some(HlsRewriteSigning {
                segment_base: "/api/playback-providers/room-1/bilibili/v1/hls-resources/durl/0",
                claims,
                resource: "hls-resources/durl/0/*",
            }),
        };
        let action = PlaybackTransportAction::M3u8BodyRewrite {
            body: body.as_bytes().to_vec(),
        };
        let mut stream = playback_transport_action_to_chunk_stream(deps, action.clone(), false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("rewritten HLS manifest should emit one chunk"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))
    }

    fn parse_rewritten_hls_claims(
        signing_key: &ProxySigningKey,
        manifest: &str,
    ) -> anyhow::Result<Vec<(String, ProxyUrlClaims)>> {
        let mut urls = Vec::new();
        for line in manifest.lines().map(str::trim) {
            if line.is_empty() {
                continue;
            }
            if !line.starts_with('#') {
                urls.push(line);
                continue;
            }

            let mut remaining = line;
            while let Some(start) = remaining.find("URI=\"") {
                remaining = &remaining[start + "URI=\"".len()..];
                let Some(end) = remaining.find('"') else {
                    break;
                };
                urls.push(&remaining[..end]);
                remaining = &remaining[end + 1..];
            }
        }

        urls.into_iter()
            .map(|resource_url| {
                let (path, query) = resource_url
                    .split_once('?')
                    .ok_or_else(|| anyhow::anyhow!("rewritten HLS URL should contain a query"))?;
                let route_kind = path
                    .rsplit('/')
                    .next()
                    .filter(|kind| matches!(*kind, "manifest" | "media"))
                    .ok_or_else(|| anyhow::anyhow!("rewritten HLS URL has an invalid route"))?;
                let claims = signing_key.parse_and_verify_playback_query(
                    query,
                    "bilibili",
                    "v1",
                    &format!("hls-resources/durl/0/{route_kind}"),
                    "room-1",
                )?;
                Ok((route_kind.to_string(), claims))
            })
            .collect()
    }

    fn hls_claim_for_target_suffix<'a>(
        claims: &'a [(String, ProxyUrlClaims)],
        suffix: &str,
    ) -> &'a (String, ProxyUrlClaims) {
        claims
            .iter()
            .find(|(_, claims)| {
                claims
                    .target_url
                    .as_deref()
                    .is_some_and(|target_url| target_url.ends_with(suffix))
            })
            .unwrap_or_else(|| panic!("rewritten HLS target ending with {suffix:?} should exist"))
    }

    fn assert_hls_resource_lifetime(
        claims: &[(String, ProxyUrlClaims)],
        suffix: &str,
        expected_route: &str,
        parent_expires_at: i64,
        now: i64,
        short_lived: bool,
    ) {
        let (route, claims) = hls_claim_for_target_suffix(claims, suffix);
        assert_eq!(route, expected_route, "unexpected route for {suffix}");
        if short_lived {
            assert!(claims.expires_at > now, "expired signature for {suffix}");
            // The signing site re-reads the clock after `now` was captured, so a
            // second boundary can push expires_at one second past now + TTL.
            assert!(
                claims.expires_at <= now + HLS_ROLLING_RESOURCE_SIGNATURE_TTL_SECONDS + 1,
                "signature for {suffix} exceeded live resource TTL"
            );
        } else {
            assert_eq!(
                claims.expires_at, parent_expires_at,
                "signature for {suffix} should inherit the parent lifetime"
            );
        }
    }

    #[test]
    fn hls_signing_matrix_shortens_only_rolling_live_segments_and_parts() -> anyhow::Result<()> {
        let signing_key =
            ProxySigningKey::try_derive_from(b"test-secret-key-for-hls-resource-expiration")?;
        let now = synctv_core::SystemClock.now().timestamp();
        let parent_expires_at = now + 1800;
        let claims = ProxyUrlClaims {
            provider: "bilibili".to_string(),
            version: "v1".to_string(),
            resource: "hls-resources/main/0/*".to_string(),
            room_id: "room-1".to_string(),
            user_id: "user-1".to_string(),
            expires_at: parent_expires_at,
            target_url: None,
        };
        let rewrite = HlsRewriteSigning {
            segment_base: "/api/playback-providers/room-1/bilibili/v1/hls-resources/main/0",
            claims: &claims,
            resource: "hls-resources/main/0/*",
        };

        let cases = [
            (
                synctv_proxy::HlsResourceKind::Segment,
                synctv_proxy::HlsPlaylistKind::LiveMedia,
                "media",
                true,
            ),
            (
                synctv_proxy::HlsResourceKind::Part,
                synctv_proxy::HlsPlaylistKind::LiveMedia,
                "media",
                true,
            ),
            (
                synctv_proxy::HlsResourceKind::Key,
                synctv_proxy::HlsPlaylistKind::LiveMedia,
                "media",
                false,
            ),
            (
                synctv_proxy::HlsResourceKind::Init,
                synctv_proxy::HlsPlaylistKind::LiveMedia,
                "media",
                false,
            ),
            (
                synctv_proxy::HlsResourceKind::Auxiliary,
                synctv_proxy::HlsPlaylistKind::LiveMedia,
                "media",
                false,
            ),
            (
                synctv_proxy::HlsResourceKind::Manifest,
                synctv_proxy::HlsPlaylistKind::Master,
                "manifest",
                false,
            ),
            (
                synctv_proxy::HlsResourceKind::Segment,
                synctv_proxy::HlsPlaylistKind::EventMedia,
                "media",
                false,
            ),
            (
                synctv_proxy::HlsResourceKind::Part,
                synctv_proxy::HlsPlaylistKind::EventMedia,
                "media",
                false,
            ),
            (
                synctv_proxy::HlsResourceKind::Segment,
                synctv_proxy::HlsPlaylistKind::VodMedia,
                "media",
                false,
            ),
        ];

        for (index, (resource_kind, playlist_kind, route_kind, short_lived)) in
            cases.into_iter().enumerate()
        {
            let target_url = format!("https://cdn.example/resource-{index}");
            let resource_url = build_hls_resource_url(
                &signing_key,
                rewrite,
                rewrite.segment_base,
                &target_url,
                resource_kind,
                playlist_kind,
            );
            assert!(resource_url.contains(&format!("/{route_kind}?")));
            let resource_claims = signing_key.parse_and_verify_playback_query(
                resource_url
                    .split_once('?')
                    .map(|(_, query)| query)
                    .expect("rewritten HLS resource URL should contain a query"),
                "bilibili",
                "v1",
                &format!("hls-resources/main/0/{route_kind}"),
                &claims.room_id,
            )?;
            if short_lived {
                assert!(resource_claims.expires_at > now);
                assert!(
                    resource_claims.expires_at <= now + HLS_ROLLING_RESOURCE_SIGNATURE_TTL_SECONDS
                );
            } else {
                assert_eq!(resource_claims.expires_at, parent_expires_at);
            }
            assert_eq!(
                resource_claims.target_url.as_deref(),
                Some(target_url.as_str())
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn generated_hls_manifest_chunks_disable_caching_for_get_and_head() -> anyhow::Result<()>
    {
        for head in [false, true] {
            let mut stream = hls_manifest_chunk_stream("#EXTM3U\n", 200, head);
            let chunk = stream
                .next()
                .await
                .ok_or_else(|| anyhow::anyhow!("manifest stream should emit metadata"))?
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;

            assert_eq!(chunk.cache_control.as_deref(), Some("no-store"));
            assert_eq!(
                chunk.content_type.as_deref(),
                Some("application/vnd.apple.mpegurl")
            );
            assert_eq!(chunk.data.is_empty(), head);
        }
        Ok(())
    }

    #[tokio::test]
    async fn realistic_hls_manifests_apply_route_and_lifetime_matrix_end_to_end()
    -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;
        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig::default(),
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key =
            ProxySigningKey::try_derive_from(b"test-secret-key-for-realistic-hls-lifetime-matrix")?;
        let now = synctv_core::SystemClock.now().timestamp();
        let parent_expires_at = now + 1_800;
        let claims = ProxyUrlClaims {
            provider: "bilibili".to_string(),
            version: "v1".to_string(),
            resource: "hls-resources/durl/0/*".to_string(),
            room_id: "room-1".to_string(),
            user_id: "user-1".to_string(),
            expires_at: parent_expires_at,
            target_url: None,
        };

        let master = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-SESSION-DATA:DATA-ID=\"com.example.metadata\",URI=\"metadata/session.json\"\n",
            "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/session.key\"\n",
            "#EXT-X-CONTENT-STEERING:SERVER-URI=\"steering/config.json\",PATHWAY-ID=\"cdn-a\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio/en.m3u8\"\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=3500000,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"audio\"\n",
            "video/main.m3u8\n",
        );
        let master_chunk = rewrite_test_hls_body(
            &signing_key,
            &client,
            &ssrf_guard,
            &proxy_slice_cache,
            &claims,
            master,
        )
        .await?;
        let master_claims =
            parse_rewritten_hls_claims(&signing_key, std::str::from_utf8(&master_chunk.data)?)?;
        assert_eq!(master_claims.len(), 5);
        for (suffix, route) in [
            ("metadata/session.json", "media"),
            ("keys/session.key", "media"),
            ("steering/config.json", "media"),
            ("audio/en.m3u8", "manifest"),
            ("video/main.m3u8", "manifest"),
        ] {
            assert_hls_resource_lifetime(
                &master_claims,
                suffix,
                route,
                parent_expires_at,
                now,
                false,
            );
        }

        let live = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:9\n",
            "#EXT-X-TARGETDURATION:4\n",
            "#EXT-X-PART-INF:PART-TARGET=0.5\n",
            "#EXT-X-MEDIA-SEQUENCE:901\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"keys/key-17.bin\",IV=0x1\n",
            "#EXT-X-MAP:URI=\"init/init-17.mp4\"\n",
            "#EXT-X-DATERANGE:ID=\"ad-1\",CLASS=\"com.example.ad\",X-ASSET-URI=\"metadata/ad-1.json\"\n",
            "#EXT-X-PART:DURATION=0.5,URI=\"parts/901.0.m4s\",INDEPENDENT=YES\n",
            "#EXT-X-PART:DURATION=0.5,URI=\"parts/901.1.m4s\"\n",
            "#EXTINF:4.0,\n",
            "segments/901.m4s\n",
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/902.0.m4s\"\n",
        );
        let live_chunk = rewrite_test_hls_body(
            &signing_key,
            &client,
            &ssrf_guard,
            &proxy_slice_cache,
            &claims,
            live,
        )
        .await?;
        let live_claims =
            parse_rewritten_hls_claims(&signing_key, std::str::from_utf8(&live_chunk.data)?)?;
        assert_eq!(live_claims.len(), 7);
        for suffix in [
            "parts/901.0.m4s",
            "parts/901.1.m4s",
            "segments/901.m4s",
            "parts/902.0.m4s",
        ] {
            assert_hls_resource_lifetime(
                &live_claims,
                suffix,
                "media",
                parent_expires_at,
                now,
                true,
            );
        }
        for suffix in ["keys/key-17.bin", "init/init-17.mp4", "metadata/ad-1.json"] {
            assert_hls_resource_lifetime(
                &live_claims,
                suffix,
                "media",
                parent_expires_at,
                now,
                false,
            );
        }

        let event = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:9\n",
            "#EXT-X-PLAYLIST-TYPE:EVENT\n",
            "#EXT-X-TARGETDURATION:4\n",
            "#EXT-X-PART:DURATION=0.5,URI=\"event/part-1.m4s\"\n",
            "#EXTINF:4.0,\n",
            "event/segment-1.m4s\n",
        );
        let event_chunk = rewrite_test_hls_body(
            &signing_key,
            &client,
            &ssrf_guard,
            &proxy_slice_cache,
            &claims,
            event,
        )
        .await?;
        let event_claims =
            parse_rewritten_hls_claims(&signing_key, std::str::from_utf8(&event_chunk.data)?)?;
        for suffix in ["event/part-1.m4s", "event/segment-1.m4s"] {
            assert_hls_resource_lifetime(
                &event_claims,
                suffix,
                "media",
                parent_expires_at,
                now,
                false,
            );
        }

        let vod = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-PLAYLIST-TYPE:VOD\n",
            "#EXT-X-MAP:URI=\"vod/init.mp4\"\n",
            "#EXTINF:120.0,\n",
            "vod/movie.m4s\n",
            "#EXT-X-ENDLIST\n",
        );
        let vod_chunk = rewrite_test_hls_body(
            &signing_key,
            &client,
            &ssrf_guard,
            &proxy_slice_cache,
            &claims,
            vod,
        )
        .await?;
        let vod_claims =
            parse_rewritten_hls_claims(&signing_key, std::str::from_utf8(&vod_chunk.data)?)?;
        for suffix in ["vod/init.mp4", "vod/movie.m4s"] {
            assert_hls_resource_lifetime(
                &vod_claims,
                suffix,
                "media",
                parent_expires_at,
                now,
                false,
            );
        }

        for chunk in [&master_chunk, &live_chunk, &event_chunk, &vod_chunk] {
            assert_eq!(chunk.cache_control.as_deref(), Some("no-store"));
        }
        Ok(())
    }

    #[test]
    fn live_flv_access_decodes_signed_public_user_id_at_api_boundary() {
        let codec = synctv_adapter::PublicIdCodec::plain();
        let claims = crate::proxy_signature::ProxyUrlClaims {
            provider: "rtmp".to_string(),
            version: "v1".to_string(),
            resource: "flv-stream".to_string(),
            room_id: "room_2".to_string(),
            user_id: "usr_7".to_string(),
            expires_at: 1234,
            target_url: None,
        };

        let access = live_flv_access_from_claims(&codec, &claims)
            .expect("prefixed public user id should decode");

        assert_eq!(
            access.user_id,
            synctv_core::models::UserId::expect_positive(7)
        );
        assert_eq!(access.expires_at, 1234);
    }

    #[test]
    fn live_flv_access_rejects_unprefixed_public_user_id() {
        let codec = synctv_adapter::PublicIdCodec::plain();
        let claims = crate::proxy_signature::ProxyUrlClaims {
            provider: "rtmp".to_string(),
            version: "v1".to_string(),
            resource: "flv-stream".to_string(),
            room_id: "room_2".to_string(),
            user_id: "7".to_string(),
            expires_at: 1234,
            target_url: None,
        };

        assert!(live_flv_access_from_claims(&codec, &claims).is_err());
    }

    #[tokio::test]
    async fn fetch_and_forward_chunk_stream_uses_slice_cache_for_full_body() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;
        let total_size = 8_u64;

        Mock::given(method("GET"))
            .and(path("/video.mp4"))
            .and(header("Range", "bytes=0-3"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes([1_u8, 2, 3, 4])
                    .insert_header("Content-Encoding", "deflate")
                    .insert_header("Content-Range", "bytes 0-3/8")
                    .insert_header("Content-Length", "4")
                    .insert_header("Content-Type", "video/mp4")
                    .insert_header("Accept-Ranges", "bytes"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/video.mp4"))
            .and(header("Range", "bytes=4-7"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes([5_u8, 6, 7, 8])
                    .insert_header("Content-Encoding", "deflate")
                    .insert_header("Content-Range", "bytes 4-7/8")
                    .insert_header("Content-Length", "4")
                    .insert_header("Content-Type", "video/mp4")
                    .insert_header("Accept-Ranges", "bytes"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig {
                    slice_size: 4,
                    ..Default::default()
                },
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-playback-provider-common",
        )?;
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::FetchAndForward {
            url: mock_public_url(&mock_server, "/video.mp4"),
            headers: HashMap::new(),
            range_header: None,
            proxy_strategy: synctv_core::provider::PlaybackResourceProxyStrategy::SliceCache,
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action.clone(), false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let metadata = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("stream should emit metadata"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(metadata.status, 200);
        assert_eq!(metadata.content_length, Some(total_size));
        assert_eq!(metadata.accept_ranges.as_deref(), Some("bytes"));
        assert_eq!(metadata.content_encoding.as_deref(), Some("deflate"));

        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            body.extend(chunk.map_err(|error| anyhow::anyhow!("{error:?}"))?.data);
        }
        assert_eq!(body, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let mut cached_stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let cached_metadata = cached_stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("cached stream should emit metadata"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(cached_metadata.status, 200);
        assert_eq!(cached_metadata.content_encoding.as_deref(), Some("deflate"));

        let mut cached_body = Vec::new();
        while let Some(chunk) = cached_stream.next().await {
            cached_body.extend(chunk.map_err(|error| anyhow::anyhow!("{error:?}"))?.data);
        }
        assert_eq!(cached_body, body);
        Ok(())
    }

    #[tokio::test]
    async fn stream_proxy_chunk_stream_uses_one_upstream_request() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;
        let body = (0_u8..=31).collect::<Vec<_>>();

        Mock::given(method("GET"))
            .and(path("/video.mkv"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.clone())
                    .insert_header("Content-Length", body.len().to_string())
                    .insert_header("Content-Type", "video/x-matroska")
                    .insert_header("Accept-Ranges", "bytes"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig {
                    slice_size: 4,
                    ..Default::default()
                },
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-playback-provider-common",
        )?;
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::FetchAndForward {
            url: mock_public_url(&mock_server, "/video.mkv"),
            headers: HashMap::new(),
            range_header: None,
            proxy_strategy: synctv_core::provider::PlaybackResourceProxyStrategy::Stream,
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let metadata = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("stream should emit metadata"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(metadata.status, 200);
        assert_eq!(metadata.content_length, Some(body.len() as u64));

        let mut received = Vec::new();
        while let Some(chunk) = stream.next().await {
            received.extend(chunk.map_err(|error| anyhow::anyhow!("{error:?}"))?.data);
        }
        assert_eq!(received, body);
        Ok(())
    }

    #[tokio::test]
    async fn fetch_and_forward_candidates_switches_before_response_commit() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;

        Mock::given(method("GET"))
            .and(path("/primary.mp4"))
            .respond_with(ResponseTemplate::new(503).set_body_string("primary failure"))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/backup.mp4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes([7_u8, 8, 9])
                    .insert_header("Content-Type", "video/mp4"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig {
                    enabled: false,
                    ..Default::default()
                },
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-playback-provider-candidate-failover",
        )?;
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::FetchAndForwardCandidates {
            urls: vec![
                mock_public_url(&mock_server, "/primary.mp4"),
                mock_public_url(&mock_server, "/backup.mp4"),
            ],
            headers: HashMap::new(),
            range_header: None,
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let metadata = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("stream should emit metadata"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(metadata.status, 200);
        assert_eq!(metadata.content_type.as_deref(), Some("video/mp4"));

        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            body.extend(chunk.map_err(|error| anyhow::anyhow!("{error:?}"))?.data);
        }
        assert_eq!(body, vec![7, 8, 9]);
        Ok(())
    }

    #[tokio::test]
    async fn fetch_and_forward_candidates_switches_on_empty_first_body() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;

        Mock::given(method("GET"))
            .and(path("/empty.mp4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes([])
                    .insert_header("Content-Type", "video/mp4"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/backup.mp4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes([7_u8, 8, 9])
                    .insert_header("Content-Type", "video/mp4"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig {
                    enabled: false,
                    ..Default::default()
                },
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-playback-provider-empty-body-failover",
        )?;
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::FetchAndForwardCandidates {
            urls: vec![
                mock_public_url(&mock_server, "/empty.mp4"),
                mock_public_url(&mock_server, "/backup.mp4"),
            ],
            headers: HashMap::new(),
            range_header: None,
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let metadata = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("stream should emit metadata"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(metadata.status, 200);
        assert_eq!(metadata.content_type.as_deref(), Some("video/mp4"));

        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            body.extend(chunk.map_err(|error| anyhow::anyhow!("{error:?}"))?.data);
        }
        assert_eq!(body, vec![7, 8, 9]);
        Ok(())
    }

    #[tokio::test]
    async fn fetch_and_forward_candidates_switches_on_first_body_read_error() -> anyhow::Result<()>
    {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            for (expected_path, response) in [
                (
                    "/truncated.mp4",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n"
                        .as_slice(),
                ),
                (
                    "/complete.mp4",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n\x04\x05\x06"
                        .as_slice(),
                ),
            ] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket.read(&mut buffer).await?;
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8_lossy(&request);
                if !request.contains(expected_path) {
                    return Err(std::io::Error::other(format!(
                        "expected request path {expected_path}, got {request}"
                    )));
                }
                socket.write_all(response).await?;
                socket.shutdown().await?;
            }
            Ok::<(), std::io::Error>(())
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("cdn.example.com", address)
            .build()?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig {
                    enabled: false,
                    ..Default::default()
                },
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-playback-provider-first-body-failover",
        )?;
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::FetchAndForwardCandidates {
            urls: vec![
                format!("http://cdn.example.com:{}/truncated.mp4", address.port()),
                format!("http://cdn.example.com:{}/complete.mp4", address.port()),
            ],
            headers: HashMap::new(),
            range_header: None,
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let metadata = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("stream should emit metadata"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(metadata.status, 200);

        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            body.extend(chunk.map_err(|error| anyhow::anyhow!("{error:?}"))?.data);
        }
        assert_eq!(body, vec![4, 5, 6]);
        server.await??;
        Ok(())
    }

    #[test]
    fn hls_rewrite_maps_same_origin_absolute_targets_to_the_stable_source() {
        assert_eq!(
            stable_hls_rewrite_target(
                "https://cdn.example/session-2/master.m3u8?token=new",
                "https://dynamic-hls.synctv.invalid/session-1/master.m3u8",
                "https://cdn.example/session-2/720p/index.m3u8?token=new",
            ),
            "https://dynamic-hls.synctv.invalid/session-1/720p/index.m3u8?token=new"
        );
        assert_eq!(
            stable_hls_rewrite_target(
                "https://cdn.example/session-2/master.m3u8",
                "https://dynamic-hls.synctv.invalid/session-1/master.m3u8",
                "https://external.example/key.bin",
            ),
            "https://external.example/key.bin"
        );
    }

    #[tokio::test]
    async fn m3u8_rewrite_follows_validated_redirects() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;

        Mock::given(method("GET"))
            .and(path("/redirect/master.m3u8"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", "/final/master.m3u8"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/final/master.m3u8"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("#EXTM3U\n#EXTINF:2,\nsegment.ts\n")
                    .insert_header("Content-Type", "application/vnd.apple.mpegurl")
                    .insert_header("Cache-Control", "public, max-age=3600"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig::default(),
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-playback-provider-common",
        )?;
        let claims = crate::proxy_signature::ProxyUrlClaims {
            provider: "direct_url".to_string(),
            version: "v1".to_string(),
            resource: "hls-resources/direct/0/*".to_string(),
            room_id: "room-1".to_string(),
            user_id: "user-1".to_string(),
            expires_at: synctv_core::SystemClock.now().timestamp() + 1800,
            target_url: None,
        };
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: Some(HlsRewriteSigning {
                segment_base: "/api/playback-providers/room-1/direct-url/v1/hls-resources/direct/0",
                claims: &claims,
                resource: "hls-resources/direct/0/*",
            }),
        };
        let action = PlaybackTransportAction::M3u8Rewrite {
            url: mock_public_url(&mock_server, "/redirect/master.m3u8"),
            headers: HashMap::new(),
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let chunk = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("rewritten manifest should emit one chunk"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let body = std::str::from_utf8(&chunk.data)?.to_string();

        assert_eq!(chunk.status, 200);
        assert_eq!(chunk.cache_control.as_deref(), Some("no-store"));
        assert!(body.contains(
            "/api/playback-providers/room-1/direct-url/v1/hls-resources/direct/0/media?"
        ));
        let rewritten_media_url = body
            .lines()
            .find(|line| line.starts_with('/'))
            .ok_or_else(|| anyhow::anyhow!("rewritten media URL should be present"))?;
        let rewritten_query = rewritten_media_url
            .split_once('?')
            .map(|(_, query)| query)
            .ok_or_else(|| anyhow::anyhow!("rewritten media URL should contain a query"))?;
        let media_claims = signing_key.parse_and_verify_playback_query(
            rewritten_query,
            "direct_url",
            "v1",
            "hls-resources/direct/0/media",
            &claims.room_id,
        )?;
        assert_eq!(
            media_claims.target_url.as_deref(),
            Some(mock_public_url(&mock_server, "/final/segment.ts").as_str())
        );
        Ok(())
    }

    #[tokio::test]
    async fn mpd_rewrite_forwards_headers_and_builds_signed_resource_scopes() -> anyhow::Result<()>
    {
        let mock_server = start_mock_server().await;
        let manifest = r#"<MPD><Location>refresh.mpd?token=next</Location><Period><AdaptationSet><SegmentTemplate initialization="init-$RepresentationID$.m4s" media="video/$RepresentationID$/segment-$Number$.m4s?token=part"/></AdaptationSet></Period></MPD>"#;
        Mock::given(method("GET"))
            .and(path("/dash/manifest.mpd"))
            .and(header("Authorization", "Bearer secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(manifest)
                    .insert_header("Content-Type", "application/dash+xml"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig::default(),
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-direct-url-dash",
        )?;
        let claims = crate::proxy_signature::ProxyUrlClaims {
            provider: "direct_url".to_string(),
            version: "v1".to_string(),
            resource: "dash-manifests/direct/0".to_string(),
            room_id: "room-1".to_string(),
            user_id: "user-1".to_string(),
            expires_at: synctv_core::SystemClock.now().timestamp() + 1_800,
            target_url: None,
        };
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::MpdRewrite {
            url: mock_public_url(&mock_server, "/dash/manifest.mpd"),
            headers: HashMap::from([("Authorization".to_string(), "Bearer secret".to_string())]),
        };

        let mut stream = dash_transport_action_to_chunk_stream(
            deps,
            action,
            DashRewriteSigning {
                resource_base:
                    "/api/playback-providers/room-1/direct-url/v1/dash-resources/direct/0",
                resource_prefix: "dash-resources/direct/0",
                claims: &claims,
            },
            false,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let chunk = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("rewritten MPD should emit one chunk"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let body = std::str::from_utf8(&chunk.data)?;
        let root_scope = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
            "http://cdn.example.com:{}/dash/",
            mock_server.address().port()
        ));
        let refresh_scope = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
            "http://cdn.example.com:{}/dash/refresh.mpd?token=next",
            mock_server.address().port()
        ));

        assert_eq!(chunk.content_type.as_deref(), Some("application/dash+xml"));
        assert!(body.contains(&format!("/media/{root_scope}/user-1/")));
        assert!(body.contains("init-$RepresentationID$.m4s"));
        assert!(body.contains("segment-$Number$.m4s?token=part"));
        assert!(body.contains(&format!("/manifest/{refresh_scope}/user-1/")));

        let generated_claims = crate::proxy_signature::ProxyUrlClaims {
            provider: "bilibili".to_string(),
            version: "v1".to_string(),
            resource: "dash-manifests/dash/proxy".to_string(),
            room_id: "room-1".to_string(),
            user_id: "user-1".to_string(),
            expires_at: synctv_core::SystemClock.now().timestamp() + 1_800,
            target_url: None,
        };
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };
        let action = PlaybackTransportAction::MpdBodyRewrite {
            body: br#"<MPD><Period><AdaptationSet><Representation><BaseURL>https://upos.example/video.m4s?token=private</BaseURL><SegmentBase indexRange="100-200"><Initialization range="0-99"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#.to_vec(),
            source_url: "https://synctv.invalid/bilibili-generated.mpd".to_string(),
        };
        let mut stream = dash_transport_action_to_chunk_stream(
            deps,
            action,
            DashRewriteSigning {
                resource_base: "/api/playback-providers/room-1/bilibili/v1/dash-resources/dash",
                resource_prefix: "dash-resources/dash",
                claims: &generated_claims,
            },
            false,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let generated = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("generated MPD should emit one chunk"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let generated_body = std::str::from_utf8(&generated.data)?;
        let generated_scope = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode("https://upos.example/video.m4s?token=private");
        assert!(generated_body.contains(&format!(
            "/api/playback-providers/room-1/bilibili/v1/dash-resources/dash/media/{generated_scope}/user-1/"
        )));
        assert!(generated_body.contains("<SegmentBase indexRange=\"100-200\">"));
        Ok(())
    }

    #[tokio::test]
    async fn in_memory_m3u8_rewrite_signs_each_segment() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;
        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig::default(),
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-in-memory-m3u8",
        )?;
        let claims = crate::proxy_signature::ProxyUrlClaims {
            provider: "bilibili".to_string(),
            version: "v1".to_string(),
            resource: "hls-resources/durl/0/*".to_string(),
            room_id: "room-1".to_string(),
            user_id: "user-1".to_string(),
            expires_at: synctv_core::SystemClock.now().timestamp() + 1_800,
            target_url: None,
        };
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: Some(HlsRewriteSigning {
                segment_base: "/api/playback-providers/room-1/bilibili/v1/hls-resources/durl/0",
                claims: &claims,
                resource: "hls-resources/durl/0/*",
            }),
        };
        let action = PlaybackTransportAction::M3u8BodyRewrite {
            body: b"#EXTM3U\n#EXTINF:2,\nhttps://cdn.example/part-1.mp4\n#EXT-X-DISCONTINUITY\n#EXTINF:3,\nhttps://cdn.example/part-2.mp4\n#EXT-X-ENDLIST\n".to_vec(),
        };

        let mut stream = playback_transport_action_to_chunk_stream(deps, action, false)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let chunk = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("rewritten manifest should emit one chunk"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let body = std::str::from_utf8(&chunk.data)?;

        assert_eq!(
            body.matches("/api/playback-providers/room-1/bilibili/v1/hls-resources/durl/0/media?")
                .count(),
            2
        );
        assert_eq!(body.matches("targetUrl=").count(), 2);
        assert!(!body.contains("https://cdn.example/part-1.mp4\n"));
        assert_eq!(chunk.cache_control.as_deref(), Some("no-store"));
        Ok(())
    }

    #[tokio::test]
    async fn in_memory_direct_m3u8_keeps_upstream_segment_urls() -> anyhow::Result<()> {
        let mock_server = start_mock_server().await;
        let client = mock_proxy_client(&mock_server)?;
        let ssrf_guard = test_ssrf_guard();
        let proxy_slice_cache =
            synctv_proxy::slice_cache::SliceCache::new_with_client_and_ssrf_guard(
                synctv_proxy::slice_cache::SliceCacheConfig::default(),
                client.clone(),
                ssrf_guard.clone(),
            )?;
        let signing_key = crate::proxy_signature::ProxySigningKey::try_derive_from(
            b"test-secret-key-for-direct-in-memory-m3u8",
        )?;
        let body = "#EXTM3U\n#EXTINF:2,\nhttps://cdn.example/part-1.mp4\n#EXT-X-ENDLIST\n";
        let deps = PlaybackTransportExecutorDeps {
            proxy_signing_key: &signing_key,
            proxy_http_client: &client,
            ssrf_guard: &ssrf_guard,
            proxy_slice_cache: &proxy_slice_cache,
            request_control: None,
            hls_rewrite: None,
        };

        let mut stream = playback_transport_action_to_chunk_stream(
            deps,
            PlaybackTransportAction::M3u8DirectBody {
                body: body.as_bytes().to_vec(),
            },
            false,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let chunk = stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("direct manifest should emit one chunk"))?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;

        assert_eq!(std::str::from_utf8(&chunk.data)?, body);
        assert_eq!(chunk.cache_control.as_deref(), Some("no-store"));
        Ok(())
    }
}
