// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use serde::Deserialize;

use crate::srt::crypto::KeySize;
use crate::srt::errors::SrtError;

pub const DEFAULT_SRT_PORT: u16 = 9000;
pub const DEFAULT_LATENCY_MS: u16 = 120;
pub const DEFAULT_MAX_PACKET_SIZE: u32 = 1500;
pub const DEFAULT_MAX_FLOW_WINDOW: u32 = 8192;
pub const DEFAULT_MAX_TS_PAYLOAD_SIZE: usize = 7 * 188; // 1316 bytes
pub const TS_PACKET_SIZE: usize = 188;
pub const IPV4_UDP_SRT_HEADER_OVERHEAD: u32 = 20 + 8 + 16; // 44 bytes

pub const MIN_PASSPHRASE_LEN: usize = 10;
pub const MAX_PASSPHRASE_LEN: usize = 79;

fn default_bind() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    DEFAULT_SRT_PORT
}

fn default_latency_ms() -> u16 {
    DEFAULT_LATENCY_MS
}

fn default_max_packet_size() -> u32 {
    DEFAULT_MAX_PACKET_SIZE
}

fn default_max_flow_window() -> u32 {
    DEFAULT_MAX_FLOW_WINDOW
}

fn default_initial_gops() -> usize {
    1
}

fn default_ring_capacity() -> usize {
    2048
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct SrtConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_latency_ms")]
    pub latency_ms: u16,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub pbkeylen: Option<KeySize>,
    #[serde(default = "default_max_packet_size")]
    pub max_packet_size: u32,
    #[serde(default = "default_max_flow_window")]
    pub max_flow_window: u32,
    #[serde(default = "default_initial_gops")]
    pub initial_gops: usize,
    #[serde(default = "default_ring_capacity")]
    pub ring_capacity: usize,
}

impl Default for SrtConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_bind(),
            port: default_port(),
            latency_ms: default_latency_ms(),
            passphrase: None,
            pbkeylen: None,
            max_packet_size: default_max_packet_size(),
            max_flow_window: default_max_flow_window(),
            initial_gops: default_initial_gops(),
            ring_capacity: default_ring_capacity(),
        }
    }
}

impl SrtConfig {
    pub fn validate(&self) -> Result<(), SrtError> {
        if let Some(passphrase) = &self.passphrase {
            validate_passphrase(passphrase)?;
        }
        if self.max_packet_size < IPV4_UDP_SRT_HEADER_OVERHEAD + TS_PACKET_SIZE as u32 {
            return Err(SrtError::InvalidConfig(format!(
                "max_packet_size {} too small for a single 188B TS packet",
                self.max_packet_size
            )));
        }
        if self.max_flow_window < 32 {
            return Err(SrtError::InvalidConfig(format!(
                "max_flow_window {} must be >= 32",
                self.max_flow_window
            )));
        }
        Ok(())
    }
}

pub fn validate_passphrase(passphrase: &str) -> Result<(), SrtError> {
    let len = passphrase.len();
    if !(MIN_PASSPHRASE_LEN..=MAX_PASSPHRASE_LEN).contains(&len) {
        return Err(SrtError::InvalidPassphraseLength(len));
    }
    Ok(())
}

/// Aligns negotiated wire MTU (`max_packet_size`) down to an integer multiple of 188-byte MPEG-TS
/// packets, capped at standard SRT live payload size (1316 = 7 * 188).
#[inline]
pub fn negotiated_ts_payload_size(max_packet_size: u32, is_ipv6: bool) -> usize {
    let header_overhead = if is_ipv6 { 40 + 8 + 16 } else { 20 + 8 + 16 };
    let avail = max_packet_size.saturating_sub(header_overhead) as usize;
    let aligned = (avail / TS_PACKET_SIZE) * TS_PACKET_SIZE;
    aligned.clamp(TS_PACKET_SIZE, DEFAULT_MAX_TS_PAYLOAD_SIZE)
}
