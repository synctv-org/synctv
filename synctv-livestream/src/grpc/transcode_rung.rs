//! Reaches the node that owns a stream for its transcode rungs: to bring one
//! live for a viewer on this node, and for the ladder it serves.

use std::time::Duration;

use tonic::{Request, codec::CompressionEncoding, metadata::MetadataValue};

use super::{
    GrpcConnectionPool,
    proto::{
        EnsureTranscodeRungRequest, GetTranscodeLadderRequest,
        stream_relay_service_client::StreamRelayServiceClient,
    },
};
use crate::{
    error::{StreamError, StreamResult},
    livestream::transcode::{RUNG_READY_TIMEOUT, RungLadder, RungStart, RungStarter},
    relay::StreamGeneration,
    util::{validate_publisher_cluster_address, validate_stream_ids},
};

/// Reaches the owner of a stream for its transcode rungs.
#[derive(Clone)]
pub(crate) struct TranscodeRungClient {
    cluster_secret: Option<String>,
    connection_pool: GrpcConnectionPool,
}

impl TranscodeRungClient {
    /// Long enough for the owner to schedule the rung and wait for it to go live.
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(RUNG_READY_TIMEOUT.as_secs() + 5);

    #[must_use]
    pub(crate) fn with_defaults(cluster_secret: Option<String>) -> Self {
        Self {
            cluster_secret,
            connection_pool: GrpcConnectionPool::with_defaults(),
        }
    }

    #[must_use]
    pub(crate) fn with_connection_pool(mut self, pool: GrpcConnectionPool) -> Self {
        self.connection_pool = pool;
        self
    }

    fn cluster_secret_metadata(&self) -> StreamResult<MetadataValue<tonic::metadata::Ascii>> {
        self.cluster_secret
            .as_deref()
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| {
                StreamError::InvalidState(
                    "cluster authentication secret is not configured".to_string(),
                )
            })?
            .parse()
            .map_err(|error| {
                StreamError::InvalidState(format!("invalid cluster authentication secret: {error}"))
            })
    }
}

impl TranscodeRungClient {
    /// A checked client for the owner of a stream, with the cluster secret its
    /// requests carry.
    async fn owner_client(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
    ) -> StreamResult<(
        StreamRelayServiceClient<tonic::transport::Channel>,
        MetadataValue<tonic::metadata::Ascii>,
    )> {
        validate_stream_ids(room_id, media_id)
            .map_err(|error| StreamError::InvalidInput(error.to_string()))?;
        validate_publisher_cluster_address(
            &owner.cluster_address,
            &owner.node_id,
            room_id,
            media_id,
        )
        .map_err(|error| StreamError::InvalidAddress(error.to_string()))?;

        let cluster_secret = self.cluster_secret_metadata()?;
        let channel = self
            .connection_pool
            .get_channel(&owner.cluster_address)
            .await
            .map_err(|error| {
                StreamError::ConnectionFailed(format!(
                    "failed to connect to the owner of {room_id}/{media_id}: {error}"
                ))
            })?;
        Ok((
            StreamRelayServiceClient::new(channel).accept_compressed(CompressionEncoding::Gzip),
            cluster_secret,
        ))
    }

    /// The error of a request the owner did not answer.
    fn unanswered(room_id: &str, media_id: &str, what: &str) -> StreamError {
        StreamError::ConnectionFailed(format!(
            "the owner of {room_id}/{media_id} did not answer the request {what} in time"
        ))
    }
}

#[async_trait::async_trait]
impl RungStarter for TranscodeRungClient {
    /// Asks `owner` to bring the rung `rung` of `room_id/media_id` live. The call
    /// returns once the rung is registered, the owner refused it, or the owner
    /// could not be asked.
    async fn start_rung(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        rung: &str,
    ) -> StreamResult<RungStart> {
        if rung.is_empty() {
            return Err(StreamError::InvalidInput(
                "the name of a transcode rung is required".to_string(),
            ));
        }
        let (mut client, cluster_secret) = self.owner_client(owner, room_id, media_id).await?;
        let mut request = Request::new(EnsureTranscodeRungRequest {
            room_id: room_id.to_string(),
            media_id: media_id.to_string(),
            rung: rung.to_string(),
        });
        request
            .metadata_mut()
            .insert("x-cluster-secret", cluster_secret);

        let result =
            tokio::time::timeout(Self::REQUEST_TIMEOUT, client.ensure_transcode_rung(request))
                .await;
        match result {
            Ok(Ok(response)) => {
                let response = response.into_inner();
                if response.ready {
                    Ok(RungStart::Live)
                } else {
                    Ok(RungStart::Refused(if response.reason.is_empty() {
                        "the owner of the stream did not start the rung".to_string()
                    } else {
                        response.reason
                    }))
                }
            }
            // The owner answered that it cannot: it lost the stream, or runs a
            // version without the request. The connection itself is fine.
            Ok(Err(status)) => Err(StreamError::ConnectionFailed(format!(
                "the owner of {room_id}/{media_id} did not answer the request for rung '{rung}': {}",
                status.message()
            ))),
            Err(_) => {
                self.connection_pool
                    .invalidate(&owner.cluster_address)
                    .await;
                Err(Self::unanswered(
                    room_id,
                    media_id,
                    &format!("to start rung '{rung}'"),
                ))
            }
        }
    }

    async fn ladder(
        &self,
        owner: &StreamGeneration,
        room_id: &str,
        media_id: &str,
        wait: Duration,
    ) -> StreamResult<RungLadder> {
        let wait_ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
        let (mut client, cluster_secret) = self.owner_client(owner, room_id, media_id).await?;
        let mut request = Request::new(GetTranscodeLadderRequest {
            room_id: room_id.to_string(),
            media_id: media_id.to_string(),
            wait_ms,
        });
        request
            .metadata_mut()
            .insert("x-cluster-secret", cluster_secret);

        // The owner waits for the rung it brings live before it answers.
        let timeout = Self::REQUEST_TIMEOUT + wait;
        let result = tokio::time::timeout(timeout, client.get_transcode_ladder(request)).await;
        match result {
            Ok(Ok(response)) => {
                let response = response.into_inner();
                // An owner of a version without the offered rungs names the
                // live ones only.
                let offered = if response.offered.is_empty() {
                    response.rungs.clone()
                } else {
                    response.offered
                };
                Ok(RungLadder {
                    offered,
                    live: response.rungs,
                })
            }
            Ok(Err(status)) => Err(StreamError::ConnectionFailed(format!(
                "the owner of {room_id}/{media_id} did not answer the request for its ladder: {}",
                status.message()
            ))),
            Err(_) => {
                self.connection_pool
                    .invalidate(&owner.cluster_address)
                    .await;
                Err(Self::unanswered(room_id, media_id, "for its ladder"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;

    use chrono::Utc;
    use futures::Stream;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tokio_util::sync::CancellationToken;
    use tonic::{Response, Status, codec::CompressionEncoding, transport::Server};

    use super::*;
    use crate::grpc::proto::{
        AddWebRtcIceCandidatesRequest, AddWebRtcIceCandidatesResponse, DeleteWebRtcSessionRequest,
        DeleteWebRtcSessionResponse, EnsureTranscodeRungRequest, EnsureTranscodeRungResponse,
        GetHlsPlaylistRequest, GetHlsPlaylistResponse, GetHlsSegmentRequest, GetHlsSegmentResponse,
        GetTranscodeLadderRequest, GetTranscodeLadderResponse, PullRtmpStreamRequest, RtmpPacket,
        RtpPacket,
        stream_relay_service_server::{StreamRelayService, StreamRelayServiceServer},
    };
    use crate::util::TEST_GENERATION_ID;

    type RtmpStream = Pin<Box<dyn Stream<Item = Result<RtmpPacket, Status>> + Send + Sync>>;
    type RtpStream = Pin<Box<dyn Stream<Item = Result<RtpPacket, Status>> + Send + Sync>>;

    const SECRET: &str = "cluster-rung-secret";
    const NOWHERE: &str = "127.0.0.1:1";

    #[derive(Clone)]
    struct Owner {
        requests: tokio::sync::mpsc::UnboundedSender<EnsureTranscodeRungRequest>,
        ladders: tokio::sync::mpsc::UnboundedSender<GetTranscodeLadderRequest>,
        ready: bool,
        /// The rungs the owner offers; empty for an owner of a version
        /// without them.
        offered: Vec<String>,
    }

    /// An owner with one live rung that offers two.
    fn owner_service(
        requests: tokio::sync::mpsc::UnboundedSender<EnsureTranscodeRungRequest>,
        ladders: tokio::sync::mpsc::UnboundedSender<GetTranscodeLadderRequest>,
        ready: bool,
    ) -> Owner {
        Owner {
            requests,
            ladders,
            ready,
            offered: vec!["720p".to_string(), "480p".to_string()],
        }
    }

    #[tonic::async_trait]
    impl StreamRelayService for Owner {
        type PullRtmpStreamStream = RtmpStream;
        type PullRtpStreamStream = RtpStream;

        async fn pull_rtmp_stream(
            &self,
            _request: Request<PullRtmpStreamRequest>,
        ) -> Result<Response<Self::PullRtmpStreamStream>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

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
            _request: Request<DeleteWebRtcSessionRequest>,
        ) -> Result<Response<DeleteWebRtcSessionResponse>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

        async fn add_web_rtc_ice_candidates(
            &self,
            _request: Request<AddWebRtcIceCandidatesRequest>,
        ) -> Result<Response<AddWebRtcIceCandidatesResponse>, Status> {
            Err(Status::unimplemented("outside this test"))
        }

        async fn get_transcode_ladder(
            &self,
            request: Request<GetTranscodeLadderRequest>,
        ) -> Result<Response<GetTranscodeLadderResponse>, Status> {
            if request
                .metadata()
                .get("x-cluster-secret")
                .and_then(|value| value.to_str().ok())
                != Some(SECRET)
            {
                return Err(Status::unauthenticated(
                    "invalid cluster authentication secret",
                ));
            }
            let _ = self.ladders.send(request.into_inner());
            Ok(Response::new(GetTranscodeLadderResponse {
                rungs: vec!["720p".to_string()],
                offered: self.offered.clone(),
            }))
        }

        async fn ensure_transcode_rung(
            &self,
            request: Request<EnsureTranscodeRungRequest>,
        ) -> Result<Response<EnsureTranscodeRungResponse>, Status> {
            if request
                .metadata()
                .get("x-cluster-secret")
                .and_then(|value| value.to_str().ok())
                != Some(SECRET)
            {
                return Err(Status::unauthenticated(
                    "invalid cluster authentication secret",
                ));
            }
            let _ = self.requests.send(request.into_inner());
            Ok(Response::new(if self.ready {
                EnsureTranscodeRungResponse {
                    ready: true,
                    reason: String::new(),
                }
            } else {
                EnsureTranscodeRungResponse {
                    ready: false,
                    reason: "the source is too small for this rung".to_string(),
                }
            }))
        }
    }

    /// Serves an owner on an address the tests reach until the returned token is cancelled.
    async fn serve(owner: Owner) -> (String, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind relay listener");
        let address = listener.local_addr().expect("relay address").to_string();
        let cancel = CancellationToken::new();
        let shutdown = cancel.clone().child_token();
        tokio::spawn(async move {
            Server::builder()
                .add_service(
                    StreamRelayServiceServer::new(owner)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    shutdown.cancelled_owned(),
                )
                .await
                .expect("relay server");
        });
        (address, cancel)
    }

    /// The publisher of a source stream, as the registry states it.
    fn owner(cluster_address: &str) -> StreamGeneration {
        StreamGeneration {
            node_id: "node-b".to_string(),
            cluster_address: cluster_address.to_string(),
            app_name: "12".to_string(),
            user_id: "7".to_string(),
            started_at: Utc::now(),
            ready_at: None,
            ended_at: None,
            lease_epoch: 1,
            generation_id: TEST_GENERATION_ID.to_string(),
            supports_rtp: false,
        }
    }

    #[tokio::test]
    async fn a_rung_the_owner_brings_live_is_live() -> anyhow::Result<()> {
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (ladders, _ladders_received) = tokio::sync::mpsc::unbounded_channel();
        let (address, _cancel) = serve(owner_service(requests, ladders, true)).await;
        let client = TranscodeRungClient::with_defaults(Some(SECRET.to_string()));

        let start = client
            .start_rung(&owner(&address), "12", "2001", "720p")
            .await?;
        assert_eq!(start, RungStart::Live);
        let request = received.try_recv().expect("the owner is asked once");
        assert_eq!(
            (
                request.room_id.as_str(),
                request.media_id.as_str(),
                request.rung.as_str()
            ),
            ("12", "2001", "720p")
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_rung_the_owner_refuses_carries_its_reason() -> anyhow::Result<()> {
        let (requests, _received) = tokio::sync::mpsc::unbounded_channel();
        let (ladders, _ladders_received) = tokio::sync::mpsc::unbounded_channel();
        let (address, _cancel) = serve(owner_service(requests, ladders, false)).await;
        let client = TranscodeRungClient::with_defaults(Some(SECRET.to_string()));

        let start = client
            .start_rung(&owner(&address), "12", "2001", "720p")
            .await?;
        assert_eq!(
            start,
            RungStart::Refused("the source is too small for this rung".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_owner_that_is_not_asked_with_the_secret_starts_no_rung() -> anyhow::Result<()> {
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (ladders, _ladders_received) = tokio::sync::mpsc::unbounded_channel();
        let (address, _cancel) = serve(owner_service(requests, ladders, true)).await;

        let start = TranscodeRungClient::with_defaults(None)
            .start_rung(&owner(&address), "12", "2001", "720p")
            .await;
        assert!(matches!(start, Err(StreamError::InvalidState(_))));
        let start = TranscodeRungClient::with_defaults(Some("another-secret".to_string()))
            .start_rung(&owner(&address), "12", "2001", "720p")
            .await;
        assert!(
            matches!(start, Err(StreamError::ConnectionFailed(_))),
            "a wrong secret is an owner that could not be asked: {start:?}"
        );
        assert!(
            received.try_recv().is_err(),
            "the owner refuses the request before it asks for a rung"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_request_without_an_address_or_a_rung_is_not_sent() -> anyhow::Result<()> {
        let client = TranscodeRungClient::with_defaults(Some(SECRET.to_string()));
        let mut unaddressed = owner(NOWHERE);
        unaddressed.cluster_address = String::new();

        let start = client.start_rung(&unaddressed, "12", "2001", "720p").await;
        assert!(matches!(start, Err(StreamError::InvalidAddress(_))));
        let start = client.start_rung(&owner(NOWHERE), "12", "2001", "").await;
        assert!(matches!(start, Err(StreamError::InvalidInput(_))));
        Ok(())
    }

    #[tokio::test]
    async fn the_ladder_comes_from_the_owner_with_the_wait_it_was_asked_to_take()
    -> anyhow::Result<()> {
        let (requests, _received) = tokio::sync::mpsc::unbounded_channel();
        let (ladders, mut ladders_received) = tokio::sync::mpsc::unbounded_channel();
        let (address, _cancel) = serve(owner_service(requests, ladders, true)).await;
        let client = TranscodeRungClient::with_defaults(Some(SECRET.to_string()));

        let ladder = client
            .ladder(&owner(&address), "12", "2001", Duration::from_secs(10))
            .await?;
        assert_eq!(
            ladder,
            RungLadder {
                offered: vec!["720p".to_string(), "480p".to_string()],
                live: vec!["720p".to_string()],
            }
        );
        let request = ladders_received
            .try_recv()
            .expect("the owner is asked for its ladder once");
        assert_eq!(
            (request.room_id.as_str(), request.media_id.as_str()),
            ("12", "2001")
        );
        assert_eq!(request.wait_ms, 10_000);

        let offered = client
            .ladder(&owner(&address), "12", "2001", Duration::ZERO)
            .await?
            .offered;
        assert_eq!(offered, ["720p", "480p"]);
        let request = ladders_received
            .try_recv()
            .expect("the owner is asked for its ladder again");
        assert_eq!(
            request.wait_ms, 0,
            "a request that waits brings no rung live"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_owner_of_a_version_without_the_offered_rungs_offers_the_live_ones()
    -> anyhow::Result<()> {
        let (requests, _received) = tokio::sync::mpsc::unbounded_channel();
        let (ladders, _ladders_received) = tokio::sync::mpsc::unbounded_channel();
        let (address, _cancel) = serve(Owner {
            offered: Vec::new(),
            ..owner_service(requests, ladders, true)
        })
        .await;

        let ladder = TranscodeRungClient::with_defaults(Some(SECRET.to_string()))
            .ladder(&owner(&address), "12", "2001", Duration::ZERO)
            .await?;
        assert_eq!(
            ladder,
            RungLadder {
                offered: vec!["720p".to_string()],
                live: vec!["720p".to_string()],
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_owner_that_cannot_be_reached_did_not_start_the_rung() -> anyhow::Result<()> {
        let client = TranscodeRungClient::with_defaults(Some(SECRET.to_string()));

        let start = client
            .start_rung(&owner(NOWHERE), "12", "2001", "720p")
            .await;
        assert!(
            matches!(start, Err(StreamError::ConnectionFailed(_))),
            "{start:?}"
        );
        Ok(())
    }
}
