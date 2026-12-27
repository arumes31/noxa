//! Bounded transport-wide congestion feedback validation, NACK receipt
//! filtering, and metered media sockets (`media_feedback.go`,
//! `media_nack_receipt.go`, `traffic.go`).

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};

use noxa_cc::{FEEDBACK_HISTORY_SIZE, PacketStatusChunk, TransportLayerCc};
use noxa_traffic::Counter;
use noxa_webrtc_nackgen::{NackPair, TransportLayerNack};

use crate::rtp::{RtpPacket, rtp_sequence_delta};
use crate::video_reorder::VIDEO_REORDER_PACKETS;

/// Bounds a TWCC feedback report against the pacer's sent count and the
/// adapter's `FEEDBACK_HISTORY_SIZE`, trimming padded chunk symbols
/// (`media_feedback.go:boundedTransportFeedback`).
pub fn bounded_transport_feedback(
    feedback: &TransportLayerCc,
    sent: u64,
) -> Option<TransportLayerCc> {
    if sent == 0
        || feedback.packet_status_count == 0
        || usize::from(feedback.packet_status_count) > FEEDBACK_HISTORY_SIZE
    {
        return None;
    }
    let last_sent = ((sent - 1) & 0xffff) as u16;
    let distance = last_sent.wrapping_sub(feedback.base_sequence_number);
    let max_history = sent.min(FEEDBACK_HISTORY_SIZE as u64);
    if u64::from(distance) >= max_history || feedback.packet_status_count > distance.wrapping_add(1)
    {
        return None;
    }
    let mut out = feedback.clone();
    out.packet_chunks.clear();
    let mut remaining = usize::from(feedback.packet_status_count);
    for chunk in &feedback.packet_chunks {
        if remaining == 0 {
            break;
        }
        match chunk {
            PacketStatusChunk::RunLength {
                packet_status_symbol,
                run_length,
            } => {
                let take = (remaining.min(usize::from(*run_length))) as u16;
                remaining -= usize::from(take);
                out.packet_chunks.push(PacketStatusChunk::RunLength {
                    packet_status_symbol: *packet_status_symbol,
                    run_length: take,
                });
            }
            PacketStatusChunk::StatusVector { symbol_list } => {
                let n = remaining.min(symbol_list.len());
                remaining -= n;
                out.packet_chunks.push(PacketStatusChunk::StatusVector {
                    symbol_list: symbol_list[..n].to_vec(),
                });
            }
            PacketStatusChunk::Unknown => return None,
        }
    }
    if remaining != 0 {
        return None;
    }
    Some(out)
}

/// Receive window size for NACK receipt suppression (`media_nack_receipt.go`).
pub const REPAIR_RECEIPT_WINDOW: usize = VIDEO_REORDER_PACKETS;
/// Maximum simultaneously tracked remote video SSRCs (`media_nack_receipt.go`).
pub const REPAIR_RECEIPT_STREAMS: usize = 64;
/// Maximum NACK pairs inspected per untrusted RTCP packet (`media_nack_receipt.go`).
pub const REPAIR_FEEDBACK_PAIRS: usize = 512;

struct ReceiptState {
    id: u64,
    active: bool,
    seen: bool,
    high: u16,
    received: Box<[bool; REPAIR_RECEIPT_WINDOW]>,
}

/// Opaque binding token issued by [`RepairNackFilter::bind_remote_stream`].
#[derive(Clone)]
pub struct RepairReceiptToken {
    owner: Arc<Mutex<FilterInner>>,
    id: u64,
    ssrc: u32,
}

impl RepairReceiptToken {
    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }
}

struct FilterInner {
    next_id: u64,
    closed: bool,
    streams: HashMap<u32, ReceiptState>,
}

/// Filters outbound RTCP NACKs to suppress retransmissions of RTP packets
/// already received via primary or RTX (`media_nack_receipt.go`).
#[derive(Clone)]
pub struct RepairNackFilter {
    inner: Arc<Mutex<FilterInner>>,
}

impl Default for RepairNackFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl RepairNackFilter {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FilterInner {
                next_id: 1,
                closed: false,
                streams: HashMap::new(),
            })),
        }
    }

    /// Registers a non-RTX video remote stream and returns its receipt token
    /// (`BindRemoteStream`).
    pub fn bind_remote_stream(&self, ssrc: u32, mime_type: &str) -> Option<RepairReceiptToken> {
        let lower = mime_type.to_ascii_lowercase();
        if !lower.starts_with("video/") || lower == "video/rtx" {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return None;
        }
        if !inner.streams.contains_key(&ssrc) && inner.streams.len() >= REPAIR_RECEIPT_STREAMS {
            return None;
        }
        let id = inner.next_id;
        inner.next_id += 1;
        inner.streams.insert(
            ssrc,
            ReceiptState {
                id,
                active: true,
                seen: false,
                high: 0,
                received: Box::new([false; REPAIR_RECEIPT_WINDOW]),
            },
        );
        Some(RepairReceiptToken {
            owner: Arc::clone(&self.inner),
            id,
            ssrc,
        })
    }

    /// Conservatively disables receipt filtering for `ssrc` (`UnbindRemoteStream`).
    pub fn unbind_remote_stream(&self, ssrc: u32) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut state) = inner.streams.remove(&ssrc) {
            state.active = false;
        }
    }

    /// Permanently closes the filter and clears all stream states (`Close`).
    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.streams.clear();
    }

    /// Filters a single [`TransportLayerNack`] against observed receipts
    /// (`BindRTCPWriter`). Returns `None` when every requested sequence number
    /// has already been received (drop the packet), or `Some(filtered)` otherwise.
    pub fn filter_nack(&self, nack: &TransportLayerNack) -> Option<TransportLayerNack> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return Some(nack.clone());
        }
        let Some(state) = inner.streams.get(&nack.media_ssrc) else {
            return Some(nack.clone());
        };
        if !state.active || !state.seen || nack.nacks.len() > REPAIR_FEEDBACK_PAIRS {
            return Some(nack.clone());
        }
        let mut kept: Vec<NackPair> = Vec::with_capacity(nack.nacks.len());
        let mut removed = false;
        for &pair in &nack.nacks {
            let mut pending = NackPair {
                packet_id: 0,
                lost_packets: 0,
            };
            let mut have = false;
            for seq in pair.packet_list() {
                let distance = usize::from(state.high.wrapping_sub(seq));
                if distance < REPAIR_RECEIPT_WINDOW
                    && state.received[usize::from(seq) % REPAIR_RECEIPT_WINDOW]
                {
                    removed = true;
                    continue;
                }
                if !have {
                    pending.packet_id = seq;
                    have = true;
                } else {
                    let diff = seq.wrapping_sub(pending.packet_id);
                    if (1..=16).contains(&diff) {
                        pending.lost_packets |= 1u16 << (diff - 1);
                    }
                }
            }
            if have {
                kept.push(pending);
            }
        }
        if !removed {
            return Some(nack.clone());
        }
        if kept.is_empty() {
            return None;
        }
        Some(TransportLayerNack {
            sender_ssrc: nack.sender_ssrc,
            media_ssrc: nack.media_ssrc,
            nacks: kept,
        })
    }
}

/// Records receipt of `packet` (either via a `primary_token` or an RTX read
/// carrying `rtx_ssrc != 0` against an established `current` token)
/// (`media_nack_receipt.go:observeRepairReceipt`).
pub fn observe_repair_receipt(
    current: &mut Option<RepairReceiptToken>,
    packet: &RtpPacket,
    primary_token: Option<&RepairReceiptToken>,
    rtx_ssrc: u32,
) {
    let primary = if let Some(tok) = primary_token {
        if tok.ssrc != packet.header.ssrc {
            return;
        }
        *current = Some(tok.clone());
        true
    } else {
        if rtx_ssrc == 0 {
            return;
        }
        false
    };
    let Some(token) = current.as_ref() else {
        return;
    };
    if token.ssrc != packet.header.ssrc {
        return;
    }
    let mut inner = token.owner.lock().unwrap_or_else(|e| e.into_inner());
    if inner.closed {
        return;
    }
    let Some(state) = inner.streams.get_mut(&packet.header.ssrc) else {
        return;
    };
    if !state.active || state.id != token.id {
        return;
    }
    let seq = packet.header.sequence_number;
    if !state.seen {
        if !primary {
            return;
        }
        state.seen = true;
        state.high = seq;
    } else {
        let delta = rtp_sequence_delta(seq, state.high);
        if delta <= -(REPAIR_RECEIPT_WINDOW as i32) {
            state.received.fill(false);
            state.seen = false;
            return;
        }
        if delta > 0 {
            if delta >= REPAIR_RECEIPT_WINDOW as i32 {
                state.received.fill(false);
            } else {
                for n in 1..=(delta as usize) {
                    let idx = (usize::from(state.high) + n) % REPAIR_RECEIPT_WINDOW;
                    state.received[idx] = false;
                }
            }
            state.high = seq;
        }
    }
    state.received[usize::from(seq) % REPAIR_RECEIPT_WINDOW] = true;
}

/// Metered synchronous UDP socket wrapper counting completed I/O bytes in a
/// [`noxa_traffic::Counter`] (`traffic.go:meteredMediaUDP`).
#[derive(Debug)]
pub struct MeteredMediaUdp {
    inner: UdpSocket,
    counter: Option<Arc<Counter>>,
}

impl MeteredMediaUdp {
    pub fn new(inner: UdpSocket, counter: Option<Arc<Counter>>) -> Self {
        Self { inner, counter }
    }

    pub fn get_ref(&self) -> &UdpSocket {
        &self.inner
    }

    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let res = self.inner.recv(buf);
        if let (Ok(n), Some(c)) = (&res, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            c.record_in(n);
        }
        res
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let res = self.inner.recv_from(buf);
        if let (Ok((n, _)), Some(c)) = (&res, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            c.record_in(n);
        }
        res
    }

    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let res = self.inner.send(buf);
        if let (Ok(n), Some(c)) = (&res, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            c.record_out(n);
        }
        res
    }

    pub fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
        let res = self.inner.send_to(buf, addr);
        if let (Ok(n), Some(c)) = (&res, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            c.record_out(n);
        }
        res
    }
}
