//! What a peer sends back about the video it receives: counters for the
//! operator and the hook of a timing capture (`upstream_feedback.go`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use noxa_gocompat_time::Time;
use noxa_netproto::{VideoUpstreamFeedbackDiagnostics, VideoUpstreamTwccDispatchDiagnostics};

use crate::rtp::{MICROSECOND, MILLISECOND, RtpHeader, unix_milli};
use crate::upstream_timing_diagnostic::{TwccFeedback, UpstreamTimingSession};

/// Writes whose start is remembered; more at once are only counted.
const FEEDBACK_SLOTS: usize = 16;

/// How one report left the server, or why it did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeedbackOutcome {
    Written(usize),
    Failed,
    QueueFull,
    Expired,
}

struct PendingWrite {
    at: Time,
    capture: Option<(Arc<UpstreamTimingSession>, Vec<usize>)>,
}

struct FeedbackState {
    started: Time,
    counters: VideoUpstreamFeedbackDiagnostics,
    dispatch: VideoUpstreamTwccDispatchDiagnostics,
    last_attempt: Option<Time>,
    /// Reports handed to the transport and not yet written, oldest first.
    pending: VecDeque<PendingWrite>,
}

/// Observes the transport-wide feedback of one peer.
pub(crate) struct UpstreamFeedback {
    timing: Mutex<Option<Arc<UpstreamTimingSession>>>,
    state: Mutex<FeedbackState>,
}

fn micros(ns: i64) -> u64 {
    noxa_safecast::i64_to_u64((ns / MICROSECOND).max(0)).unwrap_or(0)
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl UpstreamFeedback {
    pub(crate) fn new(started: Time) -> Self {
        Self {
            timing: Mutex::new(None),
            state: Mutex::new(FeedbackState {
                started,
                counters: VideoUpstreamFeedbackDiagnostics::default(),
                dispatch: VideoUpstreamTwccDispatchDiagnostics::default(),
                last_attempt: None,
                pending: VecDeque::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, FeedbackState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn capture(&self) -> Option<Arc<UpstreamTimingSession>> {
        self.timing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Starts feeding `session`; false when the peer is closed or busy.
    pub(crate) fn attach(&self, session: &Arc<UpstreamTimingSession>) -> bool {
        let state = self.state();
        let mut timing = self.timing.lock().unwrap_or_else(|e| e.into_inner());
        if state.counters.closed || timing.is_some() {
            return false;
        }
        *timing = Some(Arc::clone(session));
        true
    }

    pub(crate) fn detach(&self, session: &Arc<UpstreamTimingSession>) {
        let mut timing = self.timing.lock().unwrap_or_else(|e| e.into_inner());
        if timing.as_ref().is_some_and(|s| Arc::ptr_eq(s, session)) {
            *timing = None;
        }
    }

    /// Notes a received packet for the capture of its stream.
    pub(crate) fn received(
        &self,
        header: &rtc::rtp::header::Header,
        extensions: &HashMap<u32, u8>,
        now: Time,
    ) {
        let Some(session) = self.capture() else {
            return;
        };
        if header.ssrc != session.target_ssrc() {
            return;
        }
        let id = extensions.get(&header.ssrc).copied().unwrap_or(0);
        let mut seen = RtpHeader {
            ssrc: header.ssrc,
            sequence_number: header.sequence_number,
            ..RtpHeader::default()
        };
        if let Some(sequence) = header.get_extension(id) {
            let _ = seen.set_extension(id, sequence.to_vec());
        }
        session.record_rtp(&seen, id, now);
        session.observe_rtp_hook_ns(crate::rtp::now_time().sub(now));
    }

    pub(crate) fn unbound(&self, ssrc: u32, now: Time) {
        if let Some(session) = self.capture()
            && session.target_ssrc() == ssrc
        {
            session.stop("stream_unbound", now);
        }
    }

    /// Notes a compound of reports on its way to the transport.
    pub(crate) fn begin(&self, reports: &[TwccFeedback], now: Time) {
        let capture = self
            .capture()
            .map(|session| {
                let rows = session.begin_feedback(reports, now);
                (session, rows)
            })
            .filter(|(_, rows)| !rows.is_empty());
        let mut st = self.state();
        if st.counters.closed {
            return;
        }
        st.counters.attempts += 1;
        st.counters.reports += reports.len() as u64;
        st.counters.reported_packets += reports
            .iter()
            .map(|r| u64::from(r.packet_status_count))
            .sum::<u64>();
        if let Some(last) = st.last_attempt {
            let gap = (now.sub(last) / MICROSECOND).max(0);
            st.counters.last_attempt_gap_us = Some(gap);
            st.counters.max_attempt_gap_us =
                st.counters.max_attempt_gap_us.max(micros(now.sub(last)));
        }
        st.last_attempt = Some(now);
        if st.pending.len() == FEEDBACK_SLOTS {
            // A compound the transport could not encrypt never reaches `end`.
            st.pending.pop_front();
            st.counters.in_flight_overflow += 1;
        }
        st.pending.push_back(PendingWrite { at: now, capture });
        st.dispatch.accepted += 1;
    }

    /// Notes what became of the oldest compound from [`Self::begin`].
    pub(crate) fn end(&self, outcome: FeedbackOutcome, now: Time) {
        let write = {
            let mut st = self.state();
            let Some(write) = st.pending.pop_front() else {
                return;
            };
            match outcome {
                FeedbackOutcome::Written(_) => st.dispatch.written += 1,
                FeedbackOutcome::Failed => st.dispatch.write_errors += 1,
                FeedbackOutcome::QueueFull => st.dispatch.dropped_overflow += 1,
                FeedbackOutcome::Expired => st.dispatch.dropped_expired += 1,
            }
            let d = &mut st.counters;
            d.completed_writes += 1;
            if !matches!(outcome, FeedbackOutcome::Written(_)) {
                d.write_errors += 1;
            }
            let took = micros(now.sub(write.at));
            d.duration_total_us += took;
            d.duration_max_us = d.duration_max_us.max(took);
            let bucket = [100, 500, 1_000, 5_000, 20_000, 100_000, 500_000]
                .iter()
                .position(|&bound| took <= bound)
                .unwrap_or(7);
            d.duration_histogram[bucket] += 1;
            write
        };
        if let Some((session, rows)) = write.capture {
            let bytes = match outcome {
                FeedbackOutcome::Written(n) => count(n),
                _ => 0,
            };
            session.end_feedback(&rows, bytes, bytes > 0, now);
        }
    }

    pub(crate) fn close(&self, now: Time) {
        self.state().counters.closed = true;
        let session = self.timing.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(session) = session {
            session.stop("peer_closed", now);
        }
    }

    pub(crate) fn snapshot(&self, now: Time) -> VideoUpstreamFeedbackDiagnostics {
        let st = self.state();
        let oldest = st.pending.front().map(|w| now.sub(w.at).max(0));
        VideoUpstreamFeedbackDiagnostics {
            started_at: unix_milli(st.started),
            sample_ms: (now.sub(st.started) / MILLISECOND).max(0),
            last_attempt_age_us: st
                .last_attempt
                .map(|last| (now.sub(last) / MICROSECOND).max(0)),
            in_flight: st.pending.len() as u64,
            in_flight_oldest_age_us: oldest.map(|ns| ns / MICROSECOND),
            dispatch: Some(VideoUpstreamTwccDispatchDiagnostics {
                closed: st.counters.closed,
                queued_batches: count(st.pending.len()),
                oldest_age_ms: oldest.map(|ns| ns / MILLISECOND),
                ..st.dispatch
            }),
            ..st.counters
        }
    }
}
