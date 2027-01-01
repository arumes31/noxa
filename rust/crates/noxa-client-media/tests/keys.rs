//! The key engine against vectors from the web client's code, and its rules
//! under virtual time (the cases of `client/frontend/unit/media-keys*.mjs`).

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use base64::Engine as _;
use noxa_client::e2ee::{MediaKeyEvent, MediaKeyRequest};
use noxa_client_media::crypto::{Slot, SlotKeys};
use noxa_client_media::keys::*;
use noxa_framecrypt::Codec;
use serde_json::{Value, json};

const CHANNEL: MediaScope = MediaScope::Channel(5);

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/testdata/media-key-vectors.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn event(body: &Value, sender: &str, device: &str) -> MediaKeyEvent {
    let mut v = body.clone();
    v["sender"] = json!(sender);
    v["sender_device"] = json!(device);
    serde_json::from_value(v).unwrap()
}

fn delivered(req: &MediaKeyRequest, sender: &str, device: &str) -> MediaKeyEvent {
    event(&serde_json::to_value(req).unwrap(), sender, device)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn matches_the_web_client() {
    let v = vectors();
    let control = parse_control(&event(&v["body"], "a", "b"), &CHANNEL).unwrap();
    assert_eq!((control.kid, control.count), (3, 3));
    let same = |keys: &SlotKeys, want: &Value| {
        for slot in Slot::ALL {
            assert_eq!(
                hex(&keys[slot as usize][..]),
                want[slot.as_str()],
                "{slot:?}"
            );
        }
    };
    same(&control.keys, &v["keys"]);
    let next = ratchet_keys(&control.keys);
    same(&next, &v["ratcheted"]);
    same(&ratchet_keys(&next), &v["twice"]);
    let members = v["members"].as_array().unwrap();
    let ids = members.iter().map(|m| {
        (
            m["principal"].as_str().unwrap(),
            m["device"].as_str().unwrap(),
        )
    });
    assert_eq!(membership_digest(ids), v["digest"]);
}

#[test]
fn control_parsing_is_strict() {
    let good = vectors()["body"].clone();
    let reason = |change: &dyn Fn(&mut Value)| {
        let mut body = good.clone();
        change(&mut body);
        parse_control(&event(&body, "a", "b"), &CHANNEL).err()
    };
    assert_eq!(reason(&|_| ()), None);
    assert_eq!(reason(&|b| b["kind"] = json!("other")), Some("kind"));
    assert_eq!(reason(&|b| b["scope"]["id"] = json!("6")), Some("scope"));
    assert_eq!(
        reason(&|b| b["scope"]["type"] = json!("call-media")),
        Some("scope")
    );
    assert_eq!(reason(&|b| b["epoch"] = json!(0)), Some("epoch"));
    assert_eq!(reason(&|b| b["data"]["v"] = json!(2)), Some("version"));
    assert_eq!(reason(&|b| b["data"]["extra"] = json!(1)), Some("data"));
    assert_eq!(reason(&|b| b["data"]["kid"] = json!(16)), Some("data"));
    assert_eq!(reason(&|b| b["data"]["n"] = json!(0)), Some("data"));
    assert_eq!(
        reason(&|b| b["data"]["client"] = json!("a b")),
        Some("data")
    );
    assert_eq!(
        reason(&|b| b["data"]["keys"]["cam"] = json!("AAAA")),
        Some("keys")
    );
    assert_eq!(
        reason(&|b| b["data"]["keys"]["cam"] = Value::Null),
        Some("data")
    );
}

fn member(n: usize, tag: &str) -> RosterMember {
    RosterMember {
        client_id: format!("c{n}"),
        unique_id: format!("{tag}-u{n}"),
        media_device: format!("d{n}"),
        scope: CHANNEL,
        invisible: false,
        nickname: String::new(),
    }
}

fn identity(n: usize, tag: &str) -> Identity {
    let m = member(n, tag);
    Identity {
        client_id: m.client_id,
        principal: m.unique_id,
        device: m.media_device,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    After(u64),
    Never,
    /// The server takes it, and it never reaches the other engine.
    Lost,
    Fail(&'static str),
}

/// Arrival, sender, receiver, send number and what arrives.
type Travelling = (Instant, usize, usize, u64, Result<MediaKeyRequest, String>);

/// Engines in one channel with virtual time and a scripted key transport.
struct World {
    tag: String,
    clock: Clock,
    engines: BTreeMap<usize, KeyEngine>,
    roster: Vec<usize>,
    wire: Vec<Travelling>,
    route: Box<dyn Fn(usize, usize) -> Route>,
    /// Every control that left an engine: (time, from, to, epoch).
    sends: Vec<(Instant, usize, usize, u64)>,
    rtp: u32,
}

impl World {
    fn new(tag: &str) -> Self {
        Self {
            tag: tag.to_owned(),
            clock: Clock::now(),
            engines: BTreeMap::new(),
            roster: Vec::new(),
            wire: Vec::new(),
            route: Box::new(|_, _| Route::After(20)),
            sends: Vec::new(),
            rtp: 0,
        }
    }

    fn members(&self) -> Vec<RosterMember> {
        self.roster.iter().map(|&n| member(n, &self.tag)).collect()
    }

    fn announce(&mut self) {
        let roster = self.members();
        for (n, e) in &mut self.engines {
            if self.roster.contains(n) {
                e.set_roster(roster.clone(), self.clock);
            }
        }
        self.collect();
    }

    /// Adds a member with an engine of its own.
    fn join(&mut self, n: usize) {
        self.roster.push(n);
        let conn = format!("{}-{n}", self.tag);
        let e = KeyEngine::start(
            identity(n, &self.tag),
            CHANNEL,
            &conn,
            self.members(),
            self.clock,
        );
        self.engines.insert(n, e.unwrap());
        self.announce();
    }

    /// Adds a member that is only a name in the roster.
    fn ghost(&mut self, n: usize) {
        self.roster.push(n);
        self.announce();
    }

    fn leave(&mut self, n: usize) {
        self.roster.retain(|&m| m != n);
        self.announce();
    }

    fn collect(&mut self) {
        for (&from, e) in &mut self.engines {
            while let Some(send) = e.poll_send() {
                let to: usize = send.request.device[1..].parse().unwrap();
                let epoch = send.request.epoch.unsigned_abs();
                self.sends.push((self.clock.mono, from, to, epoch));
                let (after, outcome) = match (self.route)(from, to) {
                    Route::After(ms) => (ms, Ok(send.request)),
                    Route::Fail(code) => (5, Err(code.to_owned())),
                    Route::Never => continue,
                    Route::Lost => {
                        self.wire
                            .push((self.clock.mono, from, 0, send.id, Ok(send.request)));
                        continue;
                    }
                };
                let at = self.clock.mono + Duration::from_millis(after);
                self.wire.push((at, from, to, send.id, outcome));
            }
        }
    }

    fn advance(&mut self, ms: u64) {
        self.advance_with(ms, |_| ());
    }

    /// Runs until `ms` later, calling `each` after every event.
    fn advance_with(&mut self, ms: u64, mut each: impl FnMut(&mut Self)) {
        let end = self.clock.mono + Duration::from_millis(ms);
        for round in 0.. {
            assert!(round < 200_000, "the engine spins");
            let engines = self.engines.values().map(KeyEngine::poll_timeout);
            let next = engines
                .chain(self.wire.iter().map(|w| w.0))
                .min()
                .unwrap_or(end);
            let next = next.max(self.clock.mono).min(end);
            self.clock.wall_ms += (next - self.clock.mono).as_millis() as u64;
            self.clock.mono = next;
            let clock = self.clock;
            for (_, from, to, id, outcome) in self.wire.extract_if(.., |w| w.0 <= next) {
                if let Ok(req) = &outcome
                    && let Some(e) = self.engines.get_mut(&to)
                {
                    let sender = identity(from, &self.tag);
                    let _ = e.receive(delivered(req, &sender.principal, &sender.device), clock);
                }
                if let Some(e) = self.engines.get_mut(&from) {
                    e.sent(id, outcome.map(|_| ()), clock);
                }
            }
            for e in self.engines.values_mut() {
                e.handle_timeout(clock);
                e.poll_status(next);
            }
            self.collect();
            each(self);
            if next == end && self.wire.iter().all(|w| w.0 > end) {
                return;
            }
        }
    }

    fn encrypt(&mut self, from: usize) -> Option<Vec<u8>> {
        self.rtp += 960;
        let rtp = self.rtp;
        let crypto = self.engines.get_mut(&from).unwrap().crypto();
        crypto
            .encrypt(Slot::Mic, Codec::Opus, &[0xf8, 1, 2, 3], 7, rtp)
            .ok()
    }

    fn opens(&mut self, from: usize, to: usize, frame: &[u8]) -> bool {
        let now = self.clock.mono;
        let crypto = self.engines.get_mut(&to).unwrap().crypto();
        crypto.decrypt(&format!("c{from}"), Slot::Mic, Codec::Opus, frame, now)
            == Ok(vec![0xf8, 1, 2, 3])
    }

    fn heard(&mut self, from: usize, to: usize) -> bool {
        self.encrypt(from).is_some_and(|f| self.opens(from, to, &f))
    }

    fn status(&self, n: usize) -> KeyStatus {
        self.engines[&n].status()
    }
}

#[test]
fn everyone_hears_everyone_and_the_status_names_the_holders() {
    let mut w = World::new("all");
    (1..=3).for_each(|n| w.join(n));
    w.advance(5_000);
    for from in 1..=3 {
        for to in (1..=3).filter(|&to| to != from) {
            assert!(w.heard(from, to), "{from} to {to}");
        }
    }
    let status = w.status(1);
    assert_eq!(status.state, KeyState::Encrypted);
    assert_eq!(
        (status.recipients, status.delivered, status.waiting),
        (2, 2, 0)
    );
    let holders: Vec<_> = status
        .key_holders
        .iter()
        .map(|r| r.device.as_str())
        .collect();
    assert_eq!(holders, ["d2", "d3"]);
    assert!(status.participants.iter().all(|p| p.sent && p.received));
    assert_eq!(w.engines[&1].verified_publisher("c2"), Some("all-u2"));
    // The own echo decrypts too.
    let echo = w.encrypt(1).unwrap();
    assert!(w.opens(1, 1, &echo));
}

#[test]
fn a_join_never_interrupts_listeners_and_never_opens_the_past() {
    let mut w = World::new("join");
    w.join(1);
    w.join(2);
    w.advance(20_000);
    let past = w.encrypt(1).unwrap();
    w.join(3);
    let mut joined = None;
    let start = w.clock.mono;
    w.advance_with(3_000, |w| {
        assert!(
            w.heard(1, 2),
            "the listener lost the sender during the join"
        );
        if joined.is_none() && w.heard(1, 3) {
            joined = Some(w.clock.mono - start);
        }
    });
    let joined = joined.expect("the joiner hears the sender");
    assert!(joined <= Duration::from_millis(200), "after {joined:?}");
    assert!(!w.opens(1, 3, &past), "the joiner opened an earlier frame");
}

#[test]
fn a_departed_member_cannot_open_later_frames() {
    let mut w = World::new("leave");
    (1..=3).for_each(|n| w.join(n));
    w.advance(20_000);
    assert!(w.heard(1, 3));
    w.leave(3);
    w.advance(2_200);
    for _ in 0..3 {
        let frame = w.encrypt(1).expect("sending goes on");
        assert!(!w.opens(1, 3, &frame));
        assert!(w.opens(1, 2, &frame));
        w.advance(4_000);
    }
}

/// Whether `device` can use an epoch of engine 1: it got it, or can ratchet
/// to it from one it got. Only a ratcheted epoch directly follows another;
/// fresh random keys skip at least one number.
fn held(w: &World, device: usize, epoch: u64) -> bool {
    let sent = w.sends.iter().filter(|s| s.1 == 1);
    let used: HashSet<u64> = sent.clone().map(|s| s.3).chain([epoch]).collect();
    let mut got = sent.filter(|s| s.2 == device).map(|s| s.3);
    got.any(|e| e <= epoch && (e..=epoch).all(|n| used.contains(&n)))
}

/// The removal bound: from [`REMOVAL_BOUND`] after it left, a device never
/// holds the epoch that encrypts, whatever stalls.
fn removals_hold(mut w: World, mut script: impl FnMut(&mut World, u64) -> Vec<(usize, bool)>) {
    let mut out: BTreeMap<usize, Instant> = BTreeMap::new();
    for step in 0..200 {
        for (n, joins) in script(&mut w, step) {
            if joins {
                out.remove(&n);
                w.ghost(n);
            } else {
                out.insert(n, w.clock.mono);
                w.leave(n);
            }
        }
        w.advance_with(150, |w| {
            let status = w.status(1);
            let sending = w.encrypt(1).is_some();
            for (&n, &at) in &out {
                if w.clock.mono - at >= REMOVAL_BOUND && sending {
                    assert!(!held(w, n, status.epoch), "step {step}: d{n} can listen");
                }
            }
        });
    }
    w.advance(30_000);
    assert!(w.encrypt(1).is_some(), "sending recovers");
    let last = w.status(1).epoch;
    assert!(out.keys().all(|&n| !held(&w, n, last)));
}

fn crowd(tag: &str, route: impl Fn(usize, usize) -> Route + 'static) -> World {
    let mut w = World::new(tag);
    w.join(1);
    (10..30).for_each(|n| w.ghost(n));
    w.advance(10_000);
    w.route = Box::new(route);
    w
}

#[test]
fn removal_bound_with_stalled_deliveries_and_joins() {
    removals_hold(crowd("stall", |_, _| Route::Never), |_, step| match step {
        5 => vec![(10, false)],
        20 => vec![(11, false), (12, false)],
        n if n > 30 && n % 13 == 0 => vec![(100 + n as usize, true)],
        n if n > 30 && n % 17 == 0 => vec![(13 + n as usize / 17, false)],
        _ => vec![],
    });
}

#[test]
fn roster_changes_never_postpone_a_removal() {
    removals_hold(
        crowd("starve", |_, _| Route::After(40)),
        |_, step| match step {
            0 => vec![(10, false)],
            n if n < 100 && n % 2 == 1 => vec![(29, false)],
            n if n < 100 => vec![(29, true)],
            _ => vec![],
        },
    );
}

#[test]
fn removal_during_a_waiting_epoch_and_a_wall_clock_step_back() {
    removals_hold(
        crowd("step", |_, to| {
            if to % 3 == 0 {
                Route::Never
            } else {
                Route::After(700)
            }
        }),
        |w, step| {
            match step {
                4 => w.clock.wall_ms -= 3_600_000,
                10 => return vec![(200, true)],
                11 | 13 => return vec![(step as usize, false)],
                _ => {}
            }
            vec![]
        },
    );
}

#[test]
fn failed_deliveries_are_retried_until_they_arrive() {
    let mut w = World::new("retry");
    w.join(1);
    w.route = Box::new(|_, to| {
        if to == 3 {
            Route::Fail("device_unavailable")
        } else {
            Route::After(20)
        }
    });
    w.ghost(2);
    w.ghost(3);
    w.advance(5_000);
    let status = w.status(1);
    assert_eq!(status.state, KeyState::Partial);
    assert_eq!(status.failed.len(), 1);
    assert_eq!(status.failed[0].reason, "device_unavailable");
    let before = w.sends.len();
    w.advance(100_000);
    assert!(
        w.sends[before..]
            .iter()
            .all(|s| s.2 == 3 && s.3 == status.epoch)
    );
    assert!(
        (3..=6).contains(&(w.sends.len() - before)),
        "bounded retries"
    );
    w.route = Box::new(|_, _| Route::After(20));
    w.advance(61_000);
    assert_eq!(w.status(1).state, KeyState::Encrypted);
}

#[test]
fn a_revoked_device_is_dropped_with_a_fresh_epoch() {
    let mut w = World::new("revoke");
    w.join(1);
    w.join(2);
    w.ghost(3);
    w.advance(10_000);
    let before = w.status(1).epoch;
    w.route = Box::new(|_, to| {
        if to == 3 {
            Route::Fail("revoked")
        } else {
            Route::After(20)
        }
    });
    w.ghost(4);
    w.advance(5_000);
    let status = w.status(1);
    assert!(status.epoch > before + 1 && !held(&w, 3, status.epoch));
    assert_eq!(status.devices, 2);
    let count = w.sends.len();
    w.advance(60_000);
    assert!(w.sends[count..].iter().all(|s| s.2 != 3));
}

#[test]
fn renewal_replaces_the_keys_without_a_gap() {
    let mut w = World::new("renew");
    w.join(1);
    w.join(2);
    w.advance(20_000);
    let before = w.status(1).epoch;
    w.advance_with(310_000, |w| assert!(w.heard(1, 2)));
    assert!(w.status(1).epoch > before + 1);
}

#[test]
fn only_the_roster_device_can_install_a_newer_key() {
    let mut w = World::new("bind");
    w.join(1);
    w.join(2);
    w.advance(20_000);
    let mut body = vectors()["body"].clone();
    body["data"]["client"] = json!("c2");
    body["epoch"] = json!(9_000_000_000_000_i64);
    let clock = w.clock;
    let e = w.engines.get_mut(&1).unwrap();
    assert_eq!(
        e.receive(event(&body, "mallory", "d2"), clock),
        Err("pending")
    );
    assert_eq!(
        e.receive(event(&body, "bind-u2", "d9"), clock),
        Err("pending")
    );
    assert_eq!(e.receive(event(&body, "bind-u1", "d1"), clock), Err("own"));
    assert_eq!(
        e.receive(event(&body, "bind-u2", "d2"), clock),
        Ok(9_000_000_000_000)
    );
    assert_eq!(
        e.receive(event(&body, "bind-u2", "d2"), clock),
        Err("stale")
    );
    body["epoch"] = json!(8_999_999_999_999_i64);
    assert_eq!(
        e.receive(event(&body, "bind-u2", "d2"), clock),
        Err("stale")
    );
}

#[test]
fn a_control_before_the_roster_entry_is_applied_later() {
    let mut w = World::new("early");
    w.join(1);
    w.advance(1_000);
    let mut body = vectors()["body"].clone();
    body["data"]["client"] = json!("c2");
    let clock = w.clock;
    let e = w.engines.get_mut(&1).unwrap();
    assert_eq!(
        e.receive(event(&body, "early-u2", "d2"), clock),
        Err("pending")
    );
    assert_eq!(e.verified_publisher("c2"), None);
    w.ghost(2);
    assert_eq!(w.engines[&1].verified_publisher("c2"), Some("early-u2"));
}

#[test]
fn an_invisible_session_sends_nothing() {
    let mut roster = vec![member(1, "ghost"), member(2, "ghost")];
    roster[0].invisible = true;
    let mut e = KeyEngine::start(identity(1, "ghost"), CHANNEL, "x", roster, Clock::now()).unwrap();
    assert!(e.is_invisible());
    assert!(e.poll_send().is_none());
}

#[test]
fn a_different_member_list_is_a_warning() {
    let mut w = World::new("members");
    w.join(1);
    w.join(2);
    w.advance(10_000);
    assert!(w.status(1).membership_mismatch.is_empty());
    // Only member 2 sees a third device.
    let mut roster = w.members();
    roster.push(member(3, "members"));
    let clock = w.clock;
    w.engines.get_mut(&2).unwrap().set_roster(roster, clock);
    w.advance(10_000);
    assert_eq!(w.status(1).membership_mismatch, ["c2"]);
    assert!(w.heard(2, 1));
}

#[test]
fn moving_to_another_channel_forgets_the_old_keys() {
    let mut w = World::new("move");
    w.join(1);
    w.join(2);
    w.advance(10_000);
    let frame = w.encrypt(2).unwrap();
    let old = w.status(1).epoch;
    let clock = w.clock;
    let e = w.engines.remove(&1).unwrap();
    let e = e
        .rescope(MediaScope::Channel(6), Vec::new(), clock)
        .unwrap();
    assert!(e.status().epoch > old);
    w.engines.insert(1, e);
    assert!(!w.opens(2, 1, &frame));
}

#[test]
fn the_inbox_keeps_the_newest_key_per_publisher() {
    let (mut inbox, clock) = (KeyInbox::default(), Clock::now());
    let mut body = vectors()["body"].clone();
    assert_eq!(
        inbox.receive(event(&body, "u", "d"), &CHANNEL, clock),
        Err("expired")
    );
    body["expires_at"] = json!(clock.wall_ms / 1000 + 100);
    assert_eq!(
        inbox.receive(event(&body, "u", "d"), &CHANNEL, clock),
        Ok(())
    );
    assert_eq!(
        inbox.receive(event(&body, "u", "d"), &CHANNEL, clock),
        Err("stale")
    );
    body["epoch"] = json!(1_700_000_000_999_i64);
    assert_eq!(
        inbox.receive(event(&body, "u", "d"), &CHANNEL, clock),
        Ok(())
    );
    let kept = inbox.drain(&CHANNEL, clock);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].epoch, 1_700_000_000_999);
    assert!(inbox.drain(&CHANNEL, clock).is_empty());
}

#[test]
fn keys_are_never_printed() {
    let body = &vectors()["body"];
    let text = format!("{:?}", event(body, "u", "d"));
    let key = body["data"]["keys"]["mic"].as_str().unwrap();
    assert!(!text.contains(key));
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(key)
            .unwrap()
            .len(),
        32
    );
}

#[test]
fn a_late_result_of_the_old_channel_does_not_count_in_the_new_one() {
    let clock = Clock::now();
    let roster = |others: &[usize], scope: MediaScope| -> Vec<RosterMember> {
        let all = [1].iter().chain(others);
        all.map(|&n| RosterMember {
            scope: scope.clone(),
            ..member(n, "late")
        })
        .collect()
    };
    let mut e = KeyEngine::start(
        identity(1, "late"),
        CHANNEL,
        "late",
        roster(&[2], CHANNEL),
        clock,
    )
    .unwrap();
    let old = e.poll_send().unwrap();
    let new = MediaScope::Channel(77);
    let mut e = e.rescope(new.clone(), roster(&[3], new), clock).unwrap();
    let send = e.poll_send().unwrap();
    assert_eq!(send.request.device, "d3");
    assert_ne!(old.id, send.id);
    e.sent(old.id, Ok(()), clock);
    assert_eq!(e.status().delivered, 0);
    e.sent(send.id, Err("device_unavailable".to_owned()), clock);
    let status = e.status();
    assert_eq!(status.failed.len(), 1);
    // And it is tried again.
    let later = Clock {
        mono: clock.mono + Duration::from_secs(30),
        wall_ms: clock.wall_ms + 30_000,
    };
    e.handle_timeout(later);
    assert_eq!(e.poll_send().unwrap().request.device, "d3");
}

/// One engine whose only listener is `d2`, at a time that the test moves.
fn sender(tag: &str) -> (KeyEngine, Clock) {
    let clock = Clock::now();
    let roster = vec![member(1, tag), member(2, tag)];
    let e = KeyEngine::start(identity(1, tag), CHANNEL, tag, roster, clock).unwrap();
    (e, clock)
}

fn later(clock: Clock, seconds: u64) -> Clock {
    Clock {
        mono: clock.mono + Duration::from_secs(seconds),
        wall_ms: clock.wall_ms + seconds * 1_000,
    }
}

#[test]
fn a_retry_finishes_the_attempt_that_may_be_open() {
    let (mut e, mut clock) = sender("same");
    let mut ids = Vec::new();
    // The last answer means that the attempt is over.
    for code in ["unavailable", "limit", "roster", "unavailable"] {
        let send = e.poll_send().unwrap();
        ids.push(send.request.logical_id);
        e.sent(send.id, Err(code.to_owned()), clock);
        clock = later(clock, 31);
        e.handle_timeout(clock);
    }
    assert_eq!(ids[0], ids[1]);
    assert_eq!(ids[1], ids[2]);
    assert_ne!(ids[2], ids[3]);
    // Too old for the server to take it now.
    clock = later(clock, 100);
    e.handle_timeout(clock);
    let again = std::iter::from_fn(|| e.poll_send()).last().unwrap();
    assert_ne!(again.request.logical_id, ids[3]);
}

#[test]
fn a_delivery_ends_with_its_time_and_with_its_key() {
    let (mut e, clock) = sender("wanted");
    let first = e.poll_send().unwrap();
    assert!(first.wanted.upgrade().is_some());
    e.handle_timeout(later(clock, 19));
    assert!(first.wanted.upgrade().is_some(), "still in time");
    e.handle_timeout(later(clock, 21));
    assert!(first.wanted.upgrade().is_none(), "given up");

    // Its listener leaves: that key is never used again.
    let (mut e, clock) = sender("replaced");
    let first = e.poll_send().unwrap();
    e.set_roster(vec![member(1, "replaced"), member(3, "replaced")], clock);
    for tenth in 1..80 {
        let mut at = clock;
        at.mono += Duration::from_millis(100 * tenth);
        at.wall_ms += 100 * tenth;
        e.handle_timeout(at);
    }
    let next = std::iter::from_fn(|| e.poll_send()).last().unwrap();
    assert!(next.request.epoch > first.request.epoch);
    assert!(first.wanted.upgrade().is_none(), "replaced");
    assert!(next.wanted.upgrade().is_some());
}

#[test]
fn one_account_cannot_take_the_waiting_places_of_the_others() {
    let mut w = World::new("queue");
    w.join(1);
    w.advance(1_000);
    let clock = w.clock;
    let mut body = vectors()["body"].clone();
    body["expires_at"] = json!(clock.wall_ms / 1000 + 100);
    let mut inbox = KeyInbox::default();
    let e = w.engines.get_mut(&1).unwrap();
    for n in 0..200 {
        body["data"]["client"] = json!(format!("x{n}"));
        let device = format!("x{}", n % 100);
        let _ = inbox.receive(event(&body, "mallory", &device), &CHANNEL, clock);
        let _ = e.receive(event(&body, "mallory", &device), clock);
    }
    body["data"]["client"] = json!("c2");
    let early = || event(&body, "queue-u2", "d2");
    assert_eq!(inbox.receive(early(), &CHANNEL, clock), Ok(()));
    assert_eq!(e.receive(early(), clock), Err("pending"));
    assert_eq!(e.receive(early(), clock), Err("stale"), "it already waits");
    assert_eq!(inbox.drain(&CHANNEL, clock).len(), 9);
    w.ghost(2);
    assert_eq!(w.engines[&1].verified_publisher("c2"), Some("queue-u2"));
}

#[test]
fn a_key_counts_only_for_a_visible_member_with_that_device() {
    let mut w = World::new("bound");
    w.join(1);
    let clock = w.clock;
    let e = w.engines.get_mut(&1).unwrap();
    let mut body = vectors()["body"].clone();
    body["data"]["client"] = json!("c2");
    let mut roster = vec![member(1, "bound"), member(2, "bound")];
    roster[1].media_device.clear();
    e.set_roster(roster.clone(), clock);
    let sender = |uid: &str, device: &str| event(&body, uid, device);
    assert_eq!(e.receive(sender("bound-u2", ""), clock), Err("sender"));
    assert_eq!(e.receive(sender("", "d2"), clock), Err("sender"));
    assert_eq!(e.receive(sender("bound u2", "d2"), clock), Err("sender"));
    roster[1] = member(2, "bound");
    roster[1].invisible = true;
    e.set_roster(roster.clone(), clock);
    let mut later = clock;
    let mut sent_to = |e: &mut KeyEngine| {
        later.mono += Duration::from_secs(1);
        later.wall_ms += 1_000;
        e.handle_timeout(later);
        e.poll_send().map(|s| s.request.device)
    };
    assert_eq!(sent_to(e), None);
    assert_eq!(e.receive(sender("bound-u2", "d2"), clock), Err("pending"));
    roster[1].invisible = false;
    e.set_roster(roster, clock);
    assert_eq!(sent_to(e).as_deref(), Some("d2"));
    assert_eq!(e.verified_publisher("c2"), Some("bound-u2"));
}

#[test]
fn a_device_that_comes_back_as_another_session_gets_keys_at_once() {
    let mut w = World::new("again");
    w.join(1);
    w.join(2);
    w.advance(20_000);
    let (old, sent) = (w.status(1).epoch, w.sends.len());
    // The server keeps the lost session for a while.
    let mut roster = w.members();
    let mut back = member(2, "again");
    back.client_id = "c2-again".to_owned();
    let device = std::mem::take(&mut back.media_device);
    roster.push(back);
    let clock = w.clock;
    // Its device is known a moment later.
    let e = w.engines.get_mut(&1).unwrap();
    e.set_roster(roster.clone(), clock);
    roster.last_mut().unwrap().media_device = device;
    let e = w.engines.get_mut(&1).unwrap();
    e.set_roster(roster.clone(), clock);
    w.collect();
    w.advance(5_000);
    let new: Vec<_> = w.sends[sent..].iter().filter(|s| s.1 == 1).collect();
    assert_eq!(new.len(), 1);
    assert!(new[0].2 == 2 && new[0].3 > old);
    assert!(w.encrypt(1).is_some());
    // The old one ending changes nothing.
    let sent = w.sends.len();
    roster.remove(1);
    let clock = w.clock;
    w.engines.get_mut(&1).unwrap().set_roster(roster, clock);
    w.collect();
    w.advance(5_000);
    assert!(w.sends[sent..].iter().all(|s| s.1 != 1));
    assert_eq!(w.status(1).key_holders[0].client_id, "c2-again");
}

#[test]
fn the_inbox_gives_a_key_only_to_its_own_channel() {
    let clock = Clock::now();
    let mut inbox = KeyInbox::default();
    let mut body = vectors()["body"].clone();
    body["expires_at"] = json!(clock.wall_ms / 1000 + 120);
    let six = MediaScope::Channel(6);
    body["scope"]["id"] = json!("6");
    let early = event(&body, "u", "d");
    assert_eq!(inbox.receive(early.clone(), &CHANNEL, clock), Err("scope"));
    assert_eq!(inbox.receive(early, &six, clock), Ok(()));
    assert!(inbox.drain(&CHANNEL, clock).is_empty());
    assert_eq!(inbox.drain(&six, clock).len(), 1);

    // The publisher goes ahead of us, and we may still stop in between.
    let mut epoch = 10;
    let mut early = |channel: i64| {
        epoch += 1;
        body["scope"]["id"] = json!(channel.to_string());
        body["epoch"] = json!(epoch);
        let scope = MediaScope::Channel(channel);
        inbox.receive(event(&body, "u", "d"), &scope, clock)
    };
    assert_eq!([early(5), early(6), early(5)], [Ok(()); 3]);
    let epochs = |keys: Vec<MediaKeyEvent>| keys.iter().map(|e| e.epoch).collect::<Vec<_>>();
    assert_eq!(epochs(inbox.drain(&CHANNEL, clock)), [13]);
    assert_eq!(epochs(inbox.drain(&six, clock)), [12]);
}

#[test]
fn a_slow_join_does_not_restart_the_whole_exchange() {
    let mut w = World::new("slow-join");
    w.route = Box::new(|_, _| Route::After(7_500));
    w.join(1);
    w.join(2);
    w.advance(1_000);
    let initial = w.sends.len();
    for _ in 0..80 {
        w.heard(1, 2);
        w.heard(2, 1);
        w.advance(100);
    }
    assert_eq!(w.sends.len(), initial);
    assert!(w.heard(1, 2) && w.heard(2, 1));
}

#[test]
fn a_stalled_send_cannot_hold_up_recovery_indefinitely() {
    let mut w = World::new("stall-join");
    w.route = Box::new(|_, _| Route::Never);
    w.join(1);
    w.join(2);
    w.advance(1_000);
    let initial = w.sends.len();
    for _ in 0..120 {
        w.heard(1, 2);
        w.advance(100);
    }
    assert!(w.sends.len() > initial);
}

#[test]
fn a_key_that_got_lost_after_its_delivery_is_sent_again() {
    let mut w = World::new("lost");
    w.join(1);
    w.advance(1_000);
    w.route = Box::new(|from, to| match (from, to) {
        (1, 2) => Route::Lost,
        _ => Route::After(20),
    });
    w.join(2);
    w.advance(1_000);
    assert_eq!(w.status(1).delivered, 1, "the sender knows of no problem");
    assert!(!w.heard(1, 2));
    w.route = Box::new(|_, _| Route::After(20));
    // Nothing happens while nobody talks.
    let sent = w.sends.len();
    w.advance(20_000);
    assert_eq!(w.sends.len(), sent);
    let mut back = false;
    for _ in 0..120 {
        back |= w.heard(1, 2);
        w.advance(100);
    }
    assert!(back && w.heard(1, 2) && w.heard(2, 1));
}

/// Its new keys take the places of its old ones.
#[test]
fn the_lost_key_of_a_publisher_that_started_over_is_sent_again() {
    for quiet in [0, 13 * 60_000] {
        let mut w = World::new(&format!("over-{quiet}"));
        w.join(2);
        w.join(1);
        w.advance(1_000);
        assert!(w.heard(1, 2));
        w.route = Box::new(|from, to| match (from, to) {
            (1, 2) => Route::Lost,
            _ => Route::After(20),
        });
        w.advance(quiet);
        w.roster.retain(|&n| n != 1);
        w.join(1);
        w.advance(1_000);
        w.route = Box::new(|_, _| Route::After(20));
        // Only this direction: what 1 misses would make it send new keys too.
        // It answers the second try: the first is the first it hears of 2.
        let mut back = false;
        for _ in 0..250 {
            back = w.heard(1, 2);
            w.advance(100);
        }
        assert!(back, "after {quiet} ms");
    }
}

/// The server can replace every frame, and the publisher answers every try.
#[test]
fn forged_frames_cannot_ask_for_keys_forever() {
    for real_every in [None, Some(80)] {
        let mut w = World::new(&format!("forged-{real_every:?}"));
        w.join(1);
        w.join(2);
        w.advance(20_000);
        let sent = w.sends.len();
        for n in 1..=12_000 {
            let mut frame = w.encrypt(1).unwrap();
            if real_every.is_none_or(|every| n % every != 0) {
                frame[2] ^= 1;
            }
            w.opens(1, 2, &frame);
            w.advance(100);
        }
        let sends = w.sends[sent..].iter().filter(|s| s.1 == 2);
        let epochs: HashSet<u64> = sends.map(|s| s.3).collect();
        // Twenty minutes: at most five renewals, and four tries at all or
        // four in five minutes.
        let limit = if real_every.is_some() { 5 + 16 } else { 5 + 4 };
        assert!(epochs.len() <= limit, "{real_every:?}: {}", epochs.len());
        assert!(w.heard(1, 2));
    }
}

#[test]
fn a_try_for_one_member_does_not_take_those_of_another() {
    let mut w = World::new("both");
    (1..=3).for_each(|n| w.join(n));
    w.advance(20_000);
    let forge = |w: &mut World, from: usize, seconds: u64| {
        let sent = w.sends.len();
        for _ in 0..seconds * 10 {
            let mut frame = w.encrypt(from).unwrap();
            frame[2] ^= 1;
            w.opens(from, 2, &frame);
            w.advance(100);
        }
        let sends = w.sends[sent..].iter().filter(|s| s.1 == 2);
        sends.map(|s| s.3).collect::<HashSet<u64>>().len()
    };
    // 1 uses up its tries, is heard again and says no more.
    assert!(forge(&mut w, 1, 200) >= 4);
    assert_eq!(forge(&mut w, 1, 60), 0);
    assert!(w.heard(1, 2));
    assert!(forge(&mut w, 3, 20) >= 1);
    // The regular renewal is over when the key of 1 is lost again.
    w.advance(330_000);
    assert!(forge(&mut w, 1, 20) >= 1);
}

#[test]
fn asking_for_a_lost_key_has_an_end() {
    let mut w = World::new("mute");
    w.join(1);
    w.join(2);
    w.advance(20_000);
    // Garbage in the name of a member that sends no key.
    w.ghost(3);
    w.advance(20_000);
    let frame = w.encrypt(1).unwrap();
    let sent = w.sends.len();
    for _ in 0..2_400 {
        w.opens(3, 2, &frame);
        w.advance(100);
    }
    let epochs: HashSet<u64> = w.sends[sent..]
        .iter()
        .filter(|s| s.1 == 2)
        .map(|s| s.3)
        .collect();
    // Four tries and at most one regular renewal.
    assert!((4..=5).contains(&epochs.len()), "{}", epochs.len());
    assert!(w.heard(1, 2) && w.heard(2, 1));
}
