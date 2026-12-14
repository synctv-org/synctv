#![allow(clippy::missing_errors_doc)]
#![cfg_attr(test, allow(clippy::doc_markdown, clippy::default_trait_access))]
#![cfg_attr(
    test,
    allow(
        clippy::cast_possible_truncation,
        clippy::manual_let_else,
        clippy::unwrap_used
    )
)]

#[cfg(all(feature = "tls-aws-lc", feature = "tls-ring"))]
compile_error!("features \"tls-aws-lc\" and \"tls-ring\" are mutually exclusive - use only one");

pub mod av1;
pub mod bytesio;
pub mod flv;
pub mod fmp4;
pub mod h264;
pub mod hls;
pub mod httpflv;
pub mod mpegts;
pub mod rtmp;
pub mod rtsp;
pub mod srt;
pub mod storage;
pub mod streamhub;
pub mod webrtc;
