use std::net::{IpAddr, SocketAddr};

use hmac::{Hmac, KeyInit, Mac};
use rand::RngExt;
use sha1::Sha1;

use crate::srt::config::{SrtConfig, negotiated_ts_payload_size, validate_passphrase};
use crate::srt::crypto::{KeySize, SrtCryptoContext};
use crate::srt::errors::SrtError;
use crate::srt::packet::{
    ControlPacket, ControlType, CoreRejectReason, DataEncryption, DataPacket, HandshakeControlInfo,
    HandshakeVsInfo, HsV5Info, KeyingMaterialMessage, KmResponse, RejectReason,
    SRT_VERSION_CURRENT, SeqNumber, ServerRejectReason, ShakeType, SocketType, SrtControlPacket,
    SrtHsExtension, SrtShakeFlags,
};
use crate::srt::streamid::StreamIdInfo;

type HmacSha1 = Hmac<Sha1>;

/// Generates a random non-zero SRT Socket ID (`!= 0` and `!= reserved`).
pub fn random_socket_id(reserved: u32) -> u32 {
    let mut rng = rand::rng();
    loop {
        let id = rng.random::<u32>();
        if id != 0 && id != reserved {
            return id;
        }
    }
}

/// Stateless HMAC-SHA1 SYN Cookie generator and verifier for zero-allocation Induction flood defense.
#[derive(Clone)]
pub struct SynCookieJar {
    secret: [u8; 32],
}

impl Default for SynCookieJar {
    fn default() -> Self {
        Self::new()
    }
}

impl SynCookieJar {
    pub fn new() -> Self {
        let mut secret = [0u8; 32];
        rand::rng().fill(&mut secret);
        Self { secret }
    }

    pub const fn with_secret(secret: [u8; 32]) -> Self {
        Self { secret }
    }

    /// Computes a deterministic non-zero 32-bit cookie for `(peer, time_bucket)`.
    /// Typically `time_bucket = unix_timestamp_secs / 60` (60-second rotation window).
    pub fn generate(&self, peer: SocketAddr, time_bucket: u64) -> i32 {
        let mut mac = HmacSha1::new_from_slice(&self.secret).expect("HMAC key valid");
        match peer.ip() {
            IpAddr::V4(v4) => {
                mac.update(&[4]);
                mac.update(&v4.octets());
            }
            IpAddr::V6(v6) => {
                mac.update(&[6]);
                mac.update(&v6.octets());
            }
        }
        mac.update(&peer.port().to_be_bytes());
        mac.update(&time_bucket.to_be_bytes());
        let digest = mac.finalize().into_bytes();
        let raw = i32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        if raw == 0 || raw == -1 { 1 } else { raw }
    }

    /// Accepts cookies from either `current_bucket` or `current_bucket - 1` for seamless bucket rollover.
    pub fn verify(&self, peer: SocketAddr, current_bucket: u64, cookie: i32) -> bool {
        if cookie == 0 || cookie == -1 {
            return false;
        }
        cookie == self.generate(peer, current_bucket)
            || cookie == self.generate(peer, current_bucket.wrapping_sub(1))
    }
}

/// Bidirectional crypto state negotiated during HSv5 Conclusion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCrypto {
    pub tx: SrtCryptoContext,
    pub rx: SrtCryptoContext,
}

impl SessionCrypto {
    pub fn shared(ctx: SrtCryptoContext) -> Self {
        Self {
            tx: ctx.clone(),
            rx: ctx,
        }
    }

    pub fn encrypt_packet(&self, pkt: &mut DataPacket) -> Result<(), SrtError> {
        self.tx.encrypt_packet(pkt)
    }

    pub fn decrypt_packet(&self, pkt: &mut DataPacket) -> Result<(), SrtError> {
        self.rx.decrypt_packet(pkt)
    }
}

/// Final session parameters agreed upon by either Listener or Caller after HSv5 Conclusion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiatedSession {
    pub local_socket_id: u32,
    pub peer_socket_id: u32,
    pub peer_addr: SocketAddr,
    pub init_send_seq: SeqNumber,
    pub init_recv_seq: SeqNumber,
    pub max_packet_size: u32,
    pub max_flow_window: u32,
    pub max_ts_payload_size: usize,
    pub recv_latency_ms: u16,
    pub send_latency_ms: u16,
    pub peer_flags: SrtShakeFlags,
    pub raw_stream_id: Option<String>,
    pub stream_id: Option<StreamIdInfo>,
    pub crypto: Option<SessionCrypto>,
}

impl NegotiatedSession {
    /// Applies session-level decryption validation to an incoming `DataPacket`.
    pub fn open_data_packet(&self, pkt: &mut DataPacket) -> Result<(), SrtError> {
        match (&self.crypto, pkt.encryption) {
            (None, DataEncryption::None) => Ok(()),
            (None, slot) => Err(SrtError::UnexpectedEncryptedPacket(slot)),
            (Some(_), DataEncryption::None) => Err(SrtError::UnexpectedUnencryptedPacket),
            (Some(crypto), _) => crypto.decrypt_packet(pkt),
        }
    }

    /// Applies session-level encryption (if configured) to an outgoing `DataPacket`.
    pub fn seal_data_packet(&self, pkt: &mut DataPacket) -> Result<(), SrtError> {
        if let Some(crypto) = &self.crypto {
            crypto.encrypt_packet(pkt)
        } else {
            pkt.encryption = DataEncryption::None;
            Ok(())
        }
    }
}

/// Validated HSv5 Conclusion request awaiting final `local_socket_id` assignment (and optional
/// async `Auth` / `Hub` admission checks in `SrtServer`).
#[derive(Clone, Debug)]
pub struct VerifiedConclusion {
    pub peer_addr: SocketAddr,
    pub req_info: HandshakeControlInfo,
    pub peer_hs: SrtHsExtension,
    pub stream_id: StreamIdInfo,
    pub raw_stream_id: String,
    pub crypto_and_rsp: Option<(SessionCrypto, KeyingMaterialMessage)>,
    local_latency_ms: u16,
    local_max_packet_size: u32,
    local_max_flow_window: u32,
}

impl VerifiedConclusion {
    /// Completes the Listener handshake, returning `(conclusion_response_packet, negotiated_session)`.
    pub fn accept(
        self,
        local_socket_id: u32,
        timestamp: u32,
    ) -> (ControlPacket, NegotiatedSession) {
        let max_packet_size = self
            .local_max_packet_size
            .min(self.req_info.max_packet_size);
        let max_flow_window = self
            .local_max_flow_window
            .min(self.req_info.max_flow_window)
            .max(32);
        let recv_latency_ms = self.local_latency_ms.max(self.peer_hs.send_tsbpd_delay_ms);
        let send_latency_ms = self.local_latency_ms.max(self.peer_hs.recv_tsbpd_delay_ms);
        let max_ts_payload_size =
            negotiated_ts_payload_size(max_packet_size, self.peer_addr.is_ipv6());

        let (crypto, crypto_size, ext_km) = match self.crypto_and_rsp {
            Some((c, km_rsp)) => {
                let sz = c.tx.key_size();
                (
                    Some(c),
                    Some(sz),
                    Some(SrtControlPacket::KeyRefreshResponse(KmResponse::Material(
                        km_rsp,
                    ))),
                )
            }
            None => (None, None, None),
        };

        let mut flags = SrtShakeFlags::LIVE_DEFAULT;
        if !self.peer_hs.flags.contains(SrtShakeFlags::REXMITFLG) {
            flags.remove(SrtShakeFlags::REXMITFLG);
        }

        let hs_rsp = SrtControlPacket::HandshakeResponse(SrtHsExtension {
            srt_version: SRT_VERSION_CURRENT,
            flags,
            recv_tsbpd_delay_ms: recv_latency_ms,
            send_tsbpd_delay_ms: send_latency_ms,
        });

        // Echo Caller's initial sequence number so both `libsrt` and `srt-rs` peers agree on ISN.
        let shared_isn = self.req_info.init_seq_num;

        let rsp_pkt = ControlPacket {
            timestamp,
            dest_sockid: self.req_info.socket_id,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: shared_isn,
                max_packet_size,
                max_flow_window,
                shake_type: ShakeType::Conclusion,
                socket_id: local_socket_id,
                syn_cookie: self.req_info.syn_cookie,
                peer_addr: self.peer_addr.ip(),
                info: HandshakeVsInfo::V5(HsV5Info {
                    crypto_size,
                    ext_hs: Some(hs_rsp),
                    ext_km,
                    sid: None,
                    congestion: None,
                }),
            })),
        };

        let session = NegotiatedSession {
            local_socket_id,
            peer_socket_id: self.req_info.socket_id,
            peer_addr: self.peer_addr,
            init_send_seq: shared_isn,
            init_recv_seq: shared_isn,
            max_packet_size,
            max_flow_window,
            max_ts_payload_size,
            recv_latency_ms,
            send_latency_ms,
            peer_flags: self.peer_hs.flags,
            raw_stream_id: Some(self.raw_stream_id),
            stream_id: Some(self.stream_id),
            crypto,
        };

        (rsp_pkt, session)
    }
}

/// Outcome of processing an incoming Listener handshake packet before async admission.
#[derive(Clone, Debug)]
pub enum ListenerHandshakeStep {
    /// Reply immediately (Induction SYN Cookie response or Conclusion Rejection packet).
    SendPacket(ControlPacket),
    /// Conclusion verified; caller can perform Auth/Hub admission and call `VerifiedConclusion::accept`
    /// (or `HandshakeListener::build_rejection` if admission fails).
    ConclusionVerified(Box<VerifiedConclusion>),
}

/// Stateless Listener-side HSv5 handshake processor.
#[derive(Clone)]
pub struct HandshakeListener {
    listener_socket_id: u32,
    latency_ms: u16,
    max_packet_size: u32,
    max_flow_window: u32,
    passphrase: Option<String>,
    pbkeylen: Option<KeySize>,
    cookies: SynCookieJar,
}

impl HandshakeListener {
    pub fn new(config: &SrtConfig, listener_socket_id: u32) -> Result<Self, SrtError> {
        config.validate()?;
        let listener_socket_id = if listener_socket_id == 0 {
            1
        } else {
            listener_socket_id
        };
        Ok(Self {
            listener_socket_id,
            latency_ms: config.latency_ms,
            max_packet_size: config.max_packet_size,
            max_flow_window: config.max_flow_window,
            passphrase: config.passphrase.clone(),
            pbkeylen: config.pbkeylen,
            cookies: SynCookieJar::new(),
        })
    }

    #[must_use]
    pub fn with_cookie_jar(mut self, cookies: SynCookieJar) -> Self {
        self.cookies = cookies;
        self
    }

    #[inline]
    pub const fn listener_socket_id(&self) -> u32 {
        self.listener_socket_id
    }

    /// Handles an incoming Handshake `HandshakeControlInfo` (either `Induction` or `Conclusion`).
    pub fn handle_handshake(
        &self,
        req: &HandshakeControlInfo,
        peer_addr: SocketAddr,
        timestamp: u32,
        time_bucket: u64,
    ) -> Result<ListenerHandshakeStep, SrtError> {
        match req.shake_type {
            ShakeType::Induction => {
                let pkt = self.handle_induction(req, peer_addr, timestamp, time_bucket)?;
                Ok(ListenerHandshakeStep::SendPacket(pkt))
            }
            ShakeType::Conclusion => self.verify_conclusion(req, peer_addr, timestamp, time_bucket),
            _ => Err(SrtError::UnexpectedHandshake(
                "listener only accepts Induction or Conclusion handshakes",
            )),
        }
    }

    /// Processes Phase 1 (`Induction`) without allocating session state, returning the HSv5
    /// Induction response carrying the HMAC SYN Cookie and `SRT_MAGIC_CODE (0x4A17)`.
    pub fn handle_induction(
        &self,
        req: &HandshakeControlInfo,
        peer_addr: SocketAddr,
        timestamp: u32,
        time_bucket: u64,
    ) -> Result<ControlPacket, SrtError> {
        if req.shake_type != ShakeType::Induction {
            return Err(SrtError::UnexpectedHandshake("expected Induction"));
        }
        if let HandshakeVsInfo::V4(sock_ty) = req.info
            && sock_ty != SocketType::Datagram
        {
            return Ok(self.build_rejection(
                req,
                peer_addr,
                timestamp,
                CoreRejectReason::MessageApi.into(),
            ));
        }

        let cookie = self.cookies.generate(peer_addr, time_bucket);
        let advertised_crypto = if self.passphrase.is_some() {
            Some(self.pbkeylen.unwrap_or(KeySize::Aes128))
        } else {
            None
        };

        Ok(ControlPacket {
            timestamp,
            dest_sockid: req.socket_id,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: req.init_seq_num,
                max_packet_size: self.max_packet_size,
                max_flow_window: self.max_flow_window,
                shake_type: ShakeType::Induction,
                socket_id: self.listener_socket_id,
                syn_cookie: cookie,
                peer_addr: peer_addr.ip(),
                info: HandshakeVsInfo::V5(HsV5Info {
                    crypto_size: advertised_crypto,
                    ..HsV5Info::default()
                }),
            })),
        })
    }

    /// Validates Phase 2 (`Conclusion`): cookie, Live mode flags, `StreamID` syntax & path safety,
    /// and optional `KMREQ` passphrase unwrapping.
    pub fn verify_conclusion(
        &self,
        req: &HandshakeControlInfo,
        peer_addr: SocketAddr,
        timestamp: u32,
        time_bucket: u64,
    ) -> Result<ListenerHandshakeStep, SrtError> {
        if !self.cookies.verify(peer_addr, time_bucket, req.syn_cookie) {
            return Err(SrtError::InvalidCookie);
        }

        let HandshakeVsInfo::V5(v5) = &req.info else {
            return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                req,
                peer_addr,
                timestamp,
                ServerRejectReason::Version.into(),
            )));
        };

        let Some(SrtControlPacket::HandshakeRequest(peer_hs)) = v5.ext_hs else {
            return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                req,
                peer_addr,
                timestamp,
                CoreRejectReason::Rogue.into(),
            )));
        };

        // Reject File/Stream mode (`SRT_OPT_STREAM` or `congestion == "file"`).
        if peer_hs.flags.contains(SrtShakeFlags::STREAM) {
            return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                req,
                peer_addr,
                timestamp,
                CoreRejectReason::MessageApi.into(),
            )));
        }
        if let Some(cong) = &v5.congestion
            && !cong.eq_ignore_ascii_case("live")
        {
            return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                req,
                peer_addr,
                timestamp,
                CoreRejectReason::Congestion.into(),
            )));
        }

        // Parse and validate StreamID (`<app>/<stream>` + Publish/Play mode).
        let Some(raw_sid) = &v5.sid else {
            return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                req,
                peer_addr,
                timestamp,
                ServerRejectReason::BadRequest.into(),
            )));
        };
        let stream_id = match StreamIdInfo::parse(raw_sid) {
            Ok(info) => info,
            Err(SrtError::StreamIdRejected { reason, .. }) => {
                return Ok(ListenerHandshakeStep::SendPacket(
                    self.build_rejection(req, peer_addr, timestamp, reason),
                ));
            }
            Err(_) => {
                return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                    req,
                    peer_addr,
                    timestamp,
                    ServerRejectReason::BadRequest.into(),
                )));
            }
        };

        // Verify encryption requirements (`KMREQ` <-> `passphrase`).
        let crypto_and_rsp = match (&self.passphrase, &v5.ext_km) {
            (None, None) => {
                if v5.crypto_size.is_some() {
                    return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                        req,
                        peer_addr,
                        timestamp,
                        CoreRejectReason::Unsecure.into(),
                    )));
                }
                None
            }
            (Some(_), None) | (None, Some(_)) => {
                return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                    req,
                    peer_addr,
                    timestamp,
                    CoreRejectReason::Unsecure.into(),
                )));
            }
            (Some(pass), Some(SrtControlPacket::KeyRefreshRequest(km_req))) => {
                match SrtCryptoContext::from_km_req(pass, self.pbkeylen, km_req) {
                    Ok((ctx, km_rsp)) => Some((SessionCrypto::shared(ctx), km_rsp)),
                    Err(SrtError::BadSecret) => {
                        return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                            req,
                            peer_addr,
                            timestamp,
                            CoreRejectReason::BadSecret.into(),
                        )));
                    }
                    Err(_) => {
                        return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                            req,
                            peer_addr,
                            timestamp,
                            CoreRejectReason::Rogue.into(),
                        )));
                    }
                }
            }
            (Some(_), Some(_)) => {
                return Ok(ListenerHandshakeStep::SendPacket(self.build_rejection(
                    req,
                    peer_addr,
                    timestamp,
                    CoreRejectReason::Rogue.into(),
                )));
            }
        };

        Ok(ListenerHandshakeStep::ConclusionVerified(Box::new(
            VerifiedConclusion {
                peer_addr,
                req_info: req.clone(),
                peer_hs,
                stream_id,
                raw_stream_id: raw_sid.clone(),
                crypto_and_rsp,
                local_latency_ms: self.latency_ms,
                local_max_packet_size: self.max_packet_size,
                local_max_flow_window: self.max_flow_window,
            },
        )))
    }

    /// Builds an SRT Handshake Rejection packet (`ShakeType::Rejection(reason)`).
    pub fn build_rejection(
        &self,
        req: &HandshakeControlInfo,
        peer_addr: SocketAddr,
        timestamp: u32,
        reason: RejectReason,
    ) -> ControlPacket {
        ControlPacket {
            timestamp,
            dest_sockid: req.socket_id,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: req.init_seq_num,
                max_packet_size: self.max_packet_size,
                max_flow_window: self.max_flow_window,
                shake_type: ShakeType::Rejection(reason),
                socket_id: self.listener_socket_id,
                syn_cookie: req.syn_cookie,
                peer_addr: peer_addr.ip(),
                info: HandshakeVsInfo::V5(HsV5Info::default()),
            })),
        }
    }
}

#[derive(Clone, Debug)]
struct PendingConclusionState {
    conclusion_pkt: ControlPacket,
    tx_crypto: Option<(SrtCryptoContext, KeyingMaterialMessage)>,
}

#[derive(Clone, Debug)]
enum CallerState {
    Init,
    WaitingInductionRsp,
    WaitingConclusionRsp(Box<PendingConclusionState>),
    Completed,
}

/// Sans-IO Caller-side HSv5 handshake state machine (used by `examples/srt_probe.rs`, E2E tests,
/// and Phase 2 `SRT Pull/Push Relay`).
#[derive(Clone, Debug)]
pub struct HandshakeCaller {
    local_socket_id: u32,
    local_addr: IpAddr,
    init_seq_num: SeqNumber,
    latency_ms: u16,
    max_packet_size: u32,
    max_flow_window: u32,
    stream_id: Option<String>,
    passphrase: Option<String>,
    preferred_key_size: Option<KeySize>,
    state: CallerState,
}

impl HandshakeCaller {
    pub fn new(
        local_socket_id: u32,
        local_addr: IpAddr,
        latency_ms: u16,
        stream_id: Option<String>,
        passphrase: Option<(String, KeySize)>,
    ) -> Result<Self, SrtError> {
        if local_socket_id == 0 {
            return Err(SrtError::InvalidConfig(
                "caller local_socket_id must be non-zero".to_string(),
            ));
        }
        let (pass, key_sz) = match passphrase {
            Some((p, k)) => {
                validate_passphrase(&p)?;
                (Some(p), Some(k))
            }
            None => (None, None),
        };
        Ok(Self {
            local_socket_id,
            local_addr,
            init_seq_num: SeqNumber::random(),
            latency_ms,
            max_packet_size: crate::srt::config::DEFAULT_MAX_PACKET_SIZE,
            max_flow_window: crate::srt::config::DEFAULT_MAX_FLOW_WINDOW,
            stream_id,
            passphrase: pass,
            preferred_key_size: key_sz,
            state: CallerState::Init,
        })
    }

    #[must_use]
    pub fn with_init_seq_num(mut self, seq: SeqNumber) -> Self {
        self.init_seq_num = seq;
        self
    }

    /// Returns the cached `Conclusion` request packet while awaiting Listener's response
    /// (for UDP handshake retransmission on packet loss).
    pub fn pending_conclusion_packet(&self) -> Option<&ControlPacket> {
        match &self.state {
            CallerState::WaitingConclusionRsp(pending) => Some(&pending.conclusion_pkt),
            _ => None,
        }
    }

    /// Builds Phase 1 (`Induction`) request packet (`dest_sockid = 0`, UDTv4 Datagram).
    pub fn build_induction_req(&mut self, timestamp: u32) -> ControlPacket {
        self.state = CallerState::WaitingInductionRsp;
        ControlPacket {
            timestamp,
            dest_sockid: 0,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: self.init_seq_num,
                max_packet_size: self.max_packet_size,
                max_flow_window: self.max_flow_window,
                shake_type: ShakeType::Induction,
                socket_id: self.local_socket_id,
                syn_cookie: 0,
                peer_addr: self.local_addr,
                info: HandshakeVsInfo::V4(SocketType::Datagram),
            })),
        }
    }

    /// Processes Listener's `Induction` response and builds Phase 2 (`Conclusion`) request packet
    /// carrying `HSREQ`, `SID`, and optional `KMREQ`.
    pub fn handle_induction_rsp(
        &mut self,
        pkt: &ControlPacket,
        timestamp: u32,
    ) -> Result<ControlPacket, SrtError> {
        let ControlType::Handshake(hs) = &pkt.control_type else {
            return Err(SrtError::UnexpectedHandshake(
                "expected Handshake control packet",
            ));
        };
        if let ShakeType::Rejection(reason) = hs.shake_type {
            return Err(SrtError::HandshakeRejected(reason));
        }
        if hs.shake_type != ShakeType::Induction {
            return Err(SrtError::UnexpectedHandshake(
                "expected Induction response from listener",
            ));
        }
        let HandshakeVsInfo::V5(v5) = &hs.info else {
            return Err(SrtError::UnsupportedUdtVersion(hs.info.version()));
        };

        let (tx_crypto, crypto_size, ext_km) = if let Some(pass) = &self.passphrase {
            let key_size = self
                .preferred_key_size
                .or(v5.crypto_size)
                .unwrap_or(KeySize::Aes128);
            let (ctx, km_req) = SrtCryptoContext::new_initiator(pass, key_size)?;
            let ext = SrtControlPacket::KeyRefreshRequest(km_req.clone());
            (Some((ctx, km_req)), Some(key_size), Some(ext))
        } else {
            (None, None, None)
        };

        let hs_req = SrtControlPacket::HandshakeRequest(SrtHsExtension {
            srt_version: SRT_VERSION_CURRENT,
            flags: SrtShakeFlags::LIVE_DEFAULT,
            recv_tsbpd_delay_ms: self.latency_ms,
            send_tsbpd_delay_ms: self.latency_ms,
        });

        let conclusion_pkt = ControlPacket {
            timestamp,
            dest_sockid: hs.socket_id,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: self.init_seq_num,
                max_packet_size: self.max_packet_size.min(hs.max_packet_size),
                max_flow_window: self.max_flow_window.min(hs.max_flow_window).max(32),
                shake_type: ShakeType::Conclusion,
                socket_id: self.local_socket_id,
                syn_cookie: hs.syn_cookie,
                peer_addr: self.local_addr,
                info: HandshakeVsInfo::V5(HsV5Info {
                    crypto_size,
                    ext_hs: Some(hs_req),
                    ext_km,
                    sid: self.stream_id.clone(),
                    congestion: None,
                }),
            })),
        };

        self.state = CallerState::WaitingConclusionRsp(Box::new(PendingConclusionState {
            conclusion_pkt: conclusion_pkt.clone(),
            tx_crypto,
        }));
        Ok(conclusion_pkt)
    }

    /// Processes Listener's `Conclusion` response (or `Rejection`), finalizing `NegotiatedSession`.
    pub fn handle_conclusion_rsp(
        &mut self,
        pkt: &ControlPacket,
        peer_addr: SocketAddr,
    ) -> Result<NegotiatedSession, SrtError> {
        let ControlType::Handshake(hs) = &pkt.control_type else {
            return Err(SrtError::UnexpectedHandshake(
                "expected Handshake control packet",
            ));
        };
        if let ShakeType::Rejection(reason) = hs.shake_type {
            return Err(SrtError::HandshakeRejected(reason));
        }
        if hs.shake_type != ShakeType::Conclusion {
            return Err(SrtError::UnexpectedHandshake(
                "expected Conclusion response from listener",
            ));
        }

        let CallerState::WaitingConclusionRsp(pending) = &self.state else {
            return Err(SrtError::UnexpectedHandshake(
                "caller was not awaiting Conclusion response",
            ));
        };

        let HandshakeVsInfo::V5(v5) = &hs.info else {
            return Err(SrtError::UnsupportedUdtVersion(hs.info.version()));
        };
        let Some(SrtControlPacket::HandshakeResponse(peer_hs)) = v5.ext_hs else {
            return Err(SrtError::UnexpectedHandshake(
                "missing HSRSP extension in Conclusion response",
            ));
        };

        let crypto = match (&pending.tx_crypto, &v5.ext_km) {
            (None, None) => None,
            (None, Some(_)) | (Some(_), None) => return Err(SrtError::Unsecure),
            (
                Some((tx_ctx, sent_km)),
                Some(SrtControlPacket::KeyRefreshResponse(KmResponse::Material(rsp_km))),
            ) => {
                let rx_ctx = if rsp_km == sent_km {
                    tx_ctx.clone()
                } else {
                    let pass = self.passphrase.as_deref().ok_or(SrtError::Unsecure)?;
                    SrtCryptoContext::from_km_req(pass, Some(tx_ctx.key_size()), rsp_km)?.0
                };
                Some(SessionCrypto {
                    tx: tx_ctx.clone(),
                    rx: rx_ctx,
                })
            }
            (Some(_), Some(SrtControlPacket::KeyRefreshResponse(KmResponse::Error(_)))) => {
                return Err(SrtError::BadSecret);
            }
            (Some(_), Some(_)) => {
                return Err(SrtError::MalformedPacket(
                    "unexpected KM extension type in Conclusion response",
                ));
            }
        };

        let max_packet_size = self.max_packet_size.min(hs.max_packet_size);
        let max_flow_window = self.max_flow_window.min(hs.max_flow_window).max(32);
        let recv_latency_ms = self.latency_ms.max(peer_hs.send_tsbpd_delay_ms);
        let send_latency_ms = self.latency_ms.max(peer_hs.recv_tsbpd_delay_ms);
        let max_ts_payload_size = negotiated_ts_payload_size(max_packet_size, peer_addr.is_ipv6());

        let parsed_sid = self
            .stream_id
            .as_deref()
            .and_then(|s| StreamIdInfo::parse(s).ok());

        self.state = CallerState::Completed;

        Ok(NegotiatedSession {
            local_socket_id: self.local_socket_id,
            peer_socket_id: hs.socket_id,
            peer_addr,
            init_send_seq: self.init_seq_num,
            init_recv_seq: hs.init_seq_num,
            max_packet_size,
            max_flow_window,
            max_ts_payload_size,
            recv_latency_ms,
            send_latency_ms,
            peer_flags: peer_hs.flags,
            raw_stream_id: self.stream_id.clone(),
            stream_id: parsed_sid,
            crypto,
        })
    }
}
