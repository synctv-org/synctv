use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::srt::config::{DEFAULT_MAX_TS_PAYLOAD_SIZE, SrtConfig};
use crate::srt::crypto::{
    KeySize, RFC3394_DEFAULT_IV, SrtCryptoContext, aes_key_unwrap, aes_key_wrap, build_ctr_iv,
    pbkdf2_hmac_sha1,
};
use crate::srt::errors::SrtError;
use crate::srt::handshake::{
    HandshakeCaller, HandshakeListener, ListenerHandshakeStep, NegotiatedSession, SynCookieJar,
};
use crate::srt::packet::{
    AckControlInfo, AckStats, ControlPacket, ControlType, CoreRejectReason, DataEncryption,
    DataPacket, HandshakeControlInfo, HandshakeVsInfo, HsV5Info, LossRange, MsgNumber,
    PacketLocation, RejectReason, SRT_HEADER_SIZE, SRT_VERSION_CURRENT, SeqNumber,
    ServerRejectReason, ShakeType, SrtControlPacket, SrtHsExtension, SrtPacket, SrtShakeFlags,
    compress_loss_seqs, decode_sid_le_words, decompress_loss_ranges, encode_sid_le_words,
};
use crate::srt::streamid::{SrtStreamMode, StreamIdInfo};
use bytes::{Bytes, BytesMut};

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2));
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("two hex digits"))
        .collect()
}

// ============================================================================
// 1. StreamID 4-Byte Little-Endian Word Flip Golden Vector Tests
// ============================================================================

#[test]
fn sid_le_word_flip_golden_vectors() {
    let cases: &[(&str, &[u8])] = &[
        // Exact 4-byte boundary: "abcd" -> ['d', 'c', 'b', 'a']
        ("abcd", b"dcba"),
        // Remainder 3: padded ['a', 'b', 'c', 0] -> [0, 'c', 'b', 'a']
        ("abc", &[0, b'c', b'b', b'a']),
        // Remainder 2: padded ['a', 'b', 0, 0] -> [0, 0, 'b', 'a']
        ("ab", &[0, 0, b'b', b'a']),
        // Remainder 1: padded ['a', 0, 0, 0] -> [0, 0, 0, 'a']
        ("a", &[0, 0, 0, b'a']),
        // Multi-word ACL string (25 bytes -> 7 x 4B words = 28 bytes):
        // "#!::" | "r=li" | "ve/t" | "est," | "m=pu" | "blis" | "h\0\0\0"
        (
            "#!::r=live/test,m=publish",
            b"::!#il=rt/ev,tseup=msilb\0\0\0h",
        ),
    ];

    for &(input, expected_wire) in cases {
        let mut buf = BytesMut::new();
        encode_sid_le_words(input, &mut buf);
        assert_eq!(
            &buf[..],
            expected_wire,
            "wire bytes mismatch for SID {input:?}"
        );

        let mut slice = &buf[..];
        let decoded = decode_sid_le_words(&mut slice).expect("decode SID");
        assert!(slice.is_empty());
        assert_eq!(decoded, input);
    }

    // Non-4-byte-aligned buffer must fail cleanly without panicking.
    let mut unaligned: &[u8] = b"dcb";
    assert!(matches!(
        decode_sid_le_words(&mut unaligned),
        Err(SrtError::MalformedPacket(_))
    ));
}

#[test]
fn sid_wire_layout_inside_hsv5_conclusion_packet() {
    let pkt = ControlPacket {
        timestamp: 42_000,
        dest_sockid: 0,
        control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
            init_seq_num: SeqNumber::new_truncate(1000),
            max_packet_size: 1500,
            max_flow_window: 8192,
            shake_type: ShakeType::Conclusion,
            socket_id: 0x1234_5678,
            syn_cookie: 0x55AA_1122,
            peer_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            info: HandshakeVsInfo::V5(HsV5Info {
                crypto_size: None,
                ext_hs: Some(SrtControlPacket::HandshakeRequest(SrtHsExtension {
                    srt_version: SRT_VERSION_CURRENT,
                    flags: SrtShakeFlags::LIVE_DEFAULT,
                    recv_tsbpd_delay_ms: 120,
                    send_tsbpd_delay_ms: 120,
                })),
                ext_km: None,
                sid: Some("abcd".to_string()),
                congestion: None,
            }),
        })),
    };

    let raw = pkt.to_bytes();
    // Final 8 bytes of packet must be:
    // ext_type = 0x0005 (CMD_SID), ext_words = 0x0001, data = ['d', 'c', 'b', 'a']
    assert_eq!(
        &raw[raw.len() - 8..],
        &[0x00, 0x05, 0x00, 0x01, b'd', b'c', b'b', b'a']
    );

    let parsed = SrtPacket::parse(&raw).expect("parse conclusion packet");
    assert_eq!(parsed, SrtPacket::Control(pkt));
}

// ============================================================================
// 2. SeqNumber / MsgNumber Wrap-Around & Control/Data Packet Codec Tests
// ============================================================================

#[test]
fn seq_and_msg_number_modular_wrap_arithmetic() {
    let max_seq = SeqNumber::new(SeqNumber::MASK).expect("a sequence number in range");
    assert!(SeqNumber::new(SeqNumber::MODULO).is_err());

    let wrapped = max_seq + 1;
    assert_eq!(wrapped.as_raw(), 0);
    assert_eq!(wrapped - 1, max_seq);
    assert_eq!(wrapped.offset_from(max_seq), 1);
    assert_eq!(max_seq.offset_from(wrapped), -1);
    assert!(wrapped > max_seq);
    assert!(max_seq < wrapped);

    // 26-bit MsgNumber must never bleed into KK (bits 28..27) or R (bit 26).
    let mut msg = MsgNumber::new(MsgNumber::MASK).expect("a message number in range");
    assert_eq!(msg.increment_nonzero().as_raw(), MsgNumber::MASK);
    assert_eq!(msg.as_raw(), 1);

    let dp = DataPacket {
        seq_number: max_seq,
        message_loc: PacketLocation::ONLY,
        in_order: true,
        encryption: DataEncryption::Odd,
        retransmitted: true,
        message_number: MsgNumber::new(MsgNumber::MASK).expect("a message number in range"),
        timestamp: 0xDEAD_BEEF,
        dest_sockid: 0xCAFE_BABE,
        payload: Bytes::from_static(&[0x47; 188]),
    };
    let wire = dp.to_bytes();
    assert_eq!(wire.len(), SRT_HEADER_SIZE + 188);
    let parsed = DataPacket::parse(&wire).expect("the data packet parses");
    assert_eq!(parsed, dp);
}

#[test]
fn control_packets_and_nak_wrap_compression_round_trip() {
    // Lost sequences crossing the 31-bit wrap boundary + isolated loss.
    let seqs = [
        SeqNumber::new_truncate(SeqNumber::MASK - 1),
        SeqNumber::new_truncate(SeqNumber::MASK),
        SeqNumber::new_truncate(0),
        SeqNumber::new_truncate(1),
        SeqNumber::new_truncate(7),
    ];
    let ranges = compress_loss_seqs(&seqs);
    assert_eq!(ranges.len(), 2);

    let nak_pkt = ControlPacket {
        timestamp: 999,
        dest_sockid: 42,
        control_type: ControlType::Nak(ranges),
    };
    let nak_bytes = nak_pkt.to_bytes();
    let SrtPacket::Control(parsed_nak) = SrtPacket::parse(&nak_bytes).expect("the packet parses")
    else {
        panic!("expected control packet");
    };
    let ControlType::Nak(parsed_ranges) = parsed_nak.control_type else {
        panic!("expected NAK");
    };
    let expanded = decompress_loss_ranges(&parsed_ranges, 64).expect("the loss list decompresses");
    assert_eq!(expanded, seqs);

    // Guard against amplification/OOM when range exceeds max_items.
    let huge = [LossRange::new(
        SeqNumber::new_truncate(0),
        SeqNumber::new_truncate(50_000),
    )];
    assert!(decompress_loss_ranges(&huge, 8192).is_err());

    // Round-trip KeepAlive, Full Ack, AckAck, DropReq, Shutdown, IPv6 Handshake.
    let samples = vec![
        ControlPacket {
            timestamp: 10,
            dest_sockid: 7,
            control_type: ControlType::KeepAlive,
        },
        ControlPacket {
            timestamp: 20,
            dest_sockid: 7,
            control_type: ControlType::Ack(AckControlInfo::Full {
                ack_number: 5,
                ack_seq: SeqNumber::new_truncate(12345),
                stats: Some(AckStats {
                    rtt_us: 15_000,
                    rtt_var_us: 3_000,
                    available_buffer_pkts: 4096,
                    pkt_recv_rate: Some(1000),
                    link_capacity: Some(10_000),
                    byte_recv_rate: Some(1_316_000),
                }),
            }),
        },
        ControlPacket {
            timestamp: 30,
            dest_sockid: 7,
            control_type: ControlType::AckAck(5),
        },
        ControlPacket {
            timestamp: 40,
            dest_sockid: 7,
            control_type: ControlType::DropReq {
                msg_id: 99,
                first_seq: SeqNumber::new_truncate(200),
                last_seq: SeqNumber::new_truncate(205),
            },
        },
        ControlPacket {
            timestamp: 50,
            dest_sockid: 7,
            control_type: ControlType::Shutdown,
        },
        ControlPacket {
            timestamp: 60,
            dest_sockid: 8,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: SeqNumber::new_truncate(77),
                max_packet_size: 1500,
                max_flow_window: 8192,
                shake_type: ShakeType::Induction,
                socket_id: 99,
                syn_cookie: 123_456,
                peer_addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
                info: HandshakeVsInfo::V5(HsV5Info {
                    crypto_size: Some(KeySize::Aes256),
                    ..HsV5Info::default()
                }),
            })),
        },
    ];

    for pkt in samples {
        let raw = pkt.to_bytes();
        assert_eq!(
            SrtPacket::peek_dest_sockid(&raw).expect("a packet that states its destination"),
            pkt.dest_sockid
        );
        let decoded = SrtPacket::parse(&raw).expect("the packet parses");
        assert_eq!(decoded, SrtPacket::Control(pkt));
    }
}

// ============================================================================
// 3. Multi-Ecosystem StreamID Parsing & Path-Traversal Security Tests
// ============================================================================

#[test]
fn streamid_three_syntaxes_and_token_bridging() {
    // Syntax A: Standard `#!::` ACL
    let s1 = StreamIdInfo::parse("#!::r=live/stream01,m=publish").expect("the operation succeeds");
    assert_eq!(s1.mode, SrtStreamMode::Publish);
    assert_eq!(s1.key.to_string(), "live/stream01");
    assert_eq!(s1.raw_query, None);

    // `#!::` with `s=<token>` auto-bridged into `raw_query` + `u=<username>`
    let s2 = StreamIdInfo::parse("#!::h=media.local,r=/live/cam1?foo=bar,m=request,u=obs,s=tok999")
        .expect("the operation succeeds");
    assert_eq!(s2.mode, SrtStreamMode::Play);
    assert_eq!(s2.key.to_string(), "live/cam1");
    assert_eq!(s2.username.as_deref(), Some("obs"));
    assert_eq!(s2.raw_query.as_deref(), Some("foo=bar&token=tok999"));

    // Standard ACL round-trip
    let acl = s2.to_standard_acl_string();
    let reparsed = StreamIdInfo::parse(&acl).expect("the operation succeeds");
    assert_eq!(reparsed, s2);

    // Syntax B: Colon-prefix shorthand (FFmpeg / OBS / MediaMTX)
    let b1 =
        StreamIdInfo::parse("publish:live/obs_feed?token=sec1").expect("the operation succeeds");
    assert_eq!(b1.mode, SrtStreamMode::Publish);
    assert_eq!(b1.key.to_string(), "live/obs_feed");
    assert_eq!(b1.raw_query.as_deref(), Some("token=sec1"));

    for play_sid in ["play:live/s1", "read:/live/s1", "request:live/s1"] {
        let info = StreamIdInfo::parse(play_sid).expect("the operation succeeds");
        assert_eq!(info.mode, SrtStreamMode::Play);
        assert_eq!(info.key.to_string(), "live/s1");
    }

    // Syntax C: Path / URL query shorthand
    let c1 = StreamIdInfo::parse("srt://127.0.0.1:9000/live/room8?mode=publish&token=xyz")
        .expect("the operation succeeds");
    assert_eq!(c1.mode, SrtStreamMode::Publish);
    assert_eq!(c1.key.to_string(), "live/room8");
    assert_eq!(c1.raw_query.as_deref(), Some("mode=publish&token=xyz"));

    let c2 = StreamIdInfo::parse("/live/room8?token=pull_tok").expect("the operation succeeds");
    assert_eq!(c2.mode, SrtStreamMode::Play);
    assert_eq!(c2.key.to_string(), "live/room8");
    assert_eq!(c2.raw_query.as_deref(), Some("token=pull_tok"));
}

#[test]
fn streamid_rejects_file_mode_bad_mode_and_path_traversal() {
    // File mode must be rejected with 2415 NotSupMedia.
    for file_sid in [
        "#!::r=live/test,t=file",
        "file:live/test",
        "live/test?t=file",
    ] {
        let err = StreamIdInfo::parse(file_sid).unwrap_err();
        assert!(
            matches!(
                err,
                SrtError::StreamIdRejected {
                    reason: RejectReason::Server(ServerRejectReason::NotSupMedia),
                    ..
                }
            ),
            "expected NotSupMedia for {file_sid:?}, got {err:?}"
        );
    }

    // Unsupported mode must be rejected with 2405 BadMode.
    for bad_mode in [
        "#!::r=live/test,m=bidirectional",
        "record:live/test",
        "live/test?mode=unknown",
    ] {
        let err = StreamIdInfo::parse(bad_mode).unwrap_err();
        assert!(
            matches!(
                err,
                SrtError::StreamIdRejected {
                    reason: RejectReason::Server(ServerRejectReason::BadMode),
                    ..
                }
            ),
            "expected BadMode for {bad_mode:?}, got {err:?}"
        );
    }

    // Illegal / path-traversal StreamKeys must be rejected with 2400 BadRequest.
    for bad_path in [
        "",
        "   ",
        "#!::m=publish",
        "only_one_segment",
        "live/extra/segment",
        "../secret",
        "live/..",
        "live/.",
        "live/%2e%2e",
        r"live\escape",
        "#!::r=../etc/passwd,m=publish",
        "publish:live/../hack",
    ] {
        let err = StreamIdInfo::parse(bad_path).unwrap_err();
        assert!(
            matches!(
                err,
                SrtError::StreamIdRejected {
                    reason: RejectReason::Server(ServerRejectReason::BadRequest),
                    ..
                }
            ),
            "expected BadRequest for {bad_path:?}, got {err:?}"
        );
    }
}

// ============================================================================
// 4. Crypto Golden Vectors (RFC 6070 PBKDF2, RFC 3394 KeyWrap, Salt & CTR IV)
// ============================================================================

#[test]
fn pbkdf2_and_rfc3394_official_test_vectors() {
    // RFC 6070 PBKDF2-HMAC-SHA1 vector: P="password", S="salt", c=2, dkLen=20
    let mut dk = [0u8; 20];
    pbkdf2_hmac_sha1(b"password", b"salt", 2, &mut dk);
    assert_eq!(
        dk,
        decode_hex("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957")[..]
    );

    // RFC 3394 Section 4.1: 128-bit KEK wrapping 128-bit key data
    let kek128 = decode_hex("000102030405060708090A0B0C0D0E0F");
    let key128 = decode_hex("00112233445566778899AABBCCDDEEFF");
    let wrapped128 = aes_key_wrap(&kek128, &key128).expect("the operation succeeds");
    assert_eq!(
        wrapped128,
        decode_hex("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5")
    );
    assert_eq!(
        aes_key_unwrap(&kek128, &wrapped128).expect("the operation succeeds"),
        key128
    );

    // RFC 3394 Section 4.2: 192-bit KEK wrapping 128-bit key data
    let kek192 = decode_hex("000102030405060708090A0B0C0D0E0F1011121314151617");
    let wrapped192 = aes_key_wrap(&kek192, &key128).expect("the operation succeeds");
    assert_eq!(
        wrapped192,
        decode_hex("96778B25AE6CA435F92B5B97C050AED2468AB8A17AD84E5D")
    );
    assert_eq!(
        aes_key_unwrap(&kek192, &wrapped192).expect("the operation succeeds"),
        key128
    );

    // RFC 3394 Section 4.6: 256-bit KEK wrapping 256-bit key data
    let kek256 = decode_hex("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F");
    let key256 = decode_hex("00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F");
    let wrapped256 = aes_key_wrap(&kek256, &key256).expect("the operation succeeds");
    assert_eq!(
        wrapped256,
        decode_hex(
            "28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21"
        )
    );
    assert_eq!(
        aes_key_unwrap(&kek256, &wrapped256).expect("the operation succeeds"),
        key256
    );

    // Tampered ciphertext must fail integrity check (RFC3394_DEFAULT_IV = 0xA6..A6) with BadSecret.
    assert_eq!(RFC3394_DEFAULT_IV, [0xA6; 8]);
    let mut corrupted = wrapped256;
    corrupted[0] ^= 0x01;
    assert!(matches!(
        aes_key_unwrap(&kek256, &corrupted),
        Err(SrtError::BadSecret)
    ));
}

#[test]
fn haicrypt_salt_lsb64_and_ctr_iv_layout() {
    let salt: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, // MSB 64 bits
        0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, // LSB 64 bits
    ];
    let iv = build_ctr_iv(&salt, SeqNumber::new_truncate(0x0102_0304));
    assert_eq!(&iv[0..10], &salt[0..10]);
    assert_eq!(
        &iv[10..14],
        &[0x22 ^ 0x01, 0x23 ^ 0x02, 0x24 ^ 0x03, 0x25 ^ 0x04]
    );
    assert_eq!(&iv[14..16], &[0x00, 0x00]);

    // Verify Pitfall #2: KEK derivation uses ONLY salt[8..16], ignoring salt[0..8].
    let (_, mut km) = SrtCryptoContext::new_initiator("ten-char-secret", KeySize::Aes128)
        .expect("the operation succeeds");
    for b in &mut km.salt[0..8] {
        *b ^= 0xFF;
    }
    SrtCryptoContext::from_km_req("ten-char-secret", Some(KeySize::Aes128), &km)
        .expect("mutating salt[0..8] must not invalidate PBKDF2 KEK unwrap");

    // Mutating salt[8..16] MUST invalidate KEK unwrap with BadSecret.
    km.salt[15] ^= 0x01;
    assert!(matches!(
        SrtCryptoContext::from_km_req("ten-char-secret", Some(KeySize::Aes128), &km),
        Err(SrtError::BadSecret)
    ));
}

// ============================================================================
// 5. In-Memory Wire-Level Caller <-> Listener Handshake & Encryption Suite
// ============================================================================

fn round_trip_control_wire(pkt: &ControlPacket) -> ControlPacket {
    let bytes = pkt.to_bytes();
    match SrtPacket::parse(&bytes).expect("valid wire control packet") {
        SrtPacket::Control(c) => c,
        SrtPacket::Data(_) => panic!("expected control packet"),
    }
}

fn execute_full_handshake(
    listener: &HandshakeListener,
    caller: &mut HandshakeCaller,
    caller_addr: SocketAddr,
    listener_addr: SocketAddr,
    time_bucket: u64,
    server_session_sockid: u32,
) -> Result<(NegotiatedSession, NegotiatedSession), SrtError> {
    // 1. Caller -> Listener: Induction Request
    let ind_req_wire = round_trip_control_wire(&caller.build_induction_req(1_000));
    let ControlType::Handshake(ind_req_hs) = &ind_req_wire.control_type else {
        unreachable!()
    };

    // 2. Listener -> Caller: Induction Response (stateless HMAC SYN Cookie)
    let ListenerHandshakeStep::SendPacket(ind_rsp) =
        listener.handle_handshake(ind_req_hs, caller_addr, 1_500, time_bucket)?
    else {
        panic!("expected SendPacket for Induction");
    };
    let ind_rsp_wire = round_trip_control_wire(&ind_rsp);

    // 3. Caller -> Listener: Conclusion Request (HSREQ + SID + optional KMREQ)
    let conc_req = caller.handle_induction_rsp(&ind_rsp_wire, 2_000)?;
    let conc_req_wire = round_trip_control_wire(&conc_req);
    let ControlType::Handshake(conc_req_hs) = &conc_req_wire.control_type else {
        unreachable!()
    };

    // 4. Listener -> Caller: Conclusion Verification & Response (or Rejection)
    match listener.handle_handshake(conc_req_hs, caller_addr, 2_500, time_bucket)? {
        ListenerHandshakeStep::ConclusionVerified(verified) => {
            let (conc_rsp, listener_session) = verified.accept(server_session_sockid, 2_500);
            let conc_rsp_wire = round_trip_control_wire(&conc_rsp);
            let caller_session = caller.handle_conclusion_rsp(&conc_rsp_wire, listener_addr)?;
            Ok((caller_session, listener_session))
        }
        ListenerHandshakeStep::SendPacket(rej_pkt) => {
            let rej_wire = round_trip_control_wire(&rej_pkt);
            let err = caller
                .handle_conclusion_rsp(&rej_wire, listener_addr)
                .unwrap_err();
            Err(err)
        }
    }
}

#[test]
fn memory_handshake_cleartext_caller_listener_round_trip() {
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 120,
        passphrase: None,
        ..SrtConfig::default()
    };
    let listener = HandshakeListener::new(&cfg, 1).expect("a listener with a valid configuration");
    let caller_addr: SocketAddr = "192.168.1.50:54321".parse().expect("a socket address");
    let listener_addr: SocketAddr = "192.168.1.10:9000".parse().expect("a socket address");

    let mut caller = HandshakeCaller::new(
        0x1001,
        caller_addr.ip(),
        200, // higher peer latency to verify max(120, 200) = 200 negotiation
        Some("#!::r=live/av_stream,m=publish".to_string()),
        None,
    )
    .expect("the operation succeeds")
    .with_init_seq_num(SeqNumber::new_truncate(7777));

    let (caller_sess, listener_sess) = execute_full_handshake(
        &listener,
        &mut caller,
        caller_addr,
        listener_addr,
        50,
        0x2002,
    )
    .expect("cleartext handshake should succeed");

    assert_eq!(caller_sess.local_socket_id, 0x1001);
    assert_eq!(caller_sess.peer_socket_id, 0x2002);
    assert_eq!(listener_sess.local_socket_id, 0x2002);
    assert_eq!(listener_sess.peer_socket_id, 0x1001);
    assert_eq!(caller_sess.recv_latency_ms, 200);
    assert_eq!(listener_sess.recv_latency_ms, 200);
    assert_eq!(caller_sess.max_ts_payload_size, DEFAULT_MAX_TS_PAYLOAD_SIZE);
    assert_eq!(caller_sess.init_send_seq, listener_sess.init_recv_seq);
    assert!(caller_sess.crypto.is_none());
    assert!(listener_sess.crypto.is_none());
    assert_eq!(
        listener_sess
            .stream_id
            .as_ref()
            .expect("the caller described its stream")
            .mode,
        SrtStreamMode::Publish
    );
    assert_eq!(
        listener_sess
            .stream_id
            .as_ref()
            .expect("the caller described its stream")
            .key
            .to_string(),
        "live/av_stream"
    );
}

#[test]
fn memory_handshake_aes128_and_aes256_with_encrypted_data_plane() {
    for key_size in [KeySize::Aes128, KeySize::Aes256] {
        let secret = "super-secret-srt-passphrase-2026";
        let cfg = SrtConfig {
            enabled: true,
            latency_ms: 120,
            passphrase: Some(secret.to_string()),
            pbkeylen: None, // Listener dynamically adapts to Caller's AES-128 or AES-256
            ..SrtConfig::default()
        };
        let listener =
            HandshakeListener::new(&cfg, 1).expect("a listener with a valid configuration");
        let caller_addr: SocketAddr = "127.0.0.1:41000".parse().expect("a socket address");
        let listener_addr: SocketAddr = "127.0.0.1:9000".parse().expect("a socket address");

        let mut caller = HandshakeCaller::new(
            0x3001,
            caller_addr.ip(),
            120,
            Some("publish:live/secure_hd?token=t123".to_string()),
            Some((secret.to_string(), key_size)),
        )
        .expect("the operation succeeds");

        let (caller_sess, listener_sess) = execute_full_handshake(
            &listener,
            &mut caller,
            caller_addr,
            listener_addr,
            100,
            0x4002,
        )
        .unwrap_or_else(|e| panic!("{key_size:?} handshake failed: {e}"));

        assert_eq!(
            listener_sess
                .crypto
                .as_ref()
                .expect("the session is encrypted")
                .rx
                .key_size(),
            key_size
        );

        // Verify Caller -> Listener encrypted MPEG-TS data packet:
        // 16B header remains cleartext, payload is encrypted on the wire and losslessly decrypted.
        let mut ts_payload = vec![0u8; 1316];
        for (i, chunk) in ts_payload.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            chunk[0] = 0x47;
            chunk[1] = i as u8;
        }
        let original_payload = Bytes::from(ts_payload);

        let mut pkt = DataPacket {
            seq_number: caller_sess.init_send_seq,
            message_loc: PacketLocation::ONLY,
            in_order: false,
            encryption: DataEncryption::None,
            retransmitted: false,
            message_number: MsgNumber::INITIAL,
            timestamp: 12_345,
            dest_sockid: caller_sess.peer_socket_id,
            payload: original_payload.clone(),
        };
        caller_sess
            .seal_data_packet(&mut pkt)
            .expect("the operation succeeds");
        assert_eq!(pkt.encryption, DataEncryption::Even);
        assert_ne!(pkt.payload, original_payload);

        let wire = pkt.to_bytes();
        // Verify 16B header dest_sockid is still in cleartext on wire!
        assert_eq!(
            SrtPacket::peek_dest_sockid(&wire).expect("a packet that states its destination"),
            0x4002
        );

        let mut rx_pkt = DataPacket::parse(&wire).expect("the data packet parses");
        listener_sess
            .open_data_packet(&mut rx_pkt)
            .expect("the operation succeeds");
        assert_eq!(rx_pkt.encryption, DataEncryption::None);
        assert_eq!(rx_pkt.payload, original_payload);

        // Unencrypted packet injected into an encrypted session must be rejected!
        let mut spoofed_plain = rx_pkt.clone();
        spoofed_plain.encryption = DataEncryption::None;
        assert!(matches!(
            listener_sess.open_data_packet(&mut spoofed_plain),
            Err(SrtError::UnexpectedUnencryptedPacket)
        ));
    }
}

#[test]
fn memory_handshake_rejects_badsecret_and_unsecure_and_forged_cookie() {
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 120,
        passphrase: Some("listener-correct-passphrase".to_string()),
        ..SrtConfig::default()
    };
    let listener = HandshakeListener::new(&cfg, 1)
        .expect("the operation succeeds")
        .with_cookie_jar(SynCookieJar::with_secret([7; 32]));
    let caller_addr: SocketAddr = "10.0.0.2:50000".parse().expect("a socket address");
    let listener_addr: SocketAddr = "10.0.0.1:9000".parse().expect("a socket address");

    // 1. Wrong passphrase -> CoreRejectReason::BadSecret (1010)
    let mut wrong_secret_caller = HandshakeCaller::new(
        0x5001,
        caller_addr.ip(),
        120,
        Some("publish:live/s1".to_string()),
        Some(("caller-wrong-passphrase".to_string(), KeySize::Aes256)),
    )
    .expect("the operation succeeds");

    let err = execute_full_handshake(
        &listener,
        &mut wrong_secret_caller,
        caller_addr,
        listener_addr,
        10,
        0x6001,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            SrtError::HandshakeRejected(RejectReason::Core(CoreRejectReason::BadSecret))
        ),
        "expected BadSecret rejection, got {err:?}"
    );

    // 2. Cleartext caller against encrypted listener -> CoreRejectReason::Unsecure (1011)
    let mut unencrypted_caller = HandshakeCaller::new(
        0x5002,
        caller_addr.ip(),
        120,
        Some("publish:live/s1".to_string()),
        None,
    )
    .expect("the operation succeeds");

    let err = execute_full_handshake(
        &listener,
        &mut unencrypted_caller,
        caller_addr,
        listener_addr,
        10,
        0x6002,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        SrtError::HandshakeRejected(RejectReason::Core(CoreRejectReason::Unsecure))
    ));

    // 3. SYN Cookie rollover (bucket N -> N+1 accepted, N+2 or spoofed IP rejected)
    let jar = SynCookieJar::with_secret([9; 32]);
    let c = jar.generate(caller_addr, 100);
    assert!(jar.verify(caller_addr, 100, c));
    assert!(jar.verify(caller_addr, 101, c));
    assert!(!jar.verify(caller_addr, 102, c));
    let spoofed_addr: SocketAddr = "10.0.0.99:50000".parse().expect("a socket address");
    assert!(!jar.verify(spoofed_addr, 100, c));
}

// ============================================================================
// 6. Window 3: Sans-IO Live ARQ (NAK Recovery, RTT, TLPKTDROP, DropReq)
// ============================================================================

#[test]
fn sans_io_live_arq_nak_recovery_rtt_tlpktdrop_and_dropreq() {
    use crate::srt::transport::{LiveReceiver, LiveSender};
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let wrap_isn = SeqNumber::new_truncate(SeqNumber::MASK - 3);
    let peer_addr: SocketAddr = "127.0.0.1:9000".parse().expect("a socket address");

    let tx_session = NegotiatedSession {
        local_socket_id: 100,
        peer_socket_id: 200,
        peer_addr,
        init_send_seq: wrap_isn,
        init_recv_seq: wrap_isn,
        max_packet_size: 1500,
        max_flow_window: 256,
        max_ts_payload_size: 1316,
        recv_latency_ms: 80,
        send_latency_ms: 80,
        peer_flags: SrtShakeFlags::LIVE_DEFAULT,
        raw_stream_id: None,
        stream_id: None,
        crypto: None,
    };
    let mut rx_session = tx_session.clone();
    rx_session.local_socket_id = 200;
    rx_session.peer_socket_id = 100;

    let mut sender = LiveSender::new(&tx_session);
    let mut receiver = LiveReceiver::new(t0, &rx_session);

    let mut tx_data = Vec::new();
    let mut tx_ctrl = Vec::new();
    let mut rx_ctrl = Vec::new();
    let mut delivered = Vec::new();

    // Send 8 packets across the 31-bit wrap boundary (`MASK-3 ..= 3`).
    let mut original_payloads = Vec::new();
    for i in 0..8u32 {
        let now = t0 + Duration::from_millis(u64::from(i) * 5);
        let ts_us = i * 5_000;
        let payload = Bytes::from(vec![i as u8; 188]);
        original_payloads.push(payload.clone());
        sender
            .send_payload(
                now,
                ts_us,
                &payload,
                &tx_session,
                &mut tx_data,
                &mut tx_ctrl,
            )
            .expect("the operation succeeds");
    }
    assert_eq!(tx_data.len(), 8);

    // Deliver packets 0, 1, DROP 2, 3, 4 (spanning 0x7FFF_FFFF -> 0!), deliver 5, 6, 7.
    for (idx, wire) in tx_data.drain(..).enumerate() {
        if matches!(idx, 2..=4) {
            continue;
        }
        let arr_time = t0 + Duration::from_millis((idx as u64) * 5 + 2);
        let pkt = DataPacket::parse(&wire).expect("the data packet parses");
        receiver.on_data_packet(
            arr_time,
            idx as u32 * 5_000,
            pkt,
            &mut rx_ctrl,
            &mut delivered,
        );
    }

    // Receiver must immediately emit a compressed NAK covering the 3-packet gap!
    let nak_ranges = rx_ctrl
        .drain(..)
        .find_map(|c| match c.control_type {
            ControlType::Nak(r) => Some(r),
            _ => None,
        })
        .expect("immediate NAK on sequence gap");

    // Simulate first retransmission of packet #4 getting lost again; packets #2 and #3 arrive!
    let mut rexmit_wires = Vec::new();
    sender.on_nak(30_000, &nak_ranges, &mut rexmit_wires, &mut tx_ctrl);
    assert_eq!(rexmit_wires.len(), 3);
    for (k, wire) in rexmit_wires.drain(..).enumerate() {
        if k == 2 {
            continue; // drop packet #4 again to exercise periodic NAK!
        }
        let pkt = DataPacket::parse(&wire).expect("the data packet parses");
        assert!(pkt.retransmitted);
        receiver.on_data_packet(
            t0 + Duration::from_millis(32),
            32_000,
            pkt,
            &mut rx_ctrl,
            &mut delivered,
        );
    }

    // Before first ACKACK sample, initial RTT = 100ms -> nak_interval = max(20ms, 100ms/2) = 50ms.
    // Gap was detected at `t0 + 27ms`, so at `t0 + 78ms` (`51ms >= 50ms`) both Full ACK and periodic NAK fire!
    let t_periodic = t0 + Duration::from_millis(78);
    receiver.poll_timers(t_periodic, 78_000, &mut rx_ctrl, &mut delivered);

    let mut got_periodic_nak = false;
    let mut got_full_ack = false;
    for ctrl in rx_ctrl.drain(..) {
        match ctrl.control_type {
            ControlType::Nak(ranges) => {
                got_periodic_nak = true;
                sender.on_nak(80_000, &ranges, &mut rexmit_wires, &mut tx_ctrl);
            }
            ControlType::Ack(ack_info) => {
                got_full_ack = true;
                let ack2 = sender
                    .on_ack(80_000, &ack_info)
                    .expect("Full ACK yields ACKACK");
                if let ControlType::AckAck(ack_no) = ack2.control_type {
                    receiver.on_ack_ack(t_periodic + Duration::from_millis(4), ack_no);
                }
            }
            _ => {}
        }
    }
    assert!(got_periodic_nak, "expected periodic NAK for missing #4");
    assert!(got_full_ack, "expected Full ACK");
    assert!(
        receiver.rtt_us() < 20_000,
        "RTT should update from 4ms ACKACK sample, got {}",
        receiver.rtt_us()
    );

    // Feed second retransmission of packet #4 -> gap completely healed!
    assert_eq!(rexmit_wires.len(), 1);
    let pkt4 = DataPacket::parse(&rexmit_wires.pop().expect("the operation succeeds"))
        .expect("the operation succeeds");
    receiver.on_data_packet(
        t0 + Duration::from_millis(82),
        82_000,
        pkt4,
        &mut rx_ctrl,
        &mut delivered,
    );

    // Advance past TSBPD latency (`80ms + 40ms`) -> all 8 packets delivered in exact sequence!
    receiver.poll_timers(
        t0 + Duration::from_millis(130),
        130_000,
        &mut rx_ctrl,
        &mut delivered,
    );
    assert_eq!(delivered.len(), 8);
    assert_eq!(receiver.dropped_packets(), 0);
    assert!(receiver.recovered_packets() >= 3);
    for (i, (_, payload)) in delivered.drain(..).enumerate() {
        assert_eq!(payload, original_payloads[i]);
    }

    // Verify TLPKTDROP: send #8 (permanently lost) and #9; after TSBPD deadline, #8 is skipped and #9 delivered!
    let t_p8 = t0 + Duration::from_millis(140);
    sender
        .send_payload(
            t_p8,
            140_000,
            &Bytes::from_static(&[0xAA; 188]),
            &tx_session,
            &mut tx_data,
            &mut tx_ctrl,
        )
        .expect("the operation succeeds");
    let _lost_wire_8 = tx_data.remove(0);

    let t_p9 = t0 + Duration::from_millis(150);
    sender
        .send_payload(
            t_p9,
            150_000,
            &Bytes::from_static(&[0xBB; 188]),
            &tx_session,
            &mut tx_data,
            &mut tx_ctrl,
        )
        .expect("the operation succeeds");
    let pkt9 = DataPacket::parse(&tx_data.remove(0)).expect("the operation succeeds");
    receiver.on_data_packet(t_p9, 150_000, pkt9, &mut rx_ctrl, &mut delivered);
    assert!(delivered.is_empty());

    // Advance past #9's TSBPD delivery time (`150ms + 80ms = 230ms`): TLPKTDROP skips #8 and delivers #9!
    let t_after_drop = t0 + Duration::from_millis(245);
    receiver.poll_timers(t_after_drop, 245_000, &mut rx_ctrl, &mut delivered);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].1.as_ref(), &[0xBB; 188]);
    assert_eq!(receiver.dropped_packets(), 1);

    // Verify Sender DropReq when head packet remains unacked past `latency_ms * 1.25` (100ms):
    tx_ctrl.clear();
    sender.poll_timers(t0 + Duration::from_millis(300), 300_000, &mut tx_ctrl);
    assert!(
        tx_ctrl
            .iter()
            .any(|c| matches!(c.control_type, ControlType::DropReq { .. })),
        "expected sender DropReq on unacknowledged head timeout"
    );
}

// ============================================================================
// 7. Window 3: UDP Lossy Proxy, AES-256 H.265 E2E, Auth, Kick & HTTP-FLV Gate
// ============================================================================
