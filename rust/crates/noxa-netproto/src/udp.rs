//! UDP connectivity probe header parsing (port of `internal/netproto/udp.go`).

use std::fmt;

/// Connectivity probe. Server replies with [`UDP_MSG_PONG`].
pub const UDP_MSG_PING: u8 = 0x01;
/// Reply to [`UDP_MSG_PING`].
pub const UDP_MSG_PONG: u8 = 0x02;

/// Human-readable name for a UDP message type, or `"unknown"`.
pub const fn udp_msg_name(t: u8) -> &'static str {
    match t {
        UDP_MSG_PING => "ping",
        UDP_MSG_PONG => "pong",
        _ => "unknown",
    }
}

/// Returned by [`parse_udp_header`] when a packet is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpTooShort;

impl fmt::Display for UdpTooShort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("udp: packet too short for header")
    }
}

impl std::error::Error for UdpTooShort {}

/// Validates the leading message-type byte and returns `(msg_type, payload)`
/// without copying the payload.
pub fn parse_udp_header(packet: &[u8]) -> Result<(u8, &[u8]), UdpTooShort> {
    let (&msg_type, payload) = packet.split_first().ok_or(UdpTooShort)?;
    Ok((msg_type, payload))
}
