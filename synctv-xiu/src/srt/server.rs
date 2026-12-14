//! The SRT listener: it takes what SRT publishers send and hands it to the
//! stream hub.
//!
//! One UDP socket carries every session. A publisher states the stream it
//! pushes in the `StreamID` of its handshake, in any of the forms the
//! ecosystem writes it. It is admitted the way an RTMP publisher is, and what
//! it sends becomes the frames of the hub. The listener takes no viewers:
//! they read a stream over HTTP-FLV, HLS or WHEP.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::rtmp::auth::{AuthCallback, AuthPublishRewrite, RtmpStreamMode};
use crate::rtmp::cache::SplitCache;
use crate::rtmp::callbacks::StreamEventCallbacks;
use crate::rtmp::session::common::RtmpStreamHandler;
use crate::streamhub::define::{
    FrameData, FrameDataSender, FrameTrySendError, NotifyInfo, PubDataType, PublishType,
    PublisherInfo, StatisticData, StreamHubEvent, StreamHubEventSender,
};
use crate::streamhub::errors::{StreamHubError, StreamHubErrorValue};
use crate::streamhub::send_event_with_backpressure_timeout;
use crate::streamhub::stream::StreamIdentifier;
use crate::streamhub::utils::Uuid;

use super::config::SrtConfig;
use super::conn::SrtConnection;
use super::errors::SrtError;
use super::handshake::{
    HandshakeListener, ListenerHandshakeStep, VerifiedConclusion, random_socket_id,
};
use super::packet::{ControlType, RejectReason, ServerRejectReason, ShakeType, SrtPacket};
use super::publisher::SrtPublisher;
use super::streamid::SrtStreamMode;

/// How long the answer to the conclusion of a handshake is kept, for a
/// caller that asks again because the answer was lost.
const ANSWER_TTL: Duration = Duration::from_secs(10);
/// How often the answers that ran out of time are forgotten.
const ANSWER_SWEEP_INTERVAL: Duration = Duration::from_secs(2);
/// Packets of one session that may wait for its connection to read them.
const SESSION_INBOUND_CAPACITY: usize = 4096;
/// Handshakes answered at the same time. Each one asks the authenticator and
/// the hub, which a flood of callers must not keep to itself.
const MAX_ADMITTING: usize = 64;
/// The largest datagram a session carries: a payload of 1316 bytes, the
/// header of SRT, and what encryption pads it with.
const DATAGRAM_BYTES: usize = 2048;
/// SRT sends in bursts. The buffer the system gives a socket holds a few
/// dozen of its packets and drops the rest while the listener is busy reading
/// another one.
const RECEIVE_BUFFER_BYTES: u32 = 12 * 1024 * 1024;
/// Where the listener stops asking for a larger buffer and takes what the
/// system gives.
const MIN_RECEIVE_BUFFER_BYTES: u32 = 256 * 1024;
/// How long the hub may take to register a stream.
const HUB_RESULT_TIMEOUT: Duration = Duration::from_secs(15);
/// Grace period for the publishers to end after the shutdown signal.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);
/// What the listener waits after a datagram could not be read, so that an
/// error that stays does not turn its loop into a busy one.
const READ_ERROR_PAUSE: Duration = Duration::from_millis(5);

/// A caller of the listener: where it writes from, and the socket it names
/// itself by.
type Caller = (SocketAddr, u32);

/// The listener, which takes publishers on one UDP socket until it shuts down.
pub struct SrtServer {
    config: SrtConfig,
    event_producer: StreamHubEventSender,
    gop_num: usize,
    auth: Option<Arc<dyn AuthCallback>>,
    per_stream_max_bytes: Option<usize>,
    callbacks: Arc<StreamEventCallbacks>,
    shutdown_token: CancellationToken,
    shutdown_grace_period: Duration,
    /// A socket bound before the server starts, so that a port in use comes
    /// out before the rest of the service does.
    socket: Option<UdpSocket>,
}

impl SrtServer {
    #[must_use]
    pub fn new(
        config: SrtConfig,
        event_producer: StreamHubEventSender,
        gop_num: usize,
        auth: Option<Arc<dyn AuthCallback>>,
        per_stream_max_bytes: Option<usize>,
    ) -> Self {
        Self {
            config,
            event_producer,
            gop_num,
            auth,
            per_stream_max_bytes,
            callbacks: Arc::new(StreamEventCallbacks::default()),
            shutdown_token: CancellationToken::new(),
            shutdown_grace_period: SHUTDOWN_GRACE_PERIOD,
            socket: None,
        }
    }

    /// Takes a socket bound before the server starts, so that a port in use
    /// comes out before the rest of the service does.
    #[must_use]
    pub fn with_socket(mut self, socket: UdpSocket) -> Self {
        self.socket = Some(socket);
        self
    }

    /// Set stream event callbacks (for metrics, logging, etc).
    #[must_use]
    pub fn with_callbacks(mut self, callbacks: StreamEventCallbacks) -> Self {
        self.callbacks = Arc::new(callbacks);
        self
    }

    /// Makes the internal shutdown token a child of `parent`, so that
    /// cancelling `parent` also stops this server and all its publishers.
    #[must_use]
    pub fn with_cancellation_token(mut self, parent: &CancellationToken) -> Self {
        self.shutdown_token = parent.child_token();
        self
    }

    /// Overrides the graceful shutdown waiting period before the publishers
    /// that linger are aborted.
    #[must_use]
    pub const fn with_shutdown_grace_period(mut self, shutdown_grace_period: Duration) -> Self {
        self.shutdown_grace_period = shutdown_grace_period;
        self
    }

    /// Returns a `CancellationToken` that can be used to signal graceful
    /// shutdown.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// The address a configuration listens on.
    fn address(config: &SrtConfig) -> Result<SocketAddr, SrtError> {
        let invalid = |error: std::net::AddrParseError| {
            SrtError::InvalidConfig(format!(
                "invalid SRT bind address '{}:{}': {error}",
                config.bind, config.port
            ))
        };
        if let Ok(ip) = config.bind.parse::<std::net::IpAddr>() {
            return Ok(SocketAddr::new(ip, config.port));
        }
        format!("{}:{}", config.bind, config.port)
            .parse()
            .map_err(invalid)
    }

    /// Binds the socket of a listener on `address`, with a receive buffer
    /// that holds the bursts SRT sends in. A socket bound before the server
    /// starts brings a port in use out before the rest of the service does.
    pub fn bind(address: SocketAddr) -> Result<UdpSocket, SrtError> {
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(address),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        // The system caps the buffer. The listener takes the most it allows.
        let mut size = RECEIVE_BUFFER_BYTES;
        while let Err(error) =
            socket.set_recv_buffer_size(usize::try_from(size).unwrap_or_default())
        {
            if size <= MIN_RECEIVE_BUFFER_BYTES {
                tracing::debug!(%error, "SRT receive buffer left at what the system gives");
                break;
            }
            size /= 4;
        }
        socket.bind(&address.into())?;
        socket.set_nonblocking(true)?;
        Ok(UdpSocket::from_std(socket.into())?)
    }

    /// Takes publishers until the shutdown token is cancelled.
    pub async fn run(&mut self) -> Result<(), SrtError> {
        self.config.validate()?;
        let socket = match self.socket.take() {
            Some(socket) => socket,
            None => Self::bind(Self::address(&self.config)?)?,
        };
        let local_addr = socket.local_addr()?;
        tracing::info!("SRT server listening on srt://{local_addr}");

        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        let (admitted_tx, admitted_rx) = mpsc::unbounded_channel();
        let listener = Arc::new(Listener {
            socket: Arc::new(socket),
            handshake: HandshakeListener::new(&self.config, random_socket_id(0))?,
            passphrase: self.config.passphrase.clone(),
            epoch: Instant::now(),
            event_producer: self.event_producer.clone(),
            gop_num: self.gop_num,
            per_stream_max_bytes: self.per_stream_max_bytes,
            auth: self.auth.clone(),
            callbacks: Arc::clone(&self.callbacks),
            shutdown: self.shutdown_token.clone(),
            shutdown_grace_period: self.shutdown_grace_period,
            closed_tx,
            admitted_tx,
        });
        serve(listener, closed_rx, admitted_rx).await
    }
}

/// What every publisher of the listener is admitted by and publishes into.
struct Listener {
    socket: Arc<UdpSocket>,
    handshake: HandshakeListener,
    passphrase: Option<String>,
    /// Where the clock of the control packets starts.
    epoch: Instant,
    event_producer: StreamHubEventSender,
    gop_num: usize,
    per_stream_max_bytes: Option<usize>,
    auth: Option<Arc<dyn AuthCallback>>,
    callbacks: Arc<StreamEventCallbacks>,
    shutdown: CancellationToken,
    shutdown_grace_period: Duration,
    /// Says that the connection of a socket of the listener ended.
    closed_tx: mpsc::UnboundedSender<u32>,
    /// Says that a caller was answered, so that the one who asks again gets
    /// the same answer.
    admitted_tx: mpsc::UnboundedSender<Admission>,
}

impl Listener {
    /// Says whether a caller may publish: it is taken for the stream it asks
    /// for the way an RTMP publisher is, then its stream is registered with
    /// the hub.
    async fn admit(&self, verified: &VerifiedConclusion) -> Result<Publication, RejectReason> {
        let stream = &verified.stream_id;
        if stream.mode != SrtStreamMode::Publish {
            tracing::info!(
                peer = %verified.peer_addr,
                "an SRT caller asked to read a stream, which the listener does not serve"
            );
            return Err(ServerRejectReason::Unimplemented.into());
        }

        let generation_id = Uuid::new();
        let mut app_name = stream.key.app().to_string();
        let mut stream_name = stream.key.stream().to_string();
        let mut media_mode = RtmpStreamMode::Default;
        if let Some(auth) = &self.auth {
            let rewrite = auth
                .on_publish(
                    generation_id,
                    &app_name,
                    &stream_name,
                    stream.raw_query.as_deref(),
                )
                .await
                .map_err(|error| {
                    tracing::info!(
                        app = %app_name,
                        stream = %stream_name,
                        %error,
                        "SRT publisher was refused"
                    );
                    RejectReason::from(ServerRejectReason::Unauthorized)
                })?;
            if let Some(AuthPublishRewrite {
                app_name: rewritten_app,
                stream_name: rewritten_stream,
                media_mode: rewritten_mode,
            }) = rewrite
            {
                app_name = rewritten_app;
                stream_name = rewritten_stream;
                media_mode = rewritten_mode;
            }
        }

        let identifier = StreamIdentifier::Rtmp {
            app_name: app_name.clone(),
            stream_name: stream_name.clone(),
        };
        let query = stream.raw_query.clone();
        match self.register(generation_id, &identifier, verified).await {
            Ok(frames) => Ok(Publication {
                generation_id,
                app_name,
                stream_name,
                query,
                identifier,
                media_mode,
                frames,
            }),
            Err(reason) => {
                // What authenticating the publisher put in place comes down,
                // as its stream never started.
                if let Some(auth) = &self.auth {
                    auth.on_publish_rollback(
                        generation_id,
                        &app_name,
                        &stream_name,
                        query.as_deref(),
                    )
                    .await;
                }
                Err(reason)
            }
        }
    }

    /// Registers the stream with the hub and returns where its frames go.
    async fn register(
        &self,
        generation_id: Uuid,
        identifier: &StreamIdentifier,
        verified: &VerifiedConclusion,
    ) -> Result<FrameDataSender, RejectReason> {
        let (result_sender, result_receiver) = oneshot::channel();
        let handler = Arc::new(RtmpStreamHandler::new());
        let remote_addr = verified.peer_addr.to_string();
        send_event_with_backpressure_timeout(
            &self.event_producer,
            StreamHubEvent::Publish {
                identifier: identifier.clone(),
                info: PublisherInfo {
                    id: generation_id,
                    pub_type: PublishType::SrtPush,
                    pub_data_type: PubDataType::Frame,
                    notify_info: NotifyInfo {
                        request_url: format!("srt://{}", verified.stream_id.key),
                        remote_addr: remote_addr.clone(),
                    },
                },
                stream_handler: handler.clone(),
                result_sender,
            },
        )
        .await
        .map_err(|error| {
            tracing::error!(
                stream = %identifier,
                %error,
                "SRT publish event did not reach the stream hub"
            );
            RejectReason::from(ServerRejectReason::InternalServerError)
        })?;

        let result = match tokio::time::timeout(HUB_RESULT_TIMEOUT, result_receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(StreamHubError {
                value: StreamHubErrorValue::ResultReceiverDropped,
            }),
            Err(_) => Err(StreamHubError {
                value: StreamHubErrorValue::EventSendTimeout,
            }),
        };
        let (frames, _, statistics) = result.map_err(|error| {
            tracing::warn!(
                stream = %identifier,
                %error,
                "the stream hub did not take the stream of an SRT publisher"
            );
            let reason = match error.value {
                StreamHubErrorValue::Exists => ServerRejectReason::Conflict,
                _ => ServerRejectReason::InternalServerError,
            };
            RejectReason::from(reason)
        })?;
        let frames = frames.ok_or(RejectReason::from(ServerRejectReason::InternalServerError))?;
        handler.set_cache(SplitCache::new(
            self.gop_num,
            self.per_stream_max_bytes,
            statistics.clone(),
        ));
        if let Some(statistics) = statistics
            && let Err(error) = statistics.send(StatisticData::Publisher {
                id: generation_id,
                remote_addr,
                start_time: chrono::Local::now(),
            })
        {
            tracing::error!("send statistic_publisher err: {error}");
        }
        Ok(frames)
    }

    /// Tells a caller that it cannot publish, and returns what it was told.
    async fn reject(&self, verified: &VerifiedConclusion, reason: RejectReason) -> Bytes {
        let rejection = self
            .handshake
            .build_rejection(
                &verified.req_info,
                verified.peer_addr,
                elapsed_us(self.epoch),
                reason,
            )
            .to_bytes();
        let _ = self.socket.send_to(&rejection, verified.peer_addr).await;
        rejection
    }

    /// Takes the stream out of the hub and tells the one who authenticated
    /// the publisher that it stopped.
    async fn end(&self, publication: &Publication) {
        if let Err(error) = send_event_with_backpressure_timeout(
            &self.event_producer,
            StreamHubEvent::UnPublish {
                identifier: publication.identifier.clone(),
                generation_id: publication.generation_id,
            },
        )
        .await
        {
            tracing::error!(
                stream = %publication.identifier,
                %error,
                "SRT unpublish event did not reach the stream hub"
            );
        }
        if let Some(auth) = &self.auth {
            auth.on_unpublish(
                publication.generation_id,
                &publication.app_name,
                &publication.stream_name,
                publication.query.as_deref(),
            )
            .await;
        }
        if let Some(callback) = &self.callbacks.on_publisher_stop {
            callback();
        }
    }
}

/// A stream the hub carries on behalf of an SRT publisher.
struct Publication {
    generation_id: Uuid,
    app_name: String,
    stream_name: String,
    query: Option<String>,
    /// The stream as the hub names it.
    identifier: StreamIdentifier,
    media_mode: RtmpStreamMode,
    /// Where the frames of the publisher go.
    frames: FrameDataSender,
}

/// Where the packets of an established session go.
struct SessionRoute {
    peer_addr: SocketAddr,
    inbound_tx: mpsc::Sender<(Instant, SrtPacket)>,
    close_notify: Arc<Notify>,
}

/// The answer a caller got to the conclusion of its handshake.
struct CachedAnswer {
    at: Instant,
    /// The socket the answer gave the caller, if it may publish.
    local_sockid: Option<u32>,
    response: Bytes,
}

impl CachedAnswer {
    /// Whether a caller that asks again still gets this answer.
    fn stands(&self, now: Instant, sessions: &HashMap<u32, SessionRoute>) -> bool {
        now.saturating_duration_since(self.at) < ANSWER_TTL
            && self
                .local_sockid
                .is_none_or(|local_sockid| sessions.contains_key(&local_sockid))
    }
}

/// What the task of a caller reports once the listener answered it.
enum Admission {
    /// The caller publishes. Its answer is kept for a caller that asks again.
    Accepted {
        caller: Caller,
        local_sockid: u32,
        response: Bytes,
    },
    /// The caller may not publish. Its route goes, and its answer is kept as
    /// well: asking the authenticator again is not free.
    Rejected {
        caller: Caller,
        local_sockid: u32,
        response: Bytes,
    },
}

/// Takes the datagrams of the socket until the listener shuts down.
async fn serve(
    listener: Arc<Listener>,
    mut closed_rx: mpsc::UnboundedReceiver<u32>,
    mut admitted_rx: mpsc::UnboundedReceiver<Admission>,
) -> Result<(), SrtError> {
    let listener_sockid = listener.handshake.listener_socket_id();
    let mut sessions: HashMap<u32, SessionRoute> = HashMap::new();
    let mut answers: HashMap<Caller, CachedAnswer> = HashMap::new();
    let mut admitting: HashSet<Caller> = HashSet::new();
    let mut publishers = JoinSet::new();
    let mut datagram = vec![0u8; DATAGRAM_BYTES];
    let mut swept_at = Instant::now();

    loop {
        settle(
            &mut sessions,
            &mut answers,
            &mut admitting,
            &mut closed_rx,
            &mut admitted_rx,
        );
        tokio::select! {
            biased;
            () = listener.shutdown.cancelled() => break,
            _ = closed_rx.recv() => {},
            _ = admitted_rx.recv() => {},
            received = listener.socket.recv_from(&mut datagram) => {
                let (len, peer_addr) = match received {
                    Ok(received) => received,
                    Err(error) => {
                        tracing::debug!(%error, "SRT datagram could not be read");
                        tokio::time::sleep(READ_ERROR_PAUSE).await;
                        continue;
                    }
                };
                let Ok(dest_sockid) = SrtPacket::peek_dest_sockid(&datagram[..len]) else {
                    continue;
                };
                let now = Instant::now();

                // The traffic of an established session.
                if dest_sockid != 0 && dest_sockid != listener_sockid {
                    if let Some(route) = sessions.get(&dest_sockid)
                        && route.peer_addr == peer_addr
                        && let Ok(packet) = SrtPacket::parse_with_addr_family(
                            &Bytes::copy_from_slice(&datagram[..len]),
                            Some(peer_addr.is_ipv6()),
                        )
                        && let Err(TrySendError::Closed(_)) =
                            route.inbound_tx.try_send((now, packet))
                    {
                        sessions.remove(&dest_sockid);
                    }
                    continue;
                }

                // A handshake.
                let Ok(SrtPacket::Control(control)) = SrtPacket::parse_with_addr_family(
                    &Bytes::copy_from_slice(&datagram[..len]),
                    Some(peer_addr.is_ipv6()),
                ) else {
                    continue;
                };
                let ControlType::Handshake(request) = &control.control_type else {
                    continue;
                };
                if now.saturating_duration_since(swept_at) >= ANSWER_SWEEP_INTERVAL {
                    answers.retain(|_, answer| answer.stands(now, &sessions));
                    swept_at = now;
                }
                let caller: Caller = (peer_addr, request.socket_id);
                if request.shake_type == ShakeType::Conclusion {
                    // A caller that asks again lost the answer.
                    if let Some(answer) = answers.get(&caller) {
                        if answer.stands(now, &sessions) {
                            let _ = listener.socket.send_to(&answer.response, peer_addr).await;
                            continue;
                        }
                        answers.remove(&caller);
                    }
                    if admitting.contains(&caller) {
                        continue;
                    }
                }

                let step = listener.handshake.handle_handshake(
                    request,
                    peer_addr,
                    elapsed_us(listener.epoch),
                    cookie_bucket(),
                );
                match step {
                    Ok(ListenerHandshakeStep::SendPacket(response)) => {
                        let _ = listener.socket.send_to(&response.to_bytes(), peer_addr).await;
                    }
                    Ok(ListenerHandshakeStep::ConclusionVerified(verified)) => {
                        if admitting.len() >= MAX_ADMITTING {
                            listener
                                .reject(verified.as_ref(), ServerRejectReason::Overload.into())
                                .await;
                            continue;
                        }
                        // The route goes in before the answer, as the first
                        // packets of a publisher on the same host can arrive
                        // before the task that answers it runs.
                        let local_sockid = allocate_local_sockid(listener_sockid, &sessions);
                        let (inbound_tx, inbound_rx) = mpsc::channel(SESSION_INBOUND_CAPACITY);
                        let close_notify = Arc::new(Notify::new());
                        sessions.insert(
                            local_sockid,
                            SessionRoute {
                                peer_addr,
                                inbound_tx,
                                close_notify: Arc::clone(&close_notify),
                            },
                        );
                        admitting.insert(caller);
                        publishers.spawn(serve_publisher(PendingPublisher {
                            listener: Arc::clone(&listener),
                            verified,
                            local_sockid,
                            inbound_rx,
                            close_notify,
                        }));
                    }
                    // A handshake that does not hold up, such as a conclusion
                    // with a cookie that was not minted for the caller.
                    Err(error) => {
                        tracing::debug!(%error, %peer_addr, "SRT handshake set aside");
                    }
                }
            }
        }
    }

    // The tasks end on their own: each closes the connection of its publisher
    // and takes its stream out of the hub.
    for route in sessions.values() {
        route.close_notify.notify_waiters();
    }
    drop(sessions);
    let stopped = async { while publishers.join_next().await.is_some() {} };
    if tokio::time::timeout(listener.shutdown_grace_period, stopped)
        .await
        .is_err()
    {
        tracing::warn!(
            "SRT publishers did not stop within the shutdown grace period; aborting them"
        );
        publishers.abort_all();
        while publishers.join_next().await.is_some() {}
    }
    tracing::info!("SRT server shutdown complete");
    Ok(())
}

/// Applies what the connections and the tasks that answer callers reported
/// since the last time.
fn settle(
    sessions: &mut HashMap<u32, SessionRoute>,
    answers: &mut HashMap<Caller, CachedAnswer>,
    admitting: &mut HashSet<Caller>,
    closed: &mut mpsc::UnboundedReceiver<u32>,
    admitted: &mut mpsc::UnboundedReceiver<Admission>,
) {
    while let Ok(local_sockid) = closed.try_recv() {
        sessions.remove(&local_sockid);
    }
    while let Ok(admission) = admitted.try_recv() {
        match admission {
            Admission::Accepted {
                caller,
                local_sockid,
                response,
            } => {
                admitting.remove(&caller);
                answers.insert(
                    caller,
                    CachedAnswer {
                        at: Instant::now(),
                        local_sockid: Some(local_sockid),
                        response,
                    },
                );
            }
            Admission::Rejected {
                caller,
                local_sockid,
                response,
            } => {
                admitting.remove(&caller);
                sessions.remove(&local_sockid);
                answers.insert(
                    caller,
                    CachedAnswer {
                        at: Instant::now(),
                        local_sockid: None,
                        response,
                    },
                );
            }
        }
    }
}

/// A caller that completed its handshake and waits for the listener to say
/// whether it may publish.
struct PendingPublisher {
    listener: Arc<Listener>,
    verified: Box<VerifiedConclusion>,
    /// The socket the listener answers the caller on.
    local_sockid: u32,
    inbound_rx: mpsc::Receiver<(Instant, SrtPacket)>,
    close_notify: Arc<Notify>,
}

/// Admits the caller, then publishes what it sends until it stops.
async fn serve_publisher(pending: PendingPublisher) {
    let PendingPublisher {
        listener,
        verified,
        local_sockid,
        inbound_rx,
        close_notify,
    } = pending;
    let caller: Caller = (verified.peer_addr, verified.req_info.socket_id);
    let publication = match listener.admit(verified.as_ref()).await {
        Ok(publication) => publication,
        Err(reason) => {
            let response = listener.reject(verified.as_ref(), reason).await;
            let _ = listener.admitted_tx.send(Admission::Rejected {
                caller,
                local_sockid,
                response,
            });
            return;
        }
    };
    let (answer, session) = verified.accept(local_sockid, elapsed_us(listener.epoch));
    let answer = answer.to_bytes();
    let _ = listener.socket.send_to(&answer, session.peer_addr).await;
    let _ = listener.admitted_tx.send(Admission::Accepted {
        caller,
        local_sockid,
        response: answer,
    });
    if let Some(callback) = &listener.callbacks.on_publisher_start {
        callback();
    }

    let mut conn = SrtConnection::spawn(
        Arc::clone(&listener.socket),
        session,
        listener.passphrase.clone(),
        inbound_rx,
        close_notify,
        Some(listener.closed_tx.clone()),
    );
    relay(&mut conn, &publication, &listener).await;
    conn.close().await;
    listener.end(&publication).await;
}

/// Hands what the publisher sends to the hub, until the publisher stops, the
/// hub stops taking its frames, or the listener shuts down.
async fn relay(conn: &mut SrtConnection, publication: &Publication, listener: &Listener) {
    let mut clock = PayloadClock::default();
    let mut publisher = SrtPublisher::default();
    let mut batch = Vec::new();
    loop {
        let (time_us, chunk) = tokio::select! {
            () = listener.shutdown.cancelled() => break,
            chunk = conn.recv_data() => match chunk {
                Some(chunk) => chunk,
                None => break,
            },
        };
        publisher.push(clock.extend(time_us), &chunk, &mut batch);
        if !forward(&publication.frames, publication, &mut batch) {
            break;
        }
    }
    publisher.flush(clock.now(), &mut batch);
    forward(&publication.frames, publication, &mut batch);
}

/// Passes frames to the hub, in the media the room asks for. Returns whether
/// the hub still takes them.
fn forward(
    frames: &FrameDataSender,
    publication: &Publication,
    batch: &mut Vec<FrameData>,
) -> bool {
    let mut dropped = 0usize;
    let mut open = true;
    for frame in batch.drain(..) {
        if !takes(publication.media_mode, &frame) {
            continue;
        }
        match frames.try_send(frame) {
            Ok(()) => {}
            // A live stream drops what the hub is too far behind to take
            // rather than wait for it.
            Err(FrameTrySendError::Full(_)) => dropped += 1,
            Err(FrameTrySendError::Closed(_)) => {
                open = false;
                break;
            }
        }
    }
    if dropped > 0 {
        tracing::warn!(
            stream = %publication.identifier,
            dropped,
            "SRT frames dropped because the stream hub was behind"
        );
    }
    open
}

/// Whether a frame goes out in the media the room asks for.
fn takes(media_mode: RtmpStreamMode, frame: &FrameData) -> bool {
    !matches!(
        (media_mode, frame),
        (RtmpStreamMode::VideoOnly, FrameData::Audio { .. })
            | (RtmpStreamMode::AudioOnly, FrameData::Video { .. })
    )
}

/// The times a publisher stamps its payloads with, in microseconds, which
/// come around after 71 minutes.
#[derive(Default)]
struct PayloadClock {
    last: Option<u32>,
    /// What the wraps of the times added up to.
    wraps: u64,
}

impl PayloadClock {
    /// The time a payload states, carried past the wraps.
    fn extend(&mut self, time_us: u32) -> u64 {
        // A publisher stamps its payloads in order, so a time behind the
        // last one is the clock coming around.
        if let Some(last) = self.last
            && time_us < last
        {
            self.wraps += 1 << 32;
        }
        self.last = Some(time_us);
        self.wraps + u64::from(time_us)
    }

    /// The time of the last payload.
    fn now(&self) -> u64 {
        self.wraps + u64::from(self.last.unwrap_or_default())
    }
}

/// A socket of the listener that no session goes by.
fn allocate_local_sockid(reserved: u32, sessions: &HashMap<u32, SessionRoute>) -> u32 {
    std::iter::repeat_with(|| random_socket_id(reserved))
        .find(|local_sockid| !sessions.contains_key(local_sockid))
        .unwrap_or_default()
}

/// The microseconds since the listener started, as the clock of SRT counts
/// them.
fn elapsed_us(epoch: Instant) -> u32 {
    let micros = epoch.elapsed().as_micros();
    u32::try_from(micros % (u128::from(u32::MAX) + 1)).unwrap_or_default()
}

/// The minute the cookies of a handshake are minted for.
fn cookie_bucket() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
}

#[cfg(test)]
mod tests {
    // The trait the stand-in answers to speaks in async terms; its answers
    // only keep a record.
    #![allow(clippy::unused_async)]
    use super::*;
    use crate::flv::define::avc_packet_type;
    use crate::rtmp::auth::PublishAuthError;
    use crate::srt::crypto::KeySize;
    use crate::streamhub::StreamsHub;
    use crate::streamhub::define::{
        BroadcastEvent, FrameDataReceiver, SubDataType, SubscribeType, SubscriberInfo,
    };
    use async_trait::async_trait;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::broadcast;

    /// What ffmpeg's muxer writes for a 320x240 picture in H.264 and AAC.
    const TRANSPORT_STREAM: &[u8] = include_bytes!("../../tests/data/publish_h264_aac.ts");
    /// The payload size SRT negotiates for a path over IPv4.
    const PAYLOAD: usize = 1316;
    /// The latency the listener and the callers of a test agree on.
    const LATENCY_MS: u16 = 40;
    /// What a test waits for the listener to do.
    const TIMEOUT: Duration = Duration::from_secs(10);

    /// Answers publishers as a test says, and remembers what they asked for.
    #[derive(Default)]
    struct Authenticator {
        admits: bool,
        /// Answers with other identifiers for the stream, the way the key of
        /// a room does.
        rewrites: bool,
        media_mode: RtmpStreamMode,
        asked: Mutex<Vec<(String, String, Option<String>)>>,
        unpublished: Mutex<Vec<(String, String)>>,
        rolled_back: AtomicUsize,
    }

    impl Authenticator {
        fn admitting() -> Self {
            Self {
                admits: true,
                ..Self::default()
            }
        }

        /// What the publishers asked for, as the application, the stream and
        /// the query.
        fn asked(&self) -> Vec<(String, String, Option<String>)> {
            self.asked
                .lock()
                .expect("the record of what was asked is free")
                .clone()
        }

        /// The streams the publishers that stopped were registered under.
        fn unpublished(&self) -> Vec<(String, String)> {
            self.unpublished
                .lock()
                .expect("the record of what stopped is free")
                .clone()
        }

        /// Waits until `count` publishers stopped.
        async fn stopped(&self, count: usize) {
            let waiting = async {
                while self.unpublished().len() < count {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(TIMEOUT, waiting)
                .await
                .expect("the publishers stop");
        }
    }

    #[async_trait]
    impl AuthCallback for Authenticator {
        async fn on_publish(
            &self,
            _generation_id: Uuid,
            app_name: &str,
            stream_name: &str,
            query: Option<&str>,
        ) -> Result<Option<AuthPublishRewrite>, Box<dyn std::error::Error + Send + Sync>> {
            self.asked
                .lock()
                .expect("the record of what was asked is free")
                .push((
                    app_name.to_owned(),
                    stream_name.to_owned(),
                    query.map(str::to_owned),
                ));
            if !self.admits {
                return Err(PublishAuthError::new("the key was refused").into());
            }
            Ok(self.rewrites.then(|| AuthPublishRewrite {
                app_name: "room".to_owned(),
                stream_name: "media".to_owned(),
                media_mode: self.media_mode,
            }))
        }

        async fn on_play(
            &self,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Err("no one reads a stream over SRT".into())
        }

        async fn on_unpublish(
            &self,
            _generation_id: Uuid,
            app_name: &str,
            stream_name: &str,
            _query: Option<&str>,
        ) {
            self.unpublished
                .lock()
                .expect("the record of what stopped is free")
                .push((app_name.to_owned(), stream_name.to_owned()));
        }

        async fn on_publish_rollback(
            &self,
            _generation_id: Uuid,
            _app_name: &str,
            _stream_name: &str,
            _query: Option<&str>,
        ) {
            self.rolled_back.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A listener on a socket of its own, with the hub its publishers go to.
    struct Harness {
        address: SocketAddr,
        events: StreamHubEventSender,
        hub_events: broadcast::Receiver<BroadcastEvent>,
        shutdown: CancellationToken,
        server: tokio::task::JoinHandle<Result<(), SrtError>>,
        started: Arc<AtomicUsize>,
        stopped: Arc<AtomicUsize>,
    }

    impl Harness {
        async fn start(config: SrtConfig, auth: Option<Arc<Authenticator>>) -> Self {
            let socket = SrtServer::bind("127.0.0.1:0".parse().expect("an address of loopback"))
                .expect("the listener binds its socket");
            let address = socket
                .local_addr()
                .expect("the socket says where it listens");
            let (event_sender, event_receiver) = mpsc::channel(64);
            let mut hub = StreamsHub::new(event_sender.clone(), event_receiver);
            let hub_events = hub.get_client_event_consumer();
            tokio::spawn(async move {
                let _ = hub.run().await;
            });

            let started = Arc::new(AtomicUsize::new(0));
            let stopped = Arc::new(AtomicUsize::new(0));
            let counting = |counter: &Arc<AtomicUsize>| {
                let counter = Arc::clone(counter);
                Arc::new(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                })
            };
            let auth = auth.map(|auth| auth as Arc<dyn AuthCallback>);
            let server = SrtServer::new(config, event_sender.clone(), 2, auth, None)
                .with_socket(socket)
                .with_callbacks(StreamEventCallbacks {
                    on_publisher_start: Some(counting(&started)),
                    on_publisher_stop: Some(counting(&stopped)),
                    ..StreamEventCallbacks::default()
                });
            let shutdown = server.shutdown_token();
            let server = tokio::spawn(async move {
                let mut server = server;
                server.run().await
            });
            Self {
                address,
                events: event_sender,
                hub_events,
                shutdown,
                server,
                started,
                stopped,
            }
        }

        /// Waits until the hub says a stream was published, and returns which
        /// stream it is and how.
        async fn published(&mut self) -> (StreamIdentifier, PublishType) {
            loop {
                let event = tokio::time::timeout(TIMEOUT, self.hub_events.recv())
                    .await
                    .expect("the hub says a stream was published")
                    .expect("the hub is there");
                if let BroadcastEvent::Publish {
                    identifier,
                    pub_type,
                    ..
                } = event
                {
                    return (identifier, pub_type);
                }
            }
        }

        /// Reads what the hub hands a viewer of a stream.
        async fn view(&self, app_name: &str, stream_name: &str) -> Viewer {
            let (result_sender, result_receiver) = oneshot::channel();
            self.events
                .send(StreamHubEvent::Subscribe {
                    identifier: StreamIdentifier::Rtmp {
                        app_name: app_name.to_owned(),
                        stream_name: stream_name.to_owned(),
                    },
                    info: SubscriberInfo {
                        id: Uuid::new(),
                        sub_type: SubscribeType::RtmpRemux2HttpFlv,
                        notify_info: NotifyInfo {
                            request_url: "http://viewer/live".to_owned(),
                            remote_addr: "127.0.0.1:0".to_owned(),
                        },
                        sub_data_type: SubDataType::Frame,
                    },
                    result_sender,
                })
                .await
                .expect("the hub takes events");
            let (receiver, _) = result_receiver
                .await
                .expect("the hub answers")
                .expect("the viewer is taken to the stream");
            Viewer {
                frames: receiver.frame_receiver.expect("a viewer of frames"),
            }
        }

        /// Publishes a stream into the hub the way another server would, so
        /// that it is there already.
        async fn occupy(&self, app_name: &str, stream_name: &str) -> FrameDataSender {
            let (result_sender, result_receiver) = oneshot::channel();
            self.events
                .send(StreamHubEvent::Publish {
                    identifier: StreamIdentifier::Rtmp {
                        app_name: app_name.to_owned(),
                        stream_name: stream_name.to_owned(),
                    },
                    info: PublisherInfo {
                        id: Uuid::new(),
                        pub_type: PublishType::RtmpPush,
                        pub_data_type: PubDataType::Frame,
                        notify_info: NotifyInfo {
                            request_url: "rtmp://other/live".to_owned(),
                            remote_addr: "127.0.0.1:0".to_owned(),
                        },
                    },
                    stream_handler: Arc::new(RtmpStreamHandler::new()),
                    result_sender,
                })
                .await
                .expect("the hub takes events");
            let (frames, _, _) = result_receiver
                .await
                .expect("the hub answers")
                .expect("the hub takes the stream");
            frames.expect("the publisher sends frames")
        }

        /// Stops the listener and waits until it came down.
        async fn stop(self) {
            self.shutdown.cancel();
            let stopped = tokio::time::timeout(TIMEOUT, self.server)
                .await
                .expect("the listener stops in time");
            stopped
                .expect("the task of the listener joins")
                .expect("the listener stops cleanly");
        }
    }

    /// A viewer reading what the hub hands out for a stream.
    struct Viewer {
        frames: FrameDataReceiver,
    }

    impl Viewer {
        /// Reads until the stream goes quiet, and returns what came.
        async fn drain(&mut self) -> Vec<FrameData> {
            let mut frames = Vec::new();
            while let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(750), self.frames.recv()).await
            {
                frames.push(frame);
            }
            frames
        }
    }

    fn configuration() -> SrtConfig {
        SrtConfig {
            latency_ms: LATENCY_MS,
            ..SrtConfig::default()
        }
    }

    /// Connects to the listener as a publisher, unless the handshake fails.
    async fn dial(
        harness: &Harness,
        stream_id: &str,
        passphrase: Option<(String, KeySize)>,
    ) -> Result<SrtConnection, SrtError> {
        SrtConnection::connect(
            harness.address,
            LATENCY_MS,
            Some(stream_id.to_owned()),
            passphrase,
        )
        .await
    }

    /// Connects to the listener as a publisher that is taken.
    async fn connect(harness: &Harness, stream_id: &str) -> SrtConnection {
        dial(harness, stream_id, None)
            .await
            .expect("the handshake completes")
    }

    /// Sends a transport stream the way a publisher does, in the payloads
    /// SRT negotiates.
    async fn send_stream(conn: &SrtConnection, transport_stream: &[u8]) {
        for (index, chunk) in transport_stream.chunks(PAYLOAD).enumerate() {
            let time_us = u32::try_from(index).unwrap_or_default() * 30_000;
            conn.send_data(time_us, Bytes::copy_from_slice(chunk))
                .await
                .expect("the publisher sends");
        }
    }

    /// How many frames of a stream a kind names.
    fn count(frames: &[FrameData], is_kind: fn(&FrameData) -> bool) -> usize {
        frames.iter().filter(|frame| is_kind(frame)).count()
    }

    fn is_metadata(frame: &FrameData) -> bool {
        matches!(frame, FrameData::MetaData { .. })
    }

    fn is_sound(frame: &FrameData) -> bool {
        matches!(frame, FrameData::Audio { .. })
    }

    /// A video tag that carries a picture, rather than the sequence header.
    fn is_picture(frame: &FrameData) -> bool {
        matches!(frame, FrameData::Video { data, .. } if data[1] == avc_packet_type::AVC_NALU)
    }

    fn is_sequence_header(frame: &FrameData) -> bool {
        matches!(frame, FrameData::Video { data, .. } if data[1] == avc_packet_type::AVC_SEQHDR)
    }

    /// What a viewer reads when the fixture went through: the metadata of the
    /// stream, a sequence header for its pictures and one for its sound,
    /// eighteen pictures and the sound under them.
    fn assert_the_whole_stream(frames: &[FrameData]) {
        assert_eq!(count(frames, is_metadata), 1, "{frames:?}");
        assert_eq!(count(frames, is_sequence_header), 1, "{frames:?}");
        assert_eq!(count(frames, is_picture), 18, "{frames:?}");
        // 53 frames of sound and the sequence header in front of them.
        assert_eq!(count(frames, is_sound), 54, "{frames:?}");
    }

    #[tokio::test]
    async fn a_publisher_is_admitted_and_its_stream_reaches_the_hub() {
        let auth = Arc::new(Authenticator {
            rewrites: true,
            ..Authenticator::admitting()
        });
        let mut harness = Harness::start(configuration(), Some(Arc::clone(&auth))).await;
        let conn = connect(&harness, "#!::r=app/stream,m=publish,s=secret").await;

        let (identifier, pub_type) = harness.published().await;
        assert!(
            matches!(&identifier, StreamIdentifier::Rtmp { app_name, stream_name }
                if app_name == "room" && stream_name == "media"),
            "{identifier:?}"
        );
        assert_eq!(pub_type, PublishType::SrtPush);
        // The secret of the StreamID is the token of the key.
        assert_eq!(
            auth.asked(),
            [(
                "app".to_owned(),
                "stream".to_owned(),
                Some("token=secret".to_owned())
            )]
        );
        assert_eq!(harness.started.load(Ordering::SeqCst), 1);
        assert_eq!(harness.stopped.load(Ordering::SeqCst), 0);

        let mut viewer = harness.view("room", "media").await;
        send_stream(&conn, TRANSPORT_STREAM).await;
        drop(conn);
        auth.stopped(1).await;

        assert_the_whole_stream(&viewer.drain().await);
        assert_eq!(
            auth.unpublished(),
            [("room".to_owned(), "media".to_owned())],
            "the stream comes down under the identifiers it was registered with"
        );
        assert_eq!(harness.stopped.load(Ordering::SeqCst), 1);
        harness.stop().await;
    }

    #[tokio::test]
    async fn a_caller_the_authenticator_refuses_is_refused() {
        let auth = Arc::new(Authenticator::default());
        let harness = Harness::start(configuration(), Some(Arc::clone(&auth))).await;

        let reason = dial(&harness, "#!::r=app/stream,m=publish", None)
            .await
            .err()
            .expect("the caller is refused");
        assert!(
            matches!(
                reason,
                SrtError::HandshakeRejected(RejectReason::Server(ServerRejectReason::Unauthorized))
            ),
            "{reason}"
        );
        assert_eq!(
            auth.rolled_back.load(Ordering::SeqCst),
            0,
            "nothing was put in place to roll back"
        );
        assert_eq!(harness.started.load(Ordering::SeqCst), 0);
        harness.stop().await;
    }

    #[tokio::test]
    async fn a_caller_that_asks_to_read_a_stream_is_refused() {
        let auth = Arc::new(Authenticator::admitting());
        let harness = Harness::start(configuration(), Some(Arc::clone(&auth))).await;

        let reason = dial(&harness, "#!::r=room/media,m=request", None)
            .await
            .err()
            .expect("the caller is refused");
        assert!(
            matches!(
                reason,
                SrtError::HandshakeRejected(RejectReason::Server(
                    ServerRejectReason::Unimplemented
                ))
            ),
            "{reason}"
        );
        assert!(
            auth.asked().is_empty(),
            "no one asks the authenticator about a viewer"
        );
        harness.stop().await;
    }

    #[tokio::test]
    async fn a_stream_the_hub_already_carries_is_refused() {
        let auth = Arc::new(Authenticator::admitting());
        let harness = Harness::start(configuration(), Some(Arc::clone(&auth))).await;
        let _other_publisher = harness.occupy("room", "media").await;

        let reason = dial(&harness, "#!::r=room/media,m=publish", None)
            .await
            .err()
            .expect("the caller is refused");
        assert!(
            matches!(
                reason,
                SrtError::HandshakeRejected(RejectReason::Server(ServerRejectReason::Conflict))
            ),
            "{reason}"
        );
        assert_eq!(
            auth.rolled_back.load(Ordering::SeqCst),
            1,
            "what authenticating the caller put in place comes down"
        );
        assert_eq!(harness.started.load(Ordering::SeqCst), 0);
        harness.stop().await;
    }

    #[tokio::test]
    async fn a_room_that_takes_pictures_only_gets_no_sound() {
        let auth = Arc::new(Authenticator {
            rewrites: true,
            media_mode: RtmpStreamMode::VideoOnly,
            ..Authenticator::admitting()
        });
        let mut harness = Harness::start(configuration(), Some(Arc::clone(&auth))).await;
        let conn = connect(&harness, "#!::r=app/stream,m=publish").await;
        let _ = harness.published().await;

        let mut viewer = harness.view("room", "media").await;
        send_stream(&conn, TRANSPORT_STREAM).await;
        drop(conn);
        auth.stopped(1).await;

        let frames = viewer.drain().await;
        assert_eq!(count(&frames, is_sound), 0, "{frames:?}");
        assert_eq!(count(&frames, is_sequence_header), 1, "{frames:?}");
        assert_eq!(count(&frames, is_picture), 18, "{frames:?}");
        harness.stop().await;
    }

    #[tokio::test]
    async fn what_a_publisher_encrypts_reaches_the_hub() {
        const PASSPHRASE: &str = "a-passphrase-of-ten-plus-bytes";
        let auth = Arc::new(Authenticator::admitting());
        let config = SrtConfig {
            passphrase: Some(PASSPHRASE.to_owned()),
            ..configuration()
        };
        let mut harness = Harness::start(config, Some(Arc::clone(&auth))).await;
        // A publisher that does not know the passphrase is refused.
        assert!(
            dial(&harness, "#!::r=app/stream,m=publish", None)
                .await
                .is_err()
        );

        let conn = dial(
            &harness,
            "#!::r=app/stream,m=publish",
            Some((PASSPHRASE.to_owned(), KeySize::Aes128)),
        )
        .await
        .expect("the handshake completes");
        let _ = harness.published().await;
        let mut viewer = harness.view("app", "stream").await;
        send_stream(&conn, TRANSPORT_STREAM).await;
        drop(conn);
        auth.stopped(1).await;

        assert_the_whole_stream(&viewer.drain().await);
        harness.stop().await;
    }

    #[tokio::test]
    async fn without_an_authenticator_a_publisher_publishes_under_the_name_it_asked_for() {
        let mut harness = Harness::start(configuration(), None).await;
        let conn = connect(&harness, "#!::r=room/media,m=publish").await;
        let (identifier, pub_type) = harness.published().await;
        assert!(
            matches!(&identifier, StreamIdentifier::Rtmp { app_name, stream_name }
                if app_name == "room" && stream_name == "media"),
            "{identifier:?}"
        );
        assert_eq!(pub_type, PublishType::SrtPush);
        drop(conn);
        harness.stop().await;
    }

    #[tokio::test]
    async fn the_listener_stops_its_publishers_when_it_shuts_down() {
        let auth = Arc::new(Authenticator::admitting());
        let mut harness = Harness::start(configuration(), Some(Arc::clone(&auth))).await;
        let conn = connect(&harness, "#!::r=app/stream,m=publish").await;
        let _ = harness.published().await;
        send_stream(&conn, TRANSPORT_STREAM).await;

        harness.shutdown.cancel();
        let stopped = tokio::time::timeout(TIMEOUT, harness.server)
            .await
            .expect("the listener stops in time");
        stopped
            .expect("the task of the listener joins")
            .expect("the listener stops cleanly");
        assert_eq!(
            auth.unpublished(),
            [("app".to_owned(), "stream".to_owned())],
            "the publisher that was on is taken out of the hub"
        );
        assert_eq!(harness.stopped.load(Ordering::SeqCst), 1);
        drop(conn);
    }

    #[test]
    fn the_clock_of_payloads_carries_past_its_wrap() {
        let mut clock = PayloadClock::default();
        assert_eq!(clock.extend(1_000), 1_000);
        assert_eq!(clock.extend(u32::MAX - 10), u64::from(u32::MAX - 10));
        assert_eq!(
            clock.extend(5),
            u64::from(u32::MAX) + 6,
            "the clock came around"
        );
        assert_eq!(clock.now(), u64::from(u32::MAX) + 6);
        assert_eq!(clock.extend(7), u64::from(u32::MAX) + 8);
    }
}
