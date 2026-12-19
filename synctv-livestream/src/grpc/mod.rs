// gRPC services for stream relay

pub(crate) mod proto {
    tonic::include_proto!("synctv.stream");
}

mod connection_pool;
mod hls_proxy;
pub(crate) mod stream_puller;
mod stream_relay_service;
mod transcode_rung;
mod webrtc_session_router;

pub(crate) use connection_pool::GrpcConnectionPool;

pub(crate) use hls_proxy::{HlsProxyClient, HlsRelayRoute};

pub use proto::stream_relay_service_server::StreamRelayServiceServer;
pub(crate) use stream_puller::RelayActivity;
pub use stream_relay_service::StreamRelayServiceImpl;
pub(crate) use transcode_rung::TranscodeRungClient;
pub(crate) use webrtc_session_router::WebRtcSessionRouter;
