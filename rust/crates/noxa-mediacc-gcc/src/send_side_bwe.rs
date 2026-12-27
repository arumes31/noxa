// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::fmt;
use std::sync::{Arc, Mutex, RwLock, Weak};

use noxa_cc::{Acknowledgment, CcFeedbackReport, FeedbackAdapter, Header, Time, TransportLayerCc};

use crate::video_probe::VideoStartupProbe;
use crate::{
    DECREASE_LOSS_THRESHOLD, DelayController, DelayControllerConfig, DelayStats, LeakyBucketPacer,
    LossBasedBwe, LossStats, MICROSECOND, NowFn, Pacer, PacerError, RtpWriter, RtpWriterFn, State,
    Usage, VIDEO_PROBE_LIFETIME, clamp_int, wall_after_func, wall_clock,
};

pub const TRANSPORT_CC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";
pub const DEFAULT_INITIAL_BITRATE: i64 = 10_000;
pub const DEFAULT_MIN_BITRATE: i64 = 5_000;
pub const DEFAULT_MAX_BITRATE: i64 = 50_000_000;

/// Cancellable callback handle created by the estimator's clock.
pub trait Timer: Send + Sync {
    fn stop(&self) -> bool;
}

/// Callback scheduler matching Go's `func(time.Duration, func()) Timer`.
pub type AfterFuncFn =
    Arc<dyn Fn(i64, Box<dyn FnOnce() + Send + 'static>) -> Box<dyn Timer> + Send + Sync>;

type BitrateCallback = Arc<dyn Fn(i64) + Send + Sync>;

/// Errors returned by [`SendSideBwe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Closed,
    Feedback(noxa_cc::Error),
    Pacer(PacerError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("SendSideBwe closed"),
            Self::Feedback(err) => err.fmt(f),
            Self::Pacer(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<noxa_cc::Error> for Error {
    fn from(err: noxa_cc::Error) -> Self {
        Self::Feedback(err)
    }
}

impl From<PacerError> for Error {
    fn from(err: PacerError) -> Self {
        Self::Pacer(err)
    }
}

/// RTP header extension entry on [`StreamInfo`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RtpHeaderExtension {
    pub uri: String,
    pub id: i32,
}

/// Stream metadata supplied to [`SendSideBwe::add_stream`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub ssrc: u32,
    pub rtp_header_extensions: Vec<RtpHeaderExtension>,
}

/// Incoming RTCP feedback packet accepted by [`SendSideBwe::write_rtcp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RtcpPacket {
    TransportLayerCc(TransportLayerCc),
    CcFeedbackReport(CcFeedbackReport),
    Other,
}

/// Combined raw loss and delay statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub loss: LossStats,
    pub delay: DelayStats,
}

/// Typed equivalent of Go's `SendSideBWE.GetStats()` map.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StatsSnapshot {
    pub loss_target_bitrate: i64,
    pub average_loss: f64,
    pub delay_target_bitrate: i64,
    pub delay_measurement_ms: f64,
    pub delay_estimate_ms: f64,
    pub delay_threshold_ms: f64,
    pub usage: Usage,
    pub state: State,
}

/// Builder configuration for [`SendSideBwe`].
pub struct SendSideBweConfig {
    pub initial_bitrate: i64,
    pub min_bitrate: i64,
    pub max_bitrate: i64,
    pub pacer: Option<Arc<dyn Pacer>>,
    pub now: Option<NowFn>,
    pub after_func: Option<AfterFuncFn>,
}

impl Default for SendSideBweConfig {
    fn default() -> Self {
        Self {
            initial_bitrate: DEFAULT_INITIAL_BITRATE,
            min_bitrate: DEFAULT_MIN_BITRATE,
            max_bitrate: DEFAULT_MAX_BITRATE,
            pacer: None,
            now: None,
            after_func: None,
        }
    }
}

struct SendSideBweState {
    latest_stats: Stats,
    latest_bitrate: i64,
    min_bitrate: i64,
    max_bitrate: i64,
    video_probe_used: bool,
    video_probe: Option<VideoStartupProbe>,
    controller_generation: u64,
    on_target_bitrate_change: Option<BitrateCallback>,
}

struct SendSideBweInner {
    pacer: Arc<dyn Pacer>,
    loss_controller: Arc<LossBasedBwe>,
    delay_controller: Arc<DelayController>,
    feedback_adapter: Arc<Mutex<FeedbackAdapter>>,
    state: Mutex<SendSideBweState>,
    closed: RwLock<bool>,
    now: NowFn,
    after_func: AfterFuncFn,
}

impl SendSideBweInner {
    fn is_closed(&self) -> bool {
        *self.closed.read().expect("closed rwlock")
    }

    fn seed_video_probe_locked(
        &self,
        state: &mut SendSideBweState,
        rate: i64,
    ) -> Option<(BitrateCallback, i64)> {
        let rate = clamp_int(rate, state.min_bitrate, state.max_bitrate);
        state.controller_generation = self.delay_controller.seed_video_probe(rate);
        self.loss_controller.set_bitrate(rate);
        self.delay_controller.set_paced_bitrate(rate);
        if rate != state.latest_bitrate {
            state.latest_bitrate = rate;
            self.pacer.set_target_bitrate(rate);
            return state
                .on_target_bitrate_change
                .as_ref()
                .map(|cb| (Arc::clone(cb), rate));
        }
        None
    }

    fn end_video_probe_locked(
        &self,
        state: &mut SendSideBweState,
        rate: i64,
    ) -> Option<(BitrateCallback, i64)> {
        if let Some(mut probe) = state.video_probe.take()
            && let Some(timer) = probe.timer.take()
        {
            timer.stop();
        }
        self.seed_video_probe_locked(state, rate)
    }

    fn observe_video_probe_pending(
        &self,
        acks: &[Acknowledgment],
        now: Time,
    ) -> Option<(BitrateCallback, i64)> {
        let mut state = self.state.lock().expect("bwe state lock");
        let probe = state.video_probe.as_mut()?;
        let loss = self.loss_controller.average_loss();
        if loss > DECREASE_LOSS_THRESHOLD {
            let target = probe.base.min(state.latest_bitrate);
            self.end_video_probe_locked(&mut state, target)
        } else if now >= probe.started.add(VIDEO_PROBE_LIFETIME) {
            let confirmed = probe.confirmed_rate(now);
            self.end_video_probe_locked(&mut state, confirmed)
        } else {
            probe.observe(acks, now);
            None
        }
    }

    fn finish_video_probe_pending(&self, now: Time) -> Option<(BitrateCallback, i64)> {
        let mut state = self.state.lock().expect("bwe state lock");
        if let Some(probe) = state.video_probe.as_ref()
            && now >= probe.started.add(VIDEO_PROBE_LIFETIME)
        {
            let confirmed = probe.confirmed_rate(now);
            self.end_video_probe_locked(&mut state, confirmed)
        } else {
            None
        }
    }

    fn on_delay_update_pending(&self, delay_stats: DelayStats) -> Vec<(BitrateCallback, i64)> {
        let mut notifications: Vec<(BitrateCallback, i64)> = Vec::new();
        let mut state = self.state.lock().expect("bwe state lock");
        if delay_stats.generation != state.controller_generation {
            return notifications;
        }
        if delay_stats.usage_floor > 0 {
            self.loss_controller
                .raise_to_delivered_rate(delay_stats.usage_floor);
        }
        let loss_stats = self
            .loss_controller
            .get_estimate(delay_stats.target_bitrate);
        let mut bitrate = delay_stats.target_bitrate.min(loss_stats.target_bitrate);
        if let Some(probe) = state.video_probe.as_ref() {
            if delay_stats.state == State::Decrease
                || loss_stats.average_loss > DECREASE_LOSS_THRESHOLD
            {
                bitrate = probe.base.min(bitrate);
                if let Some(n) = self.end_video_probe_locked(&mut state, bitrate) {
                    notifications.push(n);
                }
            } else {
                bitrate = probe.rate.min(bitrate);
            }
        }
        self.delay_controller.set_paced_bitrate(bitrate);
        if bitrate != state.latest_bitrate {
            state.latest_bitrate = bitrate;
            self.pacer.set_target_bitrate(state.latest_bitrate);
            if let Some(cb) = &state.on_target_bitrate_change {
                notifications.push((Arc::clone(cb), bitrate));
            }
        }
        state.latest_stats = Stats {
            loss: loss_stats,
            delay: delay_stats,
        };
        notifications
    }

    fn on_delay_update(&self, delay_stats: DelayStats) {
        for (cb, rate) in self.on_delay_update_pending(delay_stats) {
            cb(rate);
        }
    }
}

/// Send-side Google Congestion Control combining loss-based and delay-based BWE.
#[derive(Clone)]
pub struct SendSideBwe {
    inner: Arc<SendSideBweInner>,
}

impl SendSideBwe {
    pub fn new(config: SendSideBweConfig) -> Self {
        // Match Go's SendSideBWEClock: both now and after_func must be supplied
        // together to override the wall clock.
        let (now, after_func): (NowFn, AfterFuncFn) = match (config.now, config.after_func) {
            (Some(now), Some(after_func)) => (now, after_func),
            _ => (wall_clock(), Arc::new(wall_after_func)),
        };
        let pacer = config
            .pacer
            .unwrap_or_else(|| Arc::new(LeakyBucketPacer::new(config.initial_bitrate)));
        let loss_controller = Arc::new(LossBasedBwe::new(
            config.initial_bitrate,
            Some(Arc::clone(&now)),
        ));
        let delay_controller = Arc::new(DelayController::new(DelayControllerConfig {
            now: Some(Arc::clone(&now)),
            initial_bitrate: config.initial_bitrate,
            min_bitrate: config.min_bitrate,
            max_bitrate: config.max_bitrate,
        }));

        let inner = Arc::new(SendSideBweInner {
            pacer,
            loss_controller,
            delay_controller,
            feedback_adapter: Arc::new(Mutex::new(FeedbackAdapter::new())),
            state: Mutex::new(SendSideBweState {
                latest_stats: Stats::default(),
                latest_bitrate: config.initial_bitrate,
                min_bitrate: config.min_bitrate,
                max_bitrate: config.max_bitrate,
                video_probe_used: false,
                video_probe: None,
                controller_generation: 0,
                on_target_bitrate_change: None,
            }),
            closed: RwLock::new(false),
            now,
            after_func,
        });

        let weak: Weak<SendSideBweInner> = Arc::downgrade(&inner);
        inner.delay_controller.on_update(move |ds| {
            if let Some(inner) = weak.upgrade() {
                inner.on_delay_update(ds);
            }
        });

        Self { inner }
    }

    /// Registers an outgoing stream with the estimator's pacer and feedback adapter.
    pub fn add_stream(&self, info: &StreamInfo, writer: Arc<dyn RtpWriter>) -> Arc<dyn Pacer> {
        let hdr_ext_id = info
            .rtp_header_extensions
            .iter()
            .find(|ext| ext.uri == TRANSPORT_CC_URI && ext.id > 0 && ext.id <= 255)
            .map(|ext| ext.id as u8);

        // Capture only the clock and feedback adapter so pacer.writers does
        // not form an Arc cycle back to SendSideBweInner.
        let now = Arc::clone(&self.inner.now);
        let feedback_adapter = Arc::clone(&self.inner.feedback_adapter);
        self.inner.pacer.add_stream(
            info.ssrc,
            Arc::new(RtpWriterFn(move |header: &Header, payload: &[u8]| {
                let ts = now();
                feedback_adapter
                    .lock()
                    .expect("feedback adapter lock")
                    .on_sent(ts, header, payload.len() as i64, hdr_ext_id)?;
                writer.write(header, payload)
            })),
        );

        Arc::clone(&self.inner.pacer)
    }

    /// Records a sent packet directly in the feedback adapter.
    pub fn on_sent(
        &self,
        ts: Time,
        header: &Header,
        payload_len: i64,
        twcc_extension_id: Option<u8>,
    ) -> Result<(), Error> {
        self.inner
            .feedback_adapter
            .lock()
            .expect("feedback adapter lock")
            .on_sent(ts, header, payload_len, twcc_extension_id)?;
        Ok(())
    }

    /// Processes incoming RTCP feedback packets.
    pub fn write_rtcp(&self, pkts: &[RtcpPacket]) -> Result<(), Error> {
        let now = (self.inner.now)();
        let mut pending: Vec<(BitrateCallback, i64)> = Vec::new();
        let result = {
            let closed = self.inner.closed.read().expect("closed rwlock");
            if *closed {
                return Err(Error::Closed);
            }

            let mut result = Ok(());
            for pkt in pkts {
                let (acks, feedback_sent_time) = match pkt {
                    RtcpPacket::TransportLayerCc(fb) => {
                        match self
                            .inner
                            .feedback_adapter
                            .lock()
                            .expect("feedback adapter lock")
                            .on_transport_cc_feedback(fb)
                        {
                            Ok(acks) => {
                                let mut sent_time = Time::default();
                                for (i, ack) in acks.iter().enumerate() {
                                    if i == 0 || ack.arrival > sent_time {
                                        sent_time = ack.arrival;
                                    }
                                }
                                (acks, sent_time)
                            }
                            Err(err) => {
                                result = Err(err.into());
                                break;
                            }
                        }
                    }
                    RtcpPacket::CcFeedbackReport(fb) => {
                        let acks = self
                            .inner
                            .feedback_adapter
                            .lock()
                            .expect("feedback adapter lock")
                            .on_rfc8888_feedback(fb);
                        let sent_time = Time::from_unix(
                            0,
                            noxa_ntp::to_time(u64::from(fb.report_timestamp) << 16),
                        );
                        (acks, sent_time)
                    }
                    RtcpPacket::Other => continue,
                };

                let mut feedback_min_rtt = i64::MAX;
                for ack in &acks {
                    if ack.arrival.is_zero() {
                        continue;
                    }
                    let pending_time = feedback_sent_time.sub(ack.arrival);
                    let rtt = now.sub(ack.departure).wrapping_sub(pending_time);
                    if rtt > 0 && rtt < feedback_min_rtt {
                        feedback_min_rtt = rtt;
                    }
                }
                if feedback_min_rtt < i64::MAX {
                    self.inner.delay_controller.update_rtt(feedback_min_rtt);
                }

                self.inner.loss_controller.update_loss_estimate(&acks);
                if let Some(n) = self.inner.observe_video_probe_pending(&acks, now) {
                    pending.push(n);
                }
                if let Some(ds) = self
                    .inner
                    .delay_controller
                    .update_delay_estimate_step(&acks)
                {
                    pending.extend(self.inner.on_delay_update_pending(ds));
                }
            }
            result
        };

        for (cb, rate) in pending {
            cb(rate);
        }
        result
    }

    /// Temporarily paces a cold video recipient at measured source demand.
    pub fn start_video_probe(&self, demand_bps: i64) -> bool {
        let closed = self.inner.closed.read().expect("closed rwlock");
        if *closed {
            return false;
        }
        let notify = {
            let mut state = self.inner.state.lock().expect("bwe state lock");
            if state.video_probe_used {
                return false;
            }
            state.video_probe_used = true;
            let rate = demand_bps.min(state.max_bitrate);
            if rate <= state.latest_bitrate {
                return false;
            }
            let started = (self.inner.now)();
            let probe = VideoStartupProbe::new(started, state.latest_bitrate, rate);
            state.video_probe = Some(probe);
            let notify = self.inner.seed_video_probe_locked(&mut state, rate);

            let weak = Arc::downgrade(&self.inner);
            let timer = (self.inner.after_func)(
                VIDEO_PROBE_LIFETIME,
                Box::new(move || {
                    if let Some(inner) = weak.upgrade() {
                        let notify = {
                            let closed = inner.closed.read().expect("closed rwlock");
                            if !*closed {
                                let now = (inner.now)();
                                inner.finish_video_probe_pending(now)
                            } else {
                                None
                            }
                        };
                        if let Some((cb, rate)) = notify {
                            cb(rate);
                        }
                    }
                }),
            );
            if let Some(probe) = state.video_probe.as_mut() {
                probe.timer = Some(timer);
            }
            notify
        };
        drop(closed);
        if let Some((cb, rate)) = notify {
            cb(rate);
        }
        true
    }

    pub fn get_target_bitrate(&self) -> i64 {
        self.inner
            .state
            .lock()
            .expect("bwe state lock")
            .latest_bitrate
    }

    pub fn stats(&self) -> Stats {
        self.inner
            .state
            .lock()
            .expect("bwe state lock")
            .latest_stats
    }

    pub fn get_stats(&self) -> StatsSnapshot {
        let latest = self.stats();
        StatsSnapshot {
            loss_target_bitrate: latest.loss.target_bitrate,
            average_loss: latest.loss.average_loss,
            delay_target_bitrate: latest.delay.target_bitrate,
            delay_measurement_ms: ((latest.delay.measurement / MICROSECOND) as f64) / 1000.0,
            delay_estimate_ms: ((latest.delay.estimate / MICROSECOND) as f64) / 1000.0,
            delay_threshold_ms: ((latest.delay.threshold / MICROSECOND) as f64) / 1000.0,
            usage: latest.delay.usage,
            state: latest.delay.state,
        }
    }

    pub fn on_target_bitrate_change(&self, f: impl Fn(i64) + Send + Sync + 'static) {
        self.inner
            .state
            .lock()
            .expect("bwe state lock")
            .on_target_bitrate_change = Some(Arc::new(f));
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    pub fn close(&self) -> Result<(), Error> {
        let mut closed = self.inner.closed.write().expect("closed rwlock");
        if *closed {
            return Ok(());
        }
        {
            let mut state = self.inner.state.lock().expect("bwe state lock");
            if let Some(mut probe) = state.video_probe.take()
                && let Some(timer) = probe.timer.take()
            {
                timer.stop();
            }
        }
        self.inner.delay_controller.close();
        *closed = true;
        // Release closed before joining the pacer worker so in-flight writers
        // calling is_closed / write_rtcp / start_video_probe cannot deadlock.
        drop(closed);
        self.inner.pacer.close()?;
        Ok(())
    }

    // --- Component accessors used by white-box unit tests ---

    pub fn delay_controller(&self) -> &Arc<DelayController> {
        &self.inner.delay_controller
    }

    pub fn loss_controller(&self) -> &Arc<LossBasedBwe> {
        &self.inner.loss_controller
    }

    pub fn observe_video_probe(&self, acks: &[Acknowledgment], now: Time) {
        if let Some((cb, rate)) = self.inner.observe_video_probe_pending(acks, now) {
            cb(rate);
        }
    }

    pub fn finish_video_probe(&self, now: Time) {
        if let Some((cb, rate)) = self.inner.finish_video_probe_pending(now) {
            cb(rate);
        }
    }

    pub fn on_delay_update(&self, delay_stats: DelayStats) {
        self.inner.on_delay_update(delay_stats);
    }

    pub fn probe_started(&self) -> Option<Time> {
        self.inner
            .state
            .lock()
            .expect("bwe state lock")
            .video_probe
            .as_ref()
            .map(|p| p.started)
    }

    pub fn controller_generation(&self) -> u64 {
        self.inner
            .state
            .lock()
            .expect("bwe state lock")
            .controller_generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header_marshal_size;

    #[test]
    fn add_stream_with_default_pacer_does_not_leak_inner_cycle() {
        let bwe = SendSideBwe::new(SendSideBweConfig::default());
        let weak_inner = Arc::downgrade(&bwe.inner);
        let pacer = bwe.add_stream(
            &StreamInfo {
                ssrc: 7,
                rtp_header_extensions: vec![],
            },
            Arc::new(RtpWriterFn(|h: &Header, p: &[u8]| {
                Ok(header_marshal_size(h) + p.len())
            })),
        );
        let weak_pacer = Arc::downgrade(&pacer);
        drop(pacer);
        drop(bwe);
        assert!(
            weak_inner.upgrade().is_none(),
            "SendSideBweInner leaked via Arc cycle"
        );
        assert!(
            weak_pacer.upgrade().is_none(),
            "default LeakyBucketPacer leaked after SendSideBwe drop"
        );
    }
}
