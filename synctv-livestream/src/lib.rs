#[cfg(all(feature = "tls-aws-lc", feature = "tls-ring"))]
compile_error!("features \"tls-aws-lc\" and \"tls-ring\" are mutually exclusive - use only one");

pub(crate) mod api;
pub(crate) mod error;
pub(crate) mod grpc;
pub(crate) mod livestream;
pub(crate) mod relay;
pub(crate) mod util;

// Re-exports for convenience
pub use api::livestream::{FlvStreamingApi, HlsStreamingApi, LiveStreamingInfrastructure};
pub use api::tracker::StreamTracker;
pub use error::StreamError;
pub use grpc::{StreamRelayServiceImpl, StreamRelayServiceServer};
pub use livestream::server::{
    HlsS3Options, HlsStorageBackend, LivestreamConfig, LivestreamHandle, LivestreamServer,
};
pub use livestream::transcode::{
    FfmpegWorker, FfmpegWorkerConfig, RungLadder, TranscodeConfig, TranscodeManager,
    TranscodePreset, WorkerConfig, WorkerEngine, rung_stream_name, split_rung_stream_name,
};
pub use livestream::webrtc_session_manager::{
    IceCandidateOutcome, WebRtcAnswer, WebRtcSessionConfig, WebRtcSessionManager,
};
pub use relay::{
    ActiveStreamGeneration, LeaseRefreshOutcome, NodeVerdict, NodeVerdicts, PUBLISHER_TTL_SECS,
    PublisherControlHandle, PublisherStopOutcome, PublisherStopRequest, RegistryConnectionRuntime,
    StreamGeneration, StreamGenerationRegistration, StreamLifecycleEvent, StreamRegistryTrait,
    WebRtcSessionKind, WebRtcSessionOwner, local_stream_registry, release_stream_of_gone_node,
    shared_stream_registry,
};
pub use synctv_xiu::webrtc::{WebRtcConfig, WebRtcIceServer};
pub use util::validate_hls_segment_name;
