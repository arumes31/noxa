//! High-level [`Voice`] signaling and SFU facade tying [`Engine`] and
//! [`Router`] together (`voice.go`, `voice_video_runtime.go`, `native_peer.go`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::codec::VideoBounds;
use crate::context_rwmutex::{CancelFlag, ContextRwMutex, LockError};
use crate::engine::Engine;
use crate::media_delivery::TrackWriter;
use crate::opus::rewrite_opus_fmtp;
use crate::peer::{ConnectionState, LocalIceCandidate, PeerConnectionWrapper, SignalingState};
use crate::router::{CanTalkFn, CanVideoFn, ChannelAudioLookupFn, OnSpeakingFn, Router};
use crate::rtp::SLOT_SCREEN;
use crate::sdp_helpers::{
    PeerError, check_native_offer, native_peer_id, published_video_sections, remote_fingerprint,
};
use crate::video_limits::validate_video_limits;
use crate::video_watch::{VideoPublication, VideoWatchError, VideoWatchPairs};

/// Default debounce before sending a server renegotiation offer (`voice.go`).
pub const DEFAULT_RENEG_DEBOUNCE: Duration = Duration::from_millis(200);
/// Default window for [`RENEG_BURST`] server renegotiation offers.
pub const DEFAULT_RENEG_RATE_LIMIT: Duration = Duration::from_secs(2);
/// Offers per window; the original allowed one. Somebody who leaves and comes
/// back at once costs three: gone, here again, and their voice. Nobody hears
/// them before the last one.
const RENEG_BURST: usize = 3;
/// Default unanswered-offer watchdog timeout (`voice.go`).
pub const DEFAULT_RENEG_ANSWER_TIMEOUT: Duration = Duration::from_secs(8);
/// Maximum unanswered-offer backoff (`voice.go`).
pub const RENEG_ANSWER_TIMEOUT_MAX: Duration = Duration::from_secs(30);
/// Maximum parked-offer retries (`voice.go`).
pub const RENEG_PARKED_RETRIES: u32 = 5;
/// Maximum redeliveries before closing an unresponsive peer (`voice.go`).
pub const RENEG_MAX_REDELIVERIES: u32 = 5;
/// Age after which a colliding client offer forces immediate redelivery (`voice.go`).
pub const RENEG_STALE_OFFER: Duration = Duration::from_secs(3);

/// Callback delivering server-initiated renegotiation offers to a client.
pub type OfferSenderFn = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// Synchronously authorizes SDP construction and delivery together (`voice.go:OfferGuard`).
pub type OfferGuardFn = Arc<
    dyn Fn(&str, &mut dyn FnMut() -> Result<(), PeerError>) -> Result<(), PeerError> + Send + Sync,
>;

/// Local ICE candidate callback matching Go's `onLocalCandidate(candidate, sdpMid, mlineIndex)`.
pub type LocalCandidateCallback = Arc<dyn Fn(&str, &str, u16) + Send + Sync>;

/// Connection state callback matching Go's `SetPeerStateHandler(clientID, connected)`.
pub type PeerConnectedCallback = Arc<dyn Fn(&str, bool) + Send + Sync>;

#[derive(Clone)]
struct RenegTimerToken {
    canceled: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl RenegTimerToken {
    fn new(wake: Arc<(Mutex<bool>, Condvar)>) -> Self {
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            wake,
        }
    }

    fn stop(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        let _g = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.1.notify_all();
    }

    fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct RenegState {
    timer: Option<RenegTimerToken>,
    generation: u64,
    pending: bool,
    /// When the first change came that no offer has told yet.
    pending_since: Option<Instant>,
    /// The last offers, oldest first.
    sent: [Option<Instant>; RENEG_BURST],
    unanswered: u32,
    offer_seq: u64,
    offered_at: Option<Instant>,
    answer_timer: Option<RenegTimerToken>,
    parked_timer: Option<RenegTimerToken>,
    expired: u32,
    ignored: u32,
    outstanding: String,
    parked: u32,
}

struct RenegConfig {
    reneg: HashMap<String, Arc<Mutex<RenegState>>>,
    offer_sender: Option<OfferSenderFn>,
    offer_guard: Option<OfferGuardFn>,
    debounce: Duration,
    rate_limit: Duration,
    answer_timeout: Duration,
    closed: bool,
}

/// High-level signaling and routing facade for the noXa voice/video SFU
/// (`voice.go:Voice`).
pub struct Voice {
    engine: Arc<Engine>,
    router: Arc<Router>,
    video_limits_mu: ContextRwMutex,
    reneg_mu: Mutex<RenegConfig>,
    timer_wake: Arc<(Mutex<bool>, Condvar)>,
}

impl Voice {
    /// Constructs a [`Voice`] facade over `engine` and `router` (`voice.go:NewVoice`).
    pub fn new(engine: Arc<Engine>, router: Arc<Router>) -> Arc<Self> {
        router.set_media_policy(engine.media_policy());
        let voice = Arc::new(Self {
            engine,
            router: Arc::clone(&router),
            video_limits_mu: ContextRwMutex::new(),
            reneg_mu: Mutex::new(RenegConfig {
                reneg: HashMap::new(),
                offer_sender: None,
                offer_guard: None,
                debounce: DEFAULT_RENEG_DEBOUNCE,
                rate_limit: DEFAULT_RENEG_RATE_LIMIT,
                answer_timeout: DEFAULT_RENEG_ANSWER_TIMEOUT,
                closed: false,
            }),
            timer_wake: Arc::new((Mutex::new(false), Condvar::new())),
        });

        let weak = Arc::downgrade(&voice);
        router.set_renegotiate_hook(Some(Arc::new(move |sub: &str| {
            if let Some(v) = weak.upgrade() {
                v.schedule_renegotiate(sub);
            }
        })));
        voice
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    pub fn router(&self) -> &Arc<Router> {
        &self.router
    }

    /// Overrides renegotiation timers (useful for fast deterministic tests).
    pub fn set_renegotiation_timings(
        &self,
        debounce: Duration,
        rate_limit: Duration,
        answer_timeout: Duration,
    ) {
        let mut cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
        cfg.debounce = debounce;
        cfg.rate_limit = rate_limit;
        cfg.answer_timeout = answer_timeout;
    }

    pub fn set_handlers(&self, can_talk: Option<CanTalkFn>, on_speaking: Option<OnSpeakingFn>) {
        self.router.set_handlers(can_talk, on_speaking);
    }

    pub fn set_video_handlers(&self, can_video: Option<CanVideoFn>) {
        self.router.set_video_handlers(can_video);
    }

    pub fn set_video_quality(&self, client_id: &str, quality: &str) -> Result<(), String> {
        self.router.set_video_quality(client_id, quality)
    }

    pub fn set_stream_video_quality(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        quality: &str,
    ) -> Result<(), String> {
        self.router
            .set_stream_video_quality(subscriber, publisher, slot, generation, session, quality)
    }

    pub fn declare_track_slots(&self, client_id: &str, slots: &HashMap<String, String>) {
        self.router.set_track_slots(client_id, slots);
    }

    pub fn set_offer_sender(&self, sender: Option<OfferSenderFn>) {
        self.reneg_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offer_sender = sender;
    }

    pub fn set_offer_guard(&self, guard: Option<OfferGuardFn>) {
        self.reneg_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offer_guard = guard;
    }

    pub fn refresh_subscriber(self: &Arc<Self>, client_id: &str) {
        if self.engine.peer_connection(client_id).is_some() {
            self.schedule_renegotiate(client_id);
        }
    }

    pub fn set_echo_channel(&self, channel_id: i64) {
        self.router.set_echo_channel(channel_id);
    }

    pub fn echo_channel(&self) -> i64 {
        self.router.echo_channel()
    }

    pub fn set_channel_audio_lookup(&self, lookup: Option<ChannelAudioLookupFn>) {
        self.router.set_channel_audio_lookup(lookup);
    }

    pub fn set_peer_state_handler(&self, cb: PeerConnectedCallback) {
        self.engine.set_peer_state_handler(Arc::new(
            move |client_id: &str, state: ConnectionState| match state {
                ConnectionState::Connected => cb(client_id, true),
                ConnectionState::Disconnected | ConnectionState::Failed => cb(client_id, false),
                _ => {}
            },
        ));
    }

    // -----------------------------------------------------------------------
    // Channel & Whisper Control
    // -----------------------------------------------------------------------

    pub fn join_channel(&self, client_id: &str, channel_id: i64) {
        let prev = self.router.channel_of(client_id);
        self.router.join_channel(channel_id, client_id);
        if prev.is_some_and(|p| p != channel_id) {
            self.close_native_peer(client_id);
        }
    }

    pub fn leave_channel(&self, client_id: &str, channel_id: i64) {
        self.router.leave_channel(channel_id, client_id);
        self.close_native_peer(client_id);
    }

    pub fn set_whisper(&self, client_id: &str, clients: &[&str], channels: &[i64], active: bool) {
        self.router
            .set_whisper(client_id, clients, channels, active);
    }

    pub fn whisper_targets(&self, client_id: &str) -> Vec<String> {
        self.router.whisper_targets(client_id)
    }

    pub fn peer_count(&self) -> usize {
        self.engine.peer_count()
    }

    // -----------------------------------------------------------------------
    // Recorder Tap Integration (matches `noxa_recorder::TapRouter`)
    // -----------------------------------------------------------------------

    /// Registers a channel recorder tap (`voice.go:AddTap`, `noxa_recorder::TapRouter::add_tap`).
    pub fn add_tap(
        &self,
        channel_id: i64,
        tap_id: &str,
        audio: Option<Arc<dyn TrackWriter>>,
        video: Option<Arc<dyn TrackWriter>>,
    ) {
        if let Some(a) = audio {
            self.router.add_output(tap_id, a);
        }
        if let Some(v) = video {
            self.router.add_video_output(tap_id, v);
        }
        self.router.join_channel(channel_id, tap_id);
    }

    /// Removes a previously registered recorder tap (`voice.go:RemoveTap`).
    pub fn remove_tap(&self, tap_id: &str) {
        self.router.detach_peer(tap_id);
    }

    /// Requests a keyframe for the exact recording source SSRC (`voice.go:RequestSourceKeyframe`).
    pub fn request_source_keyframe(&self, publisher: &str, slot: &str, ssrc: u32) {
        self.router.request_source_keyframe(publisher, slot, ssrc);
    }

    // -----------------------------------------------------------------------
    // Video Publications, Watches & Runtime Limits
    // -----------------------------------------------------------------------

    pub fn publish_video(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
    ) -> Result<u64, VideoWatchError> {
        self.router
            .publish_video(publisher, slot, generation, active)
    }

    pub fn publish_video_with_mode(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
    ) -> Result<u64, VideoWatchError> {
        self.router
            .publish_video_with_mode(publisher, slot, generation, active, mode)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn publish_video_with_formats(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
        hevc_level: u8,
        codec_revision: u64,
    ) -> Result<u64, VideoWatchError> {
        self.router.publish_video_with_formats(
            publisher,
            slot,
            generation,
            active,
            mode,
            codecs,
            hevc_level,
            codec_revision,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn watch_video(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
    ) -> Result<bool, VideoWatchError> {
        self.router.watch_video(
            subscriber, publisher, slot, generation, revision, session, active,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn watch_video_with_formats(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
        codecs: &[&str],
        hevc_level: u8,
    ) -> Result<bool, VideoWatchError> {
        self.router.watch_video_with_formats(
            subscriber, publisher, slot, generation, revision, session, active, codecs, hevc_level,
        )
    }

    pub fn video_watch_session(&self, subscriber: &str) -> u64 {
        self.router.video_watch_session(subscriber)
    }

    pub fn video_publications(&self, subscriber: &str) -> Vec<VideoPublication> {
        self.router.video_publications(subscriber)
    }

    pub fn revoke_video(&self, publisher: &str, slot: &str) {
        self.router.revoke_video(publisher, slot);
        if slot == SLOT_SCREEN {
            self.close_native_peer(publisher);
        }
    }

    pub fn video_watch_pairs(&self, client_id: &str) -> VideoWatchPairs {
        self.router.video_watch_pairs(client_id)
    }

    pub fn request_viewer_keyframe(
        &self,
        subscriber_id: &str,
        publisher_id: &str,
        slot: &str,
    ) -> bool {
        self.router
            .request_viewer_keyframe(subscriber_id, publisher_id, slot)
    }

    /// Replaces a viewer's stalled video output
    /// (`video_receiver_recovery.go:ResetStreamReceiver`).
    pub fn reset_stream_receiver(
        &self,
        subscriber_id: &str,
        publisher_id: &str,
        slot: &str,
        generation: u64,
        session: u64,
        revision: u64,
    ) -> Result<(), crate::ReceiverRecoveryError> {
        self.router.reset_stream_receiver(
            subscriber_id,
            publisher_id,
            slot,
            generation,
            session,
            revision,
        )
    }

    /// Coordinates video bitrate and dimension bounds updates across engine
    /// and router (`voice_video_runtime.go:SetVideoLimits`).
    pub fn set_video_limits(
        &self,
        bits_per_second: i64,
        bounds: VideoBounds,
    ) -> Result<(), PeerError> {
        self.commit_video_limits(
            bits_per_second,
            bounds,
            None,
            None,
            None::<fn() -> Result<(), PeerError>>,
        )
    }

    /// Serialized, cancellable video-limits commit across engine and router
    /// (`voice_video_runtime.go:CommitVideoLimits`).
    pub fn commit_video_limits<F>(
        &self,
        bits_per_second: i64,
        bounds: VideoBounds,
        cancel: Option<&CancelFlag>,
        deadline: Option<Instant>,
        commit: Option<F>,
    ) -> Result<(), PeerError>
    where
        F: FnOnce() -> Result<(), PeerError>,
    {
        validate_video_limits(bits_per_second, bounds).map_err(PeerError::Other)?;
        let _lim = self
            .video_limits_mu
            .lock_with_cancel(cancel, deadline)
            .map_err(|e| match e {
                LockError::Canceled => PeerError::Other("context canceled".to_owned()),
                LockError::DeadlineExceeded => {
                    PeerError::Other("context deadline exceeded".to_owned())
                }
            })?;
        let policy_guard = self
            .router
            .lock_video_policy_with_cancel(cancel, deadline)
            .map_err(|e| match e {
                LockError::Canceled => PeerError::Other("context canceled".to_owned()),
                LockError::DeadlineExceeded => {
                    PeerError::Other("context deadline exceeded".to_owned())
                }
            })?;
        self.engine
            .commit_video_bounds_with_cancel(bounds, cancel, deadline, move || {
                if let Some(c) = commit {
                    c()?;
                }
                self.router
                    .set_video_limits_with_policy_guard(&policy_guard, bits_per_second, bounds)
                    .map_err(PeerError::Other)
            })
    }

    // -----------------------------------------------------------------------
    // Signaling: Offer / Answer / ICE / Native Peer (`voice.go`, `native_peer.go`)
    // -----------------------------------------------------------------------

    /// Handles a client SDP offer, preserving the peer for same-fingerprint
    /// renegotiation or rebuilding on a new DTLS identity (`voice.go:HandleOffer`).
    pub fn handle_offer(
        self: &Arc<Self>,
        client_id: &str,
        offer_sdp: &str,
        on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, PeerError> {
        let fingerprint = remote_fingerprint(offer_sdp)?;
        if let Some(existing) = self.engine.peer_connection(client_id)
            && let Some(remote_sdp) = existing.remote_description()
            && remote_fingerprint(&remote_sdp).is_ok_and(|prev| prev == fingerprint)
        {
            self.router.ensure_publishers(client_id);
            self.router.prepare_subscriber(client_id);
            let bounds = self.engine.video_bounds();
            match existing.handle_offer_with_bounds(offer_sdp, Some(bounds)) {
                Ok(mut answer) => {
                    let cfg = self.router.channel_audio_for(client_id);
                    if !cfg.is_zero() {
                        answer = rewrite_opus_fmtp(&answer, cfg);
                    }
                    self.log_published_video_negotiation(client_id, offer_sdp, &answer);
                    if self.router.unannounced_outputs(client_id, &answer) > 0 {
                        self.schedule_renegotiate(client_id);
                    } else {
                        self.resume_pending(client_id);
                    }
                    return Ok(answer);
                }
                Err(PeerError::OfferCollision) => {
                    self.redeliver_soon(client_id, &existing, RENEG_STALE_OFFER);
                    return Err(PeerError::OfferCollision);
                }
                Err(e) => return Err(e),
            }
        }

        self.stop_reneg(client_id);
        self.router.detach_peer_keep_channel(client_id);
        self.engine.close_peer_connection(client_id);
        self.close_native_peer(client_id);

        let wrapper = self.engine.new_peer_connection(client_id)?;
        self.router.attach_peer(client_id, Arc::clone(&wrapper));
        self.router.ensure_publishers(client_id);
        self.router.prepare_subscriber(client_id);

        if let Some(cb) = on_local_candidate {
            wrapper.set_on_local_candidate(Arc::new(move |cand: LocalIceCandidate| {
                cb(&cand.candidate, &cand.sdp_mid, cand.sdp_mline_index);
            }));
        }

        let mut answer = match wrapper.handle_offer(offer_sdp) {
            Ok(a) => a,
            Err(e) => {
                self.router.detach_peer_keep_channel_if(client_id, &wrapper);
                if !self.engine.close_peer_if(client_id, &wrapper) {
                    wrapper.close();
                }
                return Err(e);
            }
        };

        let cfg = self.router.channel_audio_for(client_id);
        if !cfg.is_zero() {
            answer = rewrite_opus_fmtp(&answer, cfg);
        }
        self.log_published_video_negotiation(client_id, offer_sdp, &answer);
        if self.router.unannounced_outputs(client_id, &answer) > 0 {
            self.schedule_renegotiate(client_id);
        } else {
            self.resume_pending(client_id);
        }

        info!(client_id, "voice session established");
        Ok(answer)
    }

    /// Applies a client SDP answer to an outstanding server renegotiation offer
    /// (`voice.go:HandleAnswer`).
    pub fn handle_answer(
        self: &Arc<Self>,
        client_id: &str,
        answer_sdp: &str,
    ) -> Result<(), PeerError> {
        let st = self
            .reneg_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reneg
            .get(client_id)
            .cloned();
        let Some(wrapper) = self.engine.peer_connection(client_id) else {
            return Err(PeerError::NoPeer);
        };
        if let Err(e) = wrapper.handle_answer(answer_sdp) {
            if wrapper.signaling_state() == SignalingState::HaveLocalOffer {
                self.redeliver_soon(client_id, &wrapper, Duration::ZERO);
            }
            return Err(e);
        }
        let pending = if let Some(ref st_arc) = st {
            let is_current = self
                .reneg_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reneg
                .get(client_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, st_arc));
            if is_current {
                let mut s = st_arc.lock().unwrap_or_else(|e| e.into_inner());
                s.unanswered = 0;
                s.expired = 0;
                s.ignored = 0;
                s.outstanding.clear();
                s.offer_seq += 1;
                if let Some(t) = s.answer_timer.take() {
                    t.stop();
                }
                if let Some(t) = s.parked_timer.take() {
                    t.stop();
                }
                s.pending
            } else {
                false
            }
        } else {
            false
        };
        if pending {
            self.schedule_renegotiate_for_state(client_id, st.as_ref());
        }
        Ok(())
    }

    /// Applies a trickled remote ICE candidate (`voice.go:AddICECandidate`).
    pub fn add_ice_candidate(
        &self,
        client_id: &str,
        candidate: &str,
        sdp_mid: &str,
        mline_index: u16,
    ) -> Result<(), PeerError> {
        let Some(wrapper) = self.engine.peer_connection(client_id) else {
            return Err(PeerError::NoPeer);
        };
        let mid = if sdp_mid.is_empty() {
            None
        } else {
            Some(sdp_mid)
        };
        wrapper.add_ice_candidate(candidate, mid, Some(mline_index))
    }

    /// Handles a publish-only native media peer offer (`native_peer.go:HandleNativeOffer`).
    pub fn handle_native_offer(
        &self,
        client_id: &str,
        offer_sdp: &str,
        slots: &HashMap<String, String>,
        on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, PeerError> {
        check_native_offer(offer_sdp, slots)?;
        let fingerprint = remote_fingerprint(offer_sdp)?;
        let Some(owner) = self.engine.peer_connection(client_id) else {
            return Err(PeerError::NoPeer);
        };
        let key = native_peer_id(client_id);
        if let Some(existing) = self.engine.peer_connection(&key)
            && let Some(remote_sdp) = existing.remote_description()
            && remote_fingerprint(&remote_sdp).is_ok_and(|prev| prev == fingerprint)
        {
            self.router
                .set_native_track_slots(client_id, &existing, slots);
            let bounds = self.engine.video_bounds();
            return existing.handle_offer_with_bounds(offer_sdp, Some(bounds));
        }
        self.close_native_peer(client_id);
        let wrapper = self.engine.new_peer_connection(&key)?;
        self.router
            .attach_native_peer(client_id, Arc::clone(&wrapper), Arc::clone(&owner));
        if !self
            .engine
            .peer_connection(client_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &owner))
        {
            self.close_native(client_id, &wrapper);
            return Err(PeerError::NoPeer);
        }
        self.router
            .set_native_track_slots(client_id, &wrapper, slots);
        if let Some(cb) = on_local_candidate {
            wrapper.set_on_local_candidate(Arc::new(move |cand: LocalIceCandidate| {
                cb(&cand.candidate, &cand.sdp_mid, cand.sdp_mline_index);
            }));
        }
        let answer = match wrapper.handle_offer(offer_sdp) {
            Ok(a) => a,
            Err(e) => {
                self.close_native(client_id, &wrapper);
                return Err(e);
            }
        };
        info!(client_id, "native media peer established");
        Ok(answer)
    }

    pub fn close_native_peer(&self, client_id: &str) {
        if let Some(wrapper) = self.engine.peer_connection(&native_peer_id(client_id)) {
            self.close_native(client_id, &wrapper);
        }
    }

    fn close_native_owned_by(&self, client_id: &str, owner: &Arc<PeerConnectionWrapper>) {
        if let Some(native) = self.router.native_peer_owned_by(client_id, owner) {
            self.close_native(client_id, &native);
        }
    }

    fn close_native(&self, client_id: &str, wrapper: &Arc<PeerConnectionWrapper>) {
        self.router.detach_native_peer(client_id, wrapper);
        if !self
            .engine
            .close_peer_if(&native_peer_id(client_id), wrapper)
        {
            wrapper.close();
        }
    }

    /// Closes a client's browser peer, native peer, router tracks, and
    /// renegotiation state (`voice.go:ClosePeer`).
    pub fn close_peer(&self, client_id: &str) {
        self.stop_reneg(client_id);
        self.router.detach_peer(client_id);
        self.engine.close_peer_connection(client_id);
        self.close_native_peer(client_id);
    }

    /// Gracefully shuts down all renegotiation timers and the underlying engine.
    pub fn close(&self) {
        {
            let mut cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            cfg.closed = true;
            for (_, st_arc) in cfg.reneg.drain() {
                let mut s = st_arc.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = s.timer.take() {
                    t.stop();
                }
                if let Some(t) = s.answer_timer.take() {
                    t.stop();
                }
                if let Some(t) = s.parked_timer.take() {
                    t.stop();
                }
            }
        }
        {
            let mut stop = self.timer_wake.0.lock().unwrap_or_else(|e| e.into_inner());
            *stop = true;
            self.timer_wake.1.notify_all();
        }
        self.engine.close();
    }

    // -----------------------------------------------------------------------
    // Renegotiation Scheduler (`voice.go`)
    // -----------------------------------------------------------------------

    fn schedule_renegotiate(self: &Arc<Self>, client_id: &str) {
        self.schedule_renegotiate_for_state(client_id, None);
    }

    fn schedule_renegotiate_for_state(
        self: &Arc<Self>,
        client_id: &str,
        expected: Option<&Arc<Mutex<RenegState>>>,
    ) {
        let (st_arc, delay, generation, token) = {
            let mut cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            if cfg.closed {
                return;
            }
            if let Some(exp) = expected
                && !cfg
                    .reneg
                    .get(client_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, exp))
            {
                return;
            }
            let st_arc = cfg
                .reneg
                .entry(client_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(RenegState::default())))
                .clone();
            let mut s = st_arc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = s.timer.take() {
                t.stop();
            }
            if let Some(t) = s.parked_timer.take() {
                t.stop();
            }
            let since = *s.pending_since.get_or_insert_with(Instant::now);
            // Changes that keep coming must not put the offer off for ever.
            let mut delay = (cfg.debounce).min(cfg.rate_limit.saturating_sub(since.elapsed()));
            if let Some(oldest) = s.sent[0] {
                delay = delay.max(cfg.rate_limit.saturating_sub(oldest.elapsed()));
            }
            s.generation += 1;
            let generation = s.generation;
            s.pending = true;
            let token = RenegTimerToken::new(Arc::clone(&self.timer_wake));
            s.timer = Some(token.clone());
            drop(s);
            (st_arc, delay, generation, token)
        };

        self.spawn_timer(delay, token, {
            let voice = Arc::downgrade(self);
            let cid = client_id.to_owned();
            move || {
                if let Some(voice) = voice.upgrade() {
                    voice.send_renegotiation(&cid, &st_arc, generation);
                }
            }
        });
    }

    fn send_renegotiation(
        self: &Arc<Self>,
        client_id: &str,
        expected: &Arc<Mutex<RenegState>>,
        generation: u64,
    ) {
        let (sender, guard, rate_limit, wrapper) = {
            let cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            if cfg.closed {
                return;
            }
            let Some(cur) = cfg.reneg.get(client_id) else {
                return;
            };
            if !Arc::ptr_eq(cur, expected) {
                return;
            }
            let mut s = cur.lock().unwrap_or_else(|e| e.into_inner());
            if s.generation != generation || !s.pending {
                return;
            }
            s.timer = None;
            if s.unanswered > 0 {
                warn!(
                    client_id,
                    unanswered = s.unanswered,
                    "client did not answer previous renegotiation offer; pending changes will resume after its answer"
                );
                return;
            }
            s.pending = false;
            s.pending_since = None;
            let wrapper = self.engine.peer_connection(client_id);
            if wrapper.is_some() {
                s.unanswered = 1;
            }
            (
                cfg.offer_sender.clone(),
                cfg.offer_guard.clone(),
                cfg.rate_limit,
                wrapper,
            )
        };

        let Some(wrapper) = wrapper else {
            return;
        };

        let mut created = false;
        let mut send_fn = || -> Result<(), PeerError> {
            let is_current = self
                .reneg_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reneg
                .get(client_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, expected));
            if !is_current
                || !self
                    .engine
                    .peer_connection(client_id)
                    .is_some_and(|cur| Arc::ptr_eq(&cur, &wrapper))
            {
                return Err(PeerError::NoPeer);
            }
            if wrapper.current_remote_description().is_none() {
                expected
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unanswered = 0;
                return Err(PeerError::PeerNotNegotiated);
            }
            self.router.prepare_subscriber(client_id);
            let mut offer = match wrapper.create_offer() {
                Ok(o) => o,
                Err(e) => {
                    expected
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .unanswered = 0;
                    debug!(client_id, error = %e, "renegotiation offer skipped");
                    return Err(e);
                }
            };
            created = true;
            let audio_cfg = self.router.channel_audio_for(client_id);
            if !audio_cfg.is_zero() {
                offer = rewrite_opus_fmtp(&offer, audio_cfg);
            }
            {
                let mut s = expected.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                s.sent.rotate_left(1);
                s.sent[RENEG_BURST - 1] = Some(now);
                s.offered_at = Some(now);
                s.outstanding = offer.clone();
                s.expired = 0;
                s.ignored = 0;
                s.parked = 0;
            }
            if let Some(ref send_cb) = sender {
                send_cb(client_id, &offer).map_err(PeerError::Other)?;
            }
            Ok(())
        };

        let err = match guard {
            Some(ref g) => g(client_id, &mut send_fn),
            None => send_fn(),
        };

        if let Err(e) = err {
            if !created {
                let retry = {
                    let mut s = expected.lock().unwrap_or_else(|e| e.into_inner());
                    s.unanswered = 0;
                    s.pending = true;
                    if e != PeerError::NoPeer && s.parked < RENEG_PARKED_RETRIES {
                        s.parked += 1;
                        if let Some(prev) = s.parked_timer.take() {
                            prev.stop();
                        }
                        let token = RenegTimerToken::new(Arc::clone(&self.timer_wake));
                        s.parked_timer = Some(token.clone());
                        Some((rate_limit.saturating_mul(1u32 << (s.parked - 1)), token))
                    } else {
                        None
                    }
                };
                if let Some((delay, token)) = retry {
                    let voice = Arc::downgrade(self);
                    let cid = client_id.to_owned();
                    let exp = Arc::clone(expected);
                    self.spawn_timer(delay, token, move || {
                        let Some(voice) = voice.upgrade() else {
                            return;
                        };
                        let still = voice
                            .reneg_mu
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .reneg
                            .get(&cid)
                            .is_some_and(|cur| Arc::ptr_eq(cur, &exp));
                        if still {
                            voice.resume_pending(&cid);
                        }
                    });
                }
                return;
            }
            self.arm_answer_watchdog(client_id, expected, &wrapper, Some(rate_limit));
            return;
        }
        self.arm_answer_watchdog(client_id, expected, &wrapper, None);
    }

    fn arm_answer_watchdog(
        self: &Arc<Self>,
        client_id: &str,
        st: &Arc<Mutex<RenegState>>,
        wrapper: &Arc<PeerConnectionWrapper>,
        explicit_delay: Option<Duration>,
    ) {
        let (delay, seq, token) = {
            let cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            if cfg.closed
                || !cfg
                    .reneg
                    .get(client_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, st))
            {
                return;
            }
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            if s.unanswered == 0 {
                return;
            }
            let delay = explicit_delay.unwrap_or_else(|| {
                let mut d = cfg.answer_timeout;
                for _ in 0..s.expired {
                    d = d.saturating_mul(2).min(RENEG_ANSWER_TIMEOUT_MAX);
                }
                d.min(RENEG_ANSWER_TIMEOUT_MAX)
            });
            s.offer_seq += 1;
            let seq = s.offer_seq;
            if let Some(t) = s.answer_timer.take() {
                t.stop();
            }
            let token = RenegTimerToken::new(Arc::clone(&self.timer_wake));
            s.answer_timer = Some(token.clone());
            (delay, seq, token)
        };

        let voice = Arc::downgrade(self);
        let cid = client_id.to_owned();
        let st_clone = Arc::clone(st);
        let wrapper_clone = Arc::clone(wrapper);
        self.spawn_timer(delay, token, move || {
            if let Some(voice) = voice.upgrade() {
                voice.redeliver_offer(&cid, &st_clone, seq, &wrapper_clone);
            }
        });
    }

    fn redeliver_offer(
        self: &Arc<Self>,
        client_id: &str,
        st: &Arc<Mutex<RenegState>>,
        seq: u64,
        wrapper: &Arc<PeerConnectionWrapper>,
    ) {
        let (offer, sender, guard, abandon) = {
            let cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            if cfg.closed
                || !cfg
                    .reneg
                    .get(client_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, st))
            {
                return;
            }
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            if s.offer_seq != seq || s.unanswered == 0 || s.outstanding.is_empty() {
                return;
            }
            s.answer_timer = None;
            (
                s.outstanding.clone(),
                cfg.offer_sender.clone(),
                cfg.offer_guard.clone(),
                s.ignored >= RENEG_MAX_REDELIVERIES,
            )
        };

        if !self
            .engine
            .peer_connection(client_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur, wrapper))
        {
            return;
        }
        if wrapper.signaling_state() != SignalingState::HaveLocalOffer {
            {
                let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                if s.offer_seq == seq {
                    s.unanswered = 0;
                    s.outstanding.clear();
                }
            }
            self.resume_pending(client_id);
            return;
        }
        if abandon {
            warn!(
                client_id,
                "client ignored renegotiation offers; closing its peer connection"
            );
            if self.engine.close_peer_if(client_id, wrapper) {
                self.stop_reneg_if(client_id, st);
                self.router.detach_peer_keep_channel_if(client_id, wrapper);
                self.close_native_owned_by(client_id, wrapper);
            }
            return;
        }

        let mut send_fn = || -> Result<(), PeerError> {
            if !self
                .engine
                .peer_connection(client_id)
                .is_some_and(|cur| Arc::ptr_eq(&cur, wrapper))
                || wrapper.signaling_state() != SignalingState::HaveLocalOffer
            {
                return Err(PeerError::NoPeer);
            }
            let changed = self.router.prepare_subscriber(client_id);
            let (redelivered, stripped) = self.router.sanitize_offer(client_id, &offer);
            if changed || stripped {
                st.lock().unwrap_or_else(|e| e.into_inner()).pending = true;
            }
            if let Some(ref send_cb) = sender {
                send_cb(client_id, &redelivered).map_err(PeerError::Other)?;
            }
            Ok(())
        };

        let res = match guard {
            Some(ref g) => g(client_id, &mut send_fn),
            None => send_fn(),
        };
        {
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            if s.offer_seq == seq {
                s.expired += 1;
                if res.is_ok() {
                    s.ignored += 1;
                }
            }
        }
        if matches!(res, Err(PeerError::NoPeer)) {
            return;
        }
        self.arm_answer_watchdog(client_id, st, wrapper, None);
    }

    fn redeliver_soon(
        self: &Arc<Self>,
        client_id: &str,
        wrapper: &Arc<PeerConnectionWrapper>,
        min_age: Duration,
    ) {
        let info = {
            let cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            let Some(st) = cfg.reneg.get(client_id) else {
                return;
            };
            let s = st.lock().unwrap_or_else(|e| e.into_inner());
            let stale = s.unanswered > 0
                && !s.outstanding.is_empty()
                && s.offered_at.is_some_and(|at| at.elapsed() >= min_age);
            if !stale {
                return;
            }
            let delay = if s.expired > 0 {
                None
            } else {
                Some(Duration::from_nanos(1))
            };
            (Arc::clone(st), delay)
        };
        self.arm_answer_watchdog(client_id, &info.0, wrapper, info.1);
    }

    fn resume_pending(self: &Arc<Self>, client_id: &str) {
        let st_opt = {
            let cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
            let Some(st) = cfg.reneg.get(client_id) else {
                return;
            };
            let s = st.lock().unwrap_or_else(|e| e.into_inner());
            if s.pending && s.unanswered == 0 && s.timer.is_none() {
                Some(Arc::clone(st))
            } else {
                None
            }
        };
        if let Some(st) = st_opt {
            self.schedule_renegotiate_for_state(client_id, Some(&st));
        }
    }

    fn stop_reneg(&self, client_id: &str) {
        let mut cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = cfg.reneg.remove(client_id) {
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = s.timer.take() {
                t.stop();
            }
            if let Some(t) = s.answer_timer.take() {
                t.stop();
            }
            if let Some(t) = s.parked_timer.take() {
                t.stop();
            }
        }
    }

    fn stop_reneg_if(&self, client_id: &str, expected: &Arc<Mutex<RenegState>>) {
        let mut cfg = self.reneg_mu.lock().unwrap_or_else(|e| e.into_inner());
        if cfg
            .reneg
            .get(client_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, expected))
            && let Some(st) = cfg.reneg.remove(client_id)
        {
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = s.timer.take() {
                t.stop();
            }
            if let Some(t) = s.answer_timer.take() {
                t.stop();
            }
            if let Some(t) = s.parked_timer.take() {
                t.stop();
            }
        }
    }

    fn spawn_timer<F>(&self, delay: Duration, token: RenegTimerToken, callback: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let wake = Arc::clone(&self.timer_wake);
        thread::spawn(move || {
            let deadline = Instant::now() + delay;
            let mut stop = wake.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*stop && !token.is_canceled() {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = wake
                    .1
                    .wait_timeout(stop, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                stop = next;
            }
            if *stop || token.is_canceled() {
                return;
            }
            drop(stop);
            callback();
        });
    }

    fn log_published_video_negotiation(&self, client_id: &str, offer_sdp: &str, answer_sdp: &str) {
        let sections = match published_video_sections(offer_sdp, answer_sdp) {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    client_id,
                    error = %e,
                    "webrtc published video negotiation unreadable"
                );
                return;
            }
        };
        for section in sections {
            let slot = self.router.slot_for(client_id, &section.track_id, true);
            if section.rejected() {
                warn!(
                    client_id,
                    %slot,
                    mid = %section.mid,
                    track_id = %section.track_id,
                    offer_direction = %section.offer_direction,
                    offer_formats = ?section.offer_formats,
                    answered = section.answered,
                    answer_port = section.answer_port,
                    answer_direction = %section.answer_direction,
                    answer_formats = ?section.answer_formats,
                    "webrtc published video rejected in answer"
                );
            } else {
                info!(
                    client_id,
                    %slot,
                    mid = %section.mid,
                    track_id = %section.track_id,
                    offer_direction = %section.offer_direction,
                    offer_formats = ?section.offer_formats,
                    answer_port = section.answer_port,
                    answer_direction = %section.answer_direction,
                    answer_formats = ?section.answer_formats,
                    "webrtc published video negotiated"
                );
            }
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.close();
    }
}
