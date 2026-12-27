//! Server-side publish/subscribe registry for control events and roles-v1
//! WebSocket event stream handler (port of `internal/eventbus`).
//!
//! The bus is deliberately lossy. A subscriber that stops reading must never
//! stall a publisher: sends are non-blocking, a full subscriber buffer drops
//! the event, and a subscriber that keeps dropping consecutively is evicted.

pub mod bus;
pub mod protojson;
pub mod role_ws;
pub mod ws;

pub use bus::{Bus, CloseReason, DEFAULT_BUFFER, DEFAULT_MAX_DROPS, Event, Stats, Subscription};
pub use protojson::event_to_protojson;
pub use role_ws::{
    BoxFuture, DEVICE_CHANGED_TYPE, RoleBackend, RoleBackendError, handler_with_role_backend,
    role_ws_types,
};
pub use ws::{
    AuthFailureRecorder, DEFAULT_STREAM_LIFETIME, ERR_INVALID_EVENT_FILTER, EventStreamHandler,
    MAX_BASIC_HEADER_SIZE, MAX_PASSWORD_SIZE, MAX_RAW_QUERY_SIZE, MAX_TYPE_FILTERS,
    MAX_TYPE_QUERY_SIZE, MAX_TYPE_SIZE, MAX_UNIQUE_ID_SIZE, MAX_WS_AUTH_ATTEMPTS,
    MAX_WS_AUTH_BUCKETS, MAX_WS_CONNECTIONS, WS_AUTH_WINDOW, WS_MAX_INCOMING_BYTES,
    WS_WRITE_TIMEOUT, WsAuthLimiter, WsHandlerConfig, accept_key, is_websocket_upgrade,
    parse_types, remote_ip_key, request_types, retry_after_seconds, validate_ws_origin,
};
