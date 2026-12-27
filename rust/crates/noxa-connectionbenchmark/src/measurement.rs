//! Bounded RTP round-trip, arrival-gap and send-lateness measurement
//! reconciliation (port of `internal/connectionbenchmark/measurement.go`).

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

fn serialize_go_f64<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.is_finite()
        && v.fract() == 0.0
        && *v >= -9_007_199_254_740_992.0
        && *v <= 9_007_199_254_740_992.0
    {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

/// Timing reports milliseconds, measured with a monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Timing {
    #[serde(rename = "p50_ms", serialize_with = "serialize_go_f64")]
    pub p50: f64,
    #[serde(rename = "p95_ms", serialize_with = "serialize_go_f64")]
    pub p95: f64,
    #[serde(rename = "max_ms", serialize_with = "serialize_go_f64")]
    pub max: f64,
}

/// Bounded numeric measurements of a benchmark run; never carries RTP payloads
/// or network addresses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub duration_seconds: i64,
    pub interval_ms: i64,
    pub drain_seconds: i64,
    pub sent: i64,
    pub returned: i64,
    pub unreturned: i64,
    pub duplicates: i64,
    pub reordered: i64,
    pub round_trip: Option<Timing>,
    pub arrival_gap: Option<Timing>,
    pub send_lateness: Option<Timing>,
    pub protocol: String,
    pub candidate_type: String,
    pub server_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PacketKey {
    sequence: u16,
    timestamp: u32,
}

#[derive(Debug, Clone, Copy)]
struct PacketSent {
    at_nanos: i64,
    ordinal: i64,
    returned: bool,
}

struct State {
    sent: HashMap<PacketKey, PacketSent>,
    rtt: Vec<f64>,
    gaps: Vec<f64>,
    lateness: Vec<f64>,
    last_received_nanos: Option<i64>,
    highest_ordinal: i64,
    duplicates: i64,
    reordered: i64,
}

/// Thread-safe reconciliation of sent synthetic RTP packets against echoed
/// arrivals.
pub struct Measurement {
    state: Mutex<State>,
}

impl Default for Measurement {
    fn default() -> Self {
        Self::new()
    }
}

impl Measurement {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                sent: HashMap::new(),
                rtt: Vec::new(),
                gaps: Vec::new(),
                lateness: Vec::new(),
                last_received_nanos: None,
                highest_ordinal: -1,
                duplicates: 0,
                reordered: 0,
            }),
        }
    }

    /// Records a sent synthetic RTP packet at `at_nanos` (monotonic
    /// nanoseconds) with scheduling delay `late_nanos`. Capped at 1000 packets.
    pub fn sent_packet(&self, sequence: u16, timestamp: u32, at_nanos: i64, late_nanos: i64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.sent.len() >= 1000 {
            return;
        }
        let ordinal = st.sent.len() as i64;
        st.sent.insert(
            PacketKey {
                sequence,
                timestamp,
            },
            PacketSent {
                at_nanos,
                ordinal,
                returned: false,
            },
        );
        st.lateness.push(late_nanos.max(0) as f64 / 1_000_000.0);
    }

    /// Records a received echo packet at `at_nanos`.
    pub fn received_packet(&self, sequence: u16, timestamp: u32, at_nanos: i64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = PacketKey {
            sequence,
            timestamp,
        };
        let Some(entry) = st.sent.get_mut(&key) else {
            return;
        };
        if at_nanos < entry.at_nanos {
            return;
        }
        if entry.returned {
            st.duplicates += 1;
            return;
        }
        entry.returned = true;
        let sent_at = entry.at_nanos;
        let ordinal = entry.ordinal;

        if ordinal < st.highest_ordinal {
            st.reordered += 1;
        }
        st.highest_ordinal = st.highest_ordinal.max(ordinal);
        let rtt_nanos = i128::from(at_nanos) - i128::from(sent_at);
        st.rtt.push(rtt_nanos as f64 / 1_000_000.0);
        if let Some(last) = st.last_received_nanos {
            let gap_nanos = (i128::from(at_nanos) - i128::from(last)).max(0);
            st.gaps.push(gap_nanos as f64 / 1_000_000.0);
        }
        st.last_received_nanos = Some(at_nanos);
    }

    /// Produces the bounded summary of all recorded packets.
    #[must_use]
    pub fn summary(&self) -> BenchmarkResult {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let sent = st.sent.len() as i64;
        let returned = st.rtt.len() as i64;
        BenchmarkResult {
            duration_seconds: 20,
            interval_ms: 20,
            drain_seconds: 2,
            sent,
            returned,
            unreturned: sent - returned,
            duplicates: st.duplicates,
            reordered: st.reordered,
            round_trip: timing(&st.rtt),
            arrival_gap: timing(&st.gaps),
            send_lateness: timing(&st.lateness),
            protocol: String::new(),
            candidate_type: String::new(),
            server_version: String::new(),
        }
    }
}

/// Computes rounded p50 / p95 / max milliseconds matching Go's `timing()`.
#[must_use]
pub fn timing(samples: &[f64]) -> Option<Timing> {
    if samples.is_empty() {
        return None;
    }
    let mut values = samples.to_vec();
    values.sort_by(f64::total_cmp);
    let percentile = |f: f64| -> f64 {
        let idx = ((values.len() as f64 * f).ceil() as isize - 1).max(0) as usize;
        (values[idx] * 100.0).round() / 100.0
    };
    Some(Timing {
        p50: percentile(0.5),
        p95: percentile(0.95),
        max: percentile(1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extreme_i64_timestamps_do_not_overflow() {
        let m = Measurement::new();
        m.sent_packet(1, 100, i64::MIN, i64::MIN);
        m.sent_packet(2, 200, i64::MIN + 1_000_000, 0);
        m.received_packet(1, 100, i64::MIN + 5_000_000);
        m.received_packet(2, 200, i64::MAX);
        let summary = m.summary();
        assert_eq!(summary.returned, 2);
        assert!(summary.round_trip.is_some());
        assert!(summary.arrival_gap.is_some());
        assert!(summary.round_trip.unwrap().max.is_finite());
        assert!(summary.arrival_gap.unwrap().max.is_finite());
    }
}
