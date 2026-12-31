//! TURN REST credentials, SSRF-filtering destination policy, PROXY protocol
//! v1/v2 TLS-proxy listener, bounded pre-auth TCP listener, session/grant
//! revocation manager, and embedded pure-Rust STUN/TURN relay (port of
//! `internal/turn`).

mod error;
mod listener;
mod managed;
mod proxy_listener;
mod stun_turn;
mod tcp_listener;
mod turn;

pub use error::Error;
pub use listener::{TurnServerHandle, destination_policy, listen, listen_with_destination_policy};
pub use managed::{
    AUTHORIZATION_LEASE, CREDENTIAL_LIFETIME, DestinationCheck, Generator, Lease, Manager,
    PortRangeConfig, RelaySocket,
};
pub use proxy_listener::{
    DEFAULT_PROXY_HEADER_TIMEOUT, MAX_PROXY_CONCURRENCY, ProxyHeader, ProxyListener, ProxyStream,
    parse_proxy_header, parse_proxy_header_bytes,
};
pub use stun_turn::{
    ATTR_CHANNEL_NUMBER, ATTR_DATA, ATTR_ERROR_CODE, ATTR_FINGERPRINT, ATTR_LIFETIME,
    ATTR_MESSAGE_INTEGRITY, ATTR_MESSAGE_INTEGRITY_SHA256, ATTR_NONCE, ATTR_REALM,
    ATTR_REQUESTED_ADDRESS_FAMILY, ATTR_REQUESTED_TRANSPORT, ATTR_UNKNOWN_ATTRIBUTES,
    ATTR_USERNAME, ATTR_XOR_MAPPED_ADDRESS, ATTR_XOR_PEER_ADDRESS, ATTR_XOR_RELAYED_ADDRESS,
    METHOD_ALLOCATE_ERROR, METHOD_ALLOCATE_REQUEST, METHOD_ALLOCATE_SUCCESS,
    METHOD_BINDING_REQUEST, METHOD_BINDING_SUCCESS, METHOD_CHANNEL_BIND_ERROR,
    METHOD_CHANNEL_BIND_REQUEST, METHOD_CHANNEL_BIND_SUCCESS, METHOD_CREATE_PERMISSION_ERROR,
    METHOD_CREATE_PERMISSION_REQUEST, METHOD_CREATE_PERMISSION_SUCCESS, METHOD_DATA_INDICATION,
    METHOD_REFRESH_ERROR, METHOD_REFRESH_REQUEST, METHOD_REFRESH_SUCCESS, METHOD_SEND_INDICATION,
    STUN_MAGIC_COOKIE, StunAttribute, StunMessage, TurnClient, compute_message_integrity,
    decode_channel_data, encode_channel_data, verify_message_integrity,
};
pub use tcp_listener::{
    DEFAULT_PRE_AUTH_LIFETIME, LimitedTcpListener, LimitedTcpStream, MAX_PENDING_PER_SOURCE,
    MAX_TCP_CONNECTIONS, RawTcpListener, RawTcpStream,
};
pub use turn::{credentials, credentials_at_unix, generate_auth_key, verify_credentials};
