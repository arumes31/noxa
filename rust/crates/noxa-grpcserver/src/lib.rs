//! HTTP/2 gRPC control and event-streaming server for roles-v1 integrations
//! (port of `internal/grpcserver`).

pub mod control;
pub mod events;
pub mod framing;
pub mod proto;
pub mod scopes;
pub mod server;
pub mod status;

pub use control::{
    MAX_PROTECTED_GRPC_RESPONSE_BYTES, channel_change_from_proto, channel_list_response,
    device_record, dispatch_control_unary, format_int, role_change_from_proto, role_state_to_proto,
    subtree, unique_channels,
};
pub use events::{ROLE_STRUCTURAL_BUS_TYPES, role_event_types};
pub use framing::{
    GRPC_FRAME_HEADER_LEN, decode_grpc_frame, encode_grpc_frame, parse_grpc_timeout,
};
pub use scopes::{METHOD_SCOPES, method_allowed_by_scope, method_scope};
pub use server::{
    DEFAULT_BODY_READ_TIMEOUT, DEFAULT_ROLE_STREAM_SLOTS, DEFAULT_SHUTDOWN_TIMEOUT,
    DEFAULT_STREAM_LIFETIME, LoginLimiter, MAX_BASIC_AUTHORIZATION_BYTES, MAX_CONCURRENT_STREAMS,
    MAX_HEADER_LIST_BYTES, MAX_RECEIVE_MESSAGE_BYTES, MAX_ROLE_STREAMS_PER_ACCOUNT, MODEL_HEADER,
    RpcResponder, Server, ServerOptions, ShutdownError, call_grpc_unary, parse_basic,
    parse_status_from_headers, validate_loopback_addr,
};
pub use status::{
    Code, Status, percent_decode_grpc_message, percent_encode_grpc_message, role_status,
};
