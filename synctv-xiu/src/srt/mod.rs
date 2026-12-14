//! SRT (Secure Reliable Transport): the packets, handshake, encryption and
//! live-mode transfer of the protocol.
pub mod config;
pub mod conn;
pub mod crypto;
pub mod errors;
pub mod handshake;
pub mod packet;
pub(crate) mod publisher;
pub mod stream_key;
pub mod streamid;
#[cfg(test)]
mod tests;
pub mod timestamp;
pub mod transport;
