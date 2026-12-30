//! When to restart ICE, when to replace the whole peer, when a relay lease
//! needs a new path and when a silent speaker needs a new offer. Pure
//! schedules: the sessions feed them time and carry out what is due.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

const FIRST_RESTART_DISCONNECTED: Duration = ms(500);
const ICE_BACKOFF: [Duration; 4] = [ms(1_000), ms(2_000), ms(5_000), ms(15_000)];

/// The ICE restarts of one peer until it connects again.
#[derive(Default)]
pub(crate) struct Ladder {
    failures: usize,
    at: Option<Instant>,
    /// The waiting step is the grace of a "disconnected" path.
    grace: bool,
}

impl Ladder {
    /// Plans the next step. `true`: every step was used, replace the peer.
    pub(crate) fn schedule(&mut self, failed: bool, now: Instant) -> bool {
        // A failure during the grace step restarts now.
        if self.at.is_some() && failed && self.failures == 1 && self.grace {
            *self = Self::default();
        }
        if self.at.is_some() {
            return false;
        }
        if self.failures > ICE_BACKOFF.len() {
            return true;
        }
        self.grace = self.failures == 0 && !failed;
        let delay = match self.failures {
            0 if failed => Duration::ZERO,
            0 => FIRST_RESTART_DISCONNECTED,
            n => ICE_BACKOFF[n - 1],
        };
        self.failures += 1;
        self.at = Some(now + delay);
        false
    }

    pub(crate) fn take_due(&mut self, now: Instant) -> bool {
        self.at.take_if(|at| *at <= now).is_some()
    }

    /// The network changed: a waiting ladder starts over.
    pub(crate) fn nudge(&mut self, failed: bool, now: Instant) {
        if self.at.is_some() {
            *self = Self::default();
            self.schedule(failed, now);
        }
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.at.is_none() && self.failures > ICE_BACKOFF.len()
    }

    pub(crate) fn at(&self) -> Option<Instant> {
        self.at
    }
}

const REBUILD_MIN: Duration = ms(1_000);
const REBUILD_COOLDOWN: [Duration; 3] = [ms(30_000), ms(60_000), ms(120_000)];
const REBUILD_WATCHDOG: Duration = ms(30_000);

/// Replacements of the peer in one voice scope, at a bounded rate.
#[derive(Default)]
pub(crate) struct Rebuild {
    attempts: usize,
    next: Option<Instant>,
    at: Option<Instant>,
    watchdog: Option<Instant>,
}

impl Rebuild {
    pub(crate) fn schedule(&mut self, now: Instant) {
        self.watchdog = None;
        let soonest = now + REBUILD_MIN;
        self.at
            .get_or_insert(self.next.map_or(soonest, |next| next.max(soonest)));
    }

    /// A start is under way; one that hangs is replaced too.
    pub(crate) fn started(&mut self, now: Instant) {
        self.at = None;
        self.watchdog = Some(now + REBUILD_WATCHDOG);
    }

    /// The budget stays: a stable connection outlives the cooldown anyway.
    pub(crate) fn connected(&mut self) {
        self.at = None;
        self.watchdog = None;
    }

    pub(crate) fn take_due(&mut self, now: Instant) -> bool {
        if self.watchdog.is_some_and(|at| at <= now) {
            self.schedule(now);
        }
        if self.at.take_if(|at| *at <= now).is_none() {
            return false;
        }
        let cooldown = REBUILD_COOLDOWN[self.attempts.min(REBUILD_COOLDOWN.len() - 1)];
        self.attempts += 1;
        self.next = Some(now + cooldown);
        true
    }

    pub(crate) fn at(&self) -> Option<Instant> {
        self.at.into_iter().chain(self.watchdog).min()
    }
}

const SPEAKER_STRIKES: u32 = 2;
const RESYNC_COOLDOWN: [Duration; 4] = [ms(2_000), ms(5_000), ms(15_000), ms(30_000)];
pub(crate) const SPEAKER_SAMPLE: Duration = ms(5_000);

/// What the local receiver of a member's microphone looks like.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Receiver {
    Missing,
    /// Packets so far of this SSRC.
    Packets(u32, u64),
}

/// Finds members the server reports as speaking while nothing arrives.
#[derive(Default)]
pub(crate) struct SpeakerWatch {
    last: HashMap<String, (u32, u64)>,
    strikes: HashMap<String, u32>,
    attempts: usize,
    next: Option<Instant>,
}

impl SpeakerWatch {
    /// A replacement peer keeps the budget.
    pub(crate) fn new_peer(&mut self) {
        self.last.clear();
        self.strikes.clear();
    }

    /// One sample. `true`: offer again to get the missing media.
    /// `keyed` says whether we could decrypt that member at all; a new offer
    /// does not supply a key.
    pub(crate) fn sample(
        &mut self,
        speaking: &HashSet<String>,
        receiver: impl Fn(&str) -> Receiver,
        keyed: impl Fn(&str) -> bool,
        now: Instant,
    ) -> bool {
        self.strikes.retain(|id, _| speaking.contains(id));
        let mut silent = Vec::new();
        for id in speaking {
            let evidence = match receiver(id) {
                Receiver::Missing => true,
                Receiver::Packets(ssrc, packets) => {
                    // The first sample of a stream is only the baseline.
                    let before = self.last.insert(id.clone(), (ssrc, packets));
                    before.is_some_and(|(s, p)| s == ssrc && packets <= p)
                }
            };
            let strikes = self.strikes.entry(id.clone()).or_default();
            *strikes = if evidence { *strikes + 1 } else { 0 };
            if *strikes >= SPEAKER_STRIKES && keyed(id) {
                silent.push(id.clone());
            }
        }
        // Silence between two sentences is not a stall.
        self.last.retain(|id, _| speaking.contains(id));
        if silent.is_empty() || self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = Some(now + RESYNC_COOLDOWN[self.attempts.min(RESYNC_COOLDOWN.len() - 1)]);
        self.attempts += 1;
        for id in silent {
            self.strikes.remove(&id);
        }
        true
    }
}

const LEASE_CHECK: Duration = ms(15_000);
const LEASE_BACKOFF: [Duration; 4] = [ms(1_000), ms(5_000), ms(15_000), ms(30_000)];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Care {
    Nothing,
    /// Ask for the current lease.
    Fetch,
    /// Restart ICE onto the new relay.
    Restart,
    /// The media never moved to the new relay.
    Failed,
}

/// Renewed relay credentials: a new lease only counts once the media left
/// the old relay address.
pub(crate) struct RelayCare {
    generation: u64,
    check_at: Instant,
    fetching: bool,
    /// Waiting for the new allocation.
    allocating: bool,
    old: Option<String>,
    attempts: usize,
    restart_after: Instant,
}

impl RelayCare {
    pub(crate) fn new(generation: u64, now: Instant) -> Self {
        Self {
            generation,
            check_at: now + LEASE_CHECK,
            fetching: false,
            allocating: false,
            old: None,
            attempts: 0,
            restart_after: now,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// `ready`: a new allocation exists. Until then the old one is kept.
    pub(crate) fn poll(&mut self, ready: bool, now: Instant) -> Care {
        if self.allocating && ready {
            self.allocating = false;
            self.restart_after = now + ms(1_000);
            return Care::Restart;
        }
        if self.fetching || now < self.check_at {
            return Care::Nothing;
        }
        self.fetching = true;
        Care::Fetch
    }

    pub(crate) fn at(&self) -> Option<Instant> {
        (!self.fetching).then_some(self.check_at)
    }

    /// Something says the lease or the network changed: check now.
    pub(crate) fn wake(&mut self, now: Instant) {
        self.check_at = now;
    }

    pub(crate) fn fetch_failed(&mut self, now: Instant) -> Care {
        self.fetching = false;
        self.check_at = now + LEASE_CHECK;
        if self.generation > 0 {
            Care::Failed
        } else {
            Care::Nothing
        }
    }

    /// A lease arrived. `selected` is [`crate::peer::Peer::selected_relay`].
    /// `true`: install its servers with [`crate::peer::Peer::replace_relays`].
    pub(crate) fn fetched(
        &mut self,
        generation: u64,
        selected: Option<Option<String>>,
        connected: bool,
        now: Instant,
    ) -> (bool, Care) {
        self.fetching = false;
        self.check_at = now + LEASE_CHECK;
        if generation == 0 || generation < self.generation {
            return (false, Care::Nothing);
        }
        if generation > self.generation {
            self.generation = generation;
            self.attempts = 0;
            self.old = selected.flatten();
            self.allocating = true;
            return (true, Care::Nothing);
        }
        if self.old.is_none() || self.allocating {
            return (false, Care::Nothing);
        }
        if connected && selected.is_some_and(|now| now != self.old) {
            self.old = None;
            self.attempts = 0;
            return (false, Care::Nothing);
        }
        if now < self.restart_after {
            return (false, Care::Nothing);
        }
        let Some(delay) = LEASE_BACKOFF.get(self.attempts) else {
            return (false, Care::Failed);
        };
        self.attempts += 1;
        self.restart_after = now + *delay;
        self.check_at = self.check_at.max(self.restart_after);
        (false, Care::Restart)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ladder_restarts_five_times_and_then_gives_up() {
        let start = Instant::now();
        let (mut ladder, mut now) = (Ladder::default(), start);
        assert!(!ladder.schedule(false, now));
        assert_eq!(ladder.at(), Some(start + ms(500)));
        // The path fails during the grace step.
        assert!(!ladder.schedule(true, now));
        for wait in [0, 1_000, 2_000, 5_000, 15_000] {
            assert_eq!(ladder.at(), Some(now + ms(wait)));
            now += ms(wait);
            assert!(ladder.take_due(now) && !ladder.take_due(now));
            let exhausted = ladder.schedule(true, now);
            assert_eq!(exhausted, wait == 15_000);
        }
        assert!(ladder.exhausted());
    }

    #[test]
    fn a_network_change_restarts_only_a_waiting_ladder() {
        let now = Instant::now();
        let mut ladder = Ladder::default();
        ladder.nudge(true, now);
        assert_eq!(ladder.at(), None);
        for _ in 0..3 {
            ladder.schedule(true, now);
            ladder.at = None;
        }
        ladder.schedule(true, now);
        assert_eq!(ladder.at(), Some(now + ms(5_000)));
        ladder.nudge(true, now);
        assert_eq!(ladder.at(), Some(now));
    }

    #[test]
    fn rebuilds_are_rate_limited_and_a_hanging_start_is_replaced() {
        let mut now = Instant::now();
        let mut rebuild = Rebuild::default();
        rebuild.schedule(now);
        now += ms(1_000);
        assert!(rebuild.take_due(now));
        rebuild.started(now);
        assert!(!rebuild.take_due(now + ms(29_999)));
        // The watchdog fires, the replacement follows a second later.
        assert!(!rebuild.take_due(now + ms(30_000)));
        assert!(rebuild.take_due(now + ms(31_000)));
        now += ms(31_000);
        rebuild.schedule(now);
        assert_eq!(rebuild.at(), Some(now + ms(60_000)));
    }

    #[test]
    fn a_silent_speaker_needs_two_samples_and_a_key() {
        let mut now = Instant::now();
        let speaking = HashSet::from(["7".to_owned()]);
        let mut watch = SpeakerWatch::default();
        let mut sample = |r: Receiver, keyed: bool| {
            now += SPEAKER_SAMPLE;
            watch.sample(&speaking, |_| r, |_| keyed, now)
        };
        // Baseline, progress, one stall, progress.
        for (packets, want) in [(1, false), (2, false), (2, false), (3, false), (3, false)] {
            assert_eq!(sample(Receiver::Packets(1, packets), true), want);
        }
        assert!(sample(Receiver::Packets(1, 3), true));
        // A new stream is a new baseline; without a key no offer helps.
        assert!(!sample(Receiver::Packets(2, 0), true));
        assert!(!sample(Receiver::Missing, false));
        assert!(!sample(Receiver::Missing, false));
        assert!(sample(Receiver::Missing, true));
    }

    #[test]
    fn a_new_lease_counts_only_after_the_media_moved() {
        let start = Instant::now();
        let mut care = RelayCare::new(1, start);
        let old = Some(Some("10.0.0.1:5".to_owned()));
        assert_eq!(care.poll(true, start), Care::Nothing);
        let mut now = start + LEASE_CHECK;
        assert_eq!(care.poll(true, now), Care::Fetch);
        assert_eq!(care.poll(true, now), Care::Nothing);
        assert_eq!(
            care.fetched(2, old.clone(), true, now),
            (true, Care::Nothing)
        );
        assert_eq!(care.poll(false, now), Care::Nothing);
        assert_eq!(care.poll(true, now), Care::Restart);
        for _ in 0..4 {
            now += ms(60_000);
            assert_eq!(
                care.fetched(2, old.clone(), true, now),
                (false, Care::Restart)
            );
        }
        now += ms(60_000);
        assert_eq!(care.fetched(2, old, true, now), (false, Care::Failed));
        let new = Some(Some("10.0.0.1:6".to_owned()));
        assert_eq!(
            care.fetched(2, new.clone(), true, now),
            (false, Care::Nothing)
        );
        assert_eq!(care.fetched(2, new, true, now), (false, Care::Nothing));
        assert_eq!(care.fetched(1, None, true, now), (false, Care::Nothing));
        assert_eq!(care.fetch_failed(now), Care::Failed);
    }
}
