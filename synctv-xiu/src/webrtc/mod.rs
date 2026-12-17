//! Standards-based WHIP/WHEP media primitives.
//!
//! HTTP resource handling, authorization, and stream ownership belong to the
//! application layer. This module owns only WebRTC negotiation and bounded RTP
//! transfer to and from `StreamHub`.

mod bridge;
pub(crate) mod media;
mod packetizer;
mod peer;

pub use bridge::{BridgeError, BridgeMedia, BridgeViewer, RtpBridge, RtpBridgeRegistry};
pub use packetizer::VideoCodec;
pub use peer::{
    PeerSession, ViewerStart, WebRtcConfig, WebRtcError, WebRtcIceServer, WhepClientSession,
    WhepMedia, create_whep_client_session, create_whep_session, create_whip_session,
};
