//! Capture-time NTP/SR timing preservation, egress timing generations, RTT
//! measurement from reception reports, and server-clock fallback
//! (`media_timing.go`).

use std::collections::HashMap;
use std::sync::Mutex;

use noxa_gocompat_time::Time;

use crate::rtp::{MILLISECOND, ReceptionReport, RtpHeader, SECOND, SenderReport};

/// Default RTCP Sender Report cadence (`media_timing.go`).
pub const SENDER_REPORT_INTERVAL: i64 = SECOND;
/// Maximum age of a publisher SR mapping before server-clock fallback.
pub const SOURCE_TIMING_MAX_AGE: i64 = 15 * SECOND;
/// Idle threshold after which SRs stop (RFC 3550 §6.4).
pub const SENDER_REPORT_IDLE: i64 = 3 * SECOND;
/// Holdoff before emitting the first SR of a discontinuous timing generation.
pub const TIMING_GENERATION_HOLDOFF: i64 = 300 * MILLISECOND;
/// Tolerance within which two outbound RTP->NTP mappings are treated as equal.
pub const TIMING_PRESERVE_TOLERANCE: i64 = 2 * MILLISECOND;
/// Maximum forward timestamp step permitted for a mapping-preserving switch.
pub const TIMING_PRESERVE_MAX_STEP: u32 = 1 << 30;
/// Ring size of emitted SRs kept for RTT measurement.
pub const SENT_REPORT_HISTORY: usize = 16;
/// Seconds from 1900 (NTP epoch) to 1970 (Unix epoch).
pub const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;

/// Converts a signed difference of 64-bit NTP timestamps into nanoseconds
/// (`media_timing.go:ntpDuration`).
pub fn ntp_duration(a: u64, b: u64) -> i64 {
    let diff = a.wrapping_sub(b) as i64;
    let seconds = diff >> 32;
    let fraction = (diff as u64) & 0xffff_ffff;
    seconds
        .wrapping_mul(SECOND)
        .wrapping_add(((fraction * (SECOND as u64)) >> 32) as i64)
}

/// Adds a signed duration in nanoseconds to a 64-bit NTP timestamp
/// (`media_timing.go:ntpAdd`).
pub fn ntp_add(ntp: u64, d: i64) -> u64 {
    let negative = d < 0;
    let magnitude = if negative {
        (-(d + 1)) as u64 + 1
    } else {
        (d as u64) & 0x7fff_ffff_ffff_ffff
    };
    let sec = SECOND as u64;
    let seconds = magnitude / sec;
    let fraction = ((magnitude % sec) << 32) / sec;
    let delta = (seconds << 32).wrapping_add(fraction);
    if negative {
        ntp.wrapping_sub(delta)
    } else {
        ntp.wrapping_add(delta)
    }
}

/// Converts a signed nanosecond duration into RTP clock ticks, rounding to the
/// nearest tick (`media_timing.go:rtpTicks`).
pub fn rtp_ticks(d: i64, clock_rate: u32) -> i64 {
    let sec = d / SECOND;
    let rem = d % SECOND;
    let rate = i64::from(clock_rate);
    let scaled = rem.wrapping_mul(rate);
    let half = SECOND / 2;
    if scaled < 0 {
        sec.wrapping_mul(rate)
            .wrapping_add(scaled.wrapping_sub(half) / SECOND)
    } else {
        sec.wrapping_mul(rate)
            .wrapping_add(scaled.wrapping_add(half) / SECOND)
    }
}

/// Converts signed RTP ticks into nanoseconds (`media_timing.go:rtpDuration`).
pub fn rtp_duration(ticks: i32, clock_rate: u32) -> i64 {
    if clock_rate == 0 {
        return 0;
    }
    i64::from(ticks) * SECOND / i64::from(clock_rate)
}

/// Converts a server wall-clock [`Time`] into a 64-bit NTP timestamp
/// (`media_timing.go:serverNTP`).
pub fn server_ntp(now: Time) -> u64 {
    ntp_add(NTP_EPOCH_OFFSET << 32, now.unix_nano())
}

/// Builds a default server-clock Sender Report (`media_timing.go:serverClockReport`).
pub fn server_clock_report(
    ssrc: u32,
    last_rtp: u32,
    last_sent: Time,
    clock_rate: u32,
    packets: u32,
    octets: u32,
    now: Time,
) -> SenderReport {
    SenderReport {
        ssrc,
        ntp_time: server_ntp(now),
        rtp_time: last_rtp
            .wrapping_add((rtp_ticks(now.sub(last_sent), clock_rate) & 0xffff_ffff) as u32),
        packet_count: packets,
        octet_count: octets,
    }
}

/// One publisher Sender Report pairing RTP and NTP capture instants
/// (`media_timing.go:sourceTimingMapping`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceTimingMapping {
    pub ntp: u64,
    pub rtp: u32,
    pub clock_rate: u32,
    pub received_at: Time,
}

impl SourceTimingMapping {
    /// Returns the publisher NTP capture time of an RTP timestamp.
    pub fn capture_time(self, ts: u32) -> u64 {
        let delta = ts.wrapping_sub(self.rtp) as i32;
        ntp_add(self.ntp, rtp_duration(delta, self.clock_rate))
    }

    /// Returns the source RTP timestamp corresponding to a publisher NTP time.
    pub fn timestamp_at(self, ntp: u64) -> u32 {
        self.rtp.wrapping_add(
            (rtp_ticks(ntp_duration(ntp, self.ntp), self.clock_rate) & 0xffff_ffff) as u32,
        )
    }
}

#[derive(Debug, Clone)]
struct SourceTimingEntry {
    owner: u64,
    mapping: SourceTimingMapping,
    known: bool,
}

/// Thread-safe table holding the latest publisher SR per `(publisher, ssrc)`
/// (`media_timing.go:sourceTimingTable`).
///
/// Owners are identified by an opaque non-zero `u64` token (replacing Go's
/// `any` pointer identity).
#[derive(Debug, Default)]
pub struct SourceTimingTable {
    entries: Mutex<HashMap<(String, u32), SourceTimingEntry>>,
}

impl SourceTimingTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds `(publisher, ssrc)` to `owner`. Ignores zero `ssrc` or `owner`.
    pub fn bind(&self, publisher: &str, ssrc: u32, owner: u64) {
        if ssrc == 0 || owner == 0 {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(
            (publisher.to_owned(), ssrc),
            SourceTimingEntry {
                owner,
                mapping: SourceTimingMapping::default(),
                known: false,
            },
        );
    }

    /// Records a Sender Report that arrived on the connection `owner`, which
    /// takes the source over from an earlier connection.
    pub fn observe_from(
        &self,
        publisher: &str,
        owner: u64,
        report: &SenderReport,
        clock_rate: u32,
        now: Time,
    ) {
        let bound = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(publisher.to_owned(), report.ssrc))
            .is_some_and(|entry| entry.owner == owner);
        if !bound {
            self.bind(publisher, report.ssrc, owner);
        }
        self.observe(publisher, owner, report, clock_rate, now);
    }

    /// Unbinds `(publisher, ssrc)` only if currently owned by `owner`.
    pub fn unbind(&self, publisher: &str, ssrc: u32, owner: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let key = (publisher.to_owned(), ssrc);
        if entries.get(&key).is_some_and(|e| e.owner == owner) {
            entries.remove(&key);
        }
    }

    /// Removes what `publisher` reported on the connection `owner`.
    pub fn forget_connection(&self, publisher: &str, owner: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(p, _), entry| p != publisher || entry.owner != owner);
    }

    /// Removes all entries belonging to `publisher`.
    pub fn forget_publisher(&self, publisher: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(p, _), _| p != publisher);
    }

    /// Records a publisher Sender Report for its bound owner.
    pub fn observe(
        &self,
        publisher: &str,
        owner: u64,
        report: &SenderReport,
        clock_rate: u32,
        now: Time,
    ) -> bool {
        if report.ntp_time == 0 || clock_rate == 0 {
            return false;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = entries.get_mut(&(publisher.to_owned(), report.ssrc)) else {
            return false;
        };
        if entry.owner != owner {
            return false;
        }
        if entry.known
            && (report.ntp_time.wrapping_sub(entry.mapping.ntp) as i64) <= 0
            && (report.rtp_time.wrapping_sub(entry.mapping.rtp) as i32) <= 0
        {
            return false;
        }
        entry.mapping = SourceTimingMapping {
            ntp: report.ntp_time,
            rtp: report.rtp_time,
            clock_rate,
            received_at: now,
        };
        entry.known = true;
        true
    }

    /// Returns the latest fresh mapping for `(publisher, ssrc)`.
    pub fn mapping(&self, publisher: &str, ssrc: u32, now: Time) -> Option<SourceTimingMapping> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.get(&(publisher.to_owned(), ssrc))?;
        if !entry.known {
            return None;
        }
        let age = now.sub(entry.mapping.received_at);
        if !(0..=SOURCE_TIMING_MAX_AGE).contains(&age) {
            return None;
        }
        Some(entry.mapping)
    }

    /// Computes the outbound timestamp offset preserving RTP->capture-time
    /// mapping across a switch from `old_ssrc` to `new_ssrc`.
    pub fn preserving_offset(
        &self,
        publisher: &str,
        old_ssrc: u32,
        old_offset: u32,
        new_ssrc: u32,
        new_timestamp: u32,
        now: Time,
    ) -> Option<u32> {
        if old_ssrc == new_ssrc {
            return Some(old_offset);
        }
        let previous = self.mapping(publisher, old_ssrc, now)?;
        let next = self.mapping(publisher, new_ssrc, now)?;
        if next.clock_rate != previous.clock_rate {
            return None;
        }
        let capture = next.capture_time(new_timestamp);
        let out = previous.timestamp_at(capture).wrapping_add(old_offset);
        Some(out.wrapping_sub(new_timestamp))
    }

    /// Reports whether two `(source_ssrc, offset)` pairs describe the same
    /// outbound RTP->NTP mapping within [`TIMING_PRESERVE_TOLERANCE`].
    pub fn output_mappings_equal(
        &self,
        publisher: &str,
        ssrc_a: u32,
        offset_a: u32,
        ssrc_b: u32,
        offset_b: u32,
        now: Time,
    ) -> bool {
        if ssrc_a == ssrc_b {
            return offset_a == offset_b;
        }
        let Some(a) = self.mapping(publisher, ssrc_a, now) else {
            return false;
        };
        let Some(b) = self.mapping(publisher, ssrc_b, now) else {
            return false;
        };
        if a.clock_rate != b.clock_rate {
            return false;
        }
        let ta = a.rtp.wrapping_add(offset_a);
        let tb = b.timestamp_at(a.ntp).wrapping_add(offset_b);
        let diff = rtp_duration(ta.wrapping_sub(tb) as i32, a.clock_rate);
        (-TIMING_PRESERVE_TOLERANCE..=TIMING_PRESERVE_TOLERANCE).contains(&diff)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SentSenderReport {
    lsr: u32,
    at: Time,
}

#[derive(Debug, Default)]
struct EgressTimingInner {
    seen: bool,
    ssrc: u32,
    publisher: String,
    source_ssrc: u32,
    offset: u32,
    generation: u64,
    generation_at: Time,
    last_sent: Time,
    last_rtp: u32,
    packets: u32,
    octets: u32,
    revision: u64,
    last_ntp: u64,
    reports: [SentSenderReport; SENT_REPORT_HISTORY],
    next_report: usize,
    rtt: i64,
    rtt_at: Time,
    server_clock: bool,
    reported: bool,
}

/// Immutable snapshot of [`EgressTiming`] for SR computation (`media_timing.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressTimingSnapshot {
    pub ssrc: u32,
    pub source_ssrc: u32,
    pub offset: u32,
    pub generation: u64,
    pub packets: u32,
    pub octets: u32,
    pub last_ntp: u64,
    pub last_rtp: u32,
    pub last_sent: Time,
    pub revision: u64,
    pub publisher: String,
    pub holdoff: bool,
}

/// Outbound stream record of actually sent primary packets, timing generations,
/// SR commits, and reception-report RTT (`media_timing.go:egressTiming`).
#[derive(Debug, Default)]
pub struct EgressTiming {
    inner: Mutex<EgressTimingInner>,
}

impl EgressTiming {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one primary packet actually written to the transport.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_sent(
        &self,
        header: &RtpHeader,
        payload_size: usize,
        publisher: &str,
        timing_ssrc: u32,
        timing_timestamp: u32,
        video_revision: u64,
        source_timing: Option<&SourceTimingTable>,
        now: Time,
    ) {
        if timing_ssrc == 0 {
            return;
        }
        let offset = header.timestamp.wrapping_sub(timing_timestamp);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.packets = inner.packets.wrapping_add(1);
        inner.octets = inner.octets.wrapping_add(payload_size as u32);
        inner.last_sent = now;
        inner.last_rtp = header.timestamp;
        inner.revision = video_revision;
        if inner.seen
            && inner.ssrc == header.ssrc
            && inner.publisher == publisher
            && inner.source_ssrc == timing_ssrc
            && inner.offset == offset
        {
            return;
        }
        let mut continuous = false;
        if inner.seen
            && inner.ssrc == header.ssrc
            && inner.publisher == publisher
            && let Some(table) = source_timing
        {
            continuous = table.output_mappings_equal(
                &inner.publisher,
                inner.source_ssrc,
                inner.offset,
                timing_ssrc,
                offset,
                now,
            );
        }
        inner.ssrc = header.ssrc;
        inner.publisher = publisher.to_owned();
        inner.source_ssrc = timing_ssrc;
        inner.offset = offset;
        if !continuous {
            inner.generation += 1;
            inner.generation_at = now;
        }
        inner.seen = true;
    }

    /// Returns the current timing generation number.
    pub fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Snapshots active egress timing state when not idle past
    /// [`SENDER_REPORT_IDLE`].
    pub fn snapshot(&self, now: Time) -> Option<EgressTimingSnapshot> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.seen || now.sub(inner.last_sent) > SENDER_REPORT_IDLE {
            return None;
        }
        Some(EgressTimingSnapshot {
            ssrc: inner.ssrc,
            source_ssrc: inner.source_ssrc,
            offset: inner.offset,
            generation: inner.generation,
            packets: inner.packets,
            octets: inner.octets,
            last_ntp: inner.last_ntp,
            last_rtp: inner.last_rtp,
            last_sent: inner.last_sent,
            revision: inner.revision,
            publisher: inner.publisher.clone(),
            holdoff: inner.generation > 1
                && now.sub(inner.generation_at) < TIMING_GENERATION_HOLDOFF,
        })
    }

    /// Selects the clock domain (`server_clock = true` for fallback) and
    /// returns the active generation if not held off.
    pub fn select_clock(&self, server_clock: bool, now: Time) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.seen {
            return None;
        }
        if inner.server_clock != server_clock {
            inner.server_clock = server_clock;
            if inner.reported {
                inner.reported = false;
                inner.generation += 1;
                inner.generation_at = now;
            }
        }
        if inner.generation > 1 && now.sub(inner.generation_at) < TIMING_GENERATION_HOLDOFF {
            return None;
        }
        Some(inner.generation)
    }

    /// Computes this stream's next Sender Report from `source_timing` (or
    /// server-clock fallback when no fresh matching mapping exists).
    pub fn build_sender_report(
        &self,
        source_timing: &SourceTimingTable,
        clock_rate: u32,
        now: Time,
    ) -> Option<(SenderReport, u64)> {
        let snapshot = self.snapshot(now)?;
        if snapshot.holdoff {
            return None;
        }
        let mapping = source_timing
            .mapping(&snapshot.publisher, snapshot.source_ssrc, now)
            .filter(|m| m.clock_rate == clock_rate);
        let generation = self.select_clock(mapping.is_none(), now)?;
        match mapping {
            None => Some((
                server_clock_report(
                    snapshot.ssrc,
                    snapshot.last_rtp,
                    snapshot.last_sent,
                    clock_rate,
                    snapshot.packets,
                    snapshot.octets,
                    now,
                ),
                generation,
            )),
            Some(m) => {
                let elapsed = now.sub(m.received_at);
                let report = SenderReport {
                    ssrc: snapshot.ssrc,
                    ntp_time: ntp_add(m.ntp, elapsed),
                    rtp_time: m
                        .rtp
                        .wrapping_add(snapshot.offset)
                        .wrapping_add((rtp_ticks(elapsed, clock_rate) & 0xffff_ffff) as u32),
                    packet_count: snapshot.packets,
                    octet_count: snapshot.octets,
                };
                Some((report, generation))
            }
        }
    }

    /// Verifies `generation` is still current and commits `report` for RTT
    /// tracking (`media_timing.go:commitReport`).
    pub fn commit_report(&self, report: &SenderReport, generation: u64, now: Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.seen || inner.generation != generation || inner.ssrc != report.ssrc {
            return false;
        }
        if report.ntp_time == inner.last_ntp {
            return false;
        }
        inner.last_ntp = report.ntp_time;
        inner.reported = true;
        let idx = inner.next_report;
        inner.reports[idx] = SentSenderReport {
            lsr: ((report.ntp_time >> 16) & 0xffff_ffff) as u32,
            at: now,
        };
        inner.next_report = (idx + 1) % SENT_REPORT_HISTORY;
        true
    }

    /// Measures RTT from a receiver's reception report against the server's
    /// recorded send time of the referenced SR (`observeReception`).
    pub fn observe_reception(&self, report: &ReceptionReport, now: Time) {
        if report.last_sender_report == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for sent in inner.reports {
            if sent.lsr != report.last_sender_report || sent.at.is_zero() {
                continue;
            }
            let delay = ((u64::from(report.delay) * (SECOND as u64)) >> 16) as i64;
            let rtt = now.sub(sent.at).saturating_sub(delay).max(0);
            inner.rtt = rtt;
            inner.rtt_at = now;
            return;
        }
    }

    /// Returns `(rtt_ns, measured_at)` from the latest reception report.
    pub fn round_trip(&self) -> (i64, Time) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.rtt, inner.rtt_at)
    }
}

#[derive(Debug, Default)]
struct LocalSendStatsInner {
    seen: bool,
    last_rtp: u32,
    last_sent: Time,
    packets: u32,
    octets: u32,
}

/// Records sent packets on non-egress-managed local streams for server-clock
/// Sender Reports (`media_timing.go:localSendStats`).
#[derive(Debug, Default)]
pub struct LocalSendStats {
    inner: Mutex<LocalSendStatsInner>,
}

impl LocalSendStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&self, header: &RtpHeader, payload_size: usize, now: Time) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.seen = true;
        inner.last_rtp = header.timestamp;
        inner.last_sent = now;
        inner.packets = inner.packets.wrapping_add(1);
        inner.octets = inner.octets.wrapping_add(payload_size as u32);
    }

    pub fn report(&self, ssrc: u32, clock_rate: u32, now: Time) -> Option<SenderReport> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.seen || clock_rate == 0 || now.sub(inner.last_sent) > SENDER_REPORT_IDLE {
            return None;
        }
        Some(server_clock_report(
            ssrc,
            inner.last_rtp,
            inner.last_sent,
            clock_rate,
            inner.packets,
            inner.octets,
            now,
        ))
    }
}
