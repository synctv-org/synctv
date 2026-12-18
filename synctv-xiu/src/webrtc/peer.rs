use std::{
    borrow::Cow,
    collections::VecDeque,
    future::Future,
    io::Cursor,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use parking_lot::Mutex;
use rtc::{
    interceptor::Registry,
    media_stream::MediaStreamTrack,
    peer_connection::{
        configuration::{
            interceptor_registry::register_default_interceptors, media_engine::MediaEngine,
            setting_engine::SettingEngineBuilder,
        },
        transport::RTCDtlsRole,
    },
    rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication,
    rtp::packet::Packet,
    rtp_transceiver::{
        RTCRtpTransceiverDirection, RTCRtpTransceiverInit,
        rtp_sender::{
            RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
            RTCRtpEncodingParameters, RTCRtpHeaderExtensionCapability, RtpCodecKind,
        },
    },
    shared::marshal::{Marshal, MarshalSize, Unmarshal},
};
use sdp::description::session::{
    ATTR_KEY_INACTIVE, ATTR_KEY_RECV_ONLY, ATTR_KEY_SEND_ONLY, ATTR_KEY_SEND_RECV,
    SessionDescription,
};
use synctv_common::ssrf::SsrfGuard;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use webrtc::{
    media_stream::{
        track_local::{TrackLocal, static_rtp::TrackLocalStaticRTP},
        track_remote::{TrackRemote, TrackRemoteEvent},
    },
    peer_connection::{
        PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfiguration,
        RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState, RTCIceServer,
        RTCPeerConnectionState, RTCSessionDescription,
    },
    rtp_transceiver::RtpSender,
};

use crate::{
    rtmp::auth::RtmpStreamMode,
    streamhub::{
        PacketStart,
        define::{
            FrameData, FrameDataSender, MediaInfo, PacketData, PacketDataReceiver,
            PacketDataSender, VideoCodecType,
        },
        utils::Uuid,
    },
};

use super::{
    bridge::RtpBridge,
    media::{TrackFrameEncoder, sprop_parameter_sets},
    packetizer::VideoCodec,
};

const MIME_TYPE_H264: &str = "video/H264";
const MIME_TYPE_H265: &str = "video/H265";
const MIME_TYPE_AV1: &str = "video/AV1";
const MIME_TYPE_OPUS: &str = "audio/opus";
const H264_BRIDGE_FMTP: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f";
const OPUS_BRIDGE_FMTP: &str = "minptime=10;useinbandfec=1";
const PLI_INTERVAL: Duration = Duration::from_secs(3);
/// How long after the first request for a keyframe the second one goes out. The publisher
/// may still be completing its handshake when the connection reports connected on this side.
const KEYFRAME_REQUEST_REPEAT: Duration = Duration::from_millis(200);
const FRAME_SEND_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
pub struct WebRtcIceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

impl std::fmt::Debug for WebRtcIceServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebRtcIceServer")
            .field("urls", &self.urls)
            .field("username", &self.username)
            .field("credential", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct WebRtcConfig {
    pub ice_servers: Vec<WebRtcIceServer>,
    /// The addresses the media sessions listen on. Empty listens on every
    /// interface that can carry media.
    pub listen_ips: Vec<IpAddr>,
    /// The address a session states in place of the addresses it listens on,
    /// for a node that a 1:1 NAT puts behind another address.
    pub advertise_ip: Option<IpAddr>,
    pub ice_gathering_timeout: Duration,
    pub max_sdp_bytes: usize,
    pub ssrf_guard: SsrfGuard,
}

impl Default for WebRtcConfig {
    fn default() -> Self {
        Self {
            ice_servers: Vec::new(),
            listen_ips: Vec::new(),
            advertise_ip: None,
            ice_gathering_timeout: Duration::from_secs(10),
            max_sdp_bytes: 256 * 1024,
            ssrf_guard: SsrfGuard::strict_policy(),
        }
    }
}

impl WebRtcConfig {
    /// The UDP sockets a media session binds.
    fn udp_addrs(&self) -> Vec<String> {
        if self.listen_ips.is_empty() {
            return vec!["0.0.0.0:0".to_string()];
        }
        self.listen_ips
            .iter()
            .map(|ip| SocketAddr::new(*ip, 0).to_string())
            .collect()
    }
}

/// States the advertised address in place of the address a host candidate
/// listens on. A publisher that reads one candidate of an answer, as the WHIP
/// publisher of FFmpeg does, dials the first one, so it has to be an address
/// that reaches the node.
fn advertise_listen_addresses(sdp: &str, listen_ips: &[IpAddr], advertise_ip: IpAddr) -> String {
    let advertised_address = advertise_ip.to_string();
    sdp.split_inclusive("\r\n")
        .map(|line| {
            // candidate:<foundation> <component> <transport> <priority>
            // <address> <port> typ <type>
            let Some(mut fields) = line
                .strip_prefix("a=candidate:")
                .map(|candidate| candidate.split_whitespace().collect::<Vec<_>>())
            else {
                return Cow::Borrowed(line);
            };
            if fields.len() < 8
                || !fields[6].eq_ignore_ascii_case("typ")
                || !fields[7].eq_ignore_ascii_case("host")
            {
                return Cow::Borrowed(line);
            }
            let listens_here = fields[4]
                .parse::<IpAddr>()
                .is_ok_and(|address| listen_ips.is_empty() || listen_ips.contains(&address));
            if !listens_here {
                return Cow::Borrowed(line);
            }
            fields[4] = &advertised_address;
            let mut advertised = format!("a=candidate:{}", fields.join(" "));
            if line.ends_with("\r\n") {
                advertised.push_str("\r\n");
            }
            Cow::Owned(advertised)
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum WebRtcError {
    #[error("SDP offer is empty")]
    EmptySdp,
    #[error("SDP offer exceeds the {max_bytes}-byte limit")]
    SdpTooLarge { max_bytes: usize },
    #[error("invalid SDP offer: {0}")]
    InvalidSdp(String),
    #[error("WHIP offer has no H.264 format compatible with the livestream bridge")]
    IncompatibleWhipVideoCodec,
    #[error(
        "WHIP offer has no sendable Opus, H.264, or AV1 media compatible with the livestream bridge"
    )]
    NoCompatibleWhipMedia,
    #[error("WHEP offer cannot receive the video codec of the stream")]
    NoCompatibleWhepMedia,
    #[error("WebRTC negotiation failed: {0}")]
    Negotiation(String),
    #[error("ICE gathering timed out after {0:?}")]
    IceGatheringTimeout(Duration),
    #[error("peer connection has no local description")]
    MissingLocalDescription,
}

type RemoteTrackFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type RemoteTrackHandler = Arc<dyn Fn(Arc<dyn TrackRemote>) -> RemoteTrackFuture + Send + Sync>;
/// Called whenever the connection reports connected.
type ConnectedHandler = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct SyncTvPeerHandler {
    cancel_token: CancellationToken,
    gathering_complete: watch::Sender<bool>,
    connection_state: watch::Sender<RTCPeerConnectionState>,
    remote_track_handler: Option<RemoteTrackHandler>,
    on_connected: Option<ConnectedHandler>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for SyncTvPeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathering_complete.send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        self.connection_state.send_replace(state);
        match state {
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                self.cancel_token.cancel();
            }
            RTCPeerConnectionState::Disconnected => {
                debug!("WebRTC peer disconnected and may still recover");
            }
            RTCPeerConnectionState::Connected => {
                if let Some(on_connected) = &self.on_connected {
                    on_connected();
                }
            }
            _ => {}
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if let Some(handler) = &self.remote_track_handler {
            handler(track).await;
        }
    }
}

struct ManagedPeer {
    connection: Arc<dyn PeerConnection>,
    gathering_complete: watch::Receiver<bool>,
    connection_state: watch::Receiver<RTCPeerConnectionState>,
}

pub struct PeerSession {
    pub answer_sdp: String,
    peer_connection: Arc<dyn PeerConnection>,
    cancel_token: CancellationToken,
    ssrf_guard: SsrfGuard,
    remote_ice: Option<IceCredentials>,
}

pub struct WhepClientSession {
    pub offer_sdp: String,
    peer_connection: Arc<dyn PeerConnection>,
    cancel_token: CancellationToken,
    connection_state: watch::Receiver<RTCPeerConnectionState>,
    max_sdp_bytes: usize,
    ssrf_guard: SsrfGuard,
}

impl WhepClientSession {
    pub async fn apply_answer(&self, answer_sdp: &str) -> Result<(), WebRtcError> {
        let answer_sdp = sanitize_remote_sdp(answer_sdp, self.max_sdp_bytes, &self.ssrf_guard)?;
        let answer = RTCSessionDescription::answer(answer_sdp)
            .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
        self.peer_connection
            .set_remote_description(answer)
            .await
            .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))
    }

    pub async fn wait_closed(&self) {
        self.cancel_token.cancelled().await;
    }

    pub async fn wait_connected(&self, timeout: Duration) -> Result<(), WebRtcError> {
        let mut connection_state = self.connection_state.clone();
        let wait = async {
            loop {
                let state = *connection_state.borrow_and_update();
                match state {
                    RTCPeerConnectionState::Connected => return Ok(()),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        return Err(WebRtcError::Negotiation(
                            "peer connection closed before media transport was established"
                                .to_string(),
                        ));
                    }
                    _ => {}
                }
                tokio::select! {
                    () = self.cancel_token.cancelled() => {
                        return Err(WebRtcError::Negotiation(
                            "peer connection closed before media transport was established"
                                .to_string(),
                        ));
                    }
                    result = connection_state.changed() => {
                        if result.is_err() {
                            return Err(WebRtcError::Negotiation(
                                "peer connection state channel closed".to_string(),
                            ));
                        }
                    }
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.map_err(|_| {
            WebRtcError::Negotiation(format!(
                "peer connection did not connect within {}s",
                timeout.as_secs()
            ))
        })?
    }

    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.cancel_token.cancel();
        self.peer_connection
            .close()
            .await
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))
    }
}

impl PeerSession {
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }

    /// Adds the ICE candidates of a trickle ICE SDP fragment (RFC 8840) to the session.
    /// Returns `false` when the fragment restarts ICE, which the session does not support.
    pub async fn add_ice_candidates(&self, fragment: &str) -> Result<bool, WebRtcError> {
        let trickle = parse_trickle_ice_fragment(fragment, &self.ssrf_guard)?;
        if trickle.restarts_ice(self.remote_ice.as_ref()) {
            return Ok(false);
        }
        for candidate in trickle.candidates {
            self.peer_connection
                .add_ice_candidate(RTCIceCandidateInit {
                    candidate,
                    ..Default::default()
                })
                .await
                .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
        }
        Ok(true)
    }

    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.cancel_token.cancel();
        self.peer_connection
            .close()
            .await
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))
    }
}

fn validate_sdp(sdp: &str, max_sdp_bytes: usize) -> Result<(), WebRtcError> {
    if sdp.trim().is_empty() {
        return Err(WebRtcError::EmptySdp);
    }
    if sdp.len() > max_sdp_bytes {
        return Err(WebRtcError::SdpTooLarge {
            max_bytes: max_sdp_bytes,
        });
    }
    Ok(())
}

/// The ICE credentials a remote description states.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IceCredentials {
    username_fragment: String,
    password: String,
}

/// The ICE credentials of the first media description that states both.
fn ice_credentials(session: &SessionDescription) -> Option<IceCredentials> {
    let attributes = session
        .media_descriptions
        .iter()
        .flat_map(|media| &media.attributes)
        .collect::<Vec<_>>();
    let value = |name: &str| {
        attributes
            .iter()
            .find(|attribute| attribute.key == name)
            .and_then(|attribute| attribute.value.clone())
    };
    Some(IceCredentials {
        username_fragment: value("ice-ufrag")?,
        password: value("ice-pwd")?,
    })
}

/// The content of a trickle ICE SDP fragment (RFC 8840).
#[derive(Debug, Default, PartialEq, Eq)]
struct TrickleIceFragment {
    /// The `candidate` attributes, as SDP states them.
    candidates: Vec<String>,
    username_fragment: Option<String>,
    password: Option<String>,
}

impl TrickleIceFragment {
    /// Whether the fragment changes a credential of the remote, which restarts ICE.
    fn restarts_ice(&self, remote: Option<&IceCredentials>) -> bool {
        let Some(remote) = remote else {
            return false;
        };
        self.username_fragment
            .as_ref()
            .is_some_and(|username_fragment| username_fragment != &remote.username_fragment)
            || self
                .password
                .as_ref()
                .is_some_and(|password| password != &remote.password)
    }
}

/// Parses a trickle ICE SDP fragment. A candidate the SSRF policy keeps out of an offer
/// is left out here too; a malformed one is an error.
fn parse_trickle_ice_fragment(
    fragment: &str,
    ssrf_guard: &SsrfGuard,
) -> Result<TrickleIceFragment, WebRtcError> {
    let mut trickle = TrickleIceFragment::default();
    for line in fragment.lines() {
        let Some(attribute) = line.trim().strip_prefix("a=") else {
            continue;
        };
        let (key, value) = attribute.split_once(':').unwrap_or((attribute, ""));
        match key {
            "candidate" => {
                if candidate_target_allowed(value, ssrf_guard)? {
                    trickle.candidates.push(format!("candidate:{value}"));
                }
            }
            "ice-ufrag" => trickle.username_fragment = Some(value.to_owned()),
            "ice-pwd" => trickle.password = Some(value.to_owned()),
            _ => {}
        }
    }
    Ok(trickle)
}

fn candidate_target_allowed(candidate: &str, ssrf_guard: &SsrfGuard) -> Result<bool, WebRtcError> {
    let fields = candidate.split_whitespace().collect::<Vec<_>>();
    if fields.len() < 6 {
        return Err(WebRtcError::InvalidSdp(
            "ICE candidate has too few fields".to_string(),
        ));
    }
    let address = fields[4];
    fields[5].parse::<u16>().map_err(|error| {
        WebRtcError::InvalidSdp(format!("ICE candidate has an invalid port: {error}"))
    })?;
    if let Ok(ip) = address.parse::<IpAddr>() {
        return Ok(!ssrf_guard.is_ip_blocked(&ip));
    }
    Ok(!ssrf_guard.is_host_blocked(address) && ssrf_guard.allows_unresolved_host(address))
}

fn filter_remote_candidates(
    attributes: &mut Vec<sdp::description::common::Attribute>,
    ssrf_guard: &SsrfGuard,
) -> Result<(), WebRtcError> {
    let mut filtered = Vec::with_capacity(attributes.len());
    for attribute in std::mem::take(attributes) {
        if !attribute.key.eq_ignore_ascii_case("candidate") {
            filtered.push(attribute);
            continue;
        }
        let candidate = attribute.value.as_deref().ok_or_else(|| {
            WebRtcError::InvalidSdp("ICE candidate attribute has no value".to_string())
        })?;
        if candidate_target_allowed(candidate, ssrf_guard)? {
            filtered.push(attribute);
        }
    }
    *attributes = filtered;
    Ok(())
}

fn sanitize_remote_sdp(
    sdp: &str,
    max_sdp_bytes: usize,
    ssrf_guard: &SsrfGuard,
) -> Result<String, WebRtcError> {
    validate_sdp(sdp, max_sdp_bytes)?;
    let mut reader = Cursor::new(sdp.as_bytes());
    let mut session = SessionDescription::unmarshal(&mut reader)
        .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
    filter_remote_candidates(&mut session.attributes, ssrf_guard)?;
    for media in &mut session.media_descriptions {
        filter_remote_candidates(&mut media.attributes, ssrf_guard)?;
    }
    Ok(session.to_string())
}

fn validate_offer(
    offer_sdp: &str,
    config: &WebRtcConfig,
) -> Result<SessionDescription, WebRtcError> {
    let sanitized = sanitize_remote_sdp(offer_sdp, config.max_sdp_bytes, &config.ssrf_guard)?;
    let mut reader = Cursor::new(sanitized.as_bytes());
    SessionDescription::unmarshal(&mut reader)
        .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))
}

fn remote_sends_media(
    session: &SessionDescription,
    media: &sdp::description::media::MediaDescription,
) -> bool {
    for (key, sends) in [
        (ATTR_KEY_INACTIVE, false),
        (ATTR_KEY_RECV_ONLY, false),
        (ATTR_KEY_SEND_ONLY, true),
        (ATTR_KEY_SEND_RECV, true),
    ] {
        if media.has_attribute(key) {
            return sends;
        }
    }
    for (key, sends) in [
        (ATTR_KEY_INACTIVE, false),
        (ATTR_KEY_RECV_ONLY, false),
        (ATTR_KEY_SEND_ONLY, true),
        (ATTR_KEY_SEND_RECV, true),
    ] {
        if session.has_attribute(key) {
            return sends;
        }
    }
    true
}

pub(super) fn fmtp_parameter<'a>(fmtp: &'a str, name: &str) -> Option<&'a str> {
    fmtp.split(';').find_map(|parameter| {
        let (key, value) = parameter.trim().split_once('=')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// An H.264 format of an offer: the two `fmtp` parameters both sides have to state alike.
#[derive(Clone, Debug, PartialEq, Eq)]
struct H264Format {
    packetization_mode: u8,
    /// The six hexadecimal digits of `profile-level-id`.
    profile_level_id: String,
}

impl H264Format {
    /// The `fmtp` line that states this format.
    fn fmtp_line(&self) -> String {
        format!(
            "level-asymmetry-allowed=1;packetization-mode={};profile-level-id={}",
            self.packetization_mode, self.profile_level_id
        )
    }
}

/// The H.264 format an `fmtp` line describes. The video bitstream is forwarded unchanged,
/// so every profile is accepted, in packetization mode 0 or 1. A parameter the line leaves
/// out has the default of RFC 6184.
fn h264_fmtp_format(fmtp: &str) -> Option<H264Format> {
    let packetization_mode = match fmtp_parameter(fmtp, "packetization-mode") {
        Some("0") | None => 0,
        Some("1") => 1,
        Some(_) => return None,
    };
    let profile_level_id = fmtp_parameter(fmtp, "profile-level-id").unwrap_or("420010");
    (profile_level_id.len() == 6
        && profile_level_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()))
    .then(|| H264Format {
        packetization_mode,
        profile_level_id: profile_level_id.to_ascii_lowercase(),
    })
}

/// A WHIP offer the bridge can publish with.
struct ValidatedWhipOffer {
    session: SessionDescription,
    /// The video codec the publisher sends with, for an offer that has video the bridge
    /// takes: AV1 for a publisher that ranks it first or states no H.264 it can take,
    /// H.264 otherwise.
    video_codec: Option<VideoCodec>,
    /// The H.264 formats the offer asks for, registered before the offer is answered.
    h264_formats: Vec<H264Format>,
    /// The SPS and PPS the offer states out of band, for the sequence header of a publisher
    /// that sends none in band.
    parameter_sets: Option<(Bytes, Bytes)>,
}

fn validate_whip_offer(
    offer_sdp: &str,
    config: &WebRtcConfig,
    media_mode: RtmpStreamMode,
) -> Result<ValidatedWhipOffer, WebRtcError> {
    let session = validate_offer(offer_sdp, config)?;
    let mut video_codec = None;
    let mut has_compatible_media = false;
    let mut h264_formats = Vec::new();
    let mut parameter_sets = None;
    for media in session
        .media_descriptions
        .iter()
        .filter(|media| media.media_name.port.value != 0 && remote_sends_media(&session, media))
    {
        let kind = if media.media_name.media.eq_ignore_ascii_case("audio") {
            RtpCodecKind::Audio
        } else if media.media_name.media.eq_ignore_ascii_case("video") {
            RtpCodecKind::Video
        } else {
            continue;
        };
        if !whip_accepts_track(media_mode, kind) {
            continue;
        }
        let media_session = SessionDescription {
            media_descriptions: vec![media.clone()],
            ..Default::default()
        };
        let mut offered_h264 = false;
        let mut compatible_h264 = false;
        let mut compatible_opus = false;
        let mut compatible_av1 = false;
        // Whether the codec the publisher ranks first is AV1.
        let mut first_codec = true;
        let mut av1_first = false;
        for payload in &media.media_name.formats {
            let payload_type = payload
                .parse::<u8>()
                .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
            let codec = media_session
                .get_codec_for_payload_type(payload_type)
                .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
            // A retransmission stream follows the codec it retransmits.
            if codec.name.eq_ignore_ascii_case("rtx") {
                continue;
            }
            if first_codec {
                av1_first = codec.name.eq_ignore_ascii_case("AV1");
                first_codec = false;
            }
            if codec.name.eq_ignore_ascii_case("H264") {
                offered_h264 = true;
                if codec.clock_rate == 90_000
                    && let Some(format) = h264_fmtp_format(&codec.fmtp)
                {
                    compatible_h264 = true;
                    if !h264_formats.contains(&format) {
                        h264_formats.push(format);
                    }
                    if parameter_sets.is_none() {
                        parameter_sets = sprop_parameter_sets(&codec.fmtp);
                    }
                }
            } else if codec.name.eq_ignore_ascii_case("opus") {
                let channels = codec.encoding_parameters.parse::<u16>().unwrap_or(0);
                compatible_opus |= codec.clock_rate == 48_000 && matches!(channels, 1 | 2);
            } else if codec.name.eq_ignore_ascii_case("AV1") {
                compatible_av1 |= codec.clock_rate == 90_000;
            }
        }
        if kind == RtpCodecKind::Video {
            // A publisher that ranks AV1 first chose it. Otherwise it sends the first
            // codec it has in common with the answer, which is H.264 whenever it states
            // one the bridge takes.
            if compatible_av1 && (av1_first || !compatible_h264) {
                video_codec = Some(VideoCodec::AV1);
                h264_formats.clear();
                parameter_sets = None;
            } else if compatible_h264 {
                video_codec = Some(VideoCodec::H264);
            } else if offered_h264 {
                return Err(WebRtcError::IncompatibleWhipVideoCodec);
            }
            has_compatible_media |= video_codec.is_some();
        } else {
            has_compatible_media |= compatible_opus;
        }
    }
    if !has_compatible_media {
        return Err(WebRtcError::NoCompatibleWhipMedia);
    }
    Ok(ValidatedWhipOffer {
        session,
        video_codec,
        h264_formats,
        parameter_sets,
    })
}

fn peer_configuration(config: &WebRtcConfig) -> RTCConfiguration {
    let ice_servers = config
        .ice_servers
        .iter()
        .map(|server| RTCIceServer {
            urls: server.urls.clone(),
            username: server.username.clone(),
            credential: server.credential.clone(),
        })
        .collect();
    RTCConfigurationBuilder::new()
        .with_ice_servers(ice_servers)
        .build()
}

/// What a peer connection negotiates.
struct PeerOptions {
    remote_track_handler: Option<RemoteTrackHandler>,
    answering_dtls_role: RTCDtlsRole,
    /// H.264 formats of the remote offer that the answer has to accept.
    offered_h264_formats: Vec<H264Format>,
    /// The video codec the session negotiates, registered with the media engine. A
    /// session that receives video into the bridge negotiates H.264, the codec only the
    /// bridge can ingest; one that sends the video of a stream negotiates its codec.
    video_codec: Option<VideoCodec>,
    /// Called whenever the connection reports connected.
    on_connected: Option<ConnectedHandler>,
}

/// Registers every H.264 format of the remote offer, so that the negotiation keeps the
/// payload type the remote asked for, whatever the profile.
fn register_offered_h264_formats(
    media_engine: &mut MediaEngine,
    formats: &[H264Format],
) -> Result<(), WebRtcError> {
    let bridge_format = h264_fmtp_format(H264_BRIDGE_FMTP);
    // Payload types 35 to 63 are unassigned. This side only answers with them.
    let offered = formats
        .iter()
        .filter(|format| Some(*format) != bridge_format.as_ref());
    for (payload_type, format) in (35_u8..).zip(offered) {
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_H264.to_string(),
                        clock_rate: 90_000,
                        channels: 0,
                        sdp_fmtp_line: format.fmtp_line(),
                        rtcp_feedback: streaming_codec_capability(RtpCodecKind::Video)
                            .rtcp_feedback,
                    },
                    payload_type,
                },
                RtpCodecKind::Video,
            )
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    }
    Ok(())
}

async fn create_peer_connection(
    config: &WebRtcConfig,
    cancel_token: CancellationToken,
    options: PeerOptions,
) -> Result<ManagedPeer, WebRtcError> {
    synctv_common::install_process_crypto_provider();
    let mut media_engine = MediaEngine::default();
    register_streaming_codecs(&mut media_engine, options.video_codec)?;
    register_offered_h264_formats(&mut media_engine, &options.offered_h264_formats)?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    let (gathering_complete_tx, gathering_complete) = watch::channel(false);
    let (connection_state_tx, connection_state) = watch::channel(RTCPeerConnectionState::New);
    let handler = Arc::new(SyncTvPeerHandler {
        cancel_token: cancel_token.clone(),
        gathering_complete: gathering_complete_tx,
        connection_state: connection_state_tx,
        remote_track_handler: options.remote_track_handler,
        on_connected: options.on_connected,
    });
    let mut builder = PeerConnectionBuilder::new()
        .with_configuration(peer_configuration(config))
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_udp_addrs(config.udp_addrs());
    if options.answering_dtls_role != RTCDtlsRole::Unspecified {
        builder = builder.with_setting_engine(
            SettingEngineBuilder::new()
                .with_answering_dtls_role(options.answering_dtls_role)
                .build(),
        );
    }
    let connection = Box::pin(builder.build())
        .await
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    let connection: Arc<dyn PeerConnection> = Arc::new(connection);
    Ok(ManagedPeer {
        connection,
        gathering_complete,
        connection_state,
    })
}

fn register_streaming_codecs(
    media_engine: &mut MediaEngine,
    video_codec: Option<VideoCodec>,
) -> Result<(), WebRtcError> {
    media_engine
        .register_codec(
            RTCRtpCodecParameters {
                rtp_codec: streaming_codec_capability(RtpCodecKind::Audio),
                payload_type: 111,
            },
            RtpCodecKind::Audio,
        )
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    if let Some(codec) = video_codec {
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: video_codec_capability(codec),
                    payload_type: match codec {
                        VideoCodec::H264 => 102,
                        VideoCodec::H265 => 101,
                        VideoCodec::AV1 => 45,
                    },
                },
                RtpCodecKind::Video,
            )
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    }
    media_engine
        .register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: sdp::extmap::SDES_MID_URI.to_string(),
            },
            RtpCodecKind::Audio,
            None,
        )
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    Ok(())
}

fn streaming_codec_capability(kind: RtpCodecKind) -> RTCRtpCodec {
    match kind {
        RtpCodecKind::Audio => RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_string(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: OPUS_BRIDGE_FMTP.to_string(),
            rtcp_feedback: Vec::new(),
        },
        RtpCodecKind::Video | RtpCodecKind::Unspecified | _ => RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_string(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: H264_BRIDGE_FMTP.to_string(),
            rtcp_feedback: vec![
                RTCPFeedback {
                    typ: "nack".to_string(),
                    parameter: String::new(),
                },
                RTCPFeedback {
                    typ: "nack".to_string(),
                    parameter: "pli".to_string(),
                },
                RTCPFeedback {
                    typ: "ccm".to_string(),
                    parameter: "fir".to_string(),
                },
            ],
        },
    }
}

async fn negotiate_answer(
    peer: &ManagedPeer,
    offer_sdp: &str,
    config: &WebRtcConfig,
) -> Result<String, WebRtcError> {
    let offer = RTCSessionDescription::offer(offer_sdp.to_string())
        .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
    peer.connection
        .set_remote_description(offer)
        .await
        .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
    let answer = peer
        .connection
        .create_answer(None)
        .await
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    gather_local_description(peer, answer, config).await
}

async fn gather_local_description(
    peer: &ManagedPeer,
    description: RTCSessionDescription,
    config: &WebRtcConfig,
) -> Result<String, WebRtcError> {
    let mut gathering_complete = peer.gathering_complete.clone();
    peer.connection
        .set_local_description(description)
        .await
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    let wait_for_gathering = async {
        while !*gathering_complete.borrow_and_update() {
            gathering_complete.changed().await.map_err(|_| {
                WebRtcError::Negotiation("ICE gathering state channel closed".to_string())
            })?;
        }
        Ok::<(), WebRtcError>(())
    };
    tokio::time::timeout(config.ice_gathering_timeout, wait_for_gathering)
        .await
        .map_err(|_| WebRtcError::IceGatheringTimeout(config.ice_gathering_timeout))??;
    let sdp = peer
        .connection
        .local_description()
        .await
        .map(|description| description.sdp)
        .ok_or(WebRtcError::MissingLocalDescription)?;
    Ok(match config.advertise_ip {
        Some(advertise_ip) => advertise_listen_addresses(&sdp, &config.listen_ips, advertise_ip),
        None => sdp,
    })
}

pub async fn create_whep_client_session(
    frame_sender: FrameDataSender,
    packet_sender: PacketDataSender,
    config: &WebRtcConfig,
) -> Result<WhepClientSession, WebRtcError> {
    let cancel_token = CancellationToken::new();
    let remote_track_handler = bridge_remote_track_handler(
        frame_sender.clone(),
        packet_sender,
        cancel_token.clone(),
        None,
        None,
        None,
    );
    let peer = Box::pin(create_peer_connection(
        config,
        cancel_token.clone(),
        PeerOptions {
            remote_track_handler: Some(remote_track_handler),
            video_codec: Some(VideoCodec::H264),
            ..PeerOptions::default()
        },
    ))
    .await?;
    frame_sender
        .send(FrameData::MediaInfo {
            media_info: MediaInfo {
                audio_clock_rate: 48_000,
                video_clock_rate: 90_000,
                vcodec: VideoCodecType::H264,
            },
        })
        .await
        .map_err(|_| WebRtcError::Negotiation("StreamHub frame channel closed".to_string()))?;

    for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
        peer.connection
            .add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    }

    let offer = peer
        .connection
        .create_offer(None)
        .await
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    let offer_sdp = match gather_local_description(&peer, offer, config).await {
        Ok(offer_sdp) => offer_sdp,
        Err(error) => {
            cancel_token.cancel();
            let _ = peer.connection.close().await;
            return Err(error);
        }
    };
    Ok(WhepClientSession {
        offer_sdp,
        peer_connection: peer.connection,
        cancel_token,
        connection_state: peer.connection_state,
        max_sdp_bytes: config.max_sdp_bytes,
        ssrf_guard: config.ssrf_guard.clone(),
    })
}

/// The video tracks a publisher sends, to ask them for keyframes.
impl Default for PeerOptions {
    /// A session negotiates H.264, unless it sends the video of a stream.
    fn default() -> Self {
        Self {
            remote_track_handler: None,
            answering_dtls_role: RTCDtlsRole::Unspecified,
            offered_h264_formats: Vec::new(),
            video_codec: Some(VideoCodec::H264),
            on_connected: None,
        }
    }
}

type KeyframeTargets = Arc<Mutex<Vec<(Arc<dyn TrackRemote>, u32)>>>;

/// Asks every video track of a publisher for a keyframe. The keyframes it sent while the
/// connection was coming up can have been lost, and a stream is decodable only from one, so
/// the publisher's next keyframe is requested rather than waited for. The request goes out
/// twice: a publisher that is still completing its handshake drops the first one.
fn request_keyframes(targets: &KeyframeTargets) {
    let targets = targets.lock().clone();
    tokio::spawn(async move {
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(KEYFRAME_REQUEST_REPEAT).await;
            }
            for (track, media_ssrc) in &targets {
                if let Err(error) = track
                    .write_rtcp(vec![Box::new(PictureLossIndication {
                        sender_ssrc: 0,
                        media_ssrc: *media_ssrc,
                    })])
                    .await
                {
                    debug!(%error, "failed to request a keyframe from a WebRTC publisher");
                }
            }
        }
    });
}

fn bridge_remote_track_handler(
    frame_sender: FrameDataSender,
    packet_sender: PacketDataSender,
    cancel_token: CancellationToken,
    media_mode: Option<RtmpStreamMode>,
    parameter_sets: Option<(Bytes, Bytes)>,
    keyframe_targets: Option<KeyframeTargets>,
) -> RemoteTrackHandler {
    Arc::new(move |track| {
        let frame_sender = frame_sender.clone();
        let packet_sender = packet_sender.clone();
        let cancel_token = cancel_token.clone();
        let parameter_sets = parameter_sets.clone();
        let keyframe_targets = keyframe_targets.clone();
        Box::pin(async move {
            let kind = track.kind().await;
            if media_mode.is_some_and(|mode| !whip_accepts_track(mode, kind)) {
                return;
            }
            let Some(media_ssrc) = track.ssrcs().await.first().copied() else {
                warn!("ignoring WebRTC track without an SSRC");
                return;
            };
            if kind == RtpCodecKind::Video {
                spawn_pli_loop(Arc::clone(&track), media_ssrc, cancel_token.clone());
                if let Some(targets) = keyframe_targets {
                    targets.lock().push((track.clone(), media_ssrc));
                }
            }
            spawn_track_reader(
                track,
                media_ssrc,
                kind,
                packet_sender,
                frame_sender,
                cancel_token,
                parameter_sets,
            );
        })
    })
}

fn spawn_pli_loop(track: Arc<dyn TrackRemote>, media_ssrc: u32, cancel_token: CancellationToken) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PLI_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                () = cancel_token.cancelled() => break,
                _ = interval.tick() => {
                    if let Err(error) = track.write_rtcp(vec![Box::new(PictureLossIndication {
                        sender_ssrc: 0,
                        media_ssrc,
                    })]).await {
                        debug!(%error, "stopped WebRTC PLI loop");
                        break;
                    }
                }
            }
        }
    });
}

fn spawn_track_reader(
    track: Arc<dyn TrackRemote>,
    media_ssrc: u32,
    kind: RtpCodecKind,
    packet_sender: PacketDataSender,
    frame_sender: FrameDataSender,
    cancel_token: CancellationToken,
    parameter_sets: Option<(Bytes, Bytes)>,
) {
    tokio::spawn(async move {
        if kind == RtpCodecKind::Unspecified {
            warn!("ignoring WebRTC track with unspecified media kind");
            return;
        }
        let Some(codec) = track.codec(media_ssrc).await else {
            warn!("ignoring WebRTC track without a negotiated codec");
            return;
        };
        let mut frame_encoder =
            match TrackFrameEncoder::new(kind, &codec.mime_type, codec.channels, parameter_sets) {
                Ok(encoder) => encoder,
                Err(error) => {
                    warn!(%error, "ignoring unsupported WebRTC media track");
                    cancel_token.cancel();
                    return;
                }
            };
        loop {
            let event = tokio::select! {
                () = cancel_token.cancelled() => break,
                event = track.poll() => event,
            };
            let rtp_packet = match event {
                Some(TrackRemoteEvent::OnRtpPacket(packet)) => packet,
                Some(TrackRemoteEvent::OnError) => {
                    warn!("failed to read incoming WebRTC RTP track");
                    cancel_token.cancel();
                    break;
                }
                Some(TrackRemoteEvent::OnEnding | TrackRemoteEvent::OnEnded) | None => break,
                Some(_) => continue,
            };
            let mut marshaled = vec![0_u8; rtp_packet.marshal_size()];
            let marshaled_len = match rtp_packet.marshal_to(&mut marshaled) {
                Ok(length) => length,
                Err(error) => {
                    warn!(%error, "failed to marshal incoming WebRTC RTP packet");
                    continue;
                }
            };
            marshaled.truncate(marshaled_len);
            // The packet that ends a frame states whether the frame is a key frame. The
            // stream hub keeps the packets since the key frame for the viewers that
            // join the stream later.
            let (frames, keyframe) = match frame_encoder.push(&rtp_packet) {
                Ok(frames) => (frames, frame_encoder.ended_frame_is_key() == Some(true)),
                Err(error) => {
                    warn!(%error, "failed to convert WebRTC RTP for FLV/HLS");
                    (Vec::new(), false)
                }
            };
            let packet = match kind {
                RtpCodecKind::Video => PacketData::Video {
                    timestamp: rtp_packet.header.timestamp,
                    data: Bytes::from(marshaled),
                    keyframe,
                },
                RtpCodecKind::Audio => PacketData::Audio {
                    timestamp: rtp_packet.header.timestamp,
                    data: Bytes::from(marshaled),
                },
                RtpCodecKind::Unspecified | _ => continue,
            };
            match packet_sender.try_send(packet) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    debug!(
                        "dropping incoming WebRTC RTP packet because StreamHub is backpressured"
                    );
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    // StreamHub stopped reading the stream, so the session is over.
                    cancel_token.cancel();
                    break;
                }
            }
            for frame in frames {
                match tokio::time::timeout(FRAME_SEND_TIMEOUT, frame_sender.send(frame)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        cancel_token.cancel();
                        return;
                    }
                    Err(_) => {
                        warn!("WebRTC FLV/HLS conversion stalled on StreamHub backpressure");
                        cancel_token.cancel();
                        return;
                    }
                }
            }
        }
    });
}

/// The DTLS role to answer a WHIP offer with. RFC 5763 section 7.1 requires `passive` in
/// answer to an offer of `active`; every other offer leaves the role at the library default.
/// The role of an offer is the `setup` attribute of its first media description that has one.
fn whip_answering_dtls_role(offer: &SessionDescription) -> RTCDtlsRole {
    let setup = offer
        .media_descriptions
        .iter()
        .flat_map(|media| &media.attributes)
        .find(|attribute| attribute.key == "setup")
        .and_then(|attribute| attribute.value.as_deref());
    if setup == Some("active") {
        RTCDtlsRole::Server
    } else {
        RTCDtlsRole::Unspecified
    }
}

pub async fn create_whip_session(
    offer_sdp: &str,
    frame_sender: FrameDataSender,
    packet_sender: PacketDataSender,
    media_mode: RtmpStreamMode,
    config: &WebRtcConfig,
) -> Result<PeerSession, WebRtcError> {
    let ValidatedWhipOffer {
        session: offer,
        video_codec,
        h264_formats,
        parameter_sets,
    } = validate_whip_offer(offer_sdp, config, media_mode)?;
    let offer_sdp = offer.to_string();
    let cancel_token = CancellationToken::new();
    let keyframe_targets: KeyframeTargets = Arc::new(Mutex::new(Vec::new()));
    let on_connected: ConnectedHandler = {
        let keyframe_targets = Arc::clone(&keyframe_targets);
        Arc::new(move || request_keyframes(&keyframe_targets))
    };
    let remote_track_handler = bridge_remote_track_handler(
        frame_sender.clone(),
        packet_sender,
        cancel_token.clone(),
        Some(media_mode),
        parameter_sets,
        Some(keyframe_targets),
    );
    // An offer without video the bridge takes has nothing to negotiate, whatever is
    // registered.
    let video_codec = video_codec.unwrap_or(VideoCodec::H264);
    let peer = Box::pin(create_peer_connection(
        config,
        cancel_token.clone(),
        PeerOptions {
            remote_track_handler: Some(remote_track_handler),
            answering_dtls_role: whip_answering_dtls_role(&offer),
            offered_h264_formats: h264_formats,
            video_codec: Some(video_codec),
            on_connected: Some(on_connected),
        },
    ))
    .await?;
    frame_sender
        .send(FrameData::MediaInfo {
            media_info: MediaInfo {
                audio_clock_rate: 48_000,
                video_clock_rate: 90_000,
                vcodec: video_codec.into(),
            },
        })
        .await
        .map_err(|_| WebRtcError::Negotiation("StreamHub frame channel closed".to_string()))?;

    for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
        peer.connection
            .add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: whip_transceiver_direction(media_mode, kind),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    }

    let answer_sdp = match negotiate_answer(&peer, &offer_sdp, config).await {
        Ok(answer) => answer,
        Err(error) => {
            cancel_token.cancel();
            let _ = peer.connection.close().await;
            return Err(error);
        }
    };
    Ok(PeerSession {
        answer_sdp,
        peer_connection: peer.connection,
        cancel_token,
        ssrf_guard: config.ssrf_guard.clone(),
        remote_ice: ice_credentials(&offer),
    })
}

fn whip_accepts_track(media_mode: RtmpStreamMode, kind: RtpCodecKind) -> bool {
    matches!(
        (media_mode, kind),
        (
            RtmpStreamMode::Default,
            RtpCodecKind::Audio | RtpCodecKind::Video
        ) | (RtmpStreamMode::VideoOnly, RtpCodecKind::Video)
            | (RtmpStreamMode::AudioOnly, RtpCodecKind::Audio)
    )
}

fn whip_transceiver_direction(
    media_mode: RtmpStreamMode,
    kind: RtpCodecKind,
) -> RTCRtpTransceiverDirection {
    if whip_accepts_track(media_mode, kind) {
        RTCRtpTransceiverDirection::Recvonly
    } else {
        RTCRtpTransceiverDirection::Inactive
    }
}

fn outgoing_track(kind: RtpCodecKind, video_codec: VideoCodec) -> (Arc<TrackLocalStaticRTP>, u32) {
    let id = match kind {
        RtpCodecKind::Audio => "audio",
        RtpCodecKind::Video | RtpCodecKind::Unspecified | _ => "video",
    };
    let ssrc = rand::random();
    let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "synctv".to_string(),
        id.to_string(),
        id.to_string(),
        kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: match kind {
                RtpCodecKind::Video => video_codec_capability(video_codec),
                RtpCodecKind::Audio | RtpCodecKind::Unspecified | _ => {
                    streaming_codec_capability(kind)
                }
            },
            ..Default::default()
        }],
    )));
    (track, ssrc)
}

/// The track a kind of RTP packets goes out on, as negotiated with the viewer.
struct OutgoingTrack {
    track: Arc<TrackLocalStaticRTP>,
    ssrc: u32,
    payload_type: u8,
}

/// The payload type the viewer and the session agreed on for a codec. Every packet
/// carries the payload type of the publisher's own negotiation, which this one need not
/// share; the RTP stack drops packets of a payload type that was not negotiated.
async fn negotiated_payload_type(
    sender: &Arc<dyn RtpSender>,
    mime_type: &str,
) -> Result<u8, WebRtcError> {
    let parameters = sender
        .get_parameters()
        .await
        .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
    parameters
        .rtp_parameters
        .codecs
        .iter()
        .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(mime_type))
        .map(|codec| codec.payload_type)
        .ok_or_else(|| WebRtcError::Negotiation(format!("no {mime_type} was negotiated")))
}

/// Packets between two pauses while the burst a viewer starts with goes out.
const PACED_PACKETS: usize = 12;
const PACE_INTERVAL: Duration = Duration::from_millis(1);

/// Spreads the burst a viewer starts with, the frames since the last keyframe, over
/// time: sent at once, it could overflow the buffers on the way to the viewer.
#[derive(Default)]
struct BurstPacer {
    /// Packets of the burst still to write.
    remaining: usize,
}

impl BurstPacer {
    const fn new(queued: usize) -> Self {
        Self { remaining: queued }
    }

    /// How long to wait after a packet was written, before the next one goes out.
    const fn pause_after_packet(&mut self) -> Option<Duration> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        if self.remaining > 0 && self.remaining.is_multiple_of(PACED_PACKETS) {
            Some(PACE_INTERVAL)
        } else {
            None
        }
    }
}

/// Where a viewer starts once its connection is up, with the video packets since the
/// key frame before that moment.
#[derive(Clone)]
pub enum ViewerStart {
    /// A stream that reaches the stream hub as packets.
    Packets(PacketStart),
    /// A stream the bridge converts from frames, and the viewer the bridge attached.
    Frames {
        bridge: Arc<RtpBridge>,
        viewer: Uuid,
    },
    /// A stream the hub states no start for: the viewer gets the packets from the
    /// moment its connection is up on, and decodes from the next key frame.
    Live,
}

impl std::fmt::Debug for ViewerStart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ViewerStart")
    }
}

impl ViewerStart {
    /// The video packets since the key frame before this moment, oldest first. What
    /// reached the viewer's channel before is dropped, since the packets include it.
    async fn start(&self, receiver: &mut PacketDataReceiver) -> VecDeque<PacketData> {
        match self {
            Self::Packets(start) => start.start(receiver).await,
            Self::Frames { bridge, viewer } => bridge.start(*viewer, receiver),
            Self::Live => {
                while receiver.try_recv().is_ok() {}
                VecDeque::new()
            }
        }
    }
}

fn spawn_packet_writer(
    mut receiver: PacketDataReceiver,
    audio: Option<OutgoingTrack>,
    video: Option<OutgoingTrack>,
    cancel_token: CancellationToken,
    mut connection_state: watch::Receiver<RTCPeerConnectionState>,
    start: ViewerStart,
) {
    tokio::spawn(async move {
        // Until the handshake with the viewer completes, the peer connection has no key
        // to protect packets with, and drops every packet it is handed. The viewer holds
        // nothing while it connects: what reaches it is dropped. Once its connection is
        // up, it starts from the key frame before that moment and gets every packet from
        // there on, so it plays at once, and at no delay.
        if !until_connected(&mut connection_state, &cancel_token, &mut receiver).await {
            cancel_token.cancel();
            return;
        }
        let mut start = start.start(&mut receiver).await.into_iter();
        let burst = start.len().max(receiver.len());
        let mut pacer = BurstPacer::new(burst);
        loop {
            // What is left of the start goes out first, then the packets of the stream.
            let packet = tokio::select! {
                () = cancel_token.cancelled() => break,
                packet = next_packet(&mut start, &mut receiver) => packet,
            };
            let Some(packet) = packet else {
                break;
            };
            let (data, target) = match packet {
                PacketData::Audio { data, .. } => (data, audio.as_ref()),
                PacketData::Video { data, .. } => (data, video.as_ref()),
            };
            let Some(target) = target else {
                continue;
            };
            let mut raw = data;
            let mut packet = match Packet::unmarshal(&mut raw) {
                Ok(packet) => packet,
                Err(error) => {
                    warn!(%error, "dropping malformed StreamHub RTP packet");
                    continue;
                }
            };
            packet.header.ssrc = target.ssrc;
            packet.header.payload_type = target.payload_type;
            if let Err(error) = target.track.write_rtp(packet).await {
                debug!(%error, "stopped WebRTC RTP writer");
                break;
            }
            if let Some(pause) = pacer.pause_after_packet() {
                tokio::select! {
                    () = cancel_token.cancelled() => break,
                    () = tokio::time::sleep(pause) => {}
                }
            }
        }
        cancel_token.cancel();
    });
}

/// The next packet of a viewer: what is left of its start, then the stream's.
async fn next_packet(
    start: &mut std::collections::vec_deque::IntoIter<PacketData>,
    receiver: &mut PacketDataReceiver,
) -> Option<PacketData> {
    if let Some(packet) = start.next() {
        return Some(packet);
    }
    receiver.recv().await
}

/// Whether the peer connection carries media to the peer: it was connected, and has not
/// failed since.
fn carries_media(connection_state: &mut watch::Receiver<RTCPeerConnectionState>) -> bool {
    matches!(
        *connection_state.borrow_and_update(),
        RTCPeerConnectionState::Connected | RTCPeerConnectionState::Disconnected
    )
}

/// Waits until the peer connection carries media, dropping what reaches the viewer's
/// channel meanwhile. Returns `false` when the session ends before that happens.
async fn until_connected(
    connection_state: &mut watch::Receiver<RTCPeerConnectionState>,
    cancel_token: &CancellationToken,
    receiver: &mut PacketDataReceiver,
) -> bool {
    while !carries_media(connection_state) {
        tokio::select! {
            () = cancel_token.cancelled() => return false,
            changed = connection_state.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            // The viewer cannot receive yet, and starts from a key frame later.
            packet = receiver.recv() => {
                if packet.is_none() {
                    return false;
                }
            }
        }
    }
    true
}

/// The media a WHEP session sends to a viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WhepMedia {
    /// The video codec of the stream, for a stream that has video WebRTC can carry.
    pub video: Option<VideoCodec>,
    /// Whether the stream has audio.
    pub audio: bool,
}

/// The media of the stream an offer can receive. The offer has to state the video
/// codec of the stream: a viewer that cannot decode the video is told so, and can play
/// the stream another way.
fn validate_whep_offer(
    offer_sdp: &str,
    media: WhepMedia,
    config: &WebRtcConfig,
) -> Result<(SessionDescription, WhepMedia, Vec<H264Format>), WebRtcError> {
    let session = validate_offer(offer_sdp, config)?;
    let mut receivable = WhepMedia {
        video: None,
        audio: false,
    };
    let mut h264_formats = Vec::new();
    for description in session.media_descriptions.iter().filter(|description| {
        description.media_name.port.value != 0 && viewer_receives_media(&session, description)
    }) {
        let kind = if description.media_name.media.eq_ignore_ascii_case("audio") {
            RtpCodecKind::Audio
        } else if description.media_name.media.eq_ignore_ascii_case("video") {
            RtpCodecKind::Video
        } else {
            continue;
        };
        let media_session = SessionDescription {
            media_descriptions: vec![description.clone()],
            ..Default::default()
        };
        for payload in &description.media_name.formats {
            let payload_type = payload
                .parse::<u8>()
                .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
            let codec = media_session
                .get_codec_for_payload_type(payload_type)
                .map_err(|error| WebRtcError::InvalidSdp(error.to_string()))?;
            match kind {
                RtpCodecKind::Video => {
                    if codec.clock_rate != 90_000 {
                        continue;
                    }
                    if codec.name.eq_ignore_ascii_case("H264")
                        && media.video == Some(VideoCodec::H264)
                    {
                        // Registered before the answer, so that the negotiation keeps the
                        // payload type the viewer asked for, whatever the profile.
                        if let Some(format) = h264_fmtp_format(&codec.fmtp)
                            && !h264_formats.contains(&format)
                        {
                            h264_formats.push(format);
                        }
                        receivable.video = Some(VideoCodec::H264);
                    } else if codec.name.eq_ignore_ascii_case("H265")
                        && media.video == Some(VideoCodec::H265)
                    {
                        receivable.video = Some(VideoCodec::H265);
                    } else if codec.name.eq_ignore_ascii_case("AV1")
                        && media.video == Some(VideoCodec::AV1)
                    {
                        receivable.video = Some(VideoCodec::AV1);
                    }
                }
                RtpCodecKind::Audio => {
                    let channels = codec.encoding_parameters.parse::<u16>().unwrap_or(0);
                    if media.audio
                        && codec.name.eq_ignore_ascii_case("opus")
                        && codec.clock_rate == 48_000
                        && matches!(channels, 1 | 2)
                    {
                        receivable.audio = true;
                    }
                }
                RtpCodecKind::Unspecified | _ => {}
            }
        }
    }
    if media.video.is_some() && receivable.video.is_none()
        || media.video.is_none() && !receivable.audio
    {
        return Err(WebRtcError::NoCompatibleWhepMedia);
    }
    Ok((session, receivable, h264_formats))
}

/// Whether the media description asks to receive media: it is neither `inactive` nor
/// one the remote only sends on.
fn viewer_receives_media(
    session: &SessionDescription,
    media: &sdp::description::media::MediaDescription,
) -> bool {
    for (key, receives) in [
        (ATTR_KEY_INACTIVE, false),
        (ATTR_KEY_RECV_ONLY, true),
        (ATTR_KEY_SEND_ONLY, false),
        (ATTR_KEY_SEND_RECV, true),
    ] {
        if media.has_attribute(key) {
            return receives;
        }
    }
    for (key, receives) in [
        (ATTR_KEY_INACTIVE, false),
        (ATTR_KEY_RECV_ONLY, true),
        (ATTR_KEY_SEND_ONLY, false),
        (ATTR_KEY_SEND_RECV, true),
    ] {
        if session.has_attribute(key) {
            return receives;
        }
    }
    true
}

/// The answer with the lines the stream sends nothing on marked `inactive`. The
/// negotiation calls them `sendonly`, which promises media that never comes.
fn mark_silent_media_inactive(answer_sdp: &str, mut is_silent: impl FnMut(&str) -> bool) -> String {
    let mut media: Option<&str> = None;
    let mut marked: Vec<&str> = Vec::new();
    for line in answer_sdp.split("\r\n") {
        if let Some(kind) = line.strip_prefix("m=") {
            media = kind.split(' ').next();
        }
        let direction = matches!(
            line,
            "a=sendonly" | "a=recvonly" | "a=sendrecv" | "a=inactive"
        );
        if direction && media.is_some_and(&mut is_silent) {
            marked.push("a=inactive");
        } else {
            marked.push(line);
        }
    }
    marked.join("\r\n")
}

/// The MIME type a session states for a video codec.
fn video_mime_type(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => MIME_TYPE_H264,
        VideoCodec::H265 => MIME_TYPE_H265,
        VideoCodec::AV1 => MIME_TYPE_AV1,
    }
}

fn video_codec_capability(codec: VideoCodec) -> RTCRtpCodec {
    let mut capability = streaming_codec_capability(RtpCodecKind::Video);
    capability.mime_type = video_mime_type(codec).to_string();
    if codec != VideoCodec::H264 {
        capability.sdp_fmtp_line = String::new();
    }
    capability
}

/// Answers a WHEP offer with the media of a stream. Once the connection of the viewer
/// is up, it starts with what `start` holds, the video packets since the last keyframe,
/// which go out spread over time, and gets the packets of the stream from there on.
pub async fn create_whep_session(
    offer_sdp: &str,
    packet_receiver: PacketDataReceiver,
    media: WhepMedia,
    start: ViewerStart,
    config: &WebRtcConfig,
) -> Result<PeerSession, WebRtcError> {
    let (offer, media, h264_formats) = validate_whep_offer(offer_sdp, media, config)?;
    let offer_sdp = offer.to_string();
    let cancel_token = CancellationToken::new();
    let peer = Box::pin(create_peer_connection(
        config,
        cancel_token.clone(),
        PeerOptions {
            offered_h264_formats: h264_formats,
            video_codec: media.video,
            ..PeerOptions::default()
        },
    ))
    .await?;

    let mut tracks = Vec::new();
    if media.audio {
        tracks.push((RtpCodecKind::Audio, VideoCodec::H264));
    }
    if let Some(video_codec) = media.video {
        tracks.push((RtpCodecKind::Video, video_codec));
    }
    let mut senders = Vec::new();
    for (kind, video_codec) in tracks {
        let (track, ssrc) = outgoing_track(kind, video_codec);
        let sender = peer
            .connection
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await
            .map_err(|error| WebRtcError::Negotiation(error.to_string()))?;
        let rtcp_cancel = cancel_token.clone();
        let rtcp_track = Arc::clone(&track) as Arc<dyn TrackLocal>;
        senders.push((kind, sender, track, ssrc));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = rtcp_cancel.cancelled() => break,
                    event = rtcp_track.poll() => {
                        if event.is_none() {
                            break;
                        }
                    }
                }
            }
        });
    }
    let answer_sdp = match negotiate_answer(&peer, &offer_sdp, config).await {
        Ok(answer) => answer,
        Err(error) => {
            cancel_token.cancel();
            let _ = peer.connection.close().await;
            return Err(error);
        }
    };
    let answer_sdp = mark_silent_media_inactive(&answer_sdp, |kind| {
        kind.eq_ignore_ascii_case("audio") && !media.audio
            || kind.eq_ignore_ascii_case("video") && media.video.is_none()
    });
    let mut audio = None;
    let mut video = None;
    for (kind, sender, track, ssrc) in senders {
        let payload_type = match kind {
            RtpCodecKind::Audio => negotiated_payload_type(&sender, MIME_TYPE_OPUS).await,
            RtpCodecKind::Video => {
                // A session without video has no video sender to look up.
                let mime_type = media.video.map_or(MIME_TYPE_H265, video_mime_type);
                negotiated_payload_type(&sender, mime_type).await
            }
            RtpCodecKind::Unspecified | _ => continue,
        };
        let payload_type = match payload_type {
            Ok(payload_type) => payload_type,
            Err(error) => {
                cancel_token.cancel();
                let _ = peer.connection.close().await;
                return Err(error);
            }
        };
        let outgoing = OutgoingTrack {
            track,
            ssrc,
            payload_type,
        };
        match kind {
            RtpCodecKind::Audio => audio = Some(outgoing),
            RtpCodecKind::Video => video = Some(outgoing),
            RtpCodecKind::Unspecified | _ => {}
        }
    }
    spawn_packet_writer(
        packet_receiver,
        audio,
        video,
        cancel_token.clone(),
        peer.connection_state,
        start,
    );
    Ok(PeerSession {
        answer_sdp,
        peer_connection: peer.connection,
        cancel_token,
        ssrf_guard: config.ssrf_guard.clone(),
        remote_ice: ice_credentials(&offer),
    })
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, Result, anyhow};
    use rtc::media::Sample;
    use std::time::Instant;
    use tokio::sync::mpsc;
    use webrtc::media_stream::{Track as _, track_local::static_sample::TrackLocalStaticSample};

    use crate::flv::define::avc_packet_type;

    use super::*;

    /// The start of a viewer of a stream that holds no key frame to start from.
    fn live_start() -> ViewerStart {
        ViewerStart::Packets(crate::streamhub::packet_cache::PacketCache::new().reader())
    }

    async fn wait_for_connected(peer: &ManagedPeer, timeout: Duration) -> Result<()> {
        let mut connection_state = peer.connection_state.clone();
        tokio::time::timeout(timeout, async {
            loop {
                let state = *connection_state.borrow_and_update();
                match state {
                    RTCPeerConnectionState::Connected => return Ok(()),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        return Err(anyhow!("peer connection closed before connecting"));
                    }
                    _ => connection_state
                        .changed()
                        .await
                        .map_err(|_| anyhow!("peer connection state channel closed"))?,
                }
            }
        })
        .await
        .map_err(|_| anyhow!("peer connection timed out"))?
    }

    fn sample_track(kind: RtpCodecKind) -> Result<(Arc<TrackLocalStaticSample>, u32, u8)> {
        let ssrc = rand::random();
        let payload_type = match kind {
            RtpCodecKind::Audio => 111,
            RtpCodecKind::Video | RtpCodecKind::Unspecified | _ => 102,
        };
        let track = TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "synctv".to_string(),
                kind.to_string(),
                kind.to_string(),
                kind,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: streaming_codec_capability(kind),
                    ..Default::default()
                }],
            ),
        )?;
        Ok((Arc::new(track), ssrc, payload_type))
    }

    fn packet_collector(
        packet_sender: mpsc::Sender<Packet>,
        filter: Option<RtpCodecKind>,
    ) -> RemoteTrackHandler {
        Arc::new(move |track| {
            let packet_sender = packet_sender.clone();
            Box::pin(async move {
                let kind = track.kind().await;
                if filter.is_some_and(|filter| kind != filter) {
                    return;
                }
                tokio::spawn(async move {
                    while let Some(event) = track.poll().await {
                        if let TrackRemoteEvent::OnRtpPacket(packet) = event
                            && packet_sender.send(packet).await.is_err()
                        {
                            break;
                        }
                    }
                });
            })
        })
    }

    async fn wait_for_video_frame(
        receiver: &mut tokio::sync::mpsc::Receiver<FrameData>,
        packet_type: u8,
    ) -> Result<Bytes> {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = receiver.recv().await {
                if let FrameData::Video { data, .. } = frame
                    && data.get(1).copied() == Some(packet_type)
                {
                    return Ok(data);
                }
            }
            Err(anyhow!(
                "frame channel closed before the expected video frame"
            ))
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the expected video frame"))?
    }

    #[test]
    fn rejects_empty_and_oversized_sdp() {
        let config = WebRtcConfig {
            max_sdp_bytes: 4,
            ..WebRtcConfig::default()
        };
        assert!(matches!(
            validate_offer(" ", &config),
            Err(WebRtcError::EmptySdp)
        ));
        assert!(matches!(
            validate_offer("12345", &config),
            Err(WebRtcError::SdpTooLarge { max_bytes: 4 })
        ));
    }

    #[test]
    fn remote_sdp_filters_candidates_blocked_by_ssrf_policy() {
        const OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=candidate:1 1 UDP 2122260223 127.0.0.1 50000 typ host\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=sendonly\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=candidate:2 1 UDP 2122260222 192.168.1.20 50001 typ host\r\n\
a=candidate:3 1 UDP 2122260221 peer.local 50002 typ host\r\n\
a=candidate:4 1 UDP 2122260220 8.8.8.8 50003 typ srflx\r\n";

        let sanitized = sanitize_remote_sdp(
            OFFER,
            WebRtcConfig::default().max_sdp_bytes,
            &SsrfGuard::strict_policy(),
        )
        .expect("valid SDP should be sanitized");

        assert!(!sanitized.contains("127.0.0.1 50000"));
        assert!(!sanitized.contains("192.168.1.20 50001"));
        assert!(!sanitized.contains("peer.local 50002"));
        assert!(sanitized.contains("8.8.8.8 50003"));
    }

    #[test]
    fn remote_sdp_preserves_private_candidates_when_policy_allows_them() {
        const OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=sendonly\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=candidate:1 1 UDP 2122260223 192.168.1.20 50001 typ host\r\n";
        let guard = SsrfGuard::builder()
            .allow_private_network_targets(true)
            .build();

        let sanitized = sanitize_remote_sdp(OFFER, 256 * 1024, &guard)
            .expect("explicitly allowed private candidate should be retained");
        assert!(sanitized.contains("192.168.1.20 50001"));
    }

    #[test]
    fn remote_sdp_rejects_malformed_candidates() {
        const OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=candidate:too-short\r\n";

        assert!(matches!(
            sanitize_remote_sdp(OFFER, 256 * 1024, &SsrfGuard::strict_policy()),
            Err(WebRtcError::InvalidSdp(_))
        ));
    }

    /// A send-only video offer of H.264 with the given `fmtp` parameters.
    fn whip_video_offer(fmtp: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=sendonly\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 {fmtp}\r\n"
        )
    }

    #[test]
    fn whip_offer_rejects_h264_that_has_no_usable_format() {
        for fmtp in [
            // Packetization mode 2 interleaves the slices of several pictures.
            "level-asymmetry-allowed=1;packetization-mode=2;profile-level-id=42e01f",
            // A profile-level-id has six hexadecimal digits.
            "packetization-mode=1;profile-level-id=42e0",
            "packetization-mode=1;profile-level-id=42e0zz",
        ] {
            let offer = whip_video_offer(fmtp);
            assert!(
                matches!(
                    validate_whip_offer(&offer, &WebRtcConfig::default(), RtmpStreamMode::Default),
                    Err(WebRtcError::IncompatibleWhipVideoCodec)
                ),
                "{fmtp}"
            );
            assert!(
                matches!(
                    validate_whip_offer(
                        &offer,
                        &WebRtcConfig::default(),
                        RtmpStreamMode::AudioOnly
                    ),
                    Err(WebRtcError::NoCompatibleWhipMedia)
                ),
                "{fmtp}"
            );
        }
    }

    #[test]
    fn whip_offer_accepts_every_h264_profile() {
        for fmtp in [
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f",
            "packetization-mode=1;profile-level-id=4d001f",
            "packetization-mode=0;profile-level-id=640028",
        ] {
            let offer = whip_video_offer(fmtp);
            let validated =
                validate_whip_offer(&offer, &WebRtcConfig::default(), RtmpStreamMode::Default)
                    .expect("every H.264 profile can be published");
            assert_eq!(
                validated.h264_formats,
                [h264_fmtp_format(fmtp).expect("a usable format")],
                "{fmtp}"
            );
        }
    }

    #[test]
    fn h264_formats_accept_every_profile_in_both_packetization_modes() {
        let constrained_baseline = H264Format {
            packetization_mode: 1,
            profile_level_id: String::from("42e01f"),
        };
        for (fmtp, expected) in [
            (
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
                constrained_baseline.clone(),
            ),
            (
                "packetization-mode=1;profile-level-id=42E01F",
                constrained_baseline.clone(),
            ),
            (
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f",
                H264Format {
                    packetization_mode: 1,
                    profile_level_id: String::from("640c1f"),
                },
            ),
            (
                "packetization-mode=0;profile-level-id=640028",
                H264Format {
                    packetization_mode: 0,
                    profile_level_id: String::from("640028"),
                },
            ),
            // RFC 6184: a parameter left out has its default.
            (
                "packetization-mode=1",
                H264Format {
                    packetization_mode: 1,
                    profile_level_id: String::from("420010"),
                },
            ),
            (
                "profile-level-id=4d001f",
                H264Format {
                    packetization_mode: 0,
                    profile_level_id: String::from("4d001f"),
                },
            ),
        ] {
            assert_eq!(h264_fmtp_format(fmtp), Some(expected), "{fmtp}");
        }
        for fmtp in [
            "packetization-mode=2;profile-level-id=42e01f",
            "packetization-mode=1;profile-level-id=42e0",
            "packetization-mode=1;profile-level-id=42e0zz",
        ] {
            assert_eq!(h264_fmtp_format(fmtp), None, "{fmtp}");
        }
        assert_eq!(
            constrained_baseline.fmtp_line(),
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
        );
    }

    #[test]
    fn whip_offer_accepts_a_bridge_compatible_h264_alternative() {
        const MULTI_PROFILE_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 98\r\n\
a=sendonly\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f\r\n\
a=rtpmap:98 H264/90000\r\n\
a=fmtp:98 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e029\r\n";

        assert!(
            validate_whip_offer(
                MULTI_PROFILE_OFFER,
                &WebRtcConfig::default(),
                RtmpStreamMode::Default,
            )
            .is_ok()
        );
    }

    #[test]
    fn whip_offer_requires_a_sendable_bridge_codec() {
        const VP8_ONLY_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=sendonly\r\n\
a=rtpmap:96 VP8/90000\r\n";
        const INACTIVE_H264_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=inactive\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";

        for offer in [VP8_ONLY_OFFER, INACTIVE_H264_OFFER] {
            assert!(matches!(
                validate_whip_offer(offer, &WebRtcConfig::default(), RtmpStreamMode::Default,),
                Err(WebRtcError::NoCompatibleWhipMedia)
            ));
        }
    }

    #[test]
    fn whip_offer_states_the_video_codec_the_publisher_sends_with() {
        const H264: &str = "a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";
        const AV1: &str = "a=rtpmap:45 AV1/90000\r\n";
        const VP8: &str = "a=rtpmap:98 VP8/90000\r\n";
        let offer = |formats: &str, mappings: &str| {
            format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                 m=video 9 UDP/TLS/RTP/SAVPF {formats}\r\na=sendonly\r\n{mappings}"
            )
        };
        let video_codec = |offer: &str, mode| {
            validate_whip_offer(offer, &WebRtcConfig::default(), mode)
                .map(|validated| validated.video_codec)
        };

        // A publisher that ranks AV1 first chose it. A retransmission stream that
        // follows it ranks nothing.
        let av1_first = offer(
            "45 96 97",
            &format!("{AV1}{H264}a=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=45\r\n"),
        );
        assert_eq!(
            video_codec(&av1_first, RtmpStreamMode::Default).expect("the offer is accepted"),
            Some(VideoCodec::AV1)
        );
        // One that states AV1 and no H.264 the bridge takes sends AV1.
        for offer in [offer("98 45", &format!("{VP8}{AV1}")), offer("45", AV1)] {
            assert_eq!(
                video_codec(&offer, RtmpStreamMode::Default).expect("the offer is accepted"),
                Some(VideoCodec::AV1),
                "{offer}"
            );
        }
        // One that ranks other codecs ahead of AV1 and states H.264 sends H.264: the
        // codecs a browser states by default.
        let browser_default = offer("98 45 96", &format!("{VP8}{AV1}{H264}"));
        assert_eq!(
            video_codec(&browser_default, RtmpStreamMode::Default).expect("the offer is accepted"),
            Some(VideoCodec::H264)
        );
        // AV1 at another clock rate is no codec to take.
        let other_clock = offer("96 45", &format!("{H264}a=rtpmap:45 AV1/8000\r\n"));
        assert_eq!(
            video_codec(&other_clock, RtmpStreamMode::Default).expect("the offer is accepted"),
            Some(VideoCodec::H264)
        );

        // H.264 the bridge cannot take is refused, unless the publisher sends AV1.
        let incompatible = "a=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=2\r\n";
        assert!(matches!(
            video_codec(&offer("96", incompatible), RtmpStreamMode::Default),
            Err(WebRtcError::IncompatibleWhipVideoCodec)
        ));
        let av1_first = offer("45 96", &format!("{AV1}{incompatible}"));
        assert_eq!(
            video_codec(&av1_first, RtmpStreamMode::Default).expect("AV1 is taken"),
            Some(VideoCodec::AV1)
        );
        // An offer of codecs the bridge takes none of, and video a mode takes none of.
        assert!(matches!(
            video_codec(&offer("98", VP8), RtmpStreamMode::Default),
            Err(WebRtcError::NoCompatibleWhipMedia)
        ));
        assert!(matches!(
            video_codec(&offer("45", AV1), RtmpStreamMode::AudioOnly),
            Err(WebRtcError::NoCompatibleWhipMedia)
        ));
    }

    #[test]
    fn whip_offer_accepts_sendable_opus_for_audio_mode() {
        const OPUS_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=sendonly\r\n\
a=rtpmap:111 opus/48000/2\r\n";

        assert!(
            validate_whip_offer(
                OPUS_OFFER,
                &WebRtcConfig::default(),
                RtmpStreamMode::AudioOnly,
            )
            .is_ok()
        );
    }

    #[test]
    fn whip_offer_yields_the_parameter_sets_it_states_out_of_band() {
        const WITH_SPROP: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=sendonly\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f;sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM4G4g==\r\n";

        let validated = validate_whip_offer(
            WITH_SPROP,
            &WebRtcConfig::default(),
            RtmpStreamMode::Default,
        )
        .expect("the offer is accepted");
        // `Z0IAH5WoFAFuQA==` and `aM4G4g==` are the SPS and the PPS of an encoder.
        assert_eq!(
            validated.parameter_sets,
            Some((
                Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f, 0x95, 0xa8, 0x14, 0x01, 0x6e, 0x40]),
                Bytes::from_static(&[0x68, 0xce, 0x06, 0xe2])
            ))
        );

        let without = validate_whip_offer(
            &WITH_SPROP.replace(";sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM4G4g==", ""),
            &WebRtcConfig::default(),
            RtmpStreamMode::Default,
        )
        .expect("the offer is accepted");
        assert_eq!(without.parameter_sets, None);
    }

    #[tokio::test]
    async fn connection_reports_connected_whenever_the_state_becomes_connected() {
        let (connection_state, _receiver) = watch::channel(RTCPeerConnectionState::New);
        let connected = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler = SyncTvPeerHandler {
            cancel_token: CancellationToken::new(),
            gathering_complete: watch::channel(false).0,
            connection_state,
            remote_track_handler: None,
            on_connected: Some({
                let connected = Arc::clone(&connected);
                Arc::new(move || {
                    connected.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            }),
        };

        for state in [
            RTCPeerConnectionState::New,
            RTCPeerConnectionState::Connecting,
            RTCPeerConnectionState::Connected,
            RTCPeerConnectionState::Disconnected,
            RTCPeerConnectionState::Connected,
        ] {
            handler.on_connection_state_change(state).await;
        }
        assert_eq!(connected.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn builds_configured_ice_server() {
        let config = WebRtcConfig {
            ice_servers: vec![WebRtcIceServer {
                urls: vec!["turn:turn.example.com:3478?transport=udp".to_string()],
                username: "stream-user".to_string(),
                credential: "stream-password".to_string(),
            }],
            ..WebRtcConfig::default()
        };
        let rtc = peer_configuration(&config);
        assert_eq!(rtc.ice_servers().len(), 1);
        assert_eq!(rtc.ice_servers()[0].urls, config.ice_servers[0].urls);
        assert_eq!(rtc.ice_servers()[0].username, "stream-user");
        assert_eq!(rtc.ice_servers()[0].credential, "stream-password");
    }

    /// The addresses of the host candidates of a description, each once.
    fn host_addresses(sdp: &str) -> Vec<String> {
        let mut addresses: Vec<String> = sdp
            .lines()
            .filter_map(|line| line.strip_prefix("a=candidate:"))
            .filter(|candidate| candidate.to_ascii_lowercase().contains(" typ host"))
            .filter_map(|candidate| candidate.split_whitespace().nth(4))
            .map(str::to_owned)
            .collect();
        addresses.sort();
        addresses.dedup();
        addresses
    }

    /// A session that offers to send a video track.
    async fn offering_session(config: &WebRtcConfig) -> Result<(ManagedPeer, String)> {
        let peer = create_peer_connection(config, CancellationToken::new(), PeerOptions::default())
            .await?;
        let (track, _ssrc, _payload_type) = sample_track(RtpCodecKind::Video)?;
        peer.connection
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await?;
        let offer = peer.connection.create_offer(None).await?;
        let offer = gather_local_description(&peer, offer, config).await?;
        Ok((peer, offer))
    }

    #[test]
    fn advertised_address_takes_the_place_of_the_listening_one() {
        let listen: IpAddr = "10.0.0.5".parse().unwrap();
        let advertise: IpAddr = "203.0.113.10".parse().unwrap();
        let sdp = "v=0\r\n\
            a=candidate:1 1 UDP 2130706431 10.0.0.5 50000 typ host\r\n\
            a=candidate:2 1 UDP 2130706430 192.168.1.20 50001 typ host\r\n\
            a=candidate:3 1 UDP 1694498815 203.0.113.10 50002 typ srflx raddr 10.0.0.5 rport 50000\r\n\
            a=end-of-candidates\r\n";
        // The host candidate on the listening address states the advertised
        // one. The host candidate on another address, the server reflexive
        // candidate, and every other line stay as they were.
        assert_eq!(
            advertise_listen_addresses(sdp, &[listen], advertise),
            sdp.replacen("10.0.0.5 50000", "203.0.113.10 50000", 1)
        );
    }

    #[test]
    fn advertised_address_of_every_interface_takes_every_host_candidate() {
        let sdp = "a=candidate:1 1 udp 1 fe80::1 50000 typ host\r\n\
            a=candidate:2 1 udp 1 ::1 50001 typ host";
        let advertised = advertise_listen_addresses(sdp, &[], "::1".parse().unwrap());
        assert_eq!(
            advertised,
            "a=candidate:1 1 udp 1 ::1 50000 typ host\r\n\
            a=candidate:2 1 udp 1 ::1 50001 typ host"
        );
    }

    #[tokio::test]
    async fn a_session_states_the_advertised_address_of_its_listen_address() -> Result<()> {
        let listening = WebRtcConfig {
            listen_ips: vec!["127.0.0.1".parse()?],
            ice_gathering_timeout: Duration::from_secs(5),
            ..WebRtcConfig::default()
        };
        let (peer, offer) = offering_session(&listening).await?;
        assert_eq!(host_addresses(&offer), ["127.0.0.1"]);
        peer.connection.close().await?;

        let behind_nat = WebRtcConfig {
            advertise_ip: Some("127.0.0.2".parse()?),
            ..listening
        };
        let (peer, offer) = offering_session(&behind_nat).await?;
        assert_eq!(host_addresses(&offer), ["127.0.0.2"]);
        peer.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn sessions_listening_on_one_address_connect() -> Result<()> {
        let config = WebRtcConfig {
            listen_ips: vec!["127.0.0.1".parse()?],
            // The address stated is the address listened on, as it is behind
            // no NAT.
            advertise_ip: Some("127.0.0.1".parse()?),
            ice_gathering_timeout: Duration::from_secs(5),
            ..WebRtcConfig::default()
        };
        let (sender, offer) = offering_session(&config).await?;
        let receiver =
            create_peer_connection(&config, CancellationToken::new(), PeerOptions::default())
                .await?;
        receiver
            .connection
            .set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        let answer = receiver.connection.create_answer(None).await?;
        let answer = gather_local_description(&receiver, answer, &config).await?;
        assert_eq!(host_addresses(&answer), ["127.0.0.1"]);
        sender
            .connection
            .set_remote_description(RTCSessionDescription::answer(answer)?)
            .await?;
        wait_for_connected(&sender, Duration::from_secs(5)).await?;
        wait_for_connected(&receiver, Duration::from_secs(5)).await?;
        sender.connection.close().await?;
        receiver.connection.close().await?;
        Ok(())
    }

    #[test]
    fn whip_publish_mode_controls_accepted_tracks() {
        for (mode, audio_direction, video_direction) in [
            (
                RtmpStreamMode::Default,
                RTCRtpTransceiverDirection::Recvonly,
                RTCRtpTransceiverDirection::Recvonly,
            ),
            (
                RtmpStreamMode::VideoOnly,
                RTCRtpTransceiverDirection::Inactive,
                RTCRtpTransceiverDirection::Recvonly,
            ),
            (
                RtmpStreamMode::AudioOnly,
                RTCRtpTransceiverDirection::Recvonly,
                RTCRtpTransceiverDirection::Inactive,
            ),
        ] {
            assert_eq!(
                whip_transceiver_direction(mode, RtpCodecKind::Audio),
                audio_direction
            );
            assert_eq!(
                whip_transceiver_direction(mode, RtpCodecKind::Video),
                video_direction
            );
        }
    }

    #[tokio::test]
    async fn outgoing_tracks_use_the_bridge_codec_capabilities() {
        for (kind, expected_fmtp) in [
            (RtpCodecKind::Video, H264_BRIDGE_FMTP),
            (RtpCodecKind::Audio, OPUS_BRIDGE_FMTP),
        ] {
            let (track, ssrc) = outgoing_track(kind, VideoCodec::H264);
            let codec = track.codec(ssrc).await.expect("track should have a codec");
            assert_eq!(codec.sdp_fmtp_line, expected_fmtp);
        }
    }

    #[tokio::test]
    async fn peer_factory_delivers_h264_track() -> Result<()> {
        let config = WebRtcConfig::default();
        let sender =
            create_peer_connection(&config, CancellationToken::new(), PeerOptions::default())
                .await?;
        let (packet_sender, mut packet_receiver) = mpsc::channel(1);
        let receiver = create_peer_connection(
            &config,
            CancellationToken::new(),
            PeerOptions {
                remote_track_handler: Some(packet_collector(packet_sender, None)),
                ..PeerOptions::default()
            },
        )
        .await?;
        let (track, ssrc, payload_type) = sample_track(RtpCodecKind::Video)?;
        sender
            .connection
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await?;

        let offer = sender.connection.create_offer(None).await?;
        let offer = gather_local_description(&sender, offer, &config).await?;
        receiver
            .connection
            .set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        let answer = receiver.connection.create_answer(None).await?;
        let answer = gather_local_description(&receiver, answer, &config).await?;
        sender
            .connection
            .set_remote_description(RTCSessionDescription::answer(answer)?)
            .await?;
        wait_for_connected(&sender, Duration::from_secs(5)).await?;
        wait_for_connected(&receiver, Duration::from_secs(5)).await?;

        let packet = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                track
                    .write_sample(
                        ssrc,
                        payload_type,
                        &Sample {
                            data: Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]),
                            duration: Duration::from_millis(33),
                            ..Sample::new(Instant::now())
                        },
                        &[],
                    )
                    .await?;
                if let Ok(Some(packet)) =
                    tokio::time::timeout(Duration::from_millis(50), packet_receiver.recv()).await
                {
                    return Ok::<Packet, anyhow::Error>(packet);
                }
            }
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for peer factory RTP"))??;
        assert!(!packet.payload.is_empty());
        sender.connection.close().await?;
        receiver.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn whip_to_whep_forwards_rtp_and_emits_avc_frames() -> Result<()> {
        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (frame_sender, mut frame_receiver) = mpsc::channel(256);
        let (whip_packet_sender, mut whip_packet_receiver) = mpsc::channel(16);
        let (whep_packet_sender, packet_receiver) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Some(packet) = whip_packet_receiver.recv().await {
                if whep_packet_sender.send(packet).await.is_err() {
                    break;
                }
            }
        });

        let publisher =
            create_peer_connection(&config, CancellationToken::new(), PeerOptions::default())
                .await?;
        let (publisher_track, publisher_ssrc, publisher_payload_type) =
            sample_track(RtpCodecKind::Video)?;
        let (publisher_audio_track, _, _) = sample_track(RtpCodecKind::Audio)?;
        publisher
            .connection
            .add_transceiver_from_track(
                publisher_audio_track as Arc<dyn TrackLocal>,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    ..Default::default()
                }),
            )
            .await?;
        publisher
            .connection
            .add_transceiver_from_track(
                Arc::clone(&publisher_track) as Arc<dyn TrackLocal>,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    ..Default::default()
                }),
            )
            .await?;
        let publisher_offer = publisher.connection.create_offer(None).await?;
        let publisher_offer =
            gather_local_description(&publisher, publisher_offer, &config).await?;
        let whip = create_whip_session(
            &publisher_offer,
            FrameDataSender::bounded(frame_sender),
            whip_packet_sender,
            RtmpStreamMode::Default,
            &config,
        )
        .await?;
        publisher
            .connection
            .set_remote_description(RTCSessionDescription::answer(whip.answer_sdp.clone())?)
            .await?;

        let (viewer_packet_sender, mut viewer_packet_receiver) = mpsc::channel(16);
        let viewer = create_peer_connection(
            &config,
            CancellationToken::new(),
            PeerOptions {
                remote_track_handler: Some(packet_collector(
                    viewer_packet_sender,
                    Some(RtpCodecKind::Video),
                )),
                ..PeerOptions::default()
            },
        )
        .await?;
        for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
            viewer
                .connection
                .add_transceiver_from_kind(
                    kind,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        ..Default::default()
                    }),
                )
                .await?;
        }
        let viewer_offer = viewer.connection.create_offer(None).await?;
        let viewer_offer = gather_local_description(&viewer, viewer_offer, &config).await?;
        let whep = create_whep_session(
            &viewer_offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::H264),
                audio: true,
            },
            live_start(),
            &config,
        )
        .await?;
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;

        wait_for_connected(&publisher, Duration::from_secs(5)).await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        let viewer_idr = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for payload in [
                    Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f, 0xe5]),
                    Bytes::from_static(&[0x68, 0xce, 0x06, 0xe2]),
                    Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]),
                ] {
                    publisher_track
                        .write_sample(
                            publisher_ssrc,
                            publisher_payload_type,
                            &Sample {
                                data: payload,
                                duration: Duration::from_millis(33),
                                ..Sample::new(Instant::now())
                            },
                            &[],
                        )
                        .await?;
                }

                if let Ok(Some(packet)) =
                    tokio::time::timeout(Duration::from_millis(100), viewer_packet_receiver.recv())
                        .await
                    && packet
                        .payload
                        .first()
                        .is_some_and(|value| value & 0x1f == 5)
                {
                    return Ok::<Packet, anyhow::Error>(packet);
                }
            }
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for WHEP video RTP"))??;
        assert_eq!(
            viewer_idr.payload,
            Bytes::from_static(&[0x65, 0x88, 0x84, 0x21])
        );

        let sequence_header =
            wait_for_video_frame(&mut frame_receiver, avc_packet_type::AVC_SEQHDR).await?;
        assert_eq!(&sequence_header[..5], &[0x17, 0, 0, 0, 0]);
        let keyframe = wait_for_video_frame(&mut frame_receiver, avc_packet_type::AVC_NALU).await?;
        assert_eq!(&keyframe[..5], &[0x17, 1, 0, 0, 0]);

        whep.close().await?;
        whip.close().await?;
        viewer.connection.close().await?;
        publisher.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_av1_publisher_is_taken_over_whip_and_reaches_whep_viewers() -> Result<()> {
        use crate::av1;
        use crate::av1::fixtures::{frame_obu, sequence_header_obu, temporal_unit};
        use rtc::rtp::{
            codec::av1::{Av1Depacketizer, Av1Payloader},
            header::Header,
            packetizer::{Depacketizer, Payloader},
        };

        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (frame_sender, mut frame_receiver) = mpsc::channel(256);
        let (whip_packet_sender, mut whip_packet_receiver) = mpsc::channel(16);
        let (whep_packet_sender, packet_receiver) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Some(packet) = whip_packet_receiver.recv().await {
                if whep_packet_sender.send(packet).await.is_err() {
                    break;
                }
            }
        });

        // The publisher states AV1 alone, the way a publisher that chose it does.
        let publisher = create_peer_connection(
            &config,
            CancellationToken::new(),
            PeerOptions {
                video_codec: Some(VideoCodec::AV1),
                ..PeerOptions::default()
            },
        )
        .await?;
        let (publisher_track, publisher_ssrc) =
            outgoing_track(RtpCodecKind::Video, VideoCodec::AV1);
        publisher
            .connection
            .add_transceiver_from_track(
                Arc::clone(&publisher_track) as Arc<dyn TrackLocal>,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    ..Default::default()
                }),
            )
            .await?;
        let publisher_offer = publisher.connection.create_offer(None).await?;
        let publisher_offer =
            gather_local_description(&publisher, publisher_offer, &config).await?;
        let whip = create_whip_session(
            &publisher_offer,
            FrameDataSender::bounded(frame_sender),
            whip_packet_sender,
            RtmpStreamMode::Default,
            &config,
        )
        .await?;
        // AV1 alone is negotiated, and the publisher states it for its stream.
        let publisher_av1 = payload_types_of(&whip.answer_sdp, "AV1");
        assert!(!publisher_av1.is_empty(), "{}", whip.answer_sdp);
        assert!(
            payload_types_of(&whip.answer_sdp, "H264").is_empty(),
            "{}",
            whip.answer_sdp
        );
        match frame_receiver.recv().await {
            Some(FrameData::MediaInfo { media_info }) => {
                assert_eq!(media_info.vcodec, VideoCodecType::AV1);
            }
            other => panic!("the publisher states its media first: {other:?}"),
        }
        publisher
            .connection
            .set_remote_description(RTCSessionDescription::answer(whip.answer_sdp.clone())?)
            .await?;

        let (viewer, viewer_offer, mut viewer_video, _) =
            whep_viewer(&config, VideoCodec::AV1).await?;
        let whep = create_whep_session(
            &viewer_offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::AV1),
                audio: true,
            },
            live_start(),
            &config,
        )
        .await?;
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&publisher, Duration::from_secs(5)).await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        // A peer is connected once its side of the handshake is done, and its session
        // carries media a moment later. The publisher sends a frame until it reaches the
        // stream and the viewer, so that the packets under test are not the first the
        // sessions handle.
        let probe = temporal_unit(&[frame_obu(false, 40)]);
        let mut probe = Av1Payloader::default().payload(1_200, &probe)?;
        assert_eq!(probe.len(), 1, "the probe frame fits one packet");
        let mut probe = Packet {
            header: Header {
                version: 2,
                sequence_number: 60_000,
                timestamp: 0,
                marker: true,
                payload_type: publisher_av1[0],
                ssrc: publisher_ssrc,
                ..Default::default()
            },
            payload: probe.remove(0),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut on_stream, mut on_viewer) = (false, false);
        let mut probe_sequence = probe.header.sequence_number;
        while !(on_stream && on_viewer) {
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "the probe frame reached the stream: {on_stream}, the viewer: {on_viewer}"
                );
            }
            // A session drops a packet it received before as a replay, so every probe
            // is a new one.
            probe.header.sequence_number = probe_sequence;
            probe_sequence = probe_sequence.wrapping_add(1);
            publisher_track.write_rtp(probe.clone()).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
            on_stream |= frame_receiver.try_recv().is_ok();
            on_viewer |= viewer_video.try_recv().is_ok();
        }

        // What the packetizer of a publisher makes of a key temporal unit and of an
        // inter one, each with its sequence header in front.
        let sequence_header = sequence_header_obu();
        let units = [
            temporal_unit(&[sequence_header.clone(), frame_obu(true, 40)]),
            temporal_unit(&[frame_obu(false, 40)]),
        ];
        let mut payloader = Av1Payloader::default();
        let mut sent = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let timestamp = u32::try_from(index)?;
            let payloads = payloader.payload(1_200, unit)?;
            let last = payloads.len() - 1;
            for (position, payload) in payloads.into_iter().enumerate() {
                sent.push(Packet {
                    header: Header {
                        version: 2,
                        sequence_number: u16::try_from(sent.len())?,
                        timestamp: timestamp * 3_000,
                        marker: position == last,
                        payload_type: publisher_av1[0],
                        ssrc: publisher_ssrc,
                        ..Default::default()
                    },
                    payload,
                });
            }
        }
        for packet in &sent {
            publisher_track.write_rtp(packet.clone()).await?;
        }

        // The stream gets the packets in the form of Enhanced RTMP: the sequence start
        // with the codec record, then the two coded frames.
        let frames = tokio::time::timeout(Duration::from_secs(5), async {
            let mut frames = Vec::new();
            while frames.len() < 3 {
                match frame_receiver.recv().await {
                    // A probe frame still on its way is an inter one without a header.
                    Some(FrameData::Video { data, .. }) if frames.is_empty() && data[0] == 0xa1 => {
                    }
                    Some(frame @ FrameData::Video { .. }) => frames.push(frame),
                    Some(_) => {}
                    None => break,
                }
            }
            frames
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the AV1 frames"))?;
        assert_eq!(frames.len(), 3);

        // The viewer gets the packets on its own AV1 track, and reads the OBUs back.
        let viewer_av1 = payload_types_of(&whep.answer_sdp, "AV1");
        assert!(!viewer_av1.is_empty(), "{}", whep.answer_sdp);
        let received = publish_until_received(&publisher_track, &sent, &mut viewer_video).await?;
        let mut depacketizer = Av1Depacketizer::default();
        let mut unit = Vec::new();
        for packet in &received {
            assert!(
                viewer_av1.contains(&packet.header.payload_type),
                "{packet:?}"
            );
            unit.extend_from_slice(&depacketizer.depacketize(&packet.payload)?);
        }
        let kinds: Vec<u8> = av1::split_obus(&unit)
            .iter()
            .map(|obu| av1::parse_obu(obu).expect("an OBU").0)
            .collect();
        assert_eq!(
            kinds,
            [av1::OBU_SEQUENCE_HEADER, av1::OBU_FRAME, av1::OBU_FRAME]
        );

        let mut timestamps = Vec::new();
        for (frame, packet_type) in frames.iter().zip([0x90_u8, 0x91, 0xa1]) {
            let FrameData::Video { timestamp, data } = frame else {
                panic!("a video message");
            };
            assert_eq!(data[0], packet_type, "{frame:?}");
            assert_eq!(&data[1..5], b"av01");
            timestamps.push(*timestamp);
        }
        let FrameData::Video { data, .. } = &frames[0] else {
            panic!("a video message");
        };
        assert_eq!(
            av1::parse_av1c(&data[5..]).map(|(header, ..)| header),
            Some(sequence_header)
        );
        let mut coded = frames[1..].iter();
        let key = coded.next().expect("a key frame");
        let inter = coded.next().expect("an inter frame");
        for (frame, kinds) in [
            (key, &[av1::OBU_SEQUENCE_HEADER, av1::OBU_FRAME][..]),
            (inter, &[av1::OBU_FRAME][..]),
        ] {
            let FrameData::Video { data, .. } = frame else {
                panic!("a video message");
            };
            let found: Vec<u8> = av1::split_obus(&data[5..])
                .iter()
                .map(|obu| av1::parse_obu(obu).expect("an OBU").0)
                .collect();
            assert_eq!(found, kinds);
        }
        assert_eq!(timestamps, [0, 0, 33]);

        whep.close().await?;
        whip.close().await?;
        viewer.connection.close().await?;
        publisher.connection.close().await?;
        Ok(())
    }

    /// A publisher that offers one send-only video track, with its gathered offer.
    async fn video_publisher_offer(
        config: &WebRtcConfig,
    ) -> Result<(ManagedPeer, Arc<TrackLocalStaticSample>, u32, u8, String)> {
        let publisher =
            create_peer_connection(config, CancellationToken::new(), PeerOptions::default())
                .await?;
        let (track, ssrc, payload_type) = sample_track(RtpCodecKind::Video)?;
        publisher
            .connection
            .add_transceiver_from_track(
                Arc::clone(&track) as Arc<dyn TrackLocal>,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    ..Default::default()
                }),
            )
            .await?;
        let offer = publisher.connection.create_offer(None).await?;
        let offer = gather_local_description(&publisher, offer, config).await?;
        Ok((publisher, track, ssrc, payload_type, offer))
    }

    #[tokio::test]
    async fn whip_answer_takes_the_dtls_role_opposite_to_the_offer() -> Result<()> {
        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (publisher, _, _, _, offer) = video_publisher_offer(&config).await?;

        for (offer_setup, answer_setup) in [
            ("actpass", "a=setup:active"),
            ("passive", "a=setup:active"),
            ("active", "a=setup:passive"),
        ] {
            let offer = offer.replace("a=setup:actpass", &format!("a=setup:{offer_setup}"));
            let (frame_sender, _frame_receiver) = mpsc::channel(16);
            let (packet_sender, _packet_receiver) = mpsc::channel(16);
            let whip = create_whip_session(
                &offer,
                FrameDataSender::bounded(frame_sender),
                packet_sender,
                RtmpStreamMode::Default,
                &config,
            )
            .await?;
            let setups: Vec<&str> = whip
                .answer_sdp
                .lines()
                .filter(|line| line.starts_with("a=setup:"))
                .collect();
            assert_eq!(setups, [answer_setup], "offer a=setup:{offer_setup}");
            whip.close().await?;
        }

        publisher.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn whip_answer_keeps_the_h264_payload_type_of_a_high_profile_offer() -> Result<()> {
        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (publisher, _, _, _, offer) = video_publisher_offer(&config).await?;

        // A publisher that offers Constrained High Profile only.
        let payload_type = offer
            .lines()
            .find_map(|line| line.strip_prefix("a=rtpmap:")?.strip_suffix(" H264/90000"))
            .context("the offer has an H.264 format")?;
        let high_profile_fmtp = format!(
            "a=fmtp:{payload_type} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f"
        );
        let fmtp_prefix = format!("a=fmtp:{payload_type} ");
        let offer = offer
            .lines()
            .map(|line| {
                if line.starts_with(&fmtp_prefix) {
                    high_profile_fmtp.as_str()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n");

        let (frame_sender, _frame_receiver) = mpsc::channel(16);
        let (packet_sender, _packet_receiver) = mpsc::channel(16);
        let whip = create_whip_session(
            &offer,
            FrameDataSender::bounded(frame_sender),
            packet_sender,
            RtmpStreamMode::Default,
            &config,
        )
        .await?;
        let answer = whip.answer_sdp.lines().collect::<Vec<_>>();
        assert!(
            answer.contains(&format!("a=rtpmap:{payload_type} H264/90000").as_str()),
            "{answer:#?}"
        );
        assert!(answer.contains(&high_profile_fmtp.as_str()), "{answer:#?}");
        let video = answer
            .iter()
            .find(|line| line.starts_with("m=video "))
            .context("the answer has a video section")?;
        assert_ne!(
            video.split_whitespace().nth(1),
            Some("0"),
            "the video section stays open: {answer:#?}"
        );

        whip.close().await?;
        publisher.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn whip_session_emits_the_sequence_header_a_publisher_states_out_of_band() -> Result<()> {
        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (publisher, track, ssrc, payload_type, offer) = video_publisher_offer(&config).await?;
        // The parameter sets of the offer are those of an encoder.
        let offer = offer
            .lines()
            .map(|line| {
                if line.starts_with("a=fmtp:") {
                    format!("{line};sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM4G4g==")
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        let (frame_sender, mut frame_receiver) = mpsc::channel(256);
        let (packet_sender, _packet_receiver) = mpsc::channel(16);
        let whip = create_whip_session(
            &offer,
            FrameDataSender::bounded(frame_sender),
            packet_sender,
            RtmpStreamMode::Default,
            &config,
        )
        .await?;
        publisher
            .connection
            .set_remote_description(RTCSessionDescription::answer(whip.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&publisher, Duration::from_secs(5)).await?;

        // The publisher sends keyframes without any parameter set, repeated until the
        // session has produced both a sequence header and a keyframe.
        let (sequence, keyframe) = tokio::time::timeout(Duration::from_secs(5), async {
            let mut sequence = None;
            loop {
                track
                    .write_sample(
                        ssrc,
                        payload_type,
                        &Sample {
                            data: Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]),
                            duration: Duration::from_millis(33),
                            ..Sample::new(Instant::now())
                        },
                        &[],
                    )
                    .await?;
                while let Ok(Some(frame)) =
                    tokio::time::timeout(Duration::from_millis(100), frame_receiver.recv()).await
                {
                    let FrameData::Video { data, .. } = frame else {
                        continue;
                    };
                    match data.get(1).copied() {
                        Some(avc_packet_type::AVC_SEQHDR) => sequence = Some(data),
                        Some(avc_packet_type::AVC_NALU) => {
                            if let Some(sequence) = sequence.take() {
                                return Ok::<_, anyhow::Error>((sequence, data));
                            }
                        }
                        _ => {}
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the sequence header and a keyframe"))??;
        assert_eq!(&sequence[..5], &[0x17, 0, 0, 0, 0]);
        let sps = [0x67, 0x42, 0x00, 0x1f, 0x95, 0xa8, 0x14, 0x01, 0x6e, 0x40];
        let pps = [0x68, 0xce, 0x06, 0xe2];
        assert!(
            sequence.windows(sps.len()).any(|window| window == sps),
            "{sequence:02x?}"
        );
        assert!(
            sequence.windows(pps.len()).any(|window| window == pps),
            "{sequence:02x?}"
        );
        assert_eq!(&keyframe[..5], &[0x17, 1, 0, 0, 0]);

        whip.close().await?;
        publisher.connection.close().await?;
        Ok(())
    }

    #[test]
    fn trickle_fragment_keeps_the_candidates_the_offer_policy_allows() {
        let public = "1 1 udp 2122260223 1.2.3.4 51711 typ host";
        let private = "1 1 udp 2122260223 192.168.1.7 51711 typ host";
        let fragment = format!(
            "a=ice-ufrag:c7a3\r\na=mid:0\r\na=candidate:{public}\r\na=candidate:{private}\r\na=end-of-candidates\r\n"
        );

        let strict = parse_trickle_ice_fragment(&fragment, &SsrfGuard::strict_policy())
            .expect("the fragment is well-formed");
        assert_eq!(strict.candidates, [format!("candidate:{public}")]);
        assert_eq!(strict.username_fragment.as_deref(), Some("c7a3"));

        let open = parse_trickle_ice_fragment(&fragment, &SsrfGuard::disabled())
            .expect("the fragment is well-formed");
        assert_eq!(
            open.candidates,
            [
                format!("candidate:{public}"),
                format!("candidate:{private}")
            ]
        );
    }

    #[test]
    fn trickle_fragment_with_a_malformed_candidate_is_rejected() {
        for fragment in [
            "a=candidate:1 1 udp 2122260223 192.0.2.1 typ host\r\n",
            "a=candidate:1 1 udp 2122260223 192.0.2.1 port typ host\r\n",
        ] {
            assert!(
                matches!(
                    parse_trickle_ice_fragment(fragment, &SsrfGuard::disabled()),
                    Err(WebRtcError::InvalidSdp(_))
                ),
                "{fragment:?}"
            );
        }
    }

    #[test]
    fn trickle_fragment_restarts_ice_only_with_new_credentials() {
        let remote = IceCredentials {
            username_fragment: String::from("c7a3"),
            password: String::from("secret"),
        };
        let restated = TrickleIceFragment {
            username_fragment: Some(String::from("c7a3")),
            ..Default::default()
        };
        assert!(!restated.restarts_ice(Some(&remote)));
        assert!(!TrickleIceFragment::default().restarts_ice(Some(&remote)));

        let restarted = TrickleIceFragment {
            username_fragment: Some(String::from("9f2e")),
            password: Some(String::from("other")),
            ..Default::default()
        };
        assert!(restarted.restarts_ice(Some(&remote)));
        assert!(!restarted.restarts_ice(None));
    }

    #[tokio::test]
    async fn whip_session_connects_from_trickled_ice_candidates() -> Result<()> {
        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (publisher, track, ssrc, payload_type, gathered) =
            video_publisher_offer(&config).await?;

        // A publisher that sends its offer before it has gathered any candidate.
        let candidates = gathered
            .lines()
            .filter_map(|line| line.strip_prefix("a=candidate:"))
            .map(String::from)
            .collect::<Vec<_>>();
        let offer = gathered
            .lines()
            .filter(|line| !line.starts_with("a=candidate:"))
            .collect::<Vec<_>>()
            .join("\r\n");
        assert!(!candidates.is_empty());
        let (frame_sender, mut frame_receiver) = mpsc::channel(256);
        let (packet_sender, _packet_receiver) = mpsc::channel(16);
        let whip = create_whip_session(
            &offer,
            FrameDataSender::bounded(frame_sender),
            packet_sender,
            RtmpStreamMode::Default,
            &config,
        )
        .await?;
        publisher
            .connection
            .set_remote_description(RTCSessionDescription::answer(whip.answer_sdp.clone())?)
            .await?;

        for candidate in &candidates {
            assert!(
                whip.add_ice_candidates(&format!("a=candidate:{candidate}\r\n"))
                    .await?,
                "{candidate}"
            );
        }
        assert!(whip.add_ice_candidates("a=end-of-candidates\r\n").await?);
        // The candidate reaches the ICE agent, which rejects one it cannot read.
        assert!(matches!(
            whip.add_ice_candidates("a=candidate:1 1 bogus 2122260223 127.0.0.1 9 typ host\r\n")
                .await,
            Err(WebRtcError::InvalidSdp(_))
        ));
        // An ICE restart is not supported.
        assert!(
            !whip
                .add_ice_candidates(
                    "a=ice-ufrag:9f2e\r\na=ice-pwd:other\r\na=candidate:1 1 udp 2122260223 127.0.0.1 9 typ host\r\n"
                )
                .await?
        );

        wait_for_connected(&publisher, Duration::from_secs(5)).await?;
        // The samples are repeated until one arrives: the session may still be completing its
        // handshake when the publisher starts sending.
        let keyframe = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for payload in [
                    Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f, 0xe5]),
                    Bytes::from_static(&[0x68, 0xce, 0x06, 0xe2]),
                    Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]),
                ] {
                    track
                        .write_sample(
                            ssrc,
                            payload_type,
                            &Sample {
                                data: payload,
                                duration: Duration::from_millis(33),
                                ..Sample::new(Instant::now())
                            },
                            &[],
                        )
                        .await?;
                }
                if let Ok(Some(frame)) =
                    tokio::time::timeout(Duration::from_millis(100), frame_receiver.recv()).await
                    && let FrameData::Video { data, .. } = frame
                    && data.get(1).copied() == Some(avc_packet_type::AVC_NALU)
                {
                    return Ok::<Bytes, anyhow::Error>(data);
                }
            }
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the video frame"))??;
        assert_eq!(&keyframe[..5], &[0x17, 1, 0, 0, 0]);

        whip.close().await?;
        publisher.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn whip_session_ends_when_streamhub_stops_reading_packets() -> Result<()> {
        let config = WebRtcConfig {
            ice_gathering_timeout: Duration::from_secs(5),
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (publisher, track, ssrc, payload_type, offer) = video_publisher_offer(&config).await?;
        let (frame_sender, _frame_receiver) = mpsc::channel(16);
        let (packet_sender, packet_receiver) = mpsc::channel(16);
        drop(packet_receiver);
        let whip = create_whip_session(
            &offer,
            FrameDataSender::bounded(frame_sender),
            packet_sender,
            RtmpStreamMode::Default,
            &config,
        )
        .await?;
        publisher
            .connection
            .set_remote_description(RTCSessionDescription::answer(whip.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&publisher, Duration::from_secs(5)).await?;

        let token = whip.cancellation_token();
        let publish_until_the_session_ends = async {
            while !token.is_cancelled() {
                track
                    .write_sample(
                        ssrc,
                        payload_type,
                        &Sample {
                            data: Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]),
                            duration: Duration::from_millis(33),
                            ..Sample::new(Instant::now())
                        },
                        &[],
                    )
                    .await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(10), publish_until_the_session_ends)
            .await
            .map_err(|_| {
                anyhow!("WHIP session stayed open after StreamHub dropped its stream")
            })??;
        assert!(token.is_cancelled());

        whip.close().await?;
        publisher.connection.close().await?;
        Ok(())
    }

    /// A viewer that offers to receive audio and video, and collects the RTP it is sent.
    async fn whep_viewer(
        config: &WebRtcConfig,
        video_codec: VideoCodec,
    ) -> Result<(
        ManagedPeer,
        String,
        mpsc::Receiver<Packet>,
        mpsc::Receiver<Packet>,
    )> {
        let (video_sender, video_receiver) = mpsc::channel(256);
        let (audio_sender, audio_receiver) = mpsc::channel(256);
        let video = packet_collector(video_sender, Some(RtpCodecKind::Video));
        let audio = packet_collector(audio_sender, Some(RtpCodecKind::Audio));
        let viewer = create_peer_connection(
            config,
            CancellationToken::new(),
            PeerOptions {
                remote_track_handler: Some(Arc::new(move |track| {
                    let video = video(track.clone());
                    let audio = audio(track);
                    Box::pin(async move {
                        video.await;
                        audio.await;
                    })
                })),
                video_codec: Some(video_codec),
                ..PeerOptions::default()
            },
        )
        .await?;
        for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
            viewer
                .connection
                .add_transceiver_from_kind(
                    kind,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        ..Default::default()
                    }),
                )
                .await?;
        }
        let offer = viewer.connection.create_offer(None).await?;
        let offer = gather_local_description(&viewer, offer, config).await?;
        Ok((viewer, offer, video_receiver, audio_receiver))
    }

    /// The lines of the media section of a description that is of a kind, from its
    /// `m=` line to the next one.
    fn media_section_of<'a>(description: &'a str, kind: &str) -> Option<&'a str> {
        let start = description.find(&format!("m={kind} ")[..])?;
        let rest = &description[start..];
        let end = rest[1..].find("\nm=").map_or(rest.len(), |end| end + 1);
        Some(&rest[..end])
    }

    /// The payload types a description maps a codec to.
    fn payload_types_of(description: &str, codec: &str) -> Vec<u8> {
        description
            .lines()
            .filter_map(|line| line.strip_prefix("a=rtpmap:"))
            .filter_map(|mapping| {
                let (payload_type, encoding) = mapping.split_once(' ')?;
                let name = encoding.split('/').next()?;
                name.eq_ignore_ascii_case(codec)
                    .then(|| payload_type.parse::<u8>().ok())
                    .flatten()
            })
            .collect()
    }

    /// A packet as the bridge leaves it: its payload type is the negotiation's to set.
    fn bridge_packet(audio: bool, sequence: u16, payload: &[u8]) -> PacketData {
        let packet = Packet {
            header: rtc::rtp::header::Header {
                version: 2,
                sequence_number: sequence,
                timestamp: 0,
                ..Default::default()
            },
            payload: Bytes::copy_from_slice(payload),
        };
        let data = packet.marshal();
        let data = match data {
            Ok(data) => data.freeze(),
            Err(_) => Bytes::new(),
        };
        if audio {
            PacketData::Audio { timestamp: 0, data }
        } else {
            PacketData::Video {
                timestamp: 0,
                data,
                keyframe: false,
            }
        }
    }

    /// Feeds packets of consecutive sequence numbers to a session until the viewer has
    /// sent `count` of them back.
    async fn send_until_received(
        packets: &mpsc::Sender<PacketData>,
        receiver: &mut mpsc::Receiver<Packet>,
        audio: bool,
        payload: &[u8],
        count: usize,
    ) -> Result<Vec<Packet>> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            let mut sequence = 0_u16;
            while received.len() < count {
                packets
                    .send(bridge_packet(audio, sequence, payload))
                    .await?;
                sequence = sequence.wrapping_add(1);
                if let Ok(Some(packet)) =
                    tokio::time::timeout(Duration::from_millis(20), receiver.recv()).await
                {
                    received.push(packet);
                }
            }
            Ok(received)
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the viewer to receive RTP"))?
    }

    /// Writes the packets of a publisher's track again and again until the viewer has
    /// received them all, and returns them in order. A viewer is connected once it has
    /// sent the last flight of its handshake, while its session gets its keys when it
    /// receives that flight, and drops the packets that reach it before.
    async fn publish_until_received(
        track: &TrackLocalStaticRTP,
        packets: &[Packet],
        receiver: &mut mpsc::Receiver<Packet>,
    ) -> Result<Vec<Packet>> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for packet in packets {
                    track.write_rtp(packet.clone()).await?;
                }
                let mut received = Vec::new();
                while received.len() < packets.len() {
                    let expected = u16::try_from(received.len())?;
                    let packet =
                        tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
                    let Ok(Some(packet)) = packet else {
                        break;
                    };
                    // What a former round left behind belongs to it as much as to this one.
                    if packet.header.sequence_number != expected {
                        continue;
                    }
                    received.push(packet);
                }
                if received.len() == packets.len() {
                    return Ok(received);
                }
            }
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the viewer to receive AV1"))?
    }

    #[tokio::test]
    async fn whep_session_answers_a_viewer_that_receives_the_stream_media() -> Result<()> {
        let config = WebRtcConfig {
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (viewer, offer, mut video_receiver, mut audio_receiver) =
            whep_viewer(&config, VideoCodec::H264).await?;
        let (packets, packet_receiver) = mpsc::channel(256);
        let whep = create_whep_session(
            &offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::H264),
                audio: true,
            },
            live_start(),
            &config,
        )
        .await?;
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        // The payload types are the viewer's own: the bridge leaves them at zero, and a
        // publisher's negotiation need not match the viewer's.
        let h264 = payload_types_of(&whep.answer_sdp, "H264");
        let opus = payload_types_of(&whep.answer_sdp, "opus");
        assert!(!h264.is_empty(), "{}", whep.answer_sdp);
        assert!(!opus.is_empty(), "{}", whep.answer_sdp);
        for packet in
            send_until_received(&packets, &mut video_receiver, false, &[0x65, 0x88, 0x84], 3)
                .await?
        {
            assert!(h264.contains(&packet.header.payload_type), "{packet:?}");
            assert_ne!(packet.header.ssrc, 0);
            assert_eq!(packet.payload, &[0x65, 0x88, 0x84][..]);
        }
        for packet in
            send_until_received(&packets, &mut audio_receiver, true, &[0xf8, 0xff, 0xfe], 3).await?
        {
            assert!(opus.contains(&packet.header.payload_type), "{packet:?}");
            assert_ne!(packet.header.ssrc, 0);
            assert_eq!(packet.payload, &[0xf8, 0xff, 0xfe][..]);
        }
        whep.close().await?;
        viewer.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_whep_viewer_starts_from_the_key_frame_once_it_is_connected() -> Result<()> {
        use crate::streamhub::packet_cache::PacketCache;

        let config = WebRtcConfig {
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (packets, packet_receiver) = mpsc::channel(256);
        // A viewer joins a stream mid-GOP. The stream hub keeps the video packets since
        // the key frame, a frame the stream states with the packet that ends it.
        let cache = Arc::new(PacketCache::new());
        let payloads: Vec<Vec<u8>> = (0..30_u8).map(|sequence| vec![sequence; 60]).collect();
        let mut state = cache.lock().await;
        for (sequence, payload) in payloads.iter().enumerate() {
            let mut packet = bridge_packet(false, sequence as u16, payload);
            if let PacketData::Video { keyframe, .. } = &mut packet {
                *keyframe = sequence + 1 == payloads.len();
            }
            state.store(&packet);
        }
        drop(state);
        let (viewer, offer, mut video_receiver, _) = whep_viewer(&config, VideoCodec::H264).await?;
        let whep = create_whep_session(
            &offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::H264),
                audio: false,
            },
            ViewerStart::Packets(cache.reader()),
            &config,
        )
        .await?;
        // What reaches the viewer before its connection is up goes out to nothing.
        for sequence in 200..205 {
            packets
                .send(bridge_packet(false, sequence, &[0xee; 10]))
                .await?;
        }
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        // Each packet since the key frame arrives once, in order.
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            while received.len() < payloads.len() {
                received.push(video_receiver.recv().await);
            }
            received
        })
        .await
        .map_err(|_| anyhow!("timed out waiting for the frames since the key frame"))?;
        for (packet, payload) in received.into_iter().zip(&payloads) {
            let packet = packet.expect("the stream of the viewer is live");
            assert_eq!(packet.payload, payload[..]);
        }
        // And the packets that follow, none of before the connection among them.
        for packet in
            send_until_received(&packets, &mut video_receiver, false, &[0x65, 0x88, 0x84], 3)
                .await?
        {
            assert_eq!(packet.payload, &[0x65, 0x88, 0x84][..]);
        }
        whep.close().await?;
        viewer.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_viewer_of_a_stream_with_no_start_gets_the_packets_from_its_connection_on()
    -> Result<()> {
        let config = WebRtcConfig {
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (packets, packet_receiver) = mpsc::channel(256);
        let (viewer, offer, mut video_receiver, _) = whep_viewer(&config, VideoCodec::H264).await?;
        let whep = create_whep_session(
            &offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::H264),
                audio: false,
            },
            ViewerStart::Live,
            &config,
        )
        .await?;
        for sequence in 200..205 {
            packets
                .send(bridge_packet(false, sequence, &[0xee; 10]))
                .await?;
        }
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        // None of what reached the viewer before its connection is up arrives: it
        // starts mid-GOP. The packets after it do.
        for packet in
            send_until_received(&packets, &mut video_receiver, false, &[0x65, 0x88, 0x84], 3)
                .await?
        {
            assert_eq!(packet.payload, &[0x65, 0x88, 0x84][..]);
        }
        whep.close().await?;
        viewer.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_h265_stream_is_sent_on_an_h265_track() -> Result<()> {
        let config = WebRtcConfig {
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (viewer, offer, mut video_receiver, _) = whep_viewer(&config, VideoCodec::H265).await?;
        // A viewer whose media engine states no H.265 has nothing to negotiate.
        assert!(!payload_types_of(&offer, "H265").is_empty(), "{offer}");
        let (packets, packet_receiver) = mpsc::channel(256);
        let whep = create_whep_session(
            &offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::H265),
                audio: false,
            },
            live_start(),
            &config,
        )
        .await?;
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        let h265 = payload_types_of(&whep.answer_sdp, "H265");
        assert!(!h265.is_empty(), "{}", whep.answer_sdp);
        // The session states only the codec of the stream.
        assert!(payload_types_of(&whep.answer_sdp, "H264").is_empty());
        // The viewer is promised no audio the stream does not have.
        let audio = media_section_of(&whep.answer_sdp, "audio").unwrap_or_default();
        assert!(audio.contains("a=inactive"), "{}", whep.answer_sdp);
        assert!(
            media_section_of(&whep.answer_sdp, "video")
                .is_some_and(|section| section.contains("a=sendonly")),
            "{}",
            whep.answer_sdp
        );
        let received = send_until_received(
            &packets,
            &mut video_receiver,
            false,
            &[0x26, 0x01, 0xaa, 0xbb],
            3,
        )
        .await?;
        for received in received {
            assert!(h265.contains(&received.header.payload_type));
            assert_eq!(received.payload, &[0x26, 0x01, 0xaa, 0xbb][..]);
        }
        whep.close().await?;
        viewer.connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_av1_stream_is_sent_on_an_av1_track() -> Result<()> {
        let config = WebRtcConfig {
            ssrf_guard: SsrfGuard::disabled(),
            ..WebRtcConfig::default()
        };
        let (viewer, offer, mut video_receiver, _) = whep_viewer(&config, VideoCodec::AV1).await?;
        assert!(!payload_types_of(&offer, "AV1").is_empty(), "{offer}");
        let (packets, packet_receiver) = mpsc::channel(256);
        let whep = create_whep_session(
            &offer,
            packet_receiver,
            WhepMedia {
                video: Some(VideoCodec::AV1),
                audio: false,
            },
            live_start(),
            &config,
        )
        .await?;
        viewer
            .connection
            .set_remote_description(RTCSessionDescription::answer(whep.answer_sdp.clone())?)
            .await?;
        wait_for_connected(&viewer, Duration::from_secs(5)).await?;

        // The session states only the codec of the stream.
        let av1 = payload_types_of(&whep.answer_sdp, "AV1");
        assert!(!av1.is_empty(), "{}", whep.answer_sdp);
        for other in ["H264", "H265"] {
            assert!(
                payload_types_of(&whep.answer_sdp, other).is_empty(),
                "{}",
                whep.answer_sdp
            );
        }
        let audio = media_section_of(&whep.answer_sdp, "audio").unwrap_or_default();
        assert!(audio.contains("a=inactive"), "{}", whep.answer_sdp);
        // An aggregation header, then an OBU: the packet goes out as it came.
        let unit = [0x80, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x42];
        let received = send_until_received(&packets, &mut video_receiver, false, &unit, 3).await?;
        for received in received {
            assert!(av1.contains(&received.header.payload_type));
            assert_eq!(received.payload, &unit[..]);
        }
        whep.close().await?;
        viewer.connection.close().await?;
        Ok(())
    }

    #[test]
    fn the_packets_a_viewer_starts_with_are_spread_over_time() {
        let queued = PACED_PACKETS * 10;
        let mut pacer = BurstPacer::new(queued);
        let pauses = (0..queued)
            .filter(|_| pacer.pause_after_packet().is_some())
            .count();
        // Ten chunks of packets, a pause between each two of them.
        assert_eq!(pauses, 9);
        // The packets of the live stream that follow go out without a pause.
        assert!(pacer.pause_after_packet().is_none());

        // A burst shorter than the pause interval goes out at once.
        let mut pacer = BurstPacer::new(PACED_PACKETS - 1);
        assert!(
            (0..PACED_PACKETS - 1).all(|_| pacer.pause_after_packet().is_none()),
            "a short burst is not paused"
        );
        assert!(BurstPacer::new(0).pause_after_packet().is_none());
    }

    #[test]
    fn whep_offer_has_to_receive_the_video_codec_of_the_stream() {
        const H264_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=recvonly\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=recvonly\r\n\
a=rtpmap:111 opus/48000/2\r\n";
        const H265_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 100\r\n\
a=recvonly\r\n\
a=rtpmap:100 H265/90000\r\n\
a=fmtp:100 level-id=150;profile-id=1;tier-flag=0;tx-mode=SRST\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=recvonly\r\n\
a=rtpmap:111 opus/48000/2\r\n";
        const AV1_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 45\r\n\
a=recvonly\r\n\
a=rtpmap:45 AV1/90000\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=recvonly\r\n\
a=rtpmap:111 opus/48000/2\r\n";
        const VP8_ONLY_OFFER: &str = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 100\r\n\
a=recvonly\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtpmap:100 AV1/90000\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=recvonly\r\n\
a=rtpmap:111 opus/48000/2\r\n";
        let config = WebRtcConfig::default();
        let h264 = WhepMedia {
            video: Some(VideoCodec::H264),
            audio: true,
        };
        let h265 = WhepMedia {
            video: Some(VideoCodec::H265),
            audio: true,
        };
        let av1 = WhepMedia {
            video: Some(VideoCodec::AV1),
            audio: true,
        };
        let audio_only = WhepMedia {
            video: None,
            audio: true,
        };
        let video_only = WhepMedia {
            video: Some(VideoCodec::H264),
            audio: false,
        };
        let inactive_audio =
            H264_OFFER.replace("a=recvonly\r\na=rtpmap:111", "a=inactive\r\na=rtpmap:111");
        let telephone_audio = H264_OFFER.replace("opus/48000/2", "PCMU/8000");
        let receivable = |media, offer: &str| {
            validate_whep_offer(offer, media, &config).map(|(_, media, _)| media)
        };

        // A stream is played by an offer that receives its video codec.
        for (media, offer, expected) in [
            (h264, H264_OFFER, h264),
            (h265, H265_OFFER, h265),
            (av1, AV1_OFFER, av1),
            // Among the codecs the viewer states, the one of the stream is picked.
            (av1, VP8_ONLY_OFFER, av1),
            (audio_only, H264_OFFER, audio_only),
            (video_only, H264_OFFER, video_only),
            // A viewer that takes no audio still gets the video.
            (h264, inactive_audio.as_str(), video_only),
        ] {
            assert_eq!(
                receivable(media, offer).expect("the offer is accepted"),
                expected,
                "{offer}"
            );
        }
        // A viewer that cannot decode the video is refused, whatever else it receives.
        for (media, offer) in [
            (h264, VP8_ONLY_OFFER),
            (h264, H265_OFFER),
            (h265, H264_OFFER),
            (av1, H264_OFFER),
            (h264, AV1_OFFER),
            (audio_only, telephone_audio.as_str()),
        ] {
            assert!(
                matches!(
                    receivable(media, offer),
                    Err(WebRtcError::NoCompatibleWhepMedia)
                ),
                "{offer}"
            );
        }
    }
}
