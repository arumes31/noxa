//! Transport figures for the latency display and the diagnostics window.

use std::collections::BTreeMap;
use std::time::Instant;

use rtc::peer_connection::transport::RTCIceCandidateType;
use rtc::statistics::report::{RTCStatsReport, RTCStatsReportEntry};
use serde::Serialize;

use crate::crypto::Slot;

/// One received publication.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackStats {
    pub client: String,
    pub slot: Option<Slot>,
    pub ssrc: u32,
    pub packets_received: u64,
    pub packets_lost: i64,
    pub jitter_ms: f64,
    /// Bits per second since the last reading.
    pub bitrate: u64,
}

/// A reading of one connection. Rates cover the time since the last reading.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportStats {
    /// `None` until a round trip was measured.
    pub rtt_ms: Option<f64>,
    /// The worst jitter of any received track.
    pub jitter_ms: f64,
    /// Received packets that were lost, 0 to 1.
    pub loss_in: f64,
    /// Our packets that the far side lost, 0 to 1.
    pub loss_out: f64,
    /// The same for the microphone alone; `None` until the far side reported.
    pub mic_loss_out: Option<f64>,
    /// `None` until two readings give a rate.
    pub bitrate_in: Option<u64>,
    pub bitrate_out: Option<u64>,
    pub available_outgoing_bitrate: u64,
    /// "host", "srflx", "prflx" or "relay"; empty without a path.
    pub local_candidate: String,
    pub remote_candidate: String,
    pub tracks: Vec<TrackStats>,
    /// Frames that were not played, by reason.
    pub dropped_frames: BTreeMap<String, u64>,
}

impl TransportStats {
    pub fn relayed(&self) -> bool {
        self.local_candidate == "relay" || self.remote_candidate == "relay"
    }
}

#[derive(Default)]
pub(crate) struct Meter {
    last: Option<Instant>,
    sent: u64,
    received: u64,
    lost: i64,
    packets: u64,
    bytes: BTreeMap<u32, u64>,
}

fn candidate_name(kind: RTCIceCandidateType) -> &'static str {
    match kind {
        RTCIceCandidateType::Host => "host",
        RTCIceCandidateType::Srflx => "srflx",
        RTCIceCandidateType::Prflx => "prflx",
        RTCIceCandidateType::Relay => "relay",
        _ => "",
    }
}

fn milliseconds(seconds: f64) -> Option<f64> {
    (seconds.is_finite() && seconds > 0.0).then_some(seconds * 1000.0)
}

impl Meter {
    pub(crate) fn read(
        &mut self,
        report: &RTCStatsReport,
        mic: Option<u32>,
        now: Instant,
    ) -> TransportStats {
        let mut out = TransportStats::default();
        let seconds = self
            .last
            .replace(now)
            .map(|at| now.saturating_duration_since(at).as_secs_f64())
            .filter(|s| *s > 0.0);
        let rate = |bytes: u64| seconds.map(|s| (bytes as f64 * 8.0 / s) as u64);
        if let Some(transport) = report.transport() {
            let (sent, received) = (transport.bytes_sent, transport.bytes_received);
            out.bitrate_out = rate(sent.saturating_sub(self.sent));
            out.bitrate_in = rate(received.saturating_sub(self.received));
            (self.sent, self.received) = (sent, received);
            if let Some(RTCStatsReportEntry::IceCandidatePair(pair)) =
                report.get(&transport.selected_candidate_pair_id)
            {
                out.rtt_ms = milliseconds(pair.current_round_trip_time);
                for (id, name) in [
                    (&pair.local_candidate_id, &mut out.local_candidate),
                    (&pair.remote_candidate_id, &mut out.remote_candidate),
                ] {
                    if let Some(
                        RTCStatsReportEntry::LocalCandidate(c)
                        | RTCStatsReportEntry::RemoteCandidate(c),
                    ) = report.get(id)
                    {
                        *name = candidate_name(c.candidate_type).to_owned();
                    }
                }
            }
        }
        let (mut lost, mut packets, mut bytes) = (0, 0, BTreeMap::new());
        for entry in report.iter() {
            match entry {
                RTCStatsReportEntry::InboundRtp(s) => {
                    let received = &s.received_rtp_stream_stats;
                    let ssrc = received.rtp_stream_stats.ssrc;
                    lost += received.packets_lost.max(0);
                    packets += received.packets_received;
                    bytes.insert(ssrc, s.bytes_received);
                    let before = self.bytes.get(&ssrc).copied().unwrap_or(s.bytes_received);
                    out.tracks.push(TrackStats {
                        ssrc,
                        packets_received: received.packets_received,
                        packets_lost: received.packets_lost,
                        jitter_ms: received.jitter,
                        bitrate: rate(s.bytes_received.saturating_sub(before)).unwrap_or(0),
                        ..TrackStats::default()
                    });
                }
                RTCStatsReportEntry::RemoteInboundRtp(s) => {
                    if s.fraction_lost.is_finite() {
                        let lost = s.fraction_lost.clamp(0.0, 1.0);
                        out.loss_out = out.loss_out.max(lost);
                        let ssrc = s.received_rtp_stream_stats.rtp_stream_stats.ssrc;
                        // The entry exists before the first report arrives.
                        if mic == Some(ssrc) && s.round_trip_time_measurements > 0 {
                            out.mic_loss_out = Some(lost);
                        }
                    }
                    out.rtt_ms = out.rtt_ms.or_else(|| milliseconds(s.round_trip_time));
                }
                _ => {}
            }
        }
        let new_lost = (lost - self.lost).max(0) as f64;
        let new_packets = packets.saturating_sub(self.packets) as f64;
        if new_lost + new_packets > 0.0 {
            out.loss_in = new_lost / (new_lost + new_packets);
        }
        (self.lost, self.packets, self.bytes) = (lost, packets, bytes);
        out
    }
}
