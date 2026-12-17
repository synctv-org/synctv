// The futures the handlers of a request nest go deep; evaluating `Send` for them
// goes beyond the default recursion limit on some targets.
#![recursion_limit = "256"]

pub mod grpc;
pub mod grpc_support;
pub(crate) mod providers;

pub use grpc::{
    AdminServiceImpl, ClientServiceImpl, ClientServiceOptions, ClusterAuthInterceptor,
    GrpcServerOptions, build_axum_router,
};
pub use grpc_support::{
    extract_client_ip, grpc_unary_request_timeout, map_api_error, map_api_error_ref,
    request_metadata, request_user_agent,
};
