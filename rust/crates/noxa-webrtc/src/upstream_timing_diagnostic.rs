//! Operator upstream timing diagnostics and read-stage instrumentation
//! (`upstream_timing_diagnostic.go`, `upstream_read_stages.go`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use noxa_gocompat_time::Time;
use serde::{Deserialize, Serialize};

use crate::rtp::{MICROSECOND, MILLISECOND, MINUTE, RtpHeader, SECOND, TIMING_TRANSPORT_URI};

/// Maximum recording duration of an upstream timing capture (`upstream_timing_diagnostic.go`).
pub const UPSTREAM_TIMING_DURATION: i64 = 60 * SECOND;
/// Retention duration for completed diagnostics before expiry.
pub const UPSTREAM_TIMING_RETENTION: i64 = 5 * MINUTE;
/// Maximum RTP rows recorded per capture session.
pub const UPSTREAM_TIMING_MAX_RTP: usize = 131_072;
/// Maximum TWCC feedback reports recorded per capture session.
pub const UPSTREAM_TIMING_MAX_REPORTS: usize = 4096;
/// Maximum memory budget across RTP + feedback rows.
pub const UPSTREAM_TIMING_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Minimum read/between-read interval recorded as an explicit row (`upstream_read_stages.go`).
pub const UPSTREAM_READ_STAGE_THRESHOLD: i64 = 20 * MILLISECOND;
/// Maximum explicit read-stage rows retained.
pub const UPSTREAM_READ_STAGE_ROWS: usize = 2048;
/// Reserved byte budget for read-stage instrumentation.
pub const UPSTREAM_READ_STAGE_BUDGET: usize = UPSTREAM_READ_STAGE_ROWS * 128 + 1024;

fn unix_milli(t: Time) -> i64 {
    t.unix() * 1000 + i64::from(t.nanosecond()) / 1_000_000
}

fn duration_micros(ns: i64) -> i64 {
    ns / MICROSECOND
}

/// Operator route scope request (`stream_operator_route.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRouteRequest {
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub ssrc: u32,
    pub route_token: String,
}

/// Operator timing capture scope request (`upstream_timing_diagnostic.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingRequest {
    pub route: StreamRouteRequest,
    pub peer_id: String,
    pub ingress_started_at: i64,
}

/// Single observed RTP packet timing entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingRtp {
    pub at_us: i64,
    pub ssrc: u32,
    pub sequence: u16,
    pub transport_sequence: u16,
}

/// Single observed TWCC feedback report entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingFeedback {
    pub at_us: i64,
    pub end_us: Option<i64>,
    pub write_ok: Option<bool>,
    pub write_bytes: Option<i64>,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub base_sequence: u16,
    pub status_count: u16,
    pub reference_time: u32,
    pub feedback_count: u8,
    pub chunks: Vec<u16>,
    pub delta_types: Vec<u16>,
    pub deltas_us: Vec<i64>,
}

/// Read-stage interval row (`upstream_read_stages.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingReadStage {
    pub ordinal: u64,
    pub kind: String,
    pub read_kind: String,
    pub start_us: i64,
    pub end_us: i64,
    pub result: String,
    pub clipped: bool,
}

/// Aggregate read-stage totals (`upstream_read_stages.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingStageTotals {
    pub count: u64,
    pub total_us: u64,
    pub max_us: u64,
}

/// Snapshot of upstream read-stage diagnostics (`upstream_read_stages.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingReadStages {
    pub boundary_omitted: bool,
    pub schema: i32,
    pub threshold_us: i64,
    pub max_rows: usize,
    pub reads_started: u64,
    pub first_boundary_omitted: bool,
    pub dropped_updates: u64,
    pub omitted_rows: u64,
    pub loop_exit: String,
    pub read_rtp: StreamTimingStageTotals,
    pub between_reads: StreamTimingStageTotals,
    pub rows: Option<Vec<StreamTimingReadStage>>,
    pub boundary: Option<StreamTimingReadStage>,
}

/// Complete operator timing capture snapshot (`upstream_timing_diagnostic.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTimingDiagnostics {
    pub dropped_rtp: u64,
    pub dropped_reports: u64,
    pub read_timeouts: u64,
    pub contended: bool,
    pub rtp_hook_count: u64,
    pub rtp_hook_total_ns: u64,
    pub rtp_hook_max_ns: u64,
    pub settled: bool,
    pub data_available: bool,
    pub pending_reports: i64,
    pub rtp_count: usize,
    pub feedback_count: usize,
    pub skipped_scope_checks: u64,
    pub end_route_matches: Option<bool>,
    pub end_route_checked_at: Option<i64>,
    pub schema: i32,
    pub max_duration_ms: i64,
    pub max_rtp: usize,
    pub max_reports: usize,
    pub max_budget_bytes: usize,
    pub budget_bytes: usize,
    pub scope_check_interval_ms: i32,
    pub scope_continuity: Option<bool>,
    pub sequence_matching: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub elapsed_us: i64,
    pub reason: String,
    pub complete: bool,
    pub overflow: bool,
    pub scope_checks: u64,
    pub route_continuity: Option<bool>,
    pub match_validity: Option<bool>,
    pub peer_id: String,
    pub ingress_started_at: i64,
    #[serde(with = "string_u64")]
    pub generation: u64,
    pub ssrc: u32,
    pub route_token: String,
    pub rtp: Option<Vec<StreamTimingRtp>>,
    pub feedback: Option<Vec<StreamTimingFeedback>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_stages: Option<StreamTimingReadStages>,
}

mod string_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(v: &u64, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// TWCC packet status chunk matching Pion's `rtcp.PacketStatusChunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwccChunk {
    RunLength {
        chunk_type: u16,
        packet_status_symbol: u16,
        run_length: u16,
    },
    StatusVector {
        chunk_type: u16,
        symbol_size: u16,
        symbol_list: Vec<u16>,
    },
    Nil,
    Unknown,
}

impl TwccChunk {
    fn marshal_word(&self) -> Result<u16, &'static str> {
        match self {
            Self::RunLength {
                chunk_type,
                packet_status_symbol,
                run_length,
            } => {
                if *chunk_type != 0 || *packet_status_symbol > 3 || *run_length > 0x1fff {
                    return Err("invalid chunk");
                }
                Ok((*packet_status_symbol << 13) | (*run_length & 0x1fff))
            }
            Self::StatusVector {
                chunk_type,
                symbol_size,
                symbol_list,
            } => {
                if *chunk_type != 1 || (*symbol_size != 0 && *symbol_size != 1) {
                    return Err("invalid chunk");
                }
                let mut word = (1u16 << 15) | (*symbol_size << 14);
                if *symbol_size == 0 {
                    if symbol_list.len() > 14 {
                        return Err("invalid chunk");
                    }
                    for (i, &sym) in symbol_list.iter().enumerate() {
                        if sym > 1 {
                            return Err("invalid chunk");
                        }
                        word |= sym << (13 - i);
                    }
                } else {
                    if symbol_list.len() > 7 {
                        return Err("invalid chunk");
                    }
                    for (i, &sym) in symbol_list.iter().enumerate() {
                        if sym > 3 {
                            return Err("invalid chunk");
                        }
                        word |= sym << (12 - 2 * i);
                    }
                }
                Ok(word)
            }
            Self::Nil | Self::Unknown => Err("invalid chunk"),
        }
    }
}

/// TWCC receive delta matching Pion's `rtcp.RecvDelta`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwccRecvDelta {
    pub kind: u16,
    pub delta_us: i64,
}

/// Wire-level TWCC feedback report matching Pion's `rtcp.TransportLayerCC`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TwccFeedback {
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub base_sequence_number: u16,
    pub packet_status_count: u16,
    pub reference_time: u32,
    pub fb_pkt_count: u8,
    pub packet_chunks: Vec<TwccChunk>,
    pub recv_deltas: Vec<Option<TwccRecvDelta>>,
}

/// Extracts the unambiguous transport-wide CC header extension ID from a list
/// of `(id, uri)` entries (`timingExtensionID`).
pub fn timing_extension_id(extensions: &[(i32, &str)]) -> u8 {
    let mut id = 0u8;
    for &(ext_id, uri) in extensions {
        if uri == TIMING_TRANSPORT_URI {
            if id != 0 || !(1..=255).contains(&ext_id) {
                return 0;
            }
            id = ext_id as u8;
        }
    }
    id
}

/// Validates and copies a TWCC feedback report into [`StreamTimingFeedback`],
/// returning `(row, budget_bytes)` (`copyTimingFeedback`).
pub fn copy_timing_feedback(
    p: &TwccFeedback,
) -> Result<(StreamTimingFeedback, usize), &'static str> {
    if p.packet_status_count == 0 || p.packet_chunks.len() > 32768 || p.recv_deltas.len() > 32768 {
        return Err("invalid twcc");
    }
    let mut out = StreamTimingFeedback {
        sender_ssrc: p.sender_ssrc,
        media_ssrc: p.media_ssrc,
        base_sequence: p.base_sequence_number,
        status_count: p.packet_status_count,
        reference_time: p.reference_time,
        feedback_count: p.fb_pkt_count,
        ..StreamTimingFeedback::default()
    };
    let status_count = usize::from(p.packet_status_count);
    let mut count = 0usize;
    let mut di = 0usize;
    for chunk in &p.packet_chunks {
        if count >= status_count {
            return Err("extra chunk");
        }
        let symbols: Vec<u16> = match chunk {
            TwccChunk::Nil => return Err("invalid chunk"),
            TwccChunk::Unknown => return Err("unknown chunk"),
            TwccChunk::RunLength {
                chunk_type,
                packet_status_symbol,
                run_length,
            } => {
                if *chunk_type != 0
                    || *run_length == 0
                    || usize::from(*run_length) > status_count - count
                {
                    return Err("invalid run");
                }
                vec![*packet_status_symbol; usize::from(*run_length)]
            }
            TwccChunk::StatusVector {
                chunk_type,
                symbol_size,
                symbol_list,
            } => {
                if *chunk_type != 1
                    || (*symbol_size != 0 && *symbol_size != 1)
                    || symbol_list.is_empty()
                    || symbol_list.len() > 14
                    || (*symbol_size == 1 && symbol_list.len() > 7)
                {
                    return Err("invalid vector");
                }
                if *symbol_size == 0 && symbol_list.iter().any(|&s| s > 1) {
                    return Err("invalid one-bit symbol");
                }
                symbol_list.clone()
            }
        };
        let word = chunk.marshal_word()?;
        out.chunks.push(word);
        for symbol in symbols {
            if count == status_count {
                break;
            }
            if symbol > 2 {
                return Err("unsupported status");
            }
            count += 1;
            if symbol == 0 {
                continue;
            }
            let Some(Some(d)) = p.recv_deltas.get(di) else {
                return Err("missing delta");
            };
            di += 1;
            if d.kind != symbol
                || d.delta_us % 250 != 0
                || (symbol == 1 && (d.delta_us < 0 || d.delta_us > 63_750))
                || d.delta_us < -8_192_000
                || d.delta_us > 8_191_750
            {
                return Err("invalid delta");
            }
            out.delta_types.push(d.kind);
            out.deltas_us.push(d.delta_us);
        }
    }
    if count != status_count || di != p.recv_deltas.len() {
        return Err("incomplete twcc");
    }
    let budget = 256 + 4 * out.chunks.len() + 32 * out.deltas_us.len();
    Ok((out, budget))
}

#[derive(Debug, Clone, Copy)]
struct TimingWriteOutcome {
    ended_us: i64,
    ok: bool,
    bytes: i64,
}

#[derive(Debug)]
struct ReadStageState {
    data: StreamTimingReadStages,
    open: StreamTimingReadStage,
    has_open: bool,
    open_dropped: u64,
}

impl ReadStageState {
    fn new() -> Self {
        Self {
            data: StreamTimingReadStages {
                schema: 1,
                threshold_us: duration_micros(UPSTREAM_READ_STAGE_THRESHOLD),
                max_rows: UPSTREAM_READ_STAGE_ROWS,
                first_boundary_omitted: true,
                rows: Some(Vec::with_capacity(UPSTREAM_READ_STAGE_ROWS)),
                ..StreamTimingReadStages::default()
            },
            open: StreamTimingReadStage::default(),
            has_open: false,
            open_dropped: 0,
        }
    }
}

struct SessionInner {
    scope: StreamTimingRequest,
    ended: Time,
    reason: String,
    overflow: bool,
    expired: bool,
    bytes: usize,
    checks: u64,
    skipped: u64,
    route_end: Option<bool>,
    route_end_at: Option<i64>,
    rtp: Vec<StreamTimingRtp>,
    feedback: Vec<StreamTimingFeedback>,
    read_stages: Option<ReadStageState>,
}

type ScopeGuardFn = Box<dyn Fn() -> (bool, bool) + Send + Sync>;

/// Bounded operator upstream timing diagnostic capture session
/// (`upstream_timing_diagnostic.go`, `upstream_read_stages.go`).
pub struct UpstreamTimingSession {
    started: Time,
    target_ssrc: u32,
    has_read_stages: bool,
    read_stages_dropped: AtomicU64,
    stopped: AtomicBool,
    dropped_rtp: AtomicU64,
    dropped_reports: AtomicU64,
    read_timeouts: AtomicU64,
    write_failed: AtomicBool,
    pending_reports: AtomicI64,
    contended: AtomicBool,
    hook_count: AtomicU64,
    hook_total_ns: AtomicU64,
    hook_max_ns: AtomicU64,
    outcomes: Mutex<Vec<Option<TimingWriteOutcome>>>,
    guard: Option<ScopeGuardFn>,
    inner: Mutex<SessionInner>,
}

impl UpstreamTimingSession {
    /// Creates a new recording session started at `started`.
    pub fn new(scope: StreamTimingRequest, started: Time, with_read_stages: bool) -> Self {
        let target_ssrc = scope.route.ssrc;
        let mut bytes = 0usize;
        let read_stages = if with_read_stages {
            bytes = UPSTREAM_READ_STAGE_BUDGET;
            Some(ReadStageState::new())
        } else {
            None
        };
        Self {
            started,
            target_ssrc,
            has_read_stages: with_read_stages,
            read_stages_dropped: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            dropped_rtp: AtomicU64::new(0),
            dropped_reports: AtomicU64::new(0),
            read_timeouts: AtomicU64::new(0),
            write_failed: AtomicBool::new(false),
            pending_reports: AtomicI64::new(0),
            contended: AtomicBool::new(false),
            hook_count: AtomicU64::new(0),
            hook_total_ns: AtomicU64::new(0),
            hook_max_ns: AtomicU64::new(0),
            outcomes: Mutex::new(vec![None; UPSTREAM_TIMING_MAX_REPORTS]),
            guard: None,
            inner: Mutex::new(SessionInner {
                scope,
                ended: Time::default(),
                reason: "recording".to_owned(),
                overflow: false,
                expired: false,
                bytes,
                checks: 0,
                skipped: 0,
                route_end: None,
                route_end_at: None,
                rtp: Vec::new(),
                feedback: Vec::new(),
                read_stages,
            }),
        }
    }

    /// Installs an identity-only scope verification guard.
    pub fn with_guard<F>(mut self, guard: F) -> Self
    where
        F: Fn() -> (bool, bool) + Send + Sync + 'static,
    {
        self.guard = Some(Box::new(guard));
        self
    }

    /// Returns whether this session has stopped.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Returns a copy of this session's immutable request scope.
    pub fn scope(&self) -> StreamTimingRequest {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scope
            .clone()
    }

    /// Records the end-of-capture route re-verification result (`streamTiming` read action).
    pub fn record_route_end(&self, matches: bool, now: Time) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.route_end = Some(matches);
        inner.route_end_at = Some(now.unix_nano() / MILLISECOND);
    }

    /// Stops recording with `reason` at `now` if not already stopped.
    pub fn stop(&self, reason: &str, now: Time) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_locked(&mut inner, reason, now);
    }

    fn stop_locked(&self, inner: &mut SessionInner, reason: &str, now: Time) {
        if !inner.ended.is_zero() {
            return;
        }
        self.stopped.store(true, Ordering::Relaxed);
        inner.ended = now;
        inner.reason = reason.to_owned();
    }

    /// Runs the configured scope guard and stops on write error or scope change.
    pub fn scope_ok(&self, now: Time) -> bool {
        let Some(ref guard) = self.guard else {
            return true;
        };
        let (valid, checked) = guard();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.ended.is_zero() {
            return false;
        }
        if self.write_failed.load(Ordering::Relaxed) {
            self.stop_locked(&mut inner, "write_error", now);
            return false;
        }
        if !checked {
            inner.skipped += 1;
            return true;
        }
        inner.checks += 1;
        if !valid {
            self.stop_locked(&mut inner, "scope_changed", now);
            return false;
        }
        true
    }

    fn admit_locked(&self, inner: &mut SessionInner, now: Time, bytes: usize) -> bool {
        if !inner.ended.is_zero() {
            return false;
        }
        if self.write_failed.load(Ordering::Relaxed) {
            self.stop_locked(inner, "write_error", now);
            return false;
        }
        if now < self.started {
            self.stop_locked(inner, "clock_error", now);
            return false;
        }
        if now >= self.started.add(UPSTREAM_TIMING_DURATION) {
            self.stop_locked(inner, "complete", now);
            return false;
        }
        if bytes > UPSTREAM_TIMING_MAX_BYTES - inner.bytes {
            inner.overflow = true;
            self.stop_locked(inner, "overflow", now);
            return false;
        }
        inner.bytes += bytes;
        true
    }

    /// Records one observed RTP header (`recordRTP`).
    pub fn record_rtp(&self, header: &RtpHeader, ext_id: u8, now: Time) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        if header.ssrc != self.target_ssrc {
            self.stop("ssrc_changed", now);
            return;
        }
        let ext = header.get_extension(ext_id);
        if ext_id == 0 || ext.is_none_or(|b| b.len() != 2) {
            self.stop("transport_extension_unavailable", now);
            return;
        }
        let Ok(mut inner) = self.inner.try_lock() else {
            if !self.stopped.load(Ordering::Relaxed) {
                self.contended.store(true, Ordering::Relaxed);
                self.dropped_rtp.fetch_add(1, Ordering::Relaxed);
            }
            return;
        };
        if !inner.ended.is_zero() {
            return;
        }
        if inner.rtp.len() >= UPSTREAM_TIMING_MAX_RTP {
            inner.overflow = true;
            self.stop_locked(&mut inner, "overflow", now);
            return;
        }
        if !self.admit_locked(&mut inner, now, 64) {
            return;
        }
        let ext_bytes = ext.unwrap();
        let tsn = u16::from_be_bytes([ext_bytes[0], ext_bytes[1]]);
        let at_us = duration_micros(now.sub(self.started));
        inner.rtp.push(StreamTimingRtp {
            at_us,
            ssrc: header.ssrc,
            sequence: header.sequence_number,
            transport_sequence: tsn,
        });
    }

    /// Begins recording one batch of TWCC feedback packets (`beginFeedback`).
    pub fn begin_feedback(&self, packets: &[TwccFeedback], now: Time) -> Vec<usize> {
        if self.stopped.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(mut inner) = self.inner.try_lock() else {
            if !self.stopped.load(Ordering::Relaxed) {
                self.contended.store(true, Ordering::Relaxed);
                self.dropped_reports
                    .fetch_add(packets.len() as u64, Ordering::Relaxed);
            }
            return Vec::new();
        };
        let mut indexes = Vec::new();
        for p in packets {
            if !inner.ended.is_zero() {
                break;
            }
            if inner.feedback.len() >= UPSTREAM_TIMING_MAX_REPORTS {
                inner.overflow = true;
                self.stop_locked(&mut inner, "overflow", now);
                break;
            }
            let (mut row, size) = match copy_timing_feedback(p) {
                Ok(v) => v,
                Err(_) => {
                    self.stop_locked(&mut inner, "invalid_twcc", now);
                    break;
                }
            };
            if !self.admit_locked(&mut inner, now, size) {
                break;
            }
            row.at_us = duration_micros(now.sub(self.started));
            self.pending_reports.fetch_add(1, Ordering::Relaxed);
            indexes.push(inner.feedback.len());
            inner.feedback.push(row);
        }
        indexes
    }

    /// Completes recording the write outcomes for `indexes` (`endFeedback`).
    pub fn end_feedback(&self, indexes: &[usize], written_bytes: i64, write_ok: bool, now: Time) {
        if indexes.is_empty() {
            return;
        }
        let outcome = TimingWriteOutcome {
            ended_us: duration_micros(now.sub(self.started)),
            ok: write_ok && written_bytes > 0,
            bytes: written_bytes,
        };
        {
            let mut outcomes = self.outcomes.lock().unwrap_or_else(|e| e.into_inner());
            for &i in indexes {
                if i < outcomes.len() && outcomes[i].is_none() {
                    outcomes[i] = Some(outcome);
                    self.pending_reports.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }
        if !outcome.ok {
            self.write_failed.store(true, Ordering::Relaxed);
            if let Ok(mut inner) = self.inner.try_lock() {
                self.stop_locked(&mut inner, "write_error", now);
            }
        }
    }

    /// Records the elapsed duration of an RTP hook invocation (`observeRTPHook`).
    pub fn observe_rtp_hook_ns(&self, elapsed_ns: i64) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let ns = elapsed_ns.max(0) as u64;
        self.hook_count.fetch_add(1, Ordering::Relaxed);
        self.hook_total_ns.fetch_add(ns, Ordering::Relaxed);
        let mut old = self.hook_max_ns.load(Ordering::Relaxed);
        while ns > old {
            match self.hook_max_ns.compare_exchange_weak(
                old,
                ns,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => old = cur,
            }
        }
    }

    /// Increments the read timeout counter.
    pub fn record_read_timeout(&self) {
        self.read_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Records the beginning of a read-stage interval (`beginReadStage`).
    pub fn begin_read_stage(&self, ordinal: u64, kind: &str, previous: Time, now: Time) {
        if !self.has_read_stages || self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut inner) = self.inner.try_lock() else {
            if !self.stopped.load(Ordering::Relaxed) {
                self.read_stages_dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        };
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let Some(ref mut d) = inner.read_stages else {
            return;
        };
        if !previous.is_zero() {
            let row = StreamTimingReadStage {
                ordinal: ordinal.saturating_sub(1),
                kind: "between_reads".to_owned(),
                read_kind: kind.to_owned(),
                start_us: duration_micros(previous.sub(self.started)),
                end_us: duration_micros(now.sub(self.started)),
                result: "next_read".to_owned(),
                clipped: false,
            };
            add_read_stage_locked(d, &self.read_stages_dropped, row);
        }
        d.data.reads_started += 1;
        d.open = StreamTimingReadStage {
            ordinal,
            kind: "read_rtp".to_owned(),
            read_kind: kind.to_owned(),
            start_us: duration_micros(now.sub(self.started)),
            end_us: 0,
            result: String::new(),
            clipped: false,
        };
        d.has_open = true;
        d.open_dropped = self.read_stages_dropped.load(Ordering::Relaxed);
    }

    /// Records the completion of a read-stage interval (`endReadStage`).
    pub fn end_read_stage(
        &self,
        ordinal: u64,
        kind: &str,
        entered: Time,
        returned: Time,
        result: &str,
    ) {
        if !self.has_read_stages || self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut inner) = self.inner.try_lock() else {
            if !self.stopped.load(Ordering::Relaxed) {
                self.read_stages_dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        };
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let Some(ref mut d) = inner.read_stages else {
            return;
        };
        let row = StreamTimingReadStage {
            ordinal,
            kind: "read_rtp".to_owned(),
            read_kind: kind.to_owned(),
            start_us: duration_micros(entered.sub(self.started)),
            end_us: duration_micros(returned.sub(self.started)),
            result: result.to_owned(),
            clipped: false,
        };
        add_read_stage_locked(d, &self.read_stages_dropped, row);
        d.open = StreamTimingReadStage {
            ordinal,
            kind: "between_reads".to_owned(),
            read_kind: kind.to_owned(),
            start_us: duration_micros(returned.sub(self.started)),
            end_us: 0,
            result: String::new(),
            clipped: false,
        };
        d.has_open = true;
        d.open_dropped = self.read_stages_dropped.load(Ordering::Relaxed);
    }

    /// Finishes read-stage instrumentation on loop exit (`upstreamReadStageTracker.finish`).
    pub fn finish_read_stage(&self, ordinal: u64, previous: Time, reason: &str, now: Time) {
        if !self.has_read_stages
            || previous.is_zero()
            || self.stopped.load(Ordering::Relaxed)
            || now >= self.started.add(UPSTREAM_TIMING_DURATION)
        {
            return;
        }
        let Ok(mut inner) = self.inner.try_lock() else {
            if !self.stopped.load(Ordering::Relaxed) {
                self.read_stages_dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        };
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let Some(ref mut d) = inner.read_stages else {
            return;
        };
        let row = StreamTimingReadStage {
            ordinal,
            kind: "between_reads".to_owned(),
            read_kind: "loop_exit".to_owned(),
            start_us: duration_micros(previous.sub(self.started)),
            end_us: duration_micros(now.sub(self.started)),
            result: reason.to_owned(),
            clipped: false,
        };
        add_read_stage_locked(d, &self.read_stages_dropped, row);
        d.data.loop_exit = reason.to_owned();
        d.has_open = false;
    }

    /// Sets the end-of-capture route verification outcome.
    pub fn set_end_route_check(&self, matches: bool, checked_at_ms: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.route_end = Some(matches);
        inner.route_end_at = Some(checked_at_ms);
    }

    /// Releases retained bulk data after the retention window expires (`expire`).
    pub fn expire(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.expired = true;
        inner.rtp.clear();
        inner.feedback.clear();
        if let Some(ref mut stages) = inner.read_stages {
            stages.data.rows = None;
            stages.has_open = false;
        }
    }

    /// Produces an owned, immutable snapshot of this capture session (`snapshot`).
    pub fn snapshot(&self, now: Time) -> StreamTimingDiagnostics {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pending_reports = self.pending_reports.load(Ordering::Relaxed);
        let ended_at = if inner.ended.is_zero() {
            None
        } else {
            Some(unix_milli(inner.ended))
        };
        let elapsed_us = if inner.ended.is_zero() {
            duration_micros(now.sub(self.started))
        } else {
            duration_micros(inner.ended.sub(self.started))
        };
        let settled = !inner.ended.is_zero() && pending_reports == 0;
        let read_stages =
            read_stage_snapshot_locked(&inner, self.started, &self.read_stages_dropped, settled);
        let mut out = StreamTimingDiagnostics {
            dropped_rtp: self.dropped_rtp.load(Ordering::Relaxed),
            dropped_reports: self.dropped_reports.load(Ordering::Relaxed),
            read_timeouts: self.read_timeouts.load(Ordering::Relaxed),
            contended: self.contended.load(Ordering::Relaxed),
            rtp_hook_count: self.hook_count.load(Ordering::Relaxed),
            rtp_hook_total_ns: self.hook_total_ns.load(Ordering::Relaxed),
            rtp_hook_max_ns: self.hook_max_ns.load(Ordering::Relaxed),
            settled,
            data_available: false,
            pending_reports,
            rtp_count: inner.rtp.len(),
            feedback_count: inner.feedback.len(),
            skipped_scope_checks: inner.skipped,
            end_route_matches: None,
            end_route_checked_at: None,
            schema: 1,
            max_duration_ms: 60_000,
            max_rtp: UPSTREAM_TIMING_MAX_RTP,
            max_reports: UPSTREAM_TIMING_MAX_REPORTS,
            max_budget_bytes: UPSTREAM_TIMING_MAX_BYTES,
            budget_bytes: inner.bytes,
            scope_check_interval_ms: 500,
            scope_continuity: None,
            sequence_matching: "raw_modular_unresolved".to_owned(),
            started_at: unix_milli(self.started),
            ended_at,
            elapsed_us,
            reason: inner.reason.clone(),
            complete: false,
            overflow: inner.overflow,
            scope_checks: inner.checks,
            route_continuity: None,
            match_validity: None,
            peer_id: inner.scope.peer_id.clone(),
            ingress_started_at: inner.scope.ingress_started_at,
            generation: inner.scope.route.generation,
            ssrc: inner.scope.route.ssrc,
            route_token: inner.scope.route.route_token.clone(),
            rtp: None,
            feedback: None,
            read_stages,
        };
        if inner.expired {
            out.reason = "expired".to_owned();
            return out;
        }
        out.end_route_matches = inner.route_end;
        out.end_route_checked_at = inner.route_end_at;
        out.complete = inner.reason == "complete"
            && !inner.overflow
            && !self.contended.load(Ordering::Relaxed)
            && !self.write_failed.load(Ordering::Relaxed);
        if let Some(ref stages) = out.read_stages
            && (stages.dropped_updates != 0 || stages.omitted_rows != 0)
        {
            out.complete = false;
        }
        if !out.settled {
            out.complete = false;
            return out;
        }
        out.data_available = true;
        out.rtp = Some(inner.rtp.clone());
        let outcomes = self.outcomes.lock().unwrap_or_else(|e| e.into_inner());
        let mut feedback = Vec::with_capacity(inner.feedback.len());
        for (i, row) in inner.feedback.iter().enumerate() {
            let mut copy = row.clone();
            if let Some(outcome) = outcomes.get(i).copied().flatten() {
                copy.end_us = Some(outcome.ended_us);
                copy.write_ok = Some(outcome.ok);
                copy.write_bytes = Some(outcome.bytes);
            }
            if copy.write_ok != Some(true) {
                out.complete = false;
            }
            feedback.push(copy);
        }
        if inner.rtp.is_empty() || feedback.is_empty() {
            out.complete = false;
        }
        out.feedback = Some(feedback);
        out
    }
}

fn add_read_stage_locked(d: &mut ReadStageState, dropped: &AtomicU64, row: StreamTimingReadStage) {
    let max_us = duration_micros(UPSTREAM_TIMING_DURATION);
    if row.start_us < 0 || row.end_us < row.start_us || row.end_us > max_us {
        dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Ok(elapsed) = noxa_safecast::i64_to_u64(row.end_us - row.start_us) else {
        dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let total = if row.kind == "between_reads" {
        &mut d.data.between_reads
    } else {
        &mut d.data.read_rtp
    };
    total.count += 1;
    total.total_us += elapsed;
    total.max_us = total.max_us.max(elapsed);
    let threshold_us = (UPSTREAM_READ_STAGE_THRESHOLD / MICROSECOND) as u64;
    if elapsed < threshold_us && row.result != "error" && row.result != "timeout" {
        return;
    }
    if let Some(ref mut rows) = d.data.rows {
        if rows.len() == UPSTREAM_READ_STAGE_ROWS {
            d.data.omitted_rows += 1;
            return;
        }
        rows.push(row);
    }
}

fn read_stage_snapshot_locked(
    inner: &SessionInner,
    started: Time,
    dropped: &AtomicU64,
    include_rows: bool,
) -> Option<StreamTimingReadStages> {
    let d = inner.read_stages.as_ref()?;
    let mut out = d.data.clone();
    out.dropped_updates = dropped.load(Ordering::Relaxed);
    out.rows = None;
    if include_rows {
        out.rows = Some(d.data.rows.clone().unwrap_or_default());
        out.boundary_omitted = d.has_open && d.open_dropped != out.dropped_updates;
        if d.has_open && !out.boundary_omitted && !inner.ended.is_zero() {
            let mut row = d.open.clone();
            row.end_us = duration_micros(inner.ended.sub(started))
                .min(duration_micros(UPSTREAM_TIMING_DURATION));
            row.result = "capture_boundary".to_owned();
            row.clipped = true;
            if row.end_us >= row.start_us {
                out.boundary = Some(row);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn read_stage_contention_increments_dropped_updates_and_omits_boundary() {
        let base = Time::from_unix(1_700_000_000, 0);
        let session = UpstreamTimingSession::new(
            StreamTimingRequest {
                route: StreamRouteRequest {
                    ssrc: 42,
                    ..StreamRouteRequest::default()
                },
                ..StreamTimingRequest::default()
            },
            base,
            true,
        );
        let mut h = RtpHeader {
            version: 2,
            ssrc: 42,
            sequence_number: 1,
            ..RtpHeader::default()
        };
        h.set_extension(3, vec![0x00, 0x01]).unwrap();
        session.record_rtp(&h, 3, base.add(5 * MILLISECOND));
        let fb = TwccFeedback {
            sender_ssrc: 10,
            media_ssrc: 42,
            base_sequence_number: 1,
            packet_status_count: 1,
            reference_time: 1,
            fb_pkt_count: 1,
            packet_chunks: vec![TwccChunk::RunLength {
                chunk_type: 0,
                packet_status_symbol: 1,
                run_length: 1,
            }],
            recv_deltas: vec![Some(TwccRecvDelta {
                kind: 1,
                delta_us: 250,
            })],
        };
        let idxs = session.begin_feedback(&[fb], base.add(6 * MILLISECOND));
        session.end_feedback(&idxs, 28, true, base.add(7 * MILLISECOND));
        session.begin_read_stage(1, "ordinary", Time::default(), base.add(8 * MILLISECOND));

        // Hold inner lock to deterministically induce contention on read-stage updates.
        {
            let _held = session.inner.lock().unwrap();
            session.end_read_stage(
                1,
                "ordinary",
                base.add(8 * MILLISECOND),
                base.add(35 * MILLISECOND),
                "packet",
            );
            session.begin_read_stage(
                2,
                "ordinary",
                base.add(35 * MILLISECOND),
                base.add(40 * MILLISECOND),
            );
            session.finish_read_stage(
                2,
                base.add(40 * MILLISECOND),
                "closed",
                base.add(45 * MILLISECOND),
            );
        }

        session.stop("complete", base.add(50 * MILLISECOND));
        let snap = session.snapshot(base.add(60 * MILLISECOND));
        assert!(snap.settled);
        assert!(!snap.complete);
        let rs = snap.read_stages.as_ref().unwrap();
        assert_eq!(rs.dropped_updates, 3);
        assert!(rs.boundary_omitted);
        assert!(rs.boundary.is_none());
    }

    #[test]
    fn end_feedback_does_not_block_on_inner_and_record_rtp_validates_before_trylock() {
        let base = Time::from_unix(1_700_000_000, 0);
        let session = Arc::new(UpstreamTimingSession::new(
            StreamTimingRequest {
                route: StreamRouteRequest {
                    ssrc: 42,
                    ..StreamRouteRequest::default()
                },
                ..StreamTimingRequest::default()
            },
            base,
            false,
        ));
        let fb = TwccFeedback {
            sender_ssrc: 10,
            media_ssrc: 42,
            base_sequence_number: 1,
            packet_status_count: 1,
            reference_time: 1,
            fb_pkt_count: 1,
            packet_chunks: vec![TwccChunk::RunLength {
                chunk_type: 0,
                packet_status_symbol: 1,
                run_length: 1,
            }],
            recv_deltas: vec![Some(TwccRecvDelta {
                kind: 1,
                delta_us: 250,
            })],
        };
        let idxs = session.begin_feedback(&[fb], base.add(5 * MILLISECOND));

        // While inner lock is held, end_feedback completes without deadlocking/blocking.
        let held = session.inner.lock().unwrap();
        session.end_feedback(&idxs, 28, true, base.add(10 * MILLISECOND));
        assert_eq!(session.pending_reports.load(Ordering::Relaxed), 0);

        // Spawn a thread sending a wrong-SSRC RTP packet while inner is held:
        // it must validate SSRC before try_lock() and block in stop("ssrc_changed")
        // rather than silently dropping under contention.
        let s2 = Arc::clone(&session);
        let handle = thread::spawn(move || {
            let mut wrong = RtpHeader {
                version: 2,
                ssrc: 99,
                sequence_number: 1,
                ..RtpHeader::default()
            };
            wrong.set_extension(3, vec![0x00, 0x01]).unwrap();
            s2.record_rtp(&wrong, 3, base.add(12 * MILLISECOND));
        });
        drop(held);
        handle.join().unwrap();

        let snap = session.snapshot(base.add(20 * MILLISECOND));
        assert_eq!(snap.reason, "ssrc_changed");
        assert!(!snap.contended);
        assert_eq!(snap.dropped_rtp, 0);
    }
}
