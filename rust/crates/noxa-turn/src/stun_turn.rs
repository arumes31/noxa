//! Pure-Rust RFC 5389 / 5766 / 8656 STUN & TURN wire framing, HMAC-SHA1
//! `MESSAGE-INTEGRITY`, CRC-32 `FINGERPRINT`, UDP/TCP embedded TURN relay
//! server, and lightweight async [`TurnClient`].

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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
use crate::managed::{Generator, Manager, RelaySocket};
use crate::tcp_listener::{LimitedTcpListener, LimitedTcpStream};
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
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
pub const ATTR_LIFETIME: u16 = 0x000D;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_DATA: u16 = 0x0013;
pub const ATTR_REALM: u16 = 0x0014;
pub const ATTR_NONCE: u16 = 0x0015;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_FINGERPRINT: u16 = 0x8028;

const DEFAULT_ALLOCATION_LIFETIME_SECS: u32 = 600;
const MAX_ALLOCATION_LIFETIME_SECS: u32 = 3600;
const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
const CHANNEL_BIND_LIFETIME: Duration = Duration::from_secs(600);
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
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for attr in &self.attributes {
            append_attr(&mut body, attr.kind, &attr.value);
        }
        let mut out = Vec::with_capacity(STUN_HEADER_LEN + body.len());
        out.extend_from_slice(&self.msg_type.to_be_bytes());
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        out.extend_from_slice(&self.tx_id);
        out.extend_from_slice(&body);
        out
    }

    /// Encodes the STUN message, appends RFC 5389 `MESSAGE-INTEGRITY` using
    /// `key` (if provided), and optionally appends `FINGERPRINT`.
    #[must_use]
    pub fn encode_signed(&self, integrity_key: Option<&[u8]>, fingerprint: bool) -> Vec<u8> {
        let mut buf = self.encode();
        if let Some(key) = integrity_key {
            let mac = compute_message_integrity(&buf, key);
            // Update header length to include MESSAGE-INTEGRITY (24 bytes).
            let new_len = (buf.len() - STUN_HEADER_LEN + 24) as u16;
            buf[2..4].copy_from_slice(&new_len.to_be_bytes());
            append_attr(&mut buf, ATTR_MESSAGE_INTEGRITY, &mac);
        }
        if fingerprint {
            let new_len = (buf.len() - STUN_HEADER_LEN + 8) as u16;
            buf[2..4].copy_from_slice(&new_len.to_be_bytes());
            let mut hasher = Crc32Hasher::new();
            hasher.update(&buf);
            let fp = hasher.finalize() ^ STUN_FINGERPRINT_XOR;
            append_attr(&mut buf, ATTR_FINGERPRINT, &fp.to_be_bytes());
        }
        buf
    }

    /// Parses a STUN message from raw wire bytes.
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
        while pos < end {
            if pos + 4 > end {
                return Err(Error::invalid("truncated STUN attribute header"));
            }
            let kind = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
            let len = usize::from(u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]));
            pos += 4;
            if pos + len > end {
                return Err(Error::invalid("truncated STUN attribute value"));
            }
            attributes.push(StunAttribute {
                kind,
                value: raw[pos..pos + len].to_vec(),
            });
            pos += (len + 3) & !3;
        }
        Ok(Self {
            msg_type,
            tx_id,
            attributes,
        })
    }
}

fn append_attr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) {
    buf.extend_from_slice(&kind.to_be_bytes());
    buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
    buf.extend_from_slice(value);
    let pad = (4 - (value.len() % 4)) % 4;
    buf.extend(std::iter::repeat_n(0u8, pad));
}

/// Computes the 20-byte RFC 5389 HMAC-SHA1 `MESSAGE-INTEGRITY` tag for a STUN
/// message buffer `msg_without_mi` (containing the 20-byte header + attributes
/// preceding `MESSAGE-INTEGRITY`).
#[must_use]
pub fn compute_message_integrity(msg_without_mi: &[u8], key: &[u8]) -> [u8; 20] {
    let mut header_adjusted = msg_without_mi.to_vec();
    let len_with_mi = (msg_without_mi.len().saturating_sub(STUN_HEADER_LEN) + 24) as u16;
    if header_adjusted.len() >= 4 {
        header_adjusted[2..4].copy_from_slice(&len_with_mi.to_be_bytes());
    }
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    let tag = hmac::sign(&hmac_key, &header_adjusted);
    let mut out = [0u8; 20];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Verifies RFC 5389 `MESSAGE-INTEGRITY` on raw STUN wire bytes in constant
/// time (ignoring any trailing `FINGERPRINT` attribute per RFC 5389 §15.4).
#[must_use]
pub fn verify_message_integrity(raw: &[u8], key: &[u8]) -> bool {
    if raw.len() < STUN_HEADER_LEN {
        return false;
    }
    let msg_len = usize::from(u16::from_be_bytes([raw[2], raw[3]]));
    if !msg_len.is_multiple_of(4) || STUN_HEADER_LEN + msg_len > raw.len() {
        return false;
    }
    let mut pos = STUN_HEADER_LEN;
    let end = STUN_HEADER_LEN + msg_len;
    while pos + 4 <= end {
        let kind = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
        let len = usize::from(u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]));
        let val_start = pos + 4;
        if val_start + len > end {
            return false;
        }
        if kind == ATTR_MESSAGE_INTEGRITY {
            if len != 20 {
                return false;
            }
            let expected = compute_message_integrity(&raw[..pos], key);
            return bool::from(expected.as_slice().ct_eq(&raw[val_start..val_start + 20]));
        }
        pos = val_start + ((len + 3) & !3);
    }
    false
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
) -> Vec<u8> {
    let err_type = (req_method & 0xFEFF) | 0x0110;
    let mut msg = StunMessage::new(err_type, tx_id);
    msg.push_attr(ATTR_ERROR_CODE, encode_error_code(code, reason));
    if let Some(r) = realm {
        msg.push_attr(ATTR_REALM, r.as_bytes().to_vec());
    }
    if let Some(n) = nonce {
        msg.push_attr(ATTR_NONCE, n.as_bytes().to_vec());
    }
    msg.encode_signed(integrity_key, false)
}

#[derive(Clone)]
struct Allocation {
    user_id: String,
    relay: Arc<RelaySocket>,
    expires_at: Arc<Mutex<Instant>>,
    permissions: Arc<Mutex<HashMap<IpAddr, Instant>>>,
    channels_by_num: Arc<Mutex<HashMap<u16, (SocketAddr, Instant)>>>,
    channels_by_peer: Arc<Mutex<HashMap<SocketAddr, (u16, Instant)>>>,
    relay_task: Arc<Mutex<Option<AbortHandle>>>,
}

impl Allocation {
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
        Instant::now() >= *self.expires_at.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_permission(&self, ip: IpAddr) {
        let mut perms = self.permissions.lock().unwrap_or_else(|e| e.into_inner());
        perms.insert(ip, Instant::now() + PERMISSION_LIFETIME);
    }

    fn has_permission(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut perms = self.permissions.lock().unwrap_or_else(|e| e.into_inner());
        perms.retain(|_, exp| *exp > now);
        perms.contains_key(&ip)
    }

    fn bind_channel(&self, channel: u16, peer: SocketAddr) -> bool {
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
            return false;
        }
        if let Some(&(existing_ch, _)) = by_peer.get(&peer)
            && existing_ch != channel
        {
            return false;
        }
        let exp = now + CHANNEL_BIND_LIFETIME;
        by_num.insert(channel, (peer, exp));
        by_peer.insert(peer, (channel, exp));
        self.set_permission(peer.ip());
        true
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
    nonce: String,
}

impl TurnCore {
    pub(crate) fn new(
        realm: String,
        manager: Arc<Manager>,
        generator: Arc<Generator>,
    ) -> Arc<Self> {
        let mut rand_bytes = [0u8; 16];
        let _ = getrandom::fill(&mut rand_bytes);
        let mut nonce = String::with_capacity(32);
        for b in rand_bytes {
            use std::fmt::Write as _;
            let _ = write!(nonce, "{b:02x}");
        }
        Arc::new(Self {
            realm,
            manager,
            generator,
            nonce,
        })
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
                            let relay = Arc::clone(&new_alloc.relay);
                            let sock_out = Arc::clone(&socket);
                            let counter_out = counter.clone();
                            let alloc_clone = new_alloc.clone();
                            let allocs_drop = Arc::clone(&allocs);
                            let task = tokio::spawn(async move {
                                let mut rbuf = vec![0u8; 65536];
                                while let Ok((rn, peer_addr)) = relay.recv_from(&mut rbuf).await {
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
                                        let _ = getrandom::fill(&mut tx);
                                        let mut ind = StunMessage::new(METHOD_DATA_INDICATION, tx);
                                        ind.push_attr(
                                            ATTR_XOR_PEER_ADDRESS,
                                            encode_xor_addr(peer_addr, &tx),
                                        );
                                        ind.push_attr(ATTR_DATA, rbuf[..rn].to_vec());
                                        ind.encode()
                                    };
                                    if let Ok(sent) = sock_out.send_to(&frame, client_addr).await
                                        && let Some(c) = &counter_out
                                        && let Ok(bytes) = i64::try_from(sent)
                                    {
                                        c.record_out(bytes);
                                    }
                                }
                                allocs_drop
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&client_addr);
                            });
                            *new_alloc
                                .relay_task
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(task.abort_handle());
                            allocs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(client_addr, new_alloc);
                        },
                        || {
                            if let Some(removed) = allocs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&client_addr)
                            {
                                removed.shutdown();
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
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = wait_closed(&mut close_rx) => break,
                    res = listener.accept() => res,
                };
                let Ok(stream) = accepted else {
                    break;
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

        loop {
            tokio::select! {
                biased;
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
                    while let Some((frame, is_channel_data)) = take_tcp_frame(&mut buf) {
                        if is_channel_data {
                            if let Ok((ch, payload)) = decode_channel_data(&frame) {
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
                            }
                            continue;
                        }
                        let Ok(msg) = StunMessage::decode(&frame) else {
                            continue;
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
                                    let relay = Arc::clone(&new_alloc.relay);
                                    let tx_out = out_tx.clone();
                                    let alloc_clone = new_alloc.clone();
                                    let listener_del = Arc::clone(&listener);
                                    let uid = new_alloc.user_id.clone();
                                    let task = tokio::spawn(async move {
                                        let mut rbuf = vec![0u8; 65536];
                                        while let Ok((rn, peer_addr)) = relay.recv_from(&mut rbuf).await {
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
                                                let _ = getrandom::fill(&mut tx);
                                                let mut ind = StunMessage::new(METHOD_DATA_INDICATION, tx);
                                                ind.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer_addr, &tx));
                                                ind.push_attr(ATTR_DATA, rbuf[..rn].to_vec());
                                                ind.encode()
                                            };
                                            if tx_out.send(reply).await.is_err() {
                                                break;
                                            }
                                        }
                                        listener_del.on_allocation_deleted(client_addr, &uid);
                                    });
                                    *new_alloc
                                        .relay_task
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) =
                                        Some(task.abort_handle());
                                    *alloc_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(new_alloc);
                                },
                                || {
                                    if let Some(old) = alloc_slot
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .take()
                                    {
                                        removed_user = Some(old.user_id.clone());
                                        old.shutdown();
                                    }
                                },
                            )
                            .await;
                        if let Some(reply) = resp
                            && stream.write_all_bounded(&reply).await.is_err()
                        {
                            break;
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
        _is_tcp: bool,
        existing: Option<Allocation>,
        mut on_created: impl FnMut(Allocation),
        mut on_deleted: impl FnMut(),
    ) -> Option<Vec<u8>> {
        match msg.msg_type {
            METHOD_BINDING_REQUEST => {
                let mut reply = StunMessage::new(METHOD_BINDING_SUCCESS, msg.tx_id);
                reply.push_attr(
                    ATTR_XOR_MAPPED_ADDRESS,
                    encode_xor_addr(client_addr, &msg.tx_id),
                );
                Some(reply.encode())
            }
            METHOD_ALLOCATE_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return Some(err_reply),
                };
                if existing.is_some() {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    ));
                }
                let transport = msg.get_attr(ATTR_REQUESTED_TRANSPORT);
                if transport.is_none_or(|t| t.len() < 4 || t[0] != 17) {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        442,
                        "Unsupported Transport Protocol",
                        None,
                        None,
                        Some(&key),
                    ));
                }
                let lifetime_secs = msg
                    .get_u32(ATTR_LIFETIME)
                    .unwrap_or(DEFAULT_ALLOCATION_LIFETIME_SECS)
                    .clamp(1, MAX_ALLOCATION_LIFETIME_SECS);
                let (relay, advertised) =
                    match self.generator.allocate_udp(&user_id, &self.realm, 0).await {
                        Ok(pair) => pair,
                        Err(_) => {
                            return Some(build_error_response(
                                msg.msg_type,
                                msg.tx_id,
                                486,
                                "Allocation Quota Reached",
                                None,
                                None,
                                Some(&key),
                            ));
                        }
                    };
                let alloc = Allocation {
                    user_id,
                    relay,
                    expires_at: Arc::new(Mutex::new(
                        Instant::now() + Duration::from_secs(u64::from(lifetime_secs)),
                    )),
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
                Some(reply.encode_signed(Some(&key), false))
            }
            METHOD_REFRESH_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return Some(err_reply),
                };
                let Some(alloc) = existing.filter(|a| a.user_id == user_id) else {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    ));
                };
                let requested = msg
                    .get_u32(ATTR_LIFETIME)
                    .unwrap_or(DEFAULT_ALLOCATION_LIFETIME_SECS);
                if requested == 0 {
                    on_deleted();
                    let mut reply = StunMessage::new(METHOD_REFRESH_SUCCESS, msg.tx_id);
                    reply.push_attr(ATTR_LIFETIME, 0u32.to_be_bytes().to_vec());
                    return Some(reply.encode_signed(Some(&key), false));
                }
                let lifetime_secs = requested.min(MAX_ALLOCATION_LIFETIME_SECS);
                *alloc.expires_at.lock().unwrap_or_else(|e| e.into_inner()) =
                    Instant::now() + Duration::from_secs(u64::from(lifetime_secs));
                let mut reply = StunMessage::new(METHOD_REFRESH_SUCCESS, msg.tx_id);
                reply.push_attr(ATTR_LIFETIME, lifetime_secs.to_be_bytes().to_vec());
                Some(reply.encode_signed(Some(&key), false))
            }
            METHOD_CREATE_PERMISSION_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return Some(err_reply),
                };
                let Some(alloc) = existing.filter(|a| a.user_id == user_id && !a.is_expired())
                else {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    ));
                };
                let mut peers = Vec::new();
                for attr in &msg.attributes {
                    if attr.kind == ATTR_XOR_PEER_ADDRESS
                        && let Some(peer) = decode_xor_addr(&attr.value, &msg.tx_id)
                    {
                        peers.push(peer);
                    }
                }
                if peers.is_empty() {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        400,
                        "Bad Request",
                        None,
                        None,
                        Some(&key),
                    ));
                }
                for peer in peers {
                    alloc.set_permission(peer.ip());
                }
                let reply = StunMessage::new(METHOD_CREATE_PERMISSION_SUCCESS, msg.tx_id);
                Some(reply.encode_signed(Some(&key), false))
            }
            METHOD_CHANNEL_BIND_REQUEST => {
                let (user_id, key) = match self.authenticate_request(raw, msg) {
                    Ok(pair) => pair,
                    Err(err_reply) => return Some(err_reply),
                };
                let Some(alloc) = existing.filter(|a| a.user_id == user_id && !a.is_expired())
                else {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        437,
                        "Allocation Mismatch",
                        None,
                        None,
                        Some(&key),
                    ));
                };
                let ch_bytes = msg.get_attr(ATTR_CHANNEL_NUMBER);
                let channel = ch_bytes
                    .filter(|b| b.len() >= 4)
                    .map(|b| u16::from_be_bytes([b[0], b[1]]));
                let peer = msg.get_xor_addr(ATTR_XOR_PEER_ADDRESS);
                let (Some(channel), Some(peer)) = (channel, peer) else {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        400,
                        "Bad Request",
                        None,
                        None,
                        Some(&key),
                    ));
                };
                if !(0x4000..=0x7FFF).contains(&channel) || !alloc.bind_channel(channel, peer) {
                    return Some(build_error_response(
                        msg.msg_type,
                        msg.tx_id,
                        400,
                        "Bad Request",
                        None,
                        None,
                        Some(&key),
                    ));
                }
                let reply = StunMessage::new(METHOD_CHANNEL_BIND_SUCCESS, msg.tx_id);
                Some(reply.encode_signed(Some(&key), false))
            }
            METHOD_SEND_INDICATION => {
                if let Some(alloc) = existing
                    && !alloc.is_expired()
                    && let (Some(peer), Some(data)) = (
                        msg.get_xor_addr(ATTR_XOR_PEER_ADDRESS),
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
    ) -> Result<(String, [u8; 16]), Vec<u8>> {
        let Some(username) = msg.get_str(ATTR_USERNAME) else {
            return Err(build_error_response(
                msg.msg_type,
                msg.tx_id,
                401,
                "Unauthorized",
                Some(&self.realm),
                Some(&self.nonce),
                None,
            ));
        };
        let realm = msg.get_str(ATTR_REALM).unwrap_or("");
        let nonce = msg.get_str(ATTR_NONCE).unwrap_or("");
        if nonce != self.nonce {
            return Err(build_error_response(
                msg.msg_type,
                msg.tx_id,
                438,
                "Stale Nonce",
                Some(&self.realm),
                Some(&self.nonce),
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
                Some(&self.nonce),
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
                Some(&self.nonce),
                None,
            ));
        }
        Ok((user_id, key))
    }
}

fn take_tcp_frame(buf: &mut Vec<u8>) -> Option<(Vec<u8>, bool)> {
    if buf.len() < 4 {
        return None;
    }
    let is_channel_data = (buf[0] & 0xC0) == 0x40;
    let total_len = if is_channel_data {
        let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        4 + ((len + 3) & !3)
    } else {
        if buf.len() < STUN_HEADER_LEN {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        STUN_HEADER_LEN + len
    };
    if buf.len() < total_len {
        return None;
    }
    let frame = buf.drain(..total_len).collect();
    Some((frame, is_channel_data))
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
    realm: String,
    key: [u8; 16],
    nonce: String,
    relayed_addr: Option<SocketAddr>,
}

impl TurnClient {
    /// Connects a UDP TURN client to `server`.
    pub async fn connect_udp(
        server: SocketAddr,
        username: &str,
        password: &str,
        realm: &str,
    ) -> Result<Self, Error> {
        let sock = UdpSocket::bind("127.0.0.1:0").await?;
        Ok(Self {
            transport: ClientTransport::Udp { sock, server },
            username: username.to_owned(),
            realm: realm.to_owned(),
            key: generate_auth_key(username, realm, password),
            nonce: String::new(),
            relayed_addr: None,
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
            realm: realm.to_owned(),
            key: generate_auth_key(username, realm, password),
            nonce: String::new(),
            relayed_addr: None,
        })
    }

    #[must_use]
    pub const fn relayed_addr(&self) -> Option<SocketAddr> {
        self.relayed_addr
    }

    /// Performs the 401 challenge + authenticated TURN Allocate handshake and
    /// returns the server's allocated `XOR-RELAYED-ADDRESS`.
    pub async fn allocate(&mut self) -> Result<SocketAddr, Error> {
        let tx1 = random_tx_id();
        let mut req1 = StunMessage::new(METHOD_ALLOCATE_REQUEST, tx1);
        req1.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
        self.send_raw(&req1.encode()).await?;
        let resp1 = self.recv_stun().await?;
        let Some(nonce) = resp1.get_str(ATTR_NONCE) else {
            return Err(Error::Denied);
        };
        self.nonce = nonce.to_owned();

        let tx2 = random_tx_id();
        let mut req2 = StunMessage::new(METHOD_ALLOCATE_REQUEST, tx2);
        req2.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
        self.attach_auth(&mut req2);
        let wire = req2.encode_signed(Some(&self.key), false);
        self.send_raw(&wire).await?;
        let resp2 = self.recv_stun().await?;
        if resp2.msg_type != METHOD_ALLOCATE_SUCCESS {
            return Err(Error::Denied);
        }
        let relayed = resp2
            .get_xor_addr(ATTR_XOR_RELAYED_ADDRESS)
            .ok_or_else(|| Error::invalid("missing XOR-RELAYED-ADDRESS"))?;
        self.relayed_addr = Some(relayed);
        Ok(relayed)
    }

    /// Refreshes the allocation with `lifetime_secs` (`0` deletes it).
    pub async fn refresh(&mut self, lifetime_secs: u32) -> Result<u32, Error> {
        let tx = random_tx_id();
        let mut req = StunMessage::new(METHOD_REFRESH_REQUEST, tx);
        req.push_attr(ATTR_LIFETIME, lifetime_secs.to_be_bytes().to_vec());
        self.attach_auth(&mut req);
        let wire = req.encode_signed(Some(&self.key), false);
        self.send_raw(&wire).await?;
        let resp = self.recv_stun().await?;
        if resp.msg_type != METHOD_REFRESH_SUCCESS {
            return Err(Error::Denied);
        }
        Ok(resp.get_u32(ATTR_LIFETIME).unwrap_or(0))
    }

    /// Installs a peer permission via `CreatePermission`.
    pub async fn create_permission(&mut self, peer: SocketAddr) -> Result<(), Error> {
        let tx = random_tx_id();
        let mut req = StunMessage::new(METHOD_CREATE_PERMISSION_REQUEST, tx);
        req.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, &tx));
        self.attach_auth(&mut req);
        let wire = req.encode_signed(Some(&self.key), false);
        self.send_raw(&wire).await?;
        let resp = self.recv_stun().await?;
        if resp.msg_type != METHOD_CREATE_PERMISSION_SUCCESS {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Binds `channel` (`0x4000..=0x7FFF`) to `peer` via `ChannelBind`.
    pub async fn channel_bind(&mut self, channel: u16, peer: SocketAddr) -> Result<(), Error> {
        let tx = random_tx_id();
        let mut req = StunMessage::new(METHOD_CHANNEL_BIND_REQUEST, tx);
        let mut ch_attr = [0u8; 4];
        ch_attr[..2].copy_from_slice(&channel.to_be_bytes());
        req.push_attr(ATTR_CHANNEL_NUMBER, ch_attr.to_vec());
        req.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, &tx));
        self.attach_auth(&mut req);
        let wire = req.encode_signed(Some(&self.key), false);
        self.send_raw(&wire).await?;
        let resp = self.recv_stun().await?;
        if resp.msg_type != METHOD_CHANNEL_BIND_SUCCESS {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Sends data to `peer` using a TURN `Send` indication.
    pub async fn send_indication(&mut self, peer: SocketAddr, data: &[u8]) -> Result<(), Error> {
        let tx = random_tx_id();
        let mut ind = StunMessage::new(METHOD_SEND_INDICATION, tx);
        ind.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, &tx));
        ind.push_attr(ATTR_DATA, data.to_vec());
        self.send_raw(&ind.encode()).await
    }

    /// Sends data over a bound ChannelData channel.
    pub async fn send_channel_data(&mut self, channel: u16, data: &[u8]) -> Result<(), Error> {
        let is_tcp = matches!(self.transport, ClientTransport::Tcp { .. });
        let wire = encode_channel_data(channel, data, is_tcp)?;
        self.send_raw(&wire).await
    }

    /// Receives either a `Data` indication (`Ok((Some(peer), payload))`) or a
    /// `ChannelData` packet (`Ok((None, payload))`).
    pub async fn recv_data(
        &mut self,
        timeout: Duration,
    ) -> Result<(Option<SocketAddr>, Vec<u8>), Error> {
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

    async fn recv_stun(&mut self) -> Result<StunMessage, Error> {
        let (frame, _) = tokio::time::timeout(Duration::from_secs(2), self.recv_frame())
            .await
            .map_err(|_| {
                Error::Io(io::Error::new(io::ErrorKind::TimedOut, "stun recv timeout"))
            })??;
        StunMessage::decode(&frame)
    }

    async fn recv_frame(&mut self) -> Result<(Vec<u8>, bool), Error> {
        use tokio::io::AsyncReadExt as _;
        match &mut self.transport {
            ClientTransport::Udp { sock, .. } => {
                let mut buf = vec![0u8; 65536];
                let (n, _) = sock.recv_from(&mut buf).await?;
                buf.truncate(n);
                let is_ch = buf.len() >= 4 && (buf[0] & 0xC0) == 0x40;
                Ok((buf, is_ch))
            }
            ClientTransport::Tcp { stream, buf } => loop {
                if let Some(frame) = take_tcp_frame(buf) {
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

fn random_tx_id() -> [u8; 12] {
    let mut tx = [0u8; 12];
    let _ = getrandom::fill(&mut tx);
    tx
}
