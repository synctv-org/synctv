use crate::srt::stream_key::StreamKeyError;
use thiserror::Error;

use crate::srt::packet::{DataEncryption, RejectReason};

#[derive(Debug, Error)]
pub enum SrtError {
    #[error("packet too short: expected at least {expected} bytes, got {actual}")]
    PacketTooShort { expected: usize, actual: usize },

    #[error("number out of range for {field}: {value}")]
    OutOfRange { field: &'static str, value: u32 },

    #[error("invalid data encryption bits: 0x{0:02x}")]
    InvalidDataEncryption(u8),

    #[error("unsupported control packet type: 0x{0:04x}")]
    UnsupportedControlType(u16),

    #[error("unsupported UDT handshake version: {0}")]
    UnsupportedUdtVersion(i32),

    #[error("invalid handshake socket type: {0}")]
    InvalidSocketType(u16),

    #[error("invalid handshake request type: {0}")]
    InvalidShakeType(i32),

    #[error("unsupported SRT extension type: {0}")]
    UnsupportedExtension(u16),

    #[error("malformed SRT packet: {0}")]
    MalformedPacket(&'static str),

    #[error("stream id is not valid UTF-8")]
    InvalidStreamIdUtf8,

    #[error("stream id exceeds 512 bytes: {0}")]
    StreamIdTooLong(usize),

    #[error("stream id rejected ({reason}): {detail}")]
    StreamIdRejected {
        reason: RejectReason,
        detail: String,
    },

    #[error("invalid stream key: {0}")]
    InvalidStreamKey(#[from] StreamKeyError),

    #[error("SRT passphrase must be 10..=79 bytes, got {0}")]
    InvalidPassphraseLength(usize),

    #[error("invalid SRT configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid crypto key length: {0} bytes")]
    InvalidKeyLength(usize),

    #[error("invalid crypto salt length: {0} bytes")]
    InvalidSaltLength(usize),

    #[error("wrong passphrase or corrupted key material (BADSECRET)")]
    BadSecret,

    #[error("encryption required or unexpected (UNSECURE)")]
    Unsecure,

    #[error("unexpected unencrypted data packet on encrypted session")]
    UnexpectedUnencryptedPacket,

    #[error("unexpected encrypted data packet ({0:?}) on unencrypted session")]
    UnexpectedEncryptedPacket(DataEncryption),

    #[error("missing encryption key for slot {0:?}")]
    MissingEncryptionKey(DataEncryption),

    #[error("invalid handshake cookie")]
    InvalidCookie,

    #[error("unexpected handshake packet: {0}")]
    UnexpectedHandshake(&'static str),

    #[error("handshake rejected by peer: {0}")]
    HandshakeRejected(RejectReason),

    #[error("connection closed")]
    ConnectionClosed,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
