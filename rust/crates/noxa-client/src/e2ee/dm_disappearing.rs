//! Disappearing direct messages: timer options, expiry sweep, display-start
//! activation, late-edit redaction reopening, and protected archive redaction
//! (port of `client/dm_disappearing.go`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use noxa_netproto::DM_ACTION_EDIT;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::ratchet::{
    DM_TIMER_SKEW_SECS, RATCHET_PROTOCOL, RatchetConsumer, RatchetIntent, RatchetRecord,
    new_client_msg_id, ratchet_failure, ratchet_semantic_key, ratchet_sent,
};

pub use crate::ratchet::wire::{
    DM_DISAPPEAR_MAX_TTL, RATCHET_EXPIRED_BODY, ratchet_body_disappearing, ratchet_chat_body_with,
    ratchet_redacted_archive, valid_disappear_ttl,
};

use super::dm_context::{DmEntry, DmHistoryStore, DmLog};

/// Disappearing-message timer options offered by the UI in seconds
/// (`dmDisappearOptions`).
pub const DM_DISAPPEAR_OPTIONS: [i64; 5] = [30, 300, 3600, 86_400, 604_800];

/// Event name emitted to the frontend when messages expire (`dmDisappearEvent`).
pub const DM_DISAPPEAR_EVENT: &str = "dm_expired";

/// Default sweeper tick interval (`dmDisappearSweepInterval`).
pub const DM_DISAPPEAR_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum spacing between archive redaction scans (`dmRedactRetry`).
pub const DM_REDACT_RETRY: Duration = Duration::from_secs(30);

/// Number of scans an unbound expired message may miss across connected
/// archives before being considered fully redacted (`dmRedactGiveUp`).
pub const DM_REDACT_GIVE_UP: usize = 5;

/// Maximum per-key miss entries retained in memory for pending redactions.
const MAX_REDACT_MISSES: usize = 4096;

/// Reports whether `seconds` is one of the offered disappearing-message timers.
#[must_use]
pub const fn is_offered_disappear_option(seconds: i64) -> bool {
    matches!(seconds, 30 | 300 | 3600 | 86_400 | 604_800)
}

/// Expiry timestamp assigned to one message (`DMExpiry`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmExpiry {
    #[serde(rename = "from_unique_id")]
    pub from: String,
    pub client_msg_id: String,
    pub expires_at: i64,
}

/// Identifies one expired message in a `"dm_expired"` event (`dmExpiredMessage`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmExpiredMessage {
    #[serde(rename = "from_unique_id")]
    pub from: String,
    pub client_msg_id: String,
}

/// Applies the disappearing fields of a new direct [`RatchetRecord`] to a
/// [`DmLog`] and [`DmEntry`] (`applyRatchetDisappearing`). Returns `false` for
/// an already-redacted (expired) record, which must never reappear.
pub fn apply_ratchet_disappearing_entry(
    log: &mut DmLog,
    entry: &mut DmEntry,
    r: &RatchetRecord,
    now_unix: i64,
) -> bool {
    let (ttl, timer, expired) = ratchet_body_disappearing(&r.body);
    if expired {
        return false;
    }
    if let Some(t) = timer {
        entry.timer = Some(t);
        let mut order = r.sent_at;
        let limit = (now_unix as f64) + DM_TIMER_SKEW_SECS;
        if !r.is_self && order > limit {
            order = limit;
        }
        if order >= log.disappearing_at {
            log.disappearing = t;
            log.disappearing_at = order;
        }
        return true;
    }
    if ttl > 0 {
        entry.ttl = ttl;
        if r.is_self {
            entry.expires_at = (r.sent_at as i64).saturating_add(ttl);
        }
    }
    true
}

/// The time to live of the own message `logical_id` to `peer` (`0` = it stays):
/// the newest timer of the local log and of `records`, the archive oldest
/// first. A message that was already handed over keeps the time it has.
#[must_use]
pub fn direct_message_ttl(
    log: &DmLog,
    peer: &str,
    logical_id: &str,
    records: &[RatchetRecord],
    now_unix: f64,
) -> i64 {
    let (mut current, mut at) = (log.disappearing, log.disappearing_at);
    for r in records {
        if r.protocol != RATCHET_PROTOCOL || r.scope != "direct" || r.peer != peer {
            continue;
        }
        let (ttl, timer, _) = ratchet_body_disappearing(&r.body);
        if r.is_self && r.purpose == "chat" && r.logical_id == logical_id {
            return ttl;
        }
        let Some(timer) = timer else { continue };
        if !r.is_self && r.sent_at > now_unix + DM_TIMER_SKEW_SECS {
            // The archive does not say when such a change arrived. It can turn
            // the timer on but not off, so nothing stays by mistake.
            if current == 0 {
                current = timer;
            }
        } else if r.sent_at >= at {
            (current, at) = (timer, r.sent_at);
        }
    }
    if valid_disappear_ttl(current) {
        current
    } else {
        0
    }
}

/// Marks an expired entry for redaction again when a late edit arrives
/// (`reopenRedactionForLateEdit`).
pub fn reopen_redaction_for_late_edit(entry: &mut DmEntry, purpose: &str) -> bool {
    if !entry.expired || purpose != DM_ACTION_EDIT {
        return false;
    }
    entry.redacted = false;
    true
}

struct DisappearInner {
    /// Earliest pending expiry: `0` = unknown (scan all), `-1` = none pending,
    /// otherwise Unix seconds.
    next: i64,
    redact: bool,
    redact_at: Option<Instant>,
    misses: HashMap<String, usize>,
    pending: Option<HashMap<String, String>>,
}

impl DisappearInner {
    /// Whether messages can be due, and whether archives wait for redaction.
    fn due(&self, now_unix: i64, now_inst: Instant, retry: Duration) -> (bool, bool) {
        let due = self.next == 0 || (self.next > 0 && self.next <= now_unix);
        let redact = self.redact
            && self
                .redact_at
                .is_none_or(|at| now_inst.saturating_duration_since(at) >= retry);
        (due, redact)
    }
}

/// Tracks disappearing-message sweep scheduling and pending archive redactions
/// (`dmDisappearState`).
pub struct DmDisappearState {
    inner: Mutex<DisappearInner>,
    reopened: AtomicU64,
    redact_retry: Duration,
    redact_give_up: usize,
}

impl Default for DmDisappearState {
    fn default() -> Self {
        Self::new()
    }
}

impl DmDisappearState {
    #[must_use]
    pub fn new() -> Self {
        Self::with_policy(DM_REDACT_RETRY, DM_REDACT_GIVE_UP)
    }

    /// Creates state with custom retry/give-up thresholds (useful for tests).
    #[must_use]
    pub fn with_policy(redact_retry: Duration, redact_give_up: usize) -> Self {
        Self {
            inner: Mutex::new(DisappearInner {
                next: 0,
                redact: false,
                redact_at: None,
                misses: HashMap::new(),
                pending: None,
            }),
            reopened: AtomicU64::new(0),
            redact_retry,
            redact_give_up,
        }
    }

    /// Lowers the next scheduled sweep time to `at` (Unix seconds)
    /// (`noteDisappearing`).
    pub fn note_disappearing(&self, at: i64) {
        if at <= 0 {
            return;
        }
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.next <= 0 || at < st.next {
            st.next = at;
        }
    }

    /// Looks through all logs again at the next sweep, those of another identity.
    pub fn rescan(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.reopened.fetch_add(1, Ordering::SeqCst);
        st.redact_at = None;
        st.next = 0;
        st.pending = None;
    }

    /// Whether [`Self::sweep`] has something to do.
    pub fn is_due(&self, now_unix: i64, now_inst: Instant) -> bool {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.due(now_unix, now_inst, self.redact_retry) != (false, false)
    }

    /// Bumps the late-edit reopening counter and invalidates cached pending
    /// redactions (`reopenDisappearingRedaction`).
    pub fn bump_and_reopen_redaction(&self) {
        self.reopened.fetch_add(1, Ordering::SeqCst);
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending = None;
        st.redact = true;
        st.redact_at = None;
    }

    /// Returns the current conversation disappearing timer in seconds (`0` = off)
    /// (`dmDisappearingTTL`). Fails closed on unreadable/corrupt local history
    /// so callers never send a permanent message when a timer cannot be loaded.
    pub fn disappearing_ttl(
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
        peer: &str,
    ) -> Result<i64, String> {
        if peer.is_empty() {
            return Ok(0);
        }
        let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let log = store.load(peer)?;
        if valid_disappear_ttl(log.disappearing) {
            Ok(log.disappearing)
        } else {
            Ok(0)
        }
    }

    /// Sends a disappearing-messages timer change over `consumer`
    /// (`SetDirectDisappearingForTab`).
    pub fn set_direct_disappearing(
        consumer: &RatchetConsumer,
        peer: &str,
        seconds: i64,
        notice: &str,
        now_secs_f64: f64,
    ) -> Result<(), String> {
        if peer.is_empty() || (seconds != 0 && !is_offered_disappear_option(seconds)) {
            return Err("invalid disappearing-messages timer".to_owned());
        }
        let text = if notice.is_empty() {
            "Disappearing messages changed"
        } else {
            notice
        };
        let intent = RatchetIntent {
            logical_id: format!("timer:{}", new_client_msg_id()),
            scope: "direct".to_owned(),
            peer: peer.to_owned(),
            purpose: "chat".to_owned(),
            body: ratchet_chat_body_with(text, now_secs_f64, 0, Some(seconds)),
            ..Default::default()
        };
        match ratchet_sent(consumer.send(intent)) {
            Ok(_) => Ok(()),
            Err(err) => Err(ratchet_failure(&err)),
        }
    }

    /// Starts expiry timers on received disappearing messages from `peer` that
    /// are now displayed (`startDisappearingWith`): those with a
    /// [`ratchet_semantic_key`] in `seen`.
    pub fn start_disappearing_with(
        &self,
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
        peer: &str,
        seen: &BTreeSet<String>,
        now_unix: i64,
    ) -> Result<Vec<DmExpiry>, String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let mut log = store.load(peer)?;
        let mut out = Vec::new();
        for e in &mut log.messages {
            if e.is_self || e.ttl <= 0 || e.expires_at != 0 || e.deleted || e.expired {
                continue;
            }
            if !seen.contains(&ratchet_semantic_key(&e.from_unique_id, &e.client_msg_id)) {
                continue;
            }
            e.expires_at = now_unix.saturating_add(e.ttl);
            out.push(DmExpiry {
                from: e.from_unique_id.clone(),
                client_msg_id: e.client_msg_id.clone(),
                expires_at: e.expires_at,
            });
            self.note_disappearing(e.expires_at);
        }
        if !out.is_empty() {
            store.save(log)?;
        }
        Ok(out)
    }

    /// Expires due messages in every log of `store` (`expireDueWith`).
    /// Returns `(expired_by_peer, need_redact, next_expiry_unix)`.
    pub fn expire_due_with(
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
        now_unix: i64,
    ) -> (BTreeMap<String, Vec<DmExpiredMessage>>, bool, i64) {
        let mut expired: BTreeMap<String, Vec<DmExpiredMessage>> = BTreeMap::new();
        let mut need_redact = false;
        let mut next: i64 = 0;

        for p in store.peers() {
            let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let mut log = match store.load(&p.unique_id) {
                Ok(l) => l,
                Err(err) => {
                    warn!(peer = %p.unique_id, error = %err, "disappearing messages: failed to load log; retrying next sweep");
                    let retry = now_unix.max(1);
                    if next == 0 || retry < next {
                        next = retry;
                    }
                    continue;
                }
            };
            let mut changed = false;
            let mut peer_expired = Vec::new();
            let mut peer_need_redact = false;
            for e in &mut log.messages {
                if e.expired {
                    if !e.redacted && e.protocol == RATCHET_PROTOCOL {
                        need_redact = true;
                    }
                    continue;
                }
                if e.expires_at <= 0 {
                    continue;
                }
                // Its time was taken from a clock that was ahead.
                // One that is behind would take it away too early.
                let latest = now_unix.saturating_add(e.ttl);
                if e.ttl > 0 && e.sent_at <= now_unix && e.expires_at > latest {
                    e.expires_at = latest;
                    changed = true;
                }
                if e.expires_at > now_unix {
                    if next == 0 || e.expires_at < next {
                        next = e.expires_at;
                    }
                    continue;
                }
                e.body.clear();
                e.deleted = true;
                e.expired = true;
                e.edited = false;
                e.redacted = e.protocol != RATCHET_PROTOCOL;
                if !e.redacted {
                    peer_need_redact = true;
                }
                peer_expired.push(DmExpiredMessage {
                    from: e.from_unique_id.clone(),
                    client_msg_id: e.client_msg_id.clone(),
                });
                changed = true;
            }
            if changed {
                let peer_key = log.peer.clone();
                if let Err(err) = store.save(log) {
                    warn!(peer = %peer_key, error = %err, "disappearing messages: failed to save expired log; retrying next sweep");
                    let retry = now_unix.max(1);
                    if next == 0 || retry < next {
                        next = retry;
                    }
                } else {
                    if peer_need_redact {
                        need_redact = true;
                    }
                    if !peer_expired.is_empty() {
                        expired.insert(peer_key, peer_expired);
                    }
                }
            }
        }
        (expired, need_redact, next)
    }

    /// Marks `done` semantic keys as redacted across `store` if `reopened` has
    /// not advanced past `generation` (`markRedactedWith`).
    pub fn mark_redacted_with(
        &self,
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
        done: &BTreeSet<String>,
        generation: u64,
    ) {
        if done.is_empty() {
            return;
        }
        {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if self.reopened.load(Ordering::SeqCst) == generation
                && let Some(ref mut pending) = st.pending
            {
                for k in done {
                    pending.remove(k);
                }
            }
        }
        for p in store.peers() {
            let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
            if self.reopened.load(Ordering::SeqCst) != generation {
                return;
            }
            if let Ok(mut log) = store.load(&p.unique_id) {
                let mut changed = false;
                for e in &mut log.messages {
                    if e.expired
                        && !e.redacted
                        && done.contains(&ratchet_semantic_key(&e.from_unique_id, &e.client_msg_id))
                    {
                        e.redacted = true;
                        changed = true;
                    }
                }
                if changed {
                    let _ = store.save(log);
                }
            }
        }
    }

    /// Lists expired `noxa-olm-v1` messages whose archive copy is not yet
    /// redacted: `semantic_key -> archive_server` (`pendingRedactionsWith`).
    pub fn pending_redactions_with(
        &self,
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
    ) -> HashMap<String, String> {
        {
            let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(ref cached) = st.pending {
                return cached.clone();
            }
        }
        let generation = self.reopened.load(Ordering::SeqCst);
        let mut out = HashMap::new();
        for p in store.peers() {
            let log = {
                let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
                store.load(&p.unique_id)
            };
            let Ok(log) = log else {
                continue;
            };
            for e in &log.messages {
                if e.expired && !e.redacted && e.protocol == RATCHET_PROTOCOL {
                    out.insert(
                        ratchet_semantic_key(&e.from_unique_id, &e.client_msg_id),
                        e.archive.clone(),
                    );
                }
            }
        }
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if self.reopened.load(Ordering::SeqCst) == generation {
            st.pending = Some(out.clone());
        }
        out
    }

    /// Redacts pending archive copies across connected `consumers` and reports
    /// whether nothing remains to redact (`redactPendingWith`).
    /// `all_tabs_have_session` should be `true` only when every connected tab
    /// currently has an active ratchet consumer.
    pub fn redact_pending_with(
        &self,
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
        consumers: &[Arc<RatchetConsumer>],
        all_tabs_have_session: bool,
    ) -> bool {
        let generation = self.reopened.load(Ordering::SeqCst);
        let pending = self.pending_redactions_with(dm_mu, store);
        if pending.is_empty() {
            return true;
        }
        let mut done: BTreeSet<String> = BTreeSet::new();
        let mut blocked: BTreeSet<String> = BTreeSet::new();
        let mut all_sessions = all_tabs_have_session && !consumers.is_empty();

        for c in consumers {
            let server = &c.namespace().server;
            let targets: BTreeSet<String> = pending
                .iter()
                .filter(|(_, archive)| archive.is_empty() || archive.as_str() == server.as_str())
                .map(|(k, _)| k.clone())
                .collect();
            if targets.is_empty() {
                continue;
            }
            match c.redact(&targets) {
                Ok((found, held)) => {
                    done.extend(found);
                    blocked.extend(held);
                }
                Err(err) => {
                    all_sessions = false;
                    warn!(error = %err, "disappearing messages: archive redaction failed");
                }
            }
        }

        {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            st.misses.retain(|k, _| pending.contains_key(k));
            for (k, archive) in &pending {
                if done.contains(k) || blocked.contains(k) {
                    st.misses.remove(k);
                } else if archive.is_empty() && all_sessions {
                    if !st.misses.contains_key(k) && st.misses.len() >= MAX_REDACT_MISSES {
                        continue;
                    }
                    let count = st.misses.entry(k.clone()).or_insert(0);
                    *count += 1;
                    if *count >= self.redact_give_up {
                        done.insert(k.clone());
                        st.misses.remove(k);
                    }
                }
            }
        }
        self.mark_redacted_with(dm_mu, store, &done, generation);
        done.len() == pending.len() && self.reopened.load(Ordering::SeqCst) == generation
    }

    /// Runs one sweep tick against `store` (`sweepDisappearing` +
    /// `sweepDisappearingWith`), invoking `on_expired(peer, messages)` for
    /// every peer with newly expired entries.
    #[allow(clippy::too_many_arguments)]
    pub fn sweep<F>(
        &self,
        dm_mu: &Mutex<()>,
        store: &DmHistoryStore,
        consumers: &[Arc<RatchetConsumer>],
        all_tabs_have_session: bool,
        now_unix: i64,
        now_inst: Instant,
        mut on_expired: F,
    ) where
        F: FnMut(&str, &[DmExpiredMessage]),
    {
        let (due, mut redact, mut pending_redact) = {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let (due, redact) = st.due(now_unix, now_inst, self.redact_retry);
            if due {
                // Reset `next` before scanning so any `note_disappearing(at)`
                // arriving mid-sweep (even for `at > seen`) is captured and
                // merged with the scan result below.
                st.next = -1;
            }
            (due, redact, st.redact)
        };
        if !due && !redact {
            return;
        }
        let generation = self.reopened.load(Ordering::SeqCst);
        if due {
            let (expired, more, next) = Self::expire_due_with(dm_mu, store, now_unix);
            pending_redact = pending_redact || more;
            redact = redact || !expired.is_empty();
            if !expired.is_empty() {
                let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                st.pending = None;
            }
            for (peer, list) in &expired {
                on_expired(peer, list);
            }
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let noted = st.next;
            st.next = match (noted > 0, next > 0) {
                (true, true) => noted.min(next),
                (true, false) => noted,
                (false, true) => next,
                (false, false) => -1,
            };
        }
        if redact && pending_redact {
            pending_redact =
                !self.redact_pending_with(dm_mu, store, consumers, all_tabs_have_session);
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            st.redact_at = Some(now_inst);
        }
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.redact = pending_redact || self.reopened.load(Ordering::SeqCst) != generation;
    }
}
