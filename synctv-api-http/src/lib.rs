// The futures the handlers of a request nest go deep; evaluating `Send` for them
// goes beyond the default recursion limit on some targets.
#![recursion_limit = "256"]

pub mod http;
#[cfg(feature = "openapi")]
pub mod openapi;
pub(crate) mod providers;

pub use http::public::get_server_info;
pub use http::webtransport::{RoomWebTransportHandler, WEBTRANSPORT_ROOMS_PATH};
pub use http::{
    AppError, AppResult, AppState, AuthMethod, ProxyCacheLifecycleRuntime, RouterOptions,
    build_app_state, create_health_router, create_metrics_router, create_router_from_shared_state,
    create_router_with_state_from_options, extract_client_ip, hsts_header, liveness_check,
    map_api_error, security_headers_middleware, start_proxy_cache_lifecycle, websocket_handler,
};
