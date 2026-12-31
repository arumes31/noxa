//! Pure-Rust RFC 5389 / 5766 / 8656 STUN & TURN wire framing, HMAC-SHA1
//! `MESSAGE-INTEGRITY`, CRC-32 `FINGERPRINT`, UDP/TCP embedded TURN relay
//! server, and lightweight async [`TurnClient`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aws_lc_rs::hmac;
use crc32fast::Hasher as Crc32Hasher;
use noxa_traffic::Counter;
use subtle::ConstantTimeEq;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::error::Error;
use crate::managed::{Generator, Manager, RelaySocket, normalize_addr, unmap_ip};
use crate::tcp_listener::{
    ACCEPT_BACKOFF_INITIAL, LimitedTcpListener, LimitedTcpStream, is_recoverable_accept_error,
    next_accept_backoff,
};
use crate::turn::generate_auth_key;

/// RFC 5389 fixed magic cookie.
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_FINGERPRINT_XOR: u32 = 0x5354_554E;
const STUN_HEADER_LEN: usize = 20;

// STUN / TURN message types.
pub const METHOD_BINDING_REQUEST: u16 = 0x0001;
pub const METHOD_BINDING_SUCCESS: u16 = 0x0101;
pub const METHOD_ALLOCATE_REQUEST: u16 = 0x0003;
pub const METHOD_ALLOCATE_SUCCESS: u16 = 0x0103;
pub const METHOD_ALLOCATE_ERROR: u16 = 0x0113;
pub const METHOD_REFRESH_REQUEST: u16 = 0x0004;
pub const METHOD_REFRESH_SUCCESS: u16 = 0x0104;
pub const METHOD_REFRESH_ERROR: u16 = 0x0114;
pub const METHOD_SEND_INDICATION: u16 = 0x0016;
pub const METHOD_DATA_INDICATION: u16 = 0x0017;
pub const METHOD_CREATE_PERMISSION_REQUEST: u16 = 0x0008;
pub const METHOD_CREATE_PERMISSION_SUCCESS: u16 = 0x0108;
pub const METHOD_CREATE_PERMISSION_ERROR: u16 = 0x0118;
pub const METHOD_CHANNEL_BIND_REQUEST: u16 = 0x0009;
pub const METHOD_CHANNEL_BIND_SUCCESS: u16 = 0x0109;
pub const METHOD_CHANNEL_BIND_ERROR: u16 = 0x0119;

// STUN / TURN attribute types.
pub const ATTR_USERNAME: u16 = 0x0006;
pub const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
/// Newer clients put it after the SHA-1 tag (RFC 8489). This server checks the
/// SHA-1 tag and skips this one.
pub const ATTR_MESSAGE_INTEGRITY_SHA256: u16 = 0x001C;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_UNKNOWN_ATTRIBUTES: u16 = 0x000A;
pub const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
pub const ATTR_LIFETIME: u16 = 0x000D;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_DATA: u16 = 0x0013;
pub const ATTR_REALM: u16 = 0x0014;
pub const ATTR_NONCE: u16 = 0x0015;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_ADDRESS_FAMILY: u16 = 0x0017;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_FINGERPRINT: u16 = 0x8028;

const ATTR_EVEN_PORT: u16 = 0x0018;
const ATTR_PASSWORD_ALGORITHM: u16 = 0x001D;
const ATTR_USERHASH: u16 = 0x001E;
const ATTR_RESERVATION_TOKEN: u16 = 0x0022;

/// A client may not go on as if the server had understood these attributes
/// (RFC 8489 section 6.3.1). Types from 0x8000 are optional.
const fn is_unknown_required(kind: u16) -> bool {
    kind < 0x8000
        && !matches!(
            kind,
            ATTR_USERNAME
                | ATTR_MESSAGE_INTEGRITY
                | ATTR_MESSAGE_INTEGRITY_SHA256
                | ATTR_CHANNEL_NUMBER
                | ATTR_LIFETIME
                | ATTR_XOR_PEER_ADDRESS
                | ATTR_DATA
                | ATTR_REALM
                | ATTR_NONCE
                | ATTR_REQUESTED_ADDRESS_FAMILY
                | ATTR_EVEN_PORT
                | ATTR_REQUESTED_TRANSPORT
                | ATTR_PASSWORD_ALGORITHM
                | ATTR_USERHASH
                | ATTR_RESERVATION_TOKEN
        )
}

const DEFAULT_ALLOCATION_LIFETIME_SECS: u32 = 600;
const MAX_ALLOCATION_LIFETIME_SECS: u32 = 3600;
const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
const CHANNEL_BIND_LIFETIME: Duration = Duration::from_secs(600);
const MAX_PERMISSIONS_PER_ALLOCATION: usize = 1024;
const NONCE_LIFETIME_SECS: u64 = 600;
const MAX_STUN_FRAME_LEN: usize = 65536;

/// Single STUN TLV attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunAttribute {
    pub kind: u16,
    pub value: Vec<u8>,
}

/// Decoded STUN/TURN message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunMessage {
    pub msg_type: u16,
    pub tx_id: [u8; 12],
    pub attributes: Vec<StunAttribute>,
}

impl StunMessage {
    #[must_use]
    pub fn new(msg_type: u16, tx_id: [u8; 12]) -> Self {
        Self {
            msg_type,
            tx_id,
            attributes: Vec::new(),
        }
    }

    pub fn push_attr(&mut self, kind: u16, value: Vec<u8>) {
        self.attributes.push(StunAttribute { kind, value });
    }

    #[must_use]
    pub fn get_attr(&self, kind: u16) -> Option<&[u8]> {
        self.attributes
            .iter()
            .find(|a| a.kind == kind)
            .map(|a| a.value.as_slice())
    }

    #[must_use]
    pub fn get_str(&self, kind: u16) -> Option<&str> {
        std::str::from_utf8(self.get_attr(kind)?).ok()
    }

    #[must_use]
    pub fn get_u32(&self, kind: u16) -> Option<u32> {
        let bytes = self.get_attr(kind)?;
        let arr: [u8; 4] = bytes.try_into().ok()?;
        Some(u32::from_be_bytes(arr))
    }

    #[must_use]
    pub fn get_xor_addr(&self, kind: u16) -> Option<SocketAddr> {
        decode_xor_addr(self.get_attr(kind)?, &self.tx_id)
    }

    #[must_use]
    pub fn get_error_code(&self) -> Option<(u16, String)> {
        let b = self.get_attr(ATTR_ERROR_CODE)?;
        if b.len() < 4 {
            return None;
        }
        let class = u16::from(b[2] & 0x07);
        let number = u16::from(b[3]);
        let reason = String::from_utf8_lossy(&b[4..]).into_owned();
        Some((class * 100 + number, reason))
    }

    /// Encodes the STUN message without integrity/fingerprint.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut body = Vec::new();
        for attr in &self.attributes {
            append_attr(&mut body, attr.kind, &attr.value)?;
        }
        let body_len = u16::try_from(body.len())
            .map_err(|_| Error::invalid("STUN message body exceeds 65535 bytes"))?;
        let mut out = Vec::with_capacity(STUN_HEADER_LEN + body.len());
        out.extend_from_slice(&self.msg_type.to_be_bytes());
        out.extend_from_slice(&body_len.to_be_bytes());
        out.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        out.extend_from_slice(&self.tx_id);
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Encodes the STUN message, appends RFC 5389 `MESSAGE-INTEGRITY` using
    /// `key` (if provided), and optionally appends `FINGERPRINT`.
    pub fn encode_signed(
        &self,
        integrity_key: Option<&[u8]>,
        fingerprint: bool,
    ) -> Result<Vec<u8>, Error> {
        let mut buf = self.encode()?;
        if let Some(key) = integrity_key {
            let new_len = u16::try_from(buf.len() - STUN_HEADER_LEN + 24).map_err(|_| {
                Error::invalid("STUN message with MESSAGE-INTEGRITY exceeds 65535 bytes")
            })?;
            let mac = try_compute_message_integrity(&buf, key)?;
            buf[2..4].copy_from_slice(&new_len.to_be_bytes());
            append_attr(&mut buf, ATTR_MESSAGE_INTEGRITY, &mac)?;
        }
        if fingerprint {
            let new_len = u16::try_from(buf.len() - STUN_HEADER_LEN + 8)
                .map_err(|_| Error::invalid("STUN message with FINGERPRINT exceeds 65535 bytes"))?;
            buf[2..4].copy_from_slice(&new_len.to_be_bytes());
            let mut hasher = Crc32Hasher::new();
            hasher.update(&buf);
            let fp = hasher.finalize() ^ STUN_FINGERPRINT_XOR;
            append_attr(&mut buf, ATTR_FINGERPRINT, &fp.to_be_bytes())?;
        }
        Ok(buf)
    }

    /// Parses a STUN message from raw wire bytes, enforcing RFC 5389 header
    /// invariants, `MESSAGE-INTEGRITY` placement/uniqueness, and `FINGERPRINT`
    /// CRC-32 validation when present.
    pub fn decode(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() < STUN_HEADER_LEN {
            return Err(Error::invalid("STUN message shorter than 20 bytes"));
        }
        if (raw[0] & 0xC0) != 0 {
            return Err(Error::invalid("STUN header top 2 bits must be zero"));
        }
        let msg_type = u16::from_be_bytes([raw[0], raw[1]]);
        let msg_len = usize::from(u16::from_be_bytes([raw[2], raw[3]]));
        let cookie = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if cookie != STUN_MAGIC_COOKIE {
            return Err(Error::invalid("invalid STUN magic cookie"));
        }
        if !msg_len.is_multiple_of(4) || STUN_HEADER_LEN + msg_len > raw.len() {
            return Err(Error::invalid("invalid STUN message length"));
        }
        let mut tx_id = [0u8; 12];
        tx_id.copy_from_slice(&raw[8..20]);

        let mut attributes = Vec::new();
        let mut pos = STUN_HEADER_LEN;
        let end = STUN_HEADER_LEN + msg_len;
        let mut seen_mi = false;
        let mut seen_fp = false;
        while pos < end {
            if pos + 4 > end {
                return Err(Error::invalid("truncated STUN attribute header"));
            }
            let attr_start = pos;
            let kind = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
            let len = usize::from(u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]));
            let val_start = pos + 4;
            if val_start + len > end {
                return Err(Error::invalid("truncated STUN attribute value"));
            }
            if seen_fp {
                return Err(Error::invalid(
                    "unexpected STUN attribute after FINGERPRINT",
                ));
            }
            if seen_mi {
                if kind == ATTR_MESSAGE_INTEGRITY {
                    return Err(Error::invalid("duplicate STUN MESSAGE-INTEGRITY attribute"));
                }
                if kind == ATTR_MESSAGE_INTEGRITY_SHA256 {
                    pos = val_start + ((len + 3) & !3);
                    continue;
                }
                if kind != ATTR_FINGERPRINT {
                    return Err(Error::invalid(
                        "unexpected STUN attribute after MESSAGE-INTEGRITY",
                    ));
                }
            }
            if kind == ATTR_MESSAGE_INTEGRITY {
                if len != 20 {
                    return Err(Error::invalid("invalid STUN MESSAGE-INTEGRITY length"));
                }
                seen_mi = true;
            } else if kind == ATTR_FINGERPRINT {
                if len != 4 {
                    return Err(Error::invalid("invalid STUN FINGERPRINT length"));
                }
                if !verify_fingerprint(raw, attr_start, val_start) {
                    return Err(Error::invalid("invalid STUN FINGERPRINT"));
                }
                seen_fp = true;
            }
            attributes.push(StunAttribute {
                kind,
                value: raw[val_start..val_start + len].to_vec(),
            });
            pos = val_start + ((len + 3) & !3);
        }
        if pos != end {
            return Err(Error::invalid("misaligned STUN attributes"));
        }
        Ok(Self {
            msg_type,
            tx_id,
            attributes,
        })
    }
}

fn verify_fingerprint(raw: &[u8], attr_start: usize, val_start: usize) -> bool {
    let mut hasher = Crc32Hasher::new();
    hasher.update(&raw[..attr_start]);
    let expected = hasher.finalize() ^ STUN_FINGERPRINT_XOR;
    let got = u32::from_be_bytes([
        raw[val_start],
        raw[val_start + 1],
        raw[val_start + 2],
        raw[val_start + 3],
    ]);
    got == expected
}

fn append_attr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) -> Result<(), Error> {
    let len = u16::try_from(value.len())
        .map_err(|_| Error::invalid("STUN attribute exceeds 65535 bytes"))?;
    buf.extend_from_slice(&kind.to_be_bytes());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(value);
    let pad = (4 - (value.len() % 4)) % 4;
    buf.extend(std::iter::repeat_n(0u8, pad));
    Ok(())
}

fn try_compute_message_integrity(msg_without_mi: &[u8], key: &[u8]) -> Result<[u8; 20], Error> {
    if msg_without_mi.len() < STUN_HEADER_LEN {
        return Err(Error::invalid("STUN message shorter than 20 bytes"));
    }
    let len_with_mi = u16::try_from(msg_without_mi.len() - STUN_HEADER_LEN + 24)
        .map_err(|_| Error::invalid("STUN message with MESSAGE-INTEGRITY exceeds 65535 bytes"))?;
    let mut header_adjusted = msg_without_mi.to_vec();
    header_adjusted[2..4].copy_from_slice(&len_with_mi.to_be_bytes());
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    let tag = hmac::sign(&hmac_key, &header_adjusted);
    let mut out = [0u8; 20];
    out.copy_from_slice(tag.as_ref());
    Ok(out)
}

/// Computes the 20-byte RFC 5389 HMAC-SHA1 `MESSAGE-INTEGRITY` tag for a STUN
/// message buffer `msg_without_mi` (containing the 20-byte header + attributes
/// preceding `MESSAGE-INTEGRITY`).
#[must_use]
pub fn compute_message_integrity(msg_without_mi: &[u8], key: &[u8]) -> [u8; 20] {
    try_compute_message_integrity(msg_without_mi, key)
        .expect("STUN message with MESSAGE-INTEGRITY exceeds u16::MAX bytes")
}

/// Verifies RFC 5389 `MESSAGE-INTEGRITY` on raw STUN wire bytes in constant
/// time, rejecting malformed headers, duplicate `MESSAGE-INTEGRITY`, any
/// attribute after `MESSAGE-INTEGRITY` other than its SHA-256 variant and a
/// single valid trailing `FINGERPRINT`, and invalid `FINGERPRINT` CRC-32 values.
#[must_use]
pub fn verify_message_integrity(raw: &[u8], key: &[u8]) -> bool {
    if raw.len() < STUN_HEADER_LEN {
        return false;
    }
    if (raw[0] & 0xC0) != 0 {
        return false;
    }
    let cookie = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    if cookie != STUN_MAGIC_COOKIE {
        return false;
    }
    let msg_len = usize::from(u16::from_be_bytes([raw[2], raw[3]]));
    if !msg_len.is_multiple_of(4) || STUN_HEADER_LEN + msg_len > raw.len() {
        return false;
    }
    let mut pos = STUN_HEADER_LEN;
    let end = STUN_HEADER_LEN + msg_len;
    let mut mi: Option<(usize, &[u8])> = None;
    let mut seen_fp = false;
    while pos < end {
        if pos + 4 > end {
            return false;
        }
        let attr_start = pos;
        let kind = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
        let len = usize::from(u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]));
        let val_start = pos + 4;
        if val_start + len > end {
            return false;
        }
        if seen_fp {
            return false;
        }
        if mi.is_some() && kind != ATTR_FINGERPRINT && kind != ATTR_MESSAGE_INTEGRITY_SHA256 {
            return false;
        }
        if kind == ATTR_MESSAGE_INTEGRITY {
            if len != 20 {
                return false;
            }
            mi = Some((attr_start, &raw[val_start..val_start + 20]));
        } else if kind == ATTR_FINGERPRINT {
            if len != 4 || !verify_fingerprint(raw, attr_start, val_start) {
                return false;
            }
            seen_fp = true;
        }
        pos = val_start + ((len + 3) & !3);
    }
    if pos != end {
        return false;
    }
    let Some((mi_pos, mi_val)) = mi else {
        return false;
    };
    let Ok(expected) = try_compute_message_integrity(&raw[..mi_pos], key) else {
        return false;
    };
    bool::from(expected.as_slice().ct_eq(mi_val))
}

/// Encodes an RFC 5766 ChannelData frame (channel `0x4000..=0x7FFF`).
/// Pads to a 4-byte boundary when `pad_for_stream` is true (TCP/TLS).
pub fn encode_channel_data(
    channel: u16,
    payload: &[u8],
    pad_for_stream: bool,
) -> Result<Vec<u8>, Error> {
    if !(0x4000..=0x7FFF).contains(&channel) {
        return Err(Error::invalid(
            "channel number out of 0x4000..=0x7FFF range",
        ));
    }
    let len = u16::try_from(payload.len())
        .map_err(|_| Error::invalid("ChannelData payload exceeds 65535 bytes"))?;
    let pad = if pad_for_stream {
        (4 - (payload.len() % 4)) % 4
    } else {
        0
    };
    let mut out = Vec::with_capacity(4 + payload.len() + pad);
    out.extend_from_slice(&channel.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out.extend(std::iter::repeat_n(0u8, pad));
    Ok(out)
}

/// Decodes a ChannelData frame from `raw`, returning `(channel, payload)`.
pub fn decode_channel_data(raw: &[u8]) -> Result<(u16, &[u8]), Error> {
    if raw.len() < 4 {
        return Err(Error::invalid("ChannelData shorter than 4 bytes"));
    }
    let channel = u16::from_be_bytes([raw[0], raw[1]]);
    if !(0x4000..=0x7FFF).contains(&channel) {
        return Err(Error::invalid("not a ChannelData frame"));
    }
    let len = usize::from(u16::from_be_bytes([raw[2], raw[3]]));
    if 4 + len > raw.len() {
        return Err(Error::invalid("truncated ChannelData payload"));
    }
    Ok((channel, &raw[4..4 + len]))
}

pub(crate) fn encode_xor_addr(addr: SocketAddr, tx_id: &[u8; 12]) -> Vec<u8> {
    let xport = addr.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    match addr.ip() {
        IpAddr::V4(v4) => {
            let mut out = Vec::with_capacity(8);
            out.push(0);
            out.push(0x01);
            out.extend_from_slice(&xport.to_be_bytes());
            let xip = u32::from(v4) ^ STUN_MAGIC_COOKIE;
            out.extend_from_slice(&xip.to_be_bytes());
            out
        }
        IpAddr::V6(v6) => {
            let mut out = Vec::with_capacity(20);
            out.push(0);
            out.push(0x02);
            out.extend_from_slice(&xport.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(tx_id);
            let octets = v6.octets();
            for i in 0..16 {
                out.push(octets[i] ^ mask[i]);
            }
            out
        }
    }
}

fn decode_xor_addr(raw: &[u8], tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if raw.len() < 4 {
        return None;
    }
    let family = raw[1];
    let port = u16::from_be_bytes([raw[2], raw[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    match family {
        0x01 if raw.len() >= 8 => {
            let xip = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
            let ip = Ipv4Addr::from(xip ^ STUN_MAGIC_COOKIE);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 if raw.len() >= 20 => {
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(tx_id);
            let mut octets = [0u8; 16];
            for i in 0..16 {
                octets[i] = raw[4 + i] ^ mask[i];
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

fn encode_error_code(code: u16, reason: &str) -> Vec<u8> {
    let class = (code / 100) as u8;
    let number = (code % 100) as u8;
    let mut out = Vec::with_capacity(4 + reason.len());
    out.extend_from_slice(&[0, 0, class & 0x07, number]);
    out.extend_from_slice(reason.as_bytes());
    out
}

fn build_error_response(
    req_method: u16,
    tx_id: [u8; 12],
    code: u16,
    reason: &str,
    realm: Option<&str>,
    nonce: Option<&str>,
    integrity_key: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let err_type = (req_method & 0xFEFF) | 0x0110;
    let mut msg = StunMessage::new(err_type, tx_id);
    msg.push_attr(ATTR_ERROR_CODE, encode_error_code(code, reason));
    if let Some(r) = realm {
        msg.push_attr(ATTR_REALM, r.as_bytes().to_vec());
    }
    if let Some(n) = nonce {
        msg.push_attr(ATTR_NONCE, n.as_bytes().to_vec());
    }
    msg.encode_signed(integrity_key, false).ok()
}

#[derive(Clone)]
struct Allocation {
    alloc_id: u64,
    user_id: String,
    create_tx_id: [u8; 12],
    relayed_addr: SocketAddr,
    relay: Arc<RelaySocket>,
    expiry_tx: Arc<watch::Sender<Instant>>,
    permissions: Arc<Mutex<HashMap<IpAddr, Instant>>>,
    channels_by_num: Arc<Mutex<HashMap<u16, (SocketAddr, Instant)>>>,
    channels_by_peer: Arc<Mutex<HashMap<SocketAddr, (u16, Instant)>>>,
    relay_task: Arc<Mutex<Option<AbortHandle>>>,
}

impl Allocation {
    fn remaining_lifetime_secs(&self) -> u32 {
        let now = Instant::now();
        let deadline = *self.expiry_tx.borrow();
        let rem = deadline.saturating_duration_since(now);
        u32::try_from(rem.as_secs())
            .unwrap_or(MAX_ALLOCATION_LIFETIME_SECS)
            .clamp(1, MAX_ALLOCATION_LIFETIME_SECS)
    }
    fn shutdown(&self) {
        if let Some(h) = self
            .relay_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            h.abort();
        }
        self.relay.close();
    }

    fn is_expired(&self) -> bool {
        Instant::now() >= *self.expiry_tx.borrow()
    }

    fn set_expiry(&self, deadline: Instant) {
        let _ = self.expiry_tx.send(deadline);
    }

    fn set_permissions(&self, ips: &[IpAddr]) -> bool {
        let now = Instant::now();
        let mut perms = self.permissions.lock().unwrap_or_else(|e| e.into_inner());
        perms.retain(|_, exp| *exp > now);
        let mut new_ips = HashSet::new();
        for &raw_ip in ips {
            let ip = unmap_ip(raw_ip);
            if !perms.contains_key(&ip) {
                new_ips.insert(ip);
            }
        }
        if perms.len() + new_ips.len() > MAX_PERMISSIONS_PER_ALLOCATION {
            return false;
        }
        let exp = now + PERMISSION_LIFETIME;
        for &raw_ip in ips {
            perms.insert(unmap_ip(raw_ip), exp);
        }
        true
    }

    fn set_permission(&self, ip: IpAddr) -> bool {
        self.set_permissions(&[ip])
    }

    fn has_permission(&self, ip: IpAddr) -> bool {
        let ip = unmap_ip(ip);
        let now = Instant::now();
        let mut perms = self.permissions.lock().unwrap_or_else(|e| e.into_inner());
        perms.retain(|_, exp| *exp > now);
        perms.contains_key(&ip)
    }

    fn bind_channel(&self, channel: u16, peer: SocketAddr) -> Result<(), u16> {
        let peer = normalize_addr(peer);
        let now = Instant::now();
        let mut by_num = self
            .channels_by_num
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut by_peer = self
            .channels_by_peer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        by_num.retain(|_, (_, exp)| *exp > now);
        by_peer.retain(|_, (_, exp)| *exp > now);

        if let Some(&(existing_peer, _)) = by_num.get(&channel)
            && existing_peer != peer
        {
            return Err(400);
        }
        if let Some(&(existing_ch, _)) = by_peer.get(&peer)
            && existing_ch != channel
        {
            return Err(400);
        }
        if !self.set_permission(peer.ip()) {
            return Err(508);
        }
        let exp = now + CHANNEL_BIND_LIFETIME;
        by_num.insert(channel, (peer, exp));
        by_peer.insert(peer, (channel, exp));
        Ok(())
    }

    fn peer_for_channel(&self, channel: u16) -> Option<SocketAddr> {
        let now = Instant::now();
        let by_num = self
            .channels_by_num
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        by_num
            .get(&channel)
            .filter(|(_, exp)| *exp > now)
            .map(|(peer, _)| *peer)
    }

    fn channel_for_peer(&self, peer: SocketAddr) -> Option<u16> {
        let peer = normalize_addr(peer);
        let now = Instant::now();
        let by_peer = self
            .channels_by_peer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        by_peer
            .get(&peer)
            .filter(|(_, exp)| *exp > now)
            .map(|(ch, _)| *ch)
    }
}

/// Shared TURN server core serving UDP and/or TCP client transports.
pub(crate) struct TurnCore {
    pub(crate) realm: String,
    pub(crate) manager: Arc<Manager>,
    pub(crate) generator: Arc<Generator>,
    nonce_secret: [u8; 32],
    created_at: Instant,
    next_alloc_id: AtomicU64,
}

impl TurnCore {
    pub(crate) fn new(
        realm: String,
        manager: Arc<Manager>,
        generator: Arc<Generator>,
    ) -> Result<Arc<Self>, Error> {
        let mut nonce_secret = [0u8; 32];
        getrandom::fill(&mut nonce_secret)
            .map_err(|e| Error::invalid(format!("entropy failed: {e}")))?;
        Ok(Arc::new(Self {
            realm,
            manager,
            generator,
            nonce_secret,
            created_at: Instant::now(),
            next_alloc_id: AtomicU64::new(1),
        }))
    }

    fn issue_nonce(&self) -> String {
        self.issue_nonce_at(self.created_at.elapsed().as_secs())
    }

    fn issue_nonce_at(&self, now_secs: u64) -> String {
        let mac = self.nonce_mac(now_secs);
        let mut out = String::with_capacity(48);
        use std::fmt::Write as _;
        let _ = write!(out, "{now_secs:016x}");
        for b in mac {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    fn verify_nonce(&self, nonce: &str) -> bool {
        self.verify_nonce_at(nonce, self.created_at.elapsed().as_secs())
    }

    fn verify_nonce_at(&self, nonce: &str, now_secs: u64) -> bool {
        if nonce.len() != 48 || !nonce.is_ascii() {
            return false;
        }
        let Ok(issued_secs) = u64::from_str_radix(&nonce[..16], 16) else {
            return false;
        };
        let mut got_mac = [0u8; 16];
        let mac_hex = &nonce.as_bytes()[16..];
        for (i, slot) in got_mac.iter_mut().enumerate() {
            let Some(hi) = (mac_hex[i * 2] as char).to_digit(16) else {
                return false;
            };
            let Some(lo) = (mac_hex[i * 2 + 1] as char).to_digit(16) else {
                return false;
            };
            *slot = ((hi << 4) | lo) as u8;
        }
        let expected = self.nonce_mac(issued_secs);
        if !bool::from(expected.as_slice().ct_eq(&got_mac)) {
            return false;
        }
        now_secs >= issued_secs && now_secs - issued_secs <= NONCE_LIFETIME_SECS
    }

    fn nonce_mac(&self, issued_secs: u64) -> [u8; 16] {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.nonce_secret);
        let mut ctx = hmac::Context::with_key(&key);
        ctx.update(&issued_secs.to_be_bytes());
        ctx.update(self.realm.as_bytes());
        let tag = ctx.sign();
        let mut out = [0u8; 16];
        out.copy_from_slice(&tag.as_ref()[..16]);
        out
    }

    /// Spawns the UDP TURN server loop on `socket`.
    pub(crate) fn spawn_udp(
        self: &Arc<Self>,
        socket: Arc<UdpSocket>,
        counter: Option<Arc<Counter>>,
        mut close_rx: watch::Receiver<bool>,
    ) -> AbortHandle {
        let core = Arc::clone(self);
        let allocs: Arc<Mutex<HashMap<SocketAddr, Allocation>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_STUN_FRAME_LEN];
            loop {
                let recv = tokio::select! {
                    biased;
                    _ = wait_closed(&mut close_rx) => break,
                    res = socket.recv_from(&mut buf) => res,
                };
                let (n, client_addr) = match recv {
                    Ok(pair) => pair,
                    Err(e) if crate::managed::is_icmp_error(&e) => continue,
                    Err(_) => break,
                };
                if let Some(c) = &counter
                    && let Ok(bytes) = i64::try_from(n)
                {
                    c.record_in(bytes);
                }
                let packet = &buf[..n];
                if packet.len() >= 4 && (packet[0] & 0xC0) == 0x40 {
                    // ChannelData from UDP client.
                    if let Ok((ch, payload)) = decode_channel_data(packet) {
                        let alloc = allocs
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&client_addr)
                            .cloned();
                        if let Some(alloc) = alloc
                            && !alloc.is_expired()
                            && let Some(peer) = alloc.peer_for_channel(ch)
                        {
                            let _ = alloc.relay.send_to(payload, peer).await;
                        }
                    }
                    continue;
                }
                let Ok(msg) = StunMessage::decode(packet) else {
                    continue;
                };
                let existing = allocs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&client_addr)
                    .cloned();
                let resp = core
                    .handle_stun_message(
                        packet,
                        &msg,
                        client_addr,
                        false,
                        existing,
                        |new_alloc| {
                            let alloc_id = new_alloc.alloc_id;
                            let relay = Arc::clone(&new_alloc.relay);
                            let sock_out = Arc::clone(&socket);
                            let counter_out = counter.clone();
                            let alloc_clone = new_alloc.clone();
                            let allocs_drop = Arc::clone(&allocs);
                            let mut expiry_rx = new_alloc.expiry_tx.subscribe();
                            // Publish the allocation BEFORE spawning the relay task so
                            // concurrent revocation cannot finish cleanup ahead of insertion.
                            let replaced = allocs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(client_addr, new_alloc.clone());
                            if let Some(old) = replaced {
                                old.shutdown();
                            }
                            let task = tokio::spawn(async move {
                                let mut rbuf = vec![0u8; 65536];
                                let deadline = *expiry_rx.borrow_and_update();
                                let sleep = tokio::time::sleep_until(
                                    tokio::time::Instant::from_std(deadline),
                                );
                                tokio::pin!(sleep);
                                loop {
                                    let recv = tokio::select! {
                                        () = &mut sleep => {
                                            let cur = *expiry_rx.borrow_and_update();
                                            if cur > Instant::now() {
                                                sleep.as_mut().reset(tokio::time::Instant::from_std(cur));
                                                continue;
                                            }
                                            break;
                                        }
                                        changed = expiry_rx.changed() => {
                                            if changed.is_err() {
                                                break;
                                            }
                                            let next_deadline = *expiry_rx.borrow_and_update();
                                            sleep.as_mut().reset(tokio::time::Instant::from_std(next_deadline));
                                            continue;
                                        }
                                        res = relay.recv_from(&mut rbuf) => res,
                                    };
                                    let Ok((rn, peer_addr)) = recv else {
                                        break;
                                    };
                                    if alloc_clone.is_expired() {
                                        break;
                                    }
                                    if !alloc_clone.has_permission(peer_addr.ip()) {
                                        continue;
                                    }
                                    let frame = if let Some(ch) =
                                        alloc_clone.channel_for_peer(peer_addr)
                                    {
                                        match encode_channel_data(ch, &rbuf[..rn], false) {
                                            Ok(f) => f,
                                            Err(_) => continue,
                                        }
                                    } else {
                                        let mut tx = [0u8; 12];
                                        if getrandom::fill(&mut tx).is_err() {
                                            continue;
                                        }
                                        let mut ind = StunMessage::new(METHOD_DATA_INDICATION, tx);
                                        ind.push_attr(
                                            ATTR_XOR_PEER_ADDRESS,
                                            encode_xor_addr(peer_addr, &tx),
                                        );
                                        ind.push_attr(ATTR_DATA, rbuf[..rn].to_vec());
                                        match ind.encode() {
                                            Ok(f) => f,
                                            Err(_) => continue,
                                        }
                                    };
                                    if let Ok(sent) = sock_out.send_to(&frame, client_addr).await
                                        && let Some(c) = &counter_out
                                        && let Ok(bytes) = i64::try_from(sent)
                                    {
                                        c.record_out(bytes);
                                    }
                                }
                                {
                                    let mut map =
                                        allocs_drop.lock().unwrap_or_else(|e| e.into_inner());
                                    if map.get(&client_addr).is_some_and(|a| a.alloc_id == alloc_id)
                                    {
                                        map.remove(&client_addr);
                                    }
                                }
                                alloc_clone.shutdown();
                            });
                            let abort = task.abort_handle();
                            *new_alloc
                                .relay_task
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(abort.clone());
                            if new_alloc.relay.is_closed() {
                                abort.abort();
                            }
                        },
                        |target_id, _| {
                            let removed = {
                                let mut map = allocs.lock().unwrap_or_else(|e| e.into_inner());
                                if map
                                    .get(&client_addr)
                                    .is_some_and(|a| a.alloc_id == target_id)
                                {
                                    map.remove(&client_addr)
                                } else {
                                    None
                                }
                            };
                            if let Some(old) = removed {
                                old.shutdown();
                            }
                        },
                    )
                    .await;
                if let Some(reply) = resp
                    && let Ok(sent) = socket.send_to(&reply, client_addr).await
                    && let Some(c) = &counter
                    && let Ok(bytes) = i64::try_from(sent)
                {
                    c.record_out(bytes);
                }
            }
            let drained: Vec<Allocation> = allocs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, a)| a)
                .collect();
            for a in drained {
                a.shutdown();
            }
        });
        task.abort_handle()
    }

    /// Spawns the TCP (or PROXY-wrapped TCP) TURN listener accept loop.
    pub(crate) fn spawn_tcp(
        self: &Arc<Self>,
        listener: Arc<LimitedTcpListener>,
        mut close_rx: watch::Receiver<bool>,
    ) -> AbortHandle {
        let core = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut backoff = ACCEPT_BACKOFF_INITIAL;
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = wait_closed(&mut close_rx) => break,
                    res = listener.accept() => res,
                };
                let stream = match accepted {
                    Ok(stream) => {
                        backoff = ACCEPT_BACKOFF_INITIAL;
                        stream
                    }
                    Err(err) => {
                        if *close_rx.borrow() || listener.is_closed() {
                            break;
                        }
                        if is_recoverable_accept_error(&err) {
                            tracing::warn!(
                                error = %err,
                                backoff_ms = backoff.as_millis(),
                                "turn tcp accept loop error; retrying"
                            );
                            tokio::select! {
                                biased;
                                _ = wait_closed(&mut close_rx) => break,
                                () = tokio::time::sleep(backoff) => {}
                            }
                            backoff = next_accept_backoff(backoff);
                            continue;
                        }
                        tracing::warn!(error = %err, "turn tcp accept loop terminating");
                        break;
                    }
                };
                let core_conn = Arc::clone(&core);
                let listener_conn = Arc::clone(&listener);
                let conn_close = close_rx.clone();
                tokio::spawn(async move {
                    core_conn
                        .serve_tcp_connection(stream, listener_conn, conn_close)
                        .await;
                });
            }
        });
        task.abort_handle()
    }

    async fn serve_tcp_connection(
        self: Arc<Self>,
        mut stream: LimitedTcpStream,
        listener: Arc<LimitedTcpListener>,
        mut close_rx: watch::Receiver<bool>,
    ) {
        let client_addr = stream.remote_addr();
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
        let alloc_slot: Arc<Mutex<Option<Allocation>>> = Arc::new(Mutex::new(None));
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];

        'conn: loop {
            if *close_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = wait_closed(&mut close_rx) => break,
                maybe_out = out_rx.recv() => {
                    let Some(frame) = maybe_out else { break; };
                    if stream.write_all_bounded(&frame).await.is_err() {
                        break;
                    }
                }
                read_res = stream.read_bounded(&mut tmp) => {
                    let n = match read_res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() > MAX_STUN_FRAME_LEN * 2 {
                        break;
                    }
                    while let Some((frame, is_channel_data)) = match take_tcp_frame(&mut buf) {
                        Ok(opt) => opt,
                        Err(_) => break 'conn,
                    } {
                        if is_channel_data {
                            let Ok((ch, payload)) = decode_channel_data(&frame) else {
                                break 'conn;
                            };
                            let alloc = alloc_slot
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if let Some(alloc) = alloc
                                && !alloc.is_expired()
                                && let Some(peer) = alloc.peer_for_channel(ch)
                            {
                                let _ = alloc.relay.send_to(payload, peer).await;
                            }
                            continue;
                        }
                        let Ok(msg) = StunMessage::decode(&frame) else {
                            break 'conn;
                        };
                        let existing = alloc_slot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        let mut removed_user: Option<String> = None;
                        let resp = self
                            .handle_stun_message(
                                &frame,
                                &msg,
                                client_addr,
                                true,
                                existing,
                                |new_alloc| {
                                    listener.on_allocation_created(client_addr, &new_alloc.user_id);
                                    let alloc_id = new_alloc.alloc_id;
                                    let relay = Arc::clone(&new_alloc.relay);
                                    let tx_out = out_tx.clone();
                                    let alloc_clone = new_alloc.clone();
                                    let alloc_slot_drop = Arc::clone(&alloc_slot);
                                    let listener_del = Arc::clone(&listener);
                                    let uid = new_alloc.user_id.clone();
                                    let mut expiry_rx = new_alloc.expiry_tx.subscribe();
                                    // Publish BEFORE spawning so revocation cannot outrun insertion.
                                    let replaced = alloc_slot
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .replace(new_alloc.clone());
                                    if let Some(old) = replaced {
                                        old.shutdown();
                                    }
                                    let task = tokio::spawn(async move {
                                        let mut rbuf = vec![0u8; 65536];
                                        let deadline = *expiry_rx.borrow_and_update();
                                        let sleep = tokio::time::sleep_until(
                                            tokio::time::Instant::from_std(deadline),
                                        );
                                        tokio::pin!(sleep);
                                        loop {
                                            let recv = tokio::select! {
                                                () = &mut sleep => {
                                                    let cur = *expiry_rx.borrow_and_update();
                                                    if cur > Instant::now() {
                                                        sleep.as_mut().reset(tokio::time::Instant::from_std(cur));
                                                        continue;
                                                    }
                                                    break;
                                                }
                                                changed = expiry_rx.changed() => {
                                                    if changed.is_err() {
                                                        break;
                                                    }
                                                    let next_deadline = *expiry_rx.borrow_and_update();
                                                    sleep.as_mut().reset(tokio::time::Instant::from_std(next_deadline));
                                                    continue;
                                                }
                                                res = relay.recv_from(&mut rbuf) => res,
                                            };
                                            let Ok((rn, peer_addr)) = recv else {
                                                break;
                                            };
                                            if alloc_clone.is_expired() {
                                                break;
                                            }
                                            if !alloc_clone.has_permission(peer_addr.ip()) {
                                                continue;
                                            }
                                            let reply = if let Some(ch) = alloc_clone.channel_for_peer(peer_addr) {
                                                match encode_channel_data(ch, &rbuf[..rn], true) {
                                                    Ok(f) => f,
                                                    Err(_) => continue,
                                                }
                                            } else {
                                                let mut tx = [0u8; 12];
                                                if getrandom::fill(&mut tx).is_err() {
                                                    continue;
                                                }
                                                let mut ind = StunMessage::new(METHOD_DATA_INDICATION, tx);
                                                ind.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer_addr, &tx));
                                                ind.push_attr(ATTR_DATA, rbuf[..rn].to_vec());
                                                match ind.encode() {
                                                    Ok(f) => f,
                                                    Err(_) => continue,
                                                }
                                            };
                                            if tx_out.send(reply).await.is_err() {
                                                break;
                                            }
                                        }
                                        let removed_self = {
                                            let mut slot = alloc_slot_drop
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            if slot.as_ref().is_some_and(|a| a.alloc_id == alloc_id) {
                                                slot.take();
                                                true
                                            } else {
                                                false
                                            }
                                        };
                                        alloc_clone.shutdown();
                                        if removed_self {
                                            listener_del.on_allocation_deleted(client_addr, &uid);
                                        }
                                    });
                                    let abort = task.abort_handle();
                                    *new_alloc
                                        .relay_task
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some(abort.clone());
                                    if new_alloc.relay.is_closed() {
                                        abort.abort();
                                    }
                                },
                                |target_id, _close_conn| {
                                    let removed = {
                                        let mut slot = alloc_slot
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if slot.as_ref().is_some_and(|a| a.alloc_id == target_id) {
                                            slot.take()
                                        } else {
                                            None
                                        }
                                    };
                                    if let Some(old) = removed {
                                        removed_user = Some(old.user_id.clone());
                                        old.shutdown();
                                    }
                                },
                            )
                            .await;
                        if let Some(reply) = resp
                            && stream.write_all_bounded(&reply).await.is_err()
                        {
                            break 'conn;
                        }
                        if let Some(uid) = removed_user {
                            listener.on_allocation_deleted(client_addr, &uid);
                        }
                    }
                }
            }
        }

        if let Some(old) = alloc_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let uid = old.user_id.clone();
            old.shutdown();
            listener.on_allocation_deleted(client_addr, &uid);
        }
        stream.close();
    }

    #[expect(clippy::too_many_arguments)]
    async fn handle_stun_message(
        &self,
        raw: &[u8],
        msg: &StunMessage,
        client_addr: SocketAddr,
        is_tcp: bool,
        existing: Option<Allocation>,
        mut on_created: impl FnMut(Allocation),
        mut on_deleted: impl FnMut(u64, bool),
    ) -> Option<Vec<u8>> {
        match msg.msg_type {
            METHOD_BINDING_REQUEST => {
                let mut reply = StunMessage::new(METHOD_BINDING_SUCCESS, msg.tx_id);
                reply.push_attr(
                    ATTR_XOR_MAPPED_ADDRESS,
                    encode_xor_addr(client_addr, &msg.tx_id),
                );
                reply.encode().ok()
            }
            METHOD_ALLOCATE_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return err_reply,
                };
                if let Some(prev) = existing {
                    if !prev.is_expired() {
                        // RFC 8656 §7.2: UDP Allocate retransmission with the same
                        // transaction ID and authenticated user is idempotent.
                        if !is_tcp && prev.create_tx_id == msg.tx_id && prev.user_id == user_id {
                            let remaining_secs = prev.remaining_lifetime_secs();
                            let mut reply = StunMessage::new(METHOD_ALLOCATE_SUCCESS, msg.tx_id);
                            reply.push_attr(
                                ATTR_XOR_RELAYED_ADDRESS,
                                encode_xor_addr(prev.relayed_addr, &msg.tx_id),
                            );
                            reply.push_attr(ATTR_LIFETIME, remaining_secs.to_be_bytes().to_vec());
                            reply.push_attr(
                                ATTR_XOR_MAPPED_ADDRESS,
                                encode_xor_addr(client_addr, &msg.tx_id),
                            );
                            return reply.encode_signed(Some(&key), false).ok();
                        }
                        return build_error_response(
                            msg.msg_type,
                            msg.tx_id,
                            437,
                            "Allocation Mismatch",
                            None,
                            None,
                            Some(&key),
                        );
                    }
                    on_deleted(prev.alloc_id, false);
                }
                let transport = msg.get_attr(ATTR_REQUESTED_TRANSPORT);
                if transport.is_none_or(|t| t.len() < 4 || t[0] != 17) {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        442,
                        "Unsupported Transport Protocol",
                        None,
                        None,
                        Some(&key),
                    );
                }
                let relay_family = if self.generator.relays_ipv6() { 2 } else { 1 };
                if msg
                    .get_attr(ATTR_REQUESTED_ADDRESS_FAMILY)
                    .is_some_and(|f| f.first() != Some(&relay_family))
                {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        440,
                        "Address Family not Supported",
                        None,
                        None,
                        Some(&key),
                    );
                }
                let lifetime_secs = msg
                    .get_u32(ATTR_LIFETIME)
                    .unwrap_or(DEFAULT_ALLOCATION_LIFETIME_SECS)
                    .clamp(1, MAX_ALLOCATION_LIFETIME_SECS);
                let (relay, advertised) =
                    match self.generator.allocate_udp(&user_id, &self.realm, 0).await {
                        Ok(pair) => pair,
                        Err(_) => {
                            return build_error_response(
                                msg.msg_type,
                                msg.tx_id,
                                486,
                                "Allocation Quota Reached",
                                None,
                                None,
                                Some(&key),
                            );
                        }
                    };
                let alloc_id = self.next_alloc_id.fetch_add(1, Ordering::Relaxed);
                let (expiry_tx, _) =
                    watch::channel(Instant::now() + Duration::from_secs(u64::from(lifetime_secs)));
                let alloc = Allocation {
                    alloc_id,
                    user_id,
                    create_tx_id: msg.tx_id,
                    relayed_addr: advertised,
                    relay,
                    expiry_tx: Arc::new(expiry_tx),
                    permissions: Arc::new(Mutex::new(HashMap::new())),
                    channels_by_num: Arc::new(Mutex::new(HashMap::new())),
                    channels_by_peer: Arc::new(Mutex::new(HashMap::new())),
                    relay_task: Arc::new(Mutex::new(None)),
                };
                on_created(alloc);

                let mut reply = StunMessage::new(METHOD_ALLOCATE_SUCCESS, msg.tx_id);
                reply.push_attr(
                    ATTR_XOR_RELAYED_ADDRESS,
                    encode_xor_addr(advertised, &msg.tx_id),
                );
                reply.push_attr(ATTR_LIFETIME, lifetime_secs.to_be_bytes().to_vec());
                reply.push_attr(
                    ATTR_XOR_MAPPED_ADDRESS,
                    encode_xor_addr(client_addr, &msg.tx_id),
                );
                reply.encode_signed(Some(&key), false).ok()
            }
            METHOD_REFRESH_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return err_reply,
                };
                let Some(alloc) = existing else {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    );
                };
                if alloc.is_expired() {
                    on_deleted(alloc.alloc_id, false);
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    );
                }
                if alloc.user_id != user_id {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    );
                }
                let requested = msg
                    .get_u32(ATTR_LIFETIME)
                    .unwrap_or(DEFAULT_ALLOCATION_LIFETIME_SECS);
                if requested == 0 {
                    on_deleted(alloc.alloc_id, true);
                    let mut reply = StunMessage::new(METHOD_REFRESH_SUCCESS, msg.tx_id);
                    reply.push_attr(ATTR_LIFETIME, 0u32.to_be_bytes().to_vec());
                    return reply.encode_signed(Some(&key), false).ok();
                }
                let lifetime_secs = requested.min(MAX_ALLOCATION_LIFETIME_SECS);
                alloc.set_expiry(Instant::now() + Duration::from_secs(u64::from(lifetime_secs)));
                let mut reply = StunMessage::new(METHOD_REFRESH_SUCCESS, msg.tx_id);
                reply.push_attr(ATTR_LIFETIME, lifetime_secs.to_be_bytes().to_vec());
                reply.encode_signed(Some(&key), false).ok()
            }
            METHOD_CREATE_PERMISSION_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return err_reply,
                };
                let Some(alloc) = existing.filter(|a| a.user_id == user_id && !a.is_expired())
                else {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    );
                };
                let mut peer_ips = Vec::new();
                for attr in &msg.attributes {
                    if attr.kind == ATTR_XOR_PEER_ADDRESS
                        && let Some(peer) = decode_xor_addr(&attr.value, &msg.tx_id)
                    {
                        peer_ips.push(normalize_addr(peer).ip());
                    }
                }
                if peer_ips.is_empty() {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        400,
                        "Bad Request",
                        None,
                        None,
                        Some(&key),
                    );
                }
                if !alloc.set_permissions(&peer_ips) {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        508,
                        "Insufficient Capacity",
                        None,
                        None,
                        Some(&key),
                    );
                }
                let reply = StunMessage::new(METHOD_CREATE_PERMISSION_SUCCESS, msg.tx_id);
                reply.encode_signed(Some(&key), false).ok()
            }
            METHOD_CHANNEL_BIND_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return err_reply,
                };
                let Some(alloc) = existing.filter(|a| a.user_id == user_id && !a.is_expired())
                else {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    );
                };
                let ch_bytes = msg.get_attr(ATTR_CHANNEL_NUMBER);
                let channel = ch_bytes
                    .filter(|b| b.len() >= 4)
                    .map(|b| u16::from_be_bytes([b[0], b[1]]));
                let peer = msg.get_xor_addr(ATTR_XOR_PEER_ADDRESS).map(normalize_addr);
                let (Some(channel), Some(peer)) = (channel, peer) else {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        400,
                        "Bad Request",
                        None,
                        None,
                        Some(&key),
                    );
                };
                if !(0x4000..=0x7FFF).contains(&channel) {
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        400,
                        "Bad Request",
                        None,
                        None,
                        Some(&key),
                    );
                }
                if let Err(code) = alloc.bind_channel(channel, peer) {
                    let reason = if code == 508 {
                        "Insufficient Capacity"
                    } else {
                        "Bad Request"
                    };
                    return build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        code,
                        reason,
                        None,
                        None,
                        Some(&key),
                    );
                }
                let reply = StunMessage::new(METHOD_CHANNEL_BIND_SUCCESS, msg.tx_id);
                reply.encode_signed(Some(&key), false).ok()
            }
            METHOD_SEND_INDICATION => {
                if let Some(alloc) = existing
                    && !alloc.is_expired()
                    && let (Some(peer), Some(data)) = (
                        msg.get_xor_addr(ATTR_XOR_PEER_ADDRESS).map(normalize_addr),
                        msg.get_attr(ATTR_DATA),
                    )
                    && alloc.has_permission(peer.ip())
                {
                    let _ = alloc.relay.send_to(data, peer).await;
                }
                None
            }
            _ => None,
        }
    }

    fn authenticate_request(
        &self,
        raw: &[u8],
        msg: &StunMessage,
    ) -> Result<(String, [u8; 16]), Option<Vec<u8>>> {
        let fresh_nonce = self.issue_nonce();
        let Some(username) = msg.get_str(ATTR_USERNAME) else {
            return Err(build_error_response(
                msg.msg_type,
                msg.tx_id,
                401,
                "Unauthorized",
                Some(&self.realm),
                Some(&fresh_nonce),
                None,
            ));
        };
        let realm = msg.get_str(ATTR_REALM).unwrap_or("");
        let nonce = msg.get_str(ATTR_NONCE).unwrap_or("");
        if !self.verify_nonce(nonce) {
            return Err(build_error_response(
                msg.msg_type,
                msg.tx_id,
                438,
                "Stale Nonce",
                Some(&self.realm),
                Some(&fresh_nonce),
                None,
            ));
        }
        let Some((user_id, key)) = self.manager.authenticate(username, realm) else {
            return Err(build_error_response(
                msg.msg_type,
                msg.tx_id,
                401,
                "Unauthorized",
                Some(&self.realm),
                Some(&fresh_nonce),
                None,
            ));
        };
        if !verify_message_integrity(raw, &key) {
            return Err(build_error_response(
                msg.msg_type,
                msg.tx_id,
                401,
                "Unauthorized",
                Some(&self.realm),
                Some(&fresh_nonce),
                None,
            ));
        }
        let unknown: Vec<u8> = msg
            .attributes
            .iter()
            .filter(|a| is_unknown_required(a.kind))
            .flat_map(|a| a.kind.to_be_bytes())
            .collect();
        if !unknown.is_empty() {
            let mut reply = StunMessage::new((msg.msg_type & 0xFEFF) | 0x0110, msg.tx_id);
            reply.push_attr(ATTR_ERROR_CODE, encode_error_code(420, "Unknown Attribute"));
            reply.push_attr(ATTR_UNKNOWN_ATTRIBUTES, unknown);
            return Err(reply.encode_signed(Some(&key), false).ok());
        }
        Ok((user_id, key))
    }
}

fn take_tcp_frame(buf: &mut Vec<u8>) -> Result<Option<(Vec<u8>, bool)>, Error> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let top = buf[0] & 0xC0;
    let (total_len, is_channel_data) = match top {
        0x40 => {
            let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
            (4 + ((len + 3) & !3), true)
        }
        0x00 => {
            if buf.len() < STUN_HEADER_LEN {
                return Ok(None);
            }
            let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
            let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            if cookie != STUN_MAGIC_COOKIE {
                return Err(Error::invalid("invalid STUN magic cookie on TCP stream"));
            }
            if !len.is_multiple_of(4) {
                return Err(Error::invalid(
                    "unaligned STUN message length on TCP stream",
                ));
            }
            (STUN_HEADER_LEN + len, false)
        }
        _ => {
            return Err(Error::invalid("invalid TCP STUN/ChannelData framing bits"));
        }
    };
    if buf.len() < total_len {
        return Ok(None);
    }
    let frame = buf.drain(..total_len).collect();
    Ok(Some((frame, is_channel_data)))
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

enum ClientTransport {
    Udp { sock: UdpSocket, server: SocketAddr },
    Tcp { stream: TcpStream, buf: Vec<u8> },
}

/// Minimal async RFC 5766 TURN client supporting UDP and TCP transports for
/// end-to-end Allocate -> Refresh -> CreatePermission -> ChannelBind ->
/// Send/Data/ChannelData relay verification.
pub struct TurnClient {
    transport: ClientTransport,
    username: String,
    password: String,
    realm: String,
    key: [u8; 16],
    nonce: String,
    relayed_addr: Option<SocketAddr>,
    pending_data: VecDeque<(Option<SocketAddr>, Vec<u8>)>,
}

impl TurnClient {
    /// Connects a UDP TURN client to `server`.
    pub async fn connect_udp(
        server: SocketAddr,
        username: &str,
        password: &str,
        realm: &str,
    ) -> Result<Self, Error> {
        let bind_addr = if server.is_ipv6() {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        };
        let sock = UdpSocket::bind(bind_addr).await?;
        Ok(Self {
            transport: ClientTransport::Udp { sock, server },
            username: username.to_owned(),
            password: password.to_owned(),
            realm: realm.to_owned(),
            key: generate_auth_key(username, realm, password),
            nonce: String::new(),
            relayed_addr: None,
            pending_data: VecDeque::new(),
        })
    }

    /// Connects a TCP TURN client to `server` (optionally writing a raw
    /// prefix such as a PROXY header immediately after connect).
    pub async fn connect_tcp(
        server: SocketAddr,
        username: &str,
        password: &str,
        realm: &str,
        initial_prefix: Option<&[u8]>,
    ) -> Result<Self, Error> {
        use tokio::io::AsyncWriteExt as _;
        let mut stream = TcpStream::connect(server).await?;
        if let Some(prefix) = initial_prefix {
            stream.write_all(prefix).await?;
        }
        Ok(Self {
            transport: ClientTransport::Tcp {
                stream,
                buf: Vec::new(),
            },
            username: username.to_owned(),
            password: password.to_owned(),
            realm: realm.to_owned(),
            key: generate_auth_key(username, realm, password),
            nonce: String::new(),
            relayed_addr: None,
            pending_data: VecDeque::new(),
        })
    }

    #[must_use]
    pub const fn relayed_addr(&self) -> Option<SocketAddr> {
        self.relayed_addr
    }

    /// Performs the 401 challenge + authenticated TURN Allocate handshake and
    /// returns the server's allocated `XOR-RELAYED-ADDRESS`.
    pub async fn allocate(&mut self) -> Result<SocketAddr, Error> {
        self.allocate_with_lifetime(None).await
    }

    /// Performs the 401 challenge + authenticated TURN Allocate handshake with
    /// an optional requested lifetime in seconds.
    pub async fn allocate_with_lifetime(
        &mut self,
        lifetime_secs: Option<u32>,
    ) -> Result<SocketAddr, Error> {
        let tx1 = random_tx_id()?;
        let mut req1 = StunMessage::new(METHOD_ALLOCATE_REQUEST, tx1);
        req1.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
        self.send_raw(&req1.encode()?).await?;
        let resp1 = self
            .recv_stun_response(tx1, METHOD_ALLOCATE_SUCCESS, METHOD_ALLOCATE_ERROR, false)
            .await?;
        if resp1.msg_type != METHOD_ALLOCATE_ERROR {
            return Err(Error::Denied);
        }
        let Some(nonce) = resp1.get_str(ATTR_NONCE) else {
            return Err(Error::Denied);
        };
        self.nonce = nonce.to_owned();
        if let Some(new_realm) = resp1.get_str(ATTR_REALM)
            && new_realm != self.realm
        {
            self.realm = new_realm.to_owned();
            self.key = generate_auth_key(&self.username, &self.realm, &self.password);
        }

        let resp2 = self
            .send_authenticated_request(
                METHOD_ALLOCATE_REQUEST,
                METHOD_ALLOCATE_SUCCESS,
                METHOD_ALLOCATE_ERROR,
                |req, _tx| {
                    req.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
                    if let Some(lt) = lifetime_secs {
                        req.push_attr(ATTR_LIFETIME, lt.to_be_bytes().to_vec());
                    }
                },
            )
            .await?;
        let relayed = resp2
            .get_xor_addr(ATTR_XOR_RELAYED_ADDRESS)
            .ok_or_else(|| Error::invalid("missing XOR-RELAYED-ADDRESS"))?;
        self.relayed_addr = Some(relayed);
        Ok(relayed)
    }

    /// Refreshes the allocation with `lifetime_secs` (`0` deletes it).
    pub async fn refresh(&mut self, lifetime_secs: u32) -> Result<u32, Error> {
        let resp = self
            .send_authenticated_request(
                METHOD_REFRESH_REQUEST,
                METHOD_REFRESH_SUCCESS,
                METHOD_REFRESH_ERROR,
                |req, _tx| {
                    req.push_attr(ATTR_LIFETIME, lifetime_secs.to_be_bytes().to_vec());
                },
            )
            .await?;
        Ok(resp.get_u32(ATTR_LIFETIME).unwrap_or(0))
    }

    /// Installs a peer permission via `CreatePermission`.
    pub async fn create_permission(&mut self, peer: SocketAddr) -> Result<(), Error> {
        let _ = self
            .send_authenticated_request(
                METHOD_CREATE_PERMISSION_REQUEST,
                METHOD_CREATE_PERMISSION_SUCCESS,
                METHOD_CREATE_PERMISSION_ERROR,
                |req, tx| {
                    req.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, tx));
                },
            )
            .await?;
        Ok(())
    }

    /// Binds `channel` (`0x4000..=0x7FFF`) to `peer` via `ChannelBind`.
    pub async fn channel_bind(&mut self, channel: u16, peer: SocketAddr) -> Result<(), Error> {
        let mut ch_attr = [0u8; 4];
        ch_attr[..2].copy_from_slice(&channel.to_be_bytes());
        let _ = self
            .send_authenticated_request(
                METHOD_CHANNEL_BIND_REQUEST,
                METHOD_CHANNEL_BIND_SUCCESS,
                METHOD_CHANNEL_BIND_ERROR,
                |req, tx| {
                    req.push_attr(ATTR_CHANNEL_NUMBER, ch_attr.to_vec());
                    req.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, tx));
                },
            )
            .await?;
        Ok(())
    }

    /// Sends data to `peer` using a TURN `Send` indication.
    pub async fn send_indication(&mut self, peer: SocketAddr, data: &[u8]) -> Result<(), Error> {
        let tx = random_tx_id()?;
        let mut ind = StunMessage::new(METHOD_SEND_INDICATION, tx);
        ind.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, &tx));
        ind.push_attr(ATTR_DATA, data.to_vec());
        self.send_raw(&ind.encode()?).await
    }

    /// Sends data over a bound ChannelData channel.
    pub async fn send_channel_data(&mut self, channel: u16, data: &[u8]) -> Result<(), Error> {
        let is_tcp = matches!(self.transport, ClientTransport::Tcp { .. });
        let wire = encode_channel_data(channel, data, is_tcp)?;
        self.send_raw(&wire).await
    }

    /// Receives either a `Data` indication (`Ok((Some(peer), payload))`) or a
    /// `ChannelData` packet (`Ok((None, payload))`), draining any relayed frames
    /// queued while awaiting prior STUN transaction responses first.
    pub async fn recv_data(
        &mut self,
        timeout: Duration,
    ) -> Result<(Option<SocketAddr>, Vec<u8>), Error> {
        if let Some(queued) = self.pending_data.pop_front() {
            return Ok(queued);
        }
        let (frame, is_ch) = tokio::time::timeout(timeout, self.recv_frame())
            .await
            .map_err(|_| {
                Error::Io(io::Error::new(io::ErrorKind::TimedOut, "turn recv timeout"))
            })??;
        if is_ch {
            let (_ch, payload) = decode_channel_data(&frame)?;
            Ok((None, payload.to_vec()))
        } else {
            let msg = StunMessage::decode(&frame)?;
            if msg.msg_type != METHOD_DATA_INDICATION {
                return Err(Error::invalid(
                    "unexpected STUN message while waiting for Data",
                ));
            }
            let peer = msg.get_xor_addr(ATTR_XOR_PEER_ADDRESS);
            let data = msg.get_attr(ATTR_DATA).unwrap_or(&[]).to_vec();
            Ok((peer, data))
        }
    }

    async fn send_authenticated_request<F>(
        &mut self,
        req_method: u16,
        success_method: u16,
        error_method: u16,
        mut build_attrs: F,
    ) -> Result<StunMessage, Error>
    where
        F: FnMut(&mut StunMessage, &[u8; 12]),
    {
        for attempt in 0..2 {
            let tx = random_tx_id()?;
            let mut req = StunMessage::new(req_method, tx);
            build_attrs(&mut req, &tx);
            self.attach_auth(&mut req);
            let wire = req.encode_signed(Some(&self.key), false)?;
            self.send_raw(&wire).await?;
            let resp = self
                .recv_stun_response(tx, success_method, error_method, true)
                .await?;
            if resp.msg_type == success_method {
                return Ok(resp);
            }
            if attempt == 0
                && resp.get_error_code().map(|(c, _)| c) == Some(438)
                && let Some(new_nonce) = resp.get_str(ATTR_NONCE)
            {
                self.nonce = new_nonce.to_owned();
                if let Some(new_realm) = resp.get_str(ATTR_REALM)
                    && new_realm != self.realm
                {
                    self.realm = new_realm.to_owned();
                    self.key = generate_auth_key(&self.username, &self.realm, &self.password);
                }
                continue;
            }
            return Err(Error::Denied);
        }
        Err(Error::Denied)
    }

    fn attach_auth(&self, msg: &mut StunMessage) {
        msg.push_attr(ATTR_USERNAME, self.username.as_bytes().to_vec());
        msg.push_attr(ATTR_REALM, self.realm.as_bytes().to_vec());
        msg.push_attr(ATTR_NONCE, self.nonce.as_bytes().to_vec());
    }

    async fn send_raw(&mut self, wire: &[u8]) -> Result<(), Error> {
        use tokio::io::AsyncWriteExt as _;
        match &mut self.transport {
            ClientTransport::Udp { sock, server } => {
                sock.send_to(wire, *server).await?;
            }
            ClientTransport::Tcp { stream, .. } => {
                stream.write_all(wire).await?;
            }
        }
        Ok(())
    }

    async fn recv_stun_response(
        &mut self,
        expected_tx_id: [u8; 12],
        expected_success: u16,
        expected_error: u16,
        require_integrity: bool,
    ) -> Result<StunMessage, Error> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "stun recv timeout",
                )));
            }
            let (frame, is_ch) = tokio::time::timeout(remaining, self.recv_frame())
                .await
                .map_err(|_| {
                    Error::Io(io::Error::new(io::ErrorKind::TimedOut, "stun recv timeout"))
                })??;
            if is_ch {
                let (_ch, payload) = decode_channel_data(&frame)?;
                self.pending_data.push_back((None, payload.to_vec()));
                continue;
            }
            let msg = StunMessage::decode(&frame)?;
            if msg.msg_type == METHOD_DATA_INDICATION {
                let peer = msg.get_xor_addr(ATTR_XOR_PEER_ADDRESS);
                let data = msg.get_attr(ATTR_DATA).unwrap_or(&[]).to_vec();
                self.pending_data.push_back((peer, data));
                continue;
            }
            if msg.tx_id != expected_tx_id {
                continue;
            }
            if msg.msg_type != expected_success && msg.msg_type != expected_error {
                return Err(Error::invalid("unexpected STUN response method"));
            }
            if msg.msg_type == expected_success {
                if require_integrity && !verify_message_integrity(&frame, &self.key) {
                    return Err(Error::Denied);
                }
            } else {
                let code = msg.get_error_code().map(|(c, _)| c);
                let unsigned_allowed = matches!(code, Some(401 | 438));
                let has_mi = msg.get_attr(ATTR_MESSAGE_INTEGRITY).is_some();
                if (has_mi || (require_integrity && !unsigned_allowed))
                    && !verify_message_integrity(&frame, &self.key)
                {
                    return Err(Error::Denied);
                }
            }
            return Ok(msg);
        }
    }

    async fn recv_frame(&mut self) -> Result<(Vec<u8>, bool), Error> {
        use tokio::io::AsyncReadExt as _;
        match &mut self.transport {
            ClientTransport::Udp { sock, server } => loop {
                let mut buf = vec![0u8; 65536];
                let (n, from) = sock.recv_from(&mut buf).await?;
                if normalize_addr(from) != normalize_addr(*server) {
                    continue;
                }
                buf.truncate(n);
                let is_ch = buf.len() >= 4 && (buf[0] & 0xC0) == 0x40;
                return Ok((buf, is_ch));
            },
            ClientTransport::Tcp { stream, buf } => loop {
                if let Some(frame) = take_tcp_frame(buf)? {
                    return Ok(frame);
                }
                let mut tmp = [0u8; 4096];
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "turn tcp closed",
                    )));
                }
                buf.extend_from_slice(&tmp[..n]);
            },
        }
    }
}

fn random_tx_id() -> Result<[u8; 12], Error> {
    let mut tx = [0u8; 12];
    getrandom::fill(&mut tx).map_err(|e| Error::invalid(format!("entropy failed: {e}")))?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listener::destination_policy;
    use crate::managed::PortRangeConfig;

    #[test]
    fn hmac_nonce_expiry_and_tamper_rejection() {
        let mgr = Manager::new("realm-a", 8, 1 << 20);
        let generator = Arc::new(Generator {
            traffic: None,
            manager: Arc::clone(&mgr),
            port_range: PortRangeConfig {
                relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                min_port: 30000,
                max_port: 30010,
            },
            allowed_peer: destination_policy(&[], false, &[]),
        });
        let core = TurnCore::new("realm-a".to_owned(), mgr, generator).unwrap();

        let nonce = core.issue_nonce_at(1000);
        assert!(core.verify_nonce_at(&nonce, 1000));
        assert!(core.verify_nonce_at(&nonce, 1000 + NONCE_LIFETIME_SECS));
        // Expired by 1 second -> rejected.
        assert!(!core.verify_nonce_at(&nonce, 1000 + NONCE_LIFETIME_SECS + 1));
        // Future-dated nonce -> rejected.
        assert!(!core.verify_nonce_at(&nonce, 999));

        // Flip a hex char in timestamp and in MAC -> both rejected.
        let mut tampered_ts = nonce.clone().into_bytes();
        tampered_ts[15] = if tampered_ts[15] == b'0' { b'1' } else { b'0' };
        assert!(!core.verify_nonce_at(&String::from_utf8(tampered_ts).unwrap(), 1000));

        let mut tampered_mac = nonce.into_bytes();
        tampered_mac[47] = if tampered_mac[47] == b'0' { b'1' } else { b'0' };
        assert!(!core.verify_nonce_at(&String::from_utf8(tampered_mac).unwrap(), 1000));

        assert!(!core.verify_nonce_at("short", 1000));
        assert!(!core.verify_nonce_at("", 1000));
    }
}
