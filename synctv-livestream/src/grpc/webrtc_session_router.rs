use std::time::Duration;

use tonic::{Request, codec::CompressionEncoding, metadata::MetadataValue, transport::Channel};

use super::{
    connection_pool::GrpcConnectionPool,
    proto::{
        AddWebRtcIceCandidatesRequest, DeleteWebRtcSessionRequest,
        WebRtcSessionKind as ProtoWebRtcSessionKind,
        stream_relay_service_client::StreamRelayServiceClient,
    },
};
use crate::{
    IceCandidateOutcome,
    error::{StreamError, StreamResult},
    relay::{WebRtcSessionKind, WebRtcSessionOwner},
    util::{
        validate_publisher_cluster_address, validate_stream_generation_id, validate_stream_ids,
    },
};

#[derive(Clone)]
pub(crate) struct WebRtcSessionRouter {
    cluster_secret: Option<String>,
    grpc_max_message_size_bytes: usize,
    grpc_compression_enabled: bool,
    connection_pool: GrpcConnectionPool,
}

impl WebRtcSessionRouter {
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

    #[must_use]
    pub(crate) fn with_defaults(cluster_secret: Option<String>) -> Self {
        Self {
            cluster_secret,
            grpc_max_message_size_bytes: 16 * 1024 * 1024,
            grpc_compression_enabled: true,
            connection_pool: GrpcConnectionPool::with_defaults(),
        }
    }

    #[must_use]
    pub(crate) const fn with_grpc_max_message_size(mut self, bytes: usize) -> Self {
        self.grpc_max_message_size_bytes = bytes;
        self
    }

    #[must_use]
    pub(crate) const fn with_grpc_compression(mut self, enabled: bool) -> Self {
        self.grpc_compression_enabled = enabled;
        self
    }

    #[must_use]
    pub(crate) fn with_connection_pool(mut self, pool: GrpcConnectionPool) -> Self {
        self.connection_pool = pool;
        self
    }

    fn cluster_secret_metadata(&self) -> StreamResult<MetadataValue<tonic::metadata::Ascii>> {
        let secret = self
            .cluster_secret
            .as_deref()
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| {
                StreamError::InvalidState(
                    "cluster authentication secret is not configured".to_string(),
                )
            })?;
        secret.parse().map_err(|error| {
            StreamError::InvalidState(format!("invalid cluster authentication secret: {error}"))
        })
    }

    fn map_remote_status(status: &tonic::Status) -> StreamError {
        let message = status.message().to_string();
        match status.code() {
            tonic::Code::InvalidArgument | tonic::Code::OutOfRange => {
                StreamError::InvalidInput(message)
            }
            tonic::Code::PermissionDenied => StreamError::PermissionDenied(message),
            tonic::Code::Unauthenticated => StreamError::Authentication(message),
            tonic::Code::FailedPrecondition | tonic::Code::AlreadyExists | tonic::Code::Aborted => {
                StreamError::InvalidState(message)
            }
            tonic::Code::ResourceExhausted => StreamError::ResourceExhausted(message),
            tonic::Code::NotFound => StreamError::StreamNotFound(message),
            tonic::Code::Internal | tonic::Code::DataLoss | tonic::Code::Unknown => {
                StreamError::Internal(message)
            }
            tonic::Code::Cancelled
            | tonic::Code::DeadlineExceeded
            | tonic::Code::Unimplemented
            | tonic::Code::Unavailable => StreamError::ConnectionFailed(message),
            tonic::Code::Ok => StreamError::Internal(
                "remote WebRTC deletion returned an invalid status".to_string(),
            ),
        }
    }

    /// A checked client for the node that owns a WebRTC session, with the cluster
    /// secret its requests carry.
    async fn session_owner(
        &self,
        session_id: &str,
        owner: &WebRtcSessionOwner,
    ) -> StreamResult<(
        StreamRelayServiceClient<Channel>,
        MetadataValue<tonic::metadata::Ascii>,
    )> {
        validate_stream_generation_id(session_id)
            .map_err(|error| StreamError::InvalidInput(error.to_string()))?;
        validate_stream_ids(&owner.room_id, &owner.media_id)
            .map_err(|error| StreamError::InvalidInput(error.to_string()))?;
        validate_publisher_cluster_address(
            &owner.cluster_address,
            &owner.node_id,
            &owner.room_id,
            &owner.media_id,
        )
        .map_err(|error| StreamError::InvalidAddress(error.to_string()))?;
        let cluster_secret = self.cluster_secret_metadata()?;
        let channel = self
            .connection_pool
            .get_channel(&owner.cluster_address)
            .await
            .map_err(|error| {
                StreamError::ConnectionFailed(format!(
                    "failed to connect to WebRTC session owner: {error}"
                ))
            })?;
        let client = StreamRelayServiceClient::new(channel)
            .max_decoding_message_size(self.grpc_max_message_size_bytes)
            .max_encoding_message_size(self.grpc_max_message_size_bytes);
        let client = if self.grpc_compression_enabled {
            client
                .accept_compressed(CompressionEncoding::Gzip)
                .send_compressed(CompressionEncoding::Gzip)
        } else {
            client
        };
        Ok((client, cluster_secret))
    }

    const fn session_kind(owner: &WebRtcSessionOwner) -> ProtoWebRtcSessionKind {
        match owner.kind {
            WebRtcSessionKind::Whip => ProtoWebRtcSessionKind::Whip,
            WebRtcSessionKind::Whep => ProtoWebRtcSessionKind::Whep,
        }
    }

    pub(crate) async fn delete_session(
        &self,
        session_id: &str,
        owner: &WebRtcSessionOwner,
        publish_token: Option<&str>,
    ) -> StreamResult<bool> {
        let (mut client, cluster_secret) = self.session_owner(session_id, owner).await?;
        let mut request = Request::new(DeleteWebRtcSessionRequest {
            session_id: session_id.to_string(),
            room_id: owner.room_id.clone(),
            media_id: owner.media_id.clone(),
            kind: Self::session_kind(owner) as i32,
            publish_token: publish_token.unwrap_or_default().to_string(),
        });
        request
            .metadata_mut()
            .insert("x-cluster-secret", cluster_secret);

        let result = tokio::time::timeout(
            Self::REQUEST_TIMEOUT,
            client.delete_web_rtc_session(request),
        )
        .await
        .map_err(|_| {
            StreamError::ConnectionFailed("timed out deleting remote WebRTC session".to_string())
        })?;
        match result {
            Ok(response) => Ok(response.into_inner().deleted),
            Err(status) => {
                self.connection_pool
                    .invalidate(&owner.cluster_address)
                    .await;
                Err(Self::map_remote_status(&status))
            }
        }
    }

    pub(crate) async fn add_ice_candidates(
        &self,
        session_id: &str,
        owner: &WebRtcSessionOwner,
        publish_token: Option<&str>,
        fragment: &str,
    ) -> StreamResult<IceCandidateOutcome> {
        let (mut client, cluster_secret) = self.session_owner(session_id, owner).await?;
        let mut request = Request::new(AddWebRtcIceCandidatesRequest {
            session_id: session_id.to_string(),
            room_id: owner.room_id.clone(),
            media_id: owner.media_id.clone(),
            kind: Self::session_kind(owner) as i32,
            publish_token: publish_token.unwrap_or_default().to_string(),
            sdp_fragment: fragment.to_string(),
        });
        request
            .metadata_mut()
            .insert("x-cluster-secret", cluster_secret);

        let result = tokio::time::timeout(
            Self::REQUEST_TIMEOUT,
            client.add_web_rtc_ice_candidates(request),
        )
        .await
        .map_err(|_| {
            StreamError::ConnectionFailed(
                "timed out adding ICE candidates to the remote WebRTC session".to_string(),
            )
        })?;
        match result {
            Ok(response) => {
                let response = response.into_inner();
                Ok(match (response.added, response.restart_requested) {
                    (true, _) => IceCandidateOutcome::Added,
                    (false, true) => IceCandidateOutcome::RestartUnsupported,
                    (false, false) => IceCandidateOutcome::UnknownSession,
                })
            }
            Err(status) => {
                self.connection_pool
                    .invalidate(&owner.cluster_address)
                    .await;
                Err(Self::map_remote_status(&status))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{pin::Pin, sync::Arc};

    use futures::Stream;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tokio_util::sync::CancellationToken;
    use tonic::{Response, Status, codec::CompressionEncoding, transport::Server};

    use super::*;
    use crate::grpc::proto::{
        AddWebRtcIceCandidatesResponse, DeleteWebRtcSessionResponse, EnsureTranscodeRungRequest,
        EnsureTranscodeRungResponse, GetHlsPlaylistRequest, GetHlsPlaylistResponse,
        GetHlsSegmentRequest, GetHlsSegmentResponse, GetTranscodeLadderRequest,
        GetTranscodeLadderResponse, PullRtmpStreamRequest, RtmpPacket, RtpPacket,
        stream_relay_service_server::{StreamRelayService, StreamRelayServiceServer},
    };

    type RtmpStream =
        Pin<Box<dyn Stream<Item = Result<RtmpPacket, Status>> + Send + Sync + 'static>>;
    type RtpStream = Pin<Box<dyn Stream<Item = Result<RtpPacket, Status>> + Send + Sync + 'static>>;

    #[derive(Clone)]
    struct RecordingRelayService {
        requests: tokio::sync::mpsc::UnboundedSender<DeleteWebRtcSessionRequest>,
        candidates: tokio::sync::mpsc::UnboundedSender<AddWebRtcIceCandidatesRequest>,
        expected_secret: Arc<str>,
    }

    #[tonic::async_trait]
    impl StreamRelayService for RecordingRelayService {
        type PullRtmpStreamStream = RtmpStream;

        async fn pull_rtmp_stream(
            &self,
            _request: Request<PullRtmpStreamRequest>,
        ) -> Result<Response<Self::PullRtmpStreamStream>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

        type PullRtpStreamStream = RtpStream;

        async fn pull_rtp_stream(
            &self,
            _request: Request<PullRtmpStreamRequest>,
        ) -> Result<Response<Self::PullRtpStreamStream>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

        async fn get_hls_playlist(
            &self,
            _request: Request<GetHlsPlaylistRequest>,
        ) -> Result<Response<GetHlsPlaylistResponse>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

        async fn get_hls_segment(
            &self,
            _request: Request<GetHlsSegmentRequest>,
        ) -> Result<Response<GetHlsSegmentResponse>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

        async fn delete_web_rtc_session(
            &self,
            request: Request<DeleteWebRtcSessionRequest>,
        ) -> Result<Response<DeleteWebRtcSessionResponse>, Status> {
            let supplied_secret = request
                .metadata()
                .get("x-cluster-secret")
                .and_then(|value| value.to_str().ok());
            if supplied_secret != Some(self.expected_secret.as_ref()) {
                return Err(Status::unauthenticated("invalid cluster secret"));
            }
            let request = request.into_inner();
            if request.publish_token == "denied" {
                return Err(Status::unauthenticated(
                    "WHIP session credentials do not match",
                ));
            }
            self.requests
                .send(request)
                .map_err(|_| Status::internal("request observer closed"))?;
            Ok(Response::new(DeleteWebRtcSessionResponse { deleted: true }))
        }

        async fn add_web_rtc_ice_candidates(
            &self,
            request: Request<AddWebRtcIceCandidatesRequest>,
        ) -> Result<Response<AddWebRtcIceCandidatesResponse>, Status> {
            let supplied_secret = request
                .metadata()
                .get("x-cluster-secret")
                .and_then(|value| value.to_str().ok());
            if supplied_secret != Some(self.expected_secret.as_ref()) {
                return Err(Status::unauthenticated("invalid cluster secret"));
            }
            let request = request.into_inner();
            if request.publish_token == "denied" {
                return Err(Status::unauthenticated(
                    "WHIP session credentials do not match",
                ));
            }
            let restart = request.sdp_fragment.starts_with("a=ice-ufrag:");
            self.candidates
                .send(request)
                .map_err(|_| Status::internal("request observer closed"))?;
            Ok(Response::new(AddWebRtcIceCandidatesResponse {
                added: !restart,
                restart_requested: restart,
            }))
        }

        async fn ensure_transcode_rung(
            &self,
            _request: Request<EnsureTranscodeRungRequest>,
        ) -> Result<Response<EnsureTranscodeRungResponse>, Status> {
            Err(Status::unimplemented(
                "transcode rungs are outside this router test",
            ))
        }

        async fn get_transcode_ladder(
            &self,
            _request: Request<GetTranscodeLadderRequest>,
        ) -> Result<Response<GetTranscodeLadderResponse>, Status> {
            Err(Status::unimplemented(
                "transcode rungs are outside this router test",
            ))
        }
    }

    fn owner(address: String, kind: WebRtcSessionKind) -> WebRtcSessionOwner {
        WebRtcSessionOwner {
            node_id: "node-owner".to_string(),
            cluster_address: address,
            room_id: "room1".to_string(),
            media_id: "media1".to_string(),
            kind,
        }
    }

    #[tokio::test]
    async fn router_forwards_webrtc_session_requests_with_cluster_auth() -> anyhow::Result<()> {
        const WHIP_SESSION_ID: &str = "00000000-0000-4000-8000-000000000001";
        const WHEP_SESSION_ID: &str = "00000000-0000-4000-8000-000000000002";
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        let (candidate_tx, mut candidate_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = StreamRelayServiceServer::new(RecordingRelayService {
            requests: request_tx,
            candidates: candidate_tx,
            expected_secret: Arc::from("cluster-secret"),
        })
        .accept_compressed(CompressionEncoding::Gzip)
        .send_compressed(CompressionEncoding::Gzip);
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(service)
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    server_cancel.cancelled_owned(),
                )
                .await
        });
        let router = WebRtcSessionRouter::with_defaults(Some("cluster-secret".to_string()));

        assert!(
            router
                .delete_session(
                    WHIP_SESSION_ID,
                    &owner(address.clone(), WebRtcSessionKind::Whip),
                    Some("publish-token"),
                )
                .await?
        );
        let whip = tokio::time::timeout(Duration::from_secs(1), request_rx.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("WHIP request was not observed"))?;
        assert_eq!(whip.session_id, WHIP_SESSION_ID);
        assert_eq!(whip.room_id, "room1");
        assert_eq!(whip.media_id, "media1");
        assert_eq!(whip.kind, ProtoWebRtcSessionKind::Whip as i32);
        assert_eq!(whip.publish_token, "publish-token");

        assert!(
            router
                .delete_session(
                    WHEP_SESSION_ID,
                    &owner(address.clone(), WebRtcSessionKind::Whep),
                    None,
                )
                .await?
        );
        let whep = tokio::time::timeout(Duration::from_secs(1), request_rx.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("WHEP request was not observed"))?;
        assert_eq!(whep.kind, ProtoWebRtcSessionKind::Whep as i32);
        assert!(whep.publish_token.is_empty());

        let denied = router
            .delete_session(
                WHIP_SESSION_ID,
                &owner(address.clone(), WebRtcSessionKind::Whip),
                Some("denied"),
            )
            .await;
        assert!(matches!(denied, Err(StreamError::Authentication(_))));

        // Trickled ICE candidates take the same road.
        let fragment = "a=candidate:1 1 udp 2122260223 1.2.3.4 51711 typ host\r\n";
        let outcome = router
            .add_ice_candidates(
                WHEP_SESSION_ID,
                &owner(address.clone(), WebRtcSessionKind::Whep),
                None,
                fragment,
            )
            .await?;
        assert_eq!(outcome, IceCandidateOutcome::Added);
        let candidates = tokio::time::timeout(Duration::from_secs(1), candidate_rx.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("ICE candidate request was not observed"))?;
        assert_eq!(candidates.session_id, WHEP_SESSION_ID);
        assert_eq!(candidates.kind, ProtoWebRtcSessionKind::Whep as i32);
        assert_eq!(candidates.sdp_fragment, fragment);

        let restart = router
            .add_ice_candidates(
                WHEP_SESSION_ID,
                &owner(address.clone(), WebRtcSessionKind::Whep),
                None,
                "a=ice-ufrag:other\r\na=candidate:1 1 udp 1 1.2.3.4 9 typ host\r\n",
            )
            .await?;
        assert_eq!(restart, IceCandidateOutcome::RestartUnsupported);

        let denied = router
            .add_ice_candidates(
                WHIP_SESSION_ID,
                &owner(address, WebRtcSessionKind::Whip),
                Some("denied"),
                fragment,
            )
            .await;
        assert!(matches!(denied, Err(StreamError::Authentication(_))));

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), server).await???;
        Ok(())
    }

    #[tokio::test]
    async fn router_requires_a_cluster_secret_before_connecting() {
        let router = WebRtcSessionRouter::with_defaults(None);
        let error = router
            .delete_session(
                "00000000-0000-4000-8000-000000000001",
                &owner("127.0.0.1:1".to_string(), WebRtcSessionKind::Whep),
                None,
            )
            .await
            .expect_err("remote deletion without cluster auth must fail");
        assert!(error.to_string().contains("secret is not configured"));
    }
}
