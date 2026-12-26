//! Media key handling of one voice session, a reduced port of
//! `shared/media-keys.js` (MediaKeyEngine) plus the key table of
//! `shared/media-e2ee-core.js`. Keys are per publisher, slot and epoch. They
//! arrive and leave as "media-key" controls, which the test bridge relays
//! as plain JSON (the app sends them through the Olm ratchet).
//!
//! What is simpler than the app is listed in REPORT.md ("Faked or simplified").

use crate::crypto::{self, Codec, DecryptError};
use aes_gcm::Aes128Gcm;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SLOTS: [&str; 4] = ["mic", "cam", "screen", "screenaudio"];
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
// Values of shared/media-keys.js.
const ACTIVATE_DELAY: Duration = Duration::from_millis(2500);
const REMOVAL_ACTIVATE_DELAY: Duration = Duration::from_millis(1000);
const DEBOUNCE: Duration = Duration::from_millis(200);
const JOIN_DEBOUNCE: Duration = Duration::from_millis(50);
const RENEW: Duration = Duration::from_secs(300);
const SWITCH_GRACE: Duration = Duration::from_millis(8000 + 2500 + 10_000);
const MAX_LIVE_EPOCHS: usize = 4;
const REPLAY_FRAMES: usize = 8192;

#[derive(Clone, PartialEq, Debug)]
pub struct Member {
    pub client: String,
    pub principal: String,
    pub device: String,
}

struct Epoch {
    epoch: u64,
    keys: Vec<Aes128Gcm>, // by slot
    /// Pre-derived successor that the sender has not announced yet.
    predicted: bool,
    superseded: Option<Instant>,
    seen: Vec<(HashSet<[u8; 12]>, VecDeque<[u8; 12]>)>, // replay window by slot
}

struct Publisher {
    principal: String,
    device: String,
    session: String,
    kids: HashMap<u8, Epoch>,
    /// Epoch whose key decrypted the last frame, by slot.
    current: [u64; 4],
}

struct SendEpoch {
    epoch: u64,
    kid: u8,
    mic: Aes128Gcm,
}

pub struct Keys {
    me: Member,
    channel: i64,
    roster: Vec<Member>,
    publishers: HashMap<String, Publisher>,
    accepted: HashMap<(String, String), u64>,
    pending: Vec<Value>,
    session: String,
    epoch: u64,
    kid: u8,
    active: Option<SendEpoch>,
    next: Option<(Instant, SendEpoch)>,
    recipients: Vec<Member>,
    rekey_at: Option<(Instant, bool)>, // (when, a device was removed)
    last_rekey: Instant,
    send_counts: HashMap<u32, u64>,
    /// Log lines for the caller to print.
    pub log: Vec<Value>,
}

fn random(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    getrandom::fill(&mut out).expect("random");
    out
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn slot_index(slot: &str) -> Option<usize> {
    SLOTS.iter().position(|s| *s == slot)
}

/// `membershipDigest` of shared/media-keys.js.
fn members_digest(members: &[Member]) -> String {
    let mut lines: Vec<String> = members.iter().map(|m| format!("{}\n{}\n", m.principal, m.device)).collect();
    lines.sort();
    lines.dedup();
    B64URL.encode(Sha256::digest(lines.concat().as_bytes()))
}

impl Keys {
    pub fn new(me: Member, channel: i64) -> Keys {
        Keys {
            me,
            channel,
            roster: vec![],
            publishers: HashMap::new(),
            accepted: HashMap::new(),
            pending: vec![],
            // ".r1": this client pre-derives every sender's successor epoch.
            session: format!("{}.r1", B64URL.encode(random(16))),
            epoch: 0,
            kid: 15,
            active: None,
            next: None,
            recipients: vec![],
            rekey_at: None,
            last_rekey: Instant::now(),
            send_counts: HashMap::new(),
            log: vec![],
        }
    }

    pub fn send_epoch(&self) -> u64 {
        self.active.as_ref().map_or(0, |a| a.epoch)
    }

    /// A `roster` event: the members of my channel (the bridge already
    /// filters by channel and hidden members).
    pub fn set_roster(&mut self, clients: &Value, now: Instant) {
        self.roster = clients
            .as_array()
            .map(|list| {
                list.iter()
                    .filter(|c| c["channel_id"].as_i64() == Some(self.channel))
                    .filter_map(|c| {
                        Some(Member {
                            client: c["client_id"].as_str()?.to_owned(),
                            principal: c["unique_id"].as_str()?.to_owned(),
                            device: c["media_device"].as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Publishers that left, or whose device changed, lose their keys.
        let roster = &self.roster;
        self.publishers.retain(|client, p| roster.iter().any(|m| &m.client == client && m.principal == p.principal && m.device == p.device));
        for control in std::mem::take(&mut self.pending) {
            self.control(&control, now);
        }
        if !self.roster.iter().any(|m| m.client == self.me.client) {
            return; // not in the channel (yet)
        }
        let mut recipients: Vec<Member> = self.roster.iter().filter(|m| m.client != self.me.client && m.device != self.me.device).cloned().collect();
        recipients.sort_by(|a, b| (&a.principal, &a.device).cmp(&(&b.principal, &b.device)));
        let first = self.epoch == 0 && self.rekey_at.is_none();
        if recipients != self.recipients || first {
            let removal = self.recipients.iter().any(|old| !recipients.contains(old));
            self.recipients = recipients;
            // A pending removal stays a removal.
            let removal = removal || self.rekey_at.is_some_and(|(_, r)| r);
            self.rekey_at = Some((now + if removal { DEBOUNCE } else { JOIN_DEBOUNCE }, removal));
        }
    }

    /// Timers. Returns the key controls to send: (target device, body).
    pub fn tick(&mut self, now: Instant) -> Vec<(String, Value)> {
        if self.next.as_ref().is_some_and(|(at, _)| *at <= now) {
            let (_, epoch) = self.next.take().unwrap();
            self.log.push(json!({"ev": "send-epoch", "epoch": epoch.epoch, "kid": epoch.kid}));
            self.active = Some(epoch);
        }
        for p in self.publishers.values_mut() {
            p.kids.retain(|_, e| !e.superseded.is_some_and(|at| now - at > SWITCH_GRACE));
        }
        if self.epoch != 0 && self.rekey_at.is_none() && now - self.last_rekey > RENEW {
            self.rekey_at = Some((now, false));
        }
        let Some((at, removal)) = self.rekey_at else { return vec![] };
        if at > now {
            return vec![];
        }
        self.rekey_at = None;
        self.last_rekey = now;
        // Always a fresh epoch: e+1 and kid+1 are reserved for the ratchet
        // successor that receivers pre-derive, so a fresh one skips both.
        self.epoch = (self.epoch + 2).max(now_ms());
        self.kid = (self.kid + 2) % 16;
        let material: Vec<Vec<u8>> = SLOTS.iter().map(|_| random(32)).collect();
        let epoch = SendEpoch { epoch: self.epoch, kid: self.kid, mic: crypto::derive(&material[0]) };
        let mut everyone = self.recipients.clone();
        everyone.push(self.me.clone());
        let keys: serde_json::Map<String, Value> = SLOTS.iter().zip(&material).map(|(slot, key)| ((*slot).to_owned(), json!(B64.encode(key)))).collect();
        let body = json!({
            "kind": "media-key",
            "scope": {"type": "channel-media", "id": self.channel.to_string()},
            "epoch": self.epoch,
            "expires_at": now_ms() / 1000 + 120,
            "data": {"v": 1, "client": self.me.client, "session": self.session, "kid": self.kid,
                     "members": members_digest(&everyone), "n": everyone.len(), "keys": keys},
        });
        // The first epoch is used at once (nobody can decrypt this sender
        // before it anyway). A later one waits until receivers had time to
        // install it; listeners keep the previous epoch meanwhile.
        let delay = if self.active.is_none() { Duration::ZERO } else if removal { REMOVAL_ACTIVATE_DELAY } else { ACTIVATE_DELAY };
        self.log.push(json!({"ev": "rekey", "epoch": self.epoch, "kid": self.kid, "recipients": self.recipients.len(), "removal": removal, "activate_ms": delay.as_millis() as u64}));
        if delay.is_zero() {
            self.log.push(json!({"ev": "send-epoch", "epoch": epoch.epoch, "kid": epoch.kid}));
            self.active = Some(epoch);
        } else {
            self.next = Some((now + delay, epoch));
        }
        self.recipients.iter().map(|r| (r.device.clone(), body.clone())).collect()
    }

    /// A `control` event from the bridge.
    pub fn control(&mut self, event: &Value, now: Instant) {
        let ignore = |log: &mut Vec<Value>, reason: &str| log.push(json!({"ev": "control-ignored", "reason": reason}));
        let (body, data) = (&event["body"], &event["body"]["data"]);
        let (Some(sender), Some(device)) = (event["sender"].as_str(), event["senderDevice"].as_str()) else { return ignore(&mut self.log, "sender") };
        if body["kind"] != "media-key" || body["scope"]["type"] != "channel-media" || body["scope"]["id"].as_str() != Some(&self.channel.to_string()) {
            return ignore(&mut self.log, "scope");
        }
        let (Some(epoch), Some(kid), Some(client)) = (body["epoch"].as_u64(), data["kid"].as_u64(), data["client"].as_str()) else { return ignore(&mut self.log, "data") };
        if epoch == 0 || kid > 15 || data["v"] != 1 {
            return ignore(&mut self.log, "data");
        }
        if device == self.me.device {
            return ignore(&mut self.log, "own");
        }
        let mut material = vec![];
        for slot in SLOTS {
            match data["keys"][slot].as_str().and_then(|k| B64.decode(k).ok()) {
                Some(key) if key.len() == 32 => material.push(key),
                _ => return ignore(&mut self.log, "keys"),
            }
        }
        // Only from the device the roster names for that publisher.
        if !self.roster.iter().any(|m| m.client == client && m.principal == sender && m.device == device) {
            self.pending.push(event.clone());
            return;
        }
        // One rising epoch line per sending device: no replays, no old keys.
        let line = (sender.to_owned(), device.to_owned());
        if epoch <= self.accepted.get(&line).copied().unwrap_or(0) {
            return ignore(&mut self.log, "stale");
        }
        self.accepted.insert(line, epoch);
        let session = data["session"].as_str().unwrap_or("").to_owned();
        let fresh = Publisher { principal: sender.to_owned(), device: device.to_owned(), session: String::new(), kids: HashMap::new(), current: [0; 4] };
        let p = self.publishers.entry(client.to_owned()).or_insert(fresh);
        if p.device != device {
            p.kids.clear();
        }
        // A restarted media session on that device lost my keys.
        if !p.session.is_empty() && p.session != session && self.rekey_at.is_none() {
            self.rekey_at = Some((now + DEBOUNCE, false));
        }
        p.session = session.clone();
        // A pre-derived successor that this control does not continue is dropped.
        p.kids.retain(|_, e| !(e.predicted && e.epoch != epoch));
        for e in p.kids.values_mut() {
            if e.epoch < epoch && e.superseded.is_none() {
                e.superseded = Some(now);
            }
        }
        let install = |p: &mut Publisher, epoch: u64, kid: u8, material: &[Vec<u8>], predicted: bool| {
            let keys = material.iter().map(|m| crypto::derive(m)).collect();
            p.kids.insert(kid, Epoch { epoch, keys, predicted, superseded: None, seen: (0..4).map(|_| Default::default()).collect() });
            while p.kids.len() > MAX_LIVE_EPOCHS {
                let oldest = p.kids.iter().min_by_key(|(_, e)| e.epoch).map(|(k, _)| *k).unwrap();
                p.kids.remove(&oldest);
            }
        };
        let already = p.kids.get(&(kid as u8)).is_some_and(|e| e.epoch == epoch);
        if already {
            p.kids.get_mut(&(kid as u8)).unwrap().predicted = false; // the announced successor: keep its replay window
        } else {
            install(p, epoch, kid as u8, &material, false);
        }
        if session.split('.').skip(1).any(|f| f == "r1") {
            let next: Vec<Vec<u8>> = SLOTS.iter().zip(&material).map(|(slot, m)| crypto::ratchet(m, slot).to_vec()).collect();
            install(p, epoch + 1, ((kid + 1) % 16) as u8, &next, true);
        }
        self.log.push(json!({"ev": "key", "from": client, "epoch": epoch, "kid": kid, "was_predicted": already}));
    }

    /// Encrypts one Opus packet of my microphone, or None while no epoch is
    /// active (the frame must then be dropped, never sent in clear).
    pub fn encrypt_mic(&mut self, packet: &[u8], ssrc: u32, timestamp: u32) -> Option<Vec<u8>> {
        let active = self.active.as_ref()?;
        let count = self.send_counts.entry(ssrc).or_insert_with(|| u16::from_be_bytes(random(2).try_into().unwrap()) as u64 % 0xffff);
        *count += 1;
        Some(crypto::encrypt_opus(&active.mic, active.kid, packet, ssrc, timestamp, *count - 1))
    }

    /// Decrypts one frame of publication `pid` ("A|mic"). The error names the
    /// reason like the drop counters of the browser worker.
    pub fn decrypt(&mut self, pid: &str, codec: Codec, frame: &[u8]) -> Result<Vec<u8>, &'static str> {
        let (client, slot) = pid.split_once('|').unwrap_or((pid, "mic"));
        let slot = slot_index(slot).ok_or("unbound")?;
        let (kid, iv) = crypto::trailer(codec, frame).map_err(|e| if e == DecryptError::Codec { "codec" } else { "plaintext" })?;
        let p = self.publishers.get_mut(client).ok_or("nokey")?;
        let e = p.kids.get_mut(&kid).ok_or("nokey")?;
        let plain = crypto::decrypt(codec, &e.keys[slot], frame).map_err(|e| match e {
            DecryptError::Unauthenticated => "unauthenticated",
            DecryptError::Plaintext => "plaintext",
            DecryptError::Codec => "codec",
        })?;
        // Replay window, after authentication.
        let (set, order) = &mut e.seen[slot];
        if !set.insert(iv) {
            return Err("replay");
        }
        order.push_back(iv);
        if order.len() > REPLAY_FRAMES {
            set.remove(&order.pop_front().unwrap());
        }
        if p.current[slot] != e.epoch {
            self.log.push(json!({"ev": "decrypt-epoch", "pid": pid, "epoch": e.epoch, "kid": kid, "previous": p.current[slot], "predicted": e.predicted}));
            p.current[slot] = e.epoch;
        }
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roster(ids: &[&str]) -> Value {
        Value::Array(ids.iter().map(|id| json!({"client_id": id, "unique_id": format!("u-{id}"), "media_device": format!("dev-{id}"), "channel_id": 1})).collect())
    }
    fn member(id: &str) -> Member {
        Member { client: id.into(), principal: format!("u-{id}"), device: format!("dev-{id}") }
    }

    /// Two engines exchange keys through their controls: fresh epochs skip
    /// e+1, a joiner gets no earlier epoch, a removal makes a new epoch.
    #[test]
    fn rekey_on_join_and_leave() {
        let t0 = Instant::now();
        let (mut a, mut b) = (Keys::new(member("A"), 1), Keys::new(member("B"), 1));
        a.set_roster(&roster(&["A", "B"]), t0);
        b.set_roster(&roster(&["A", "B"]), t0);
        let controls = a.tick(t0 + Duration::from_secs(1));
        assert_eq!(controls.len(), 1);
        assert_eq!(controls[0].0, "dev-B");
        let first = a.send_epoch();
        assert!(first > 0, "the first epoch is active at once");
        b.control(&json!({"sender": "u-A", "senderDevice": "dev-A", "body": controls[0].1}), t0);
        let frame = a.encrypt_mic(&[0x78, 1, 2, 3], 7, 960).unwrap();
        assert_eq!(b.decrypt("A|mic", Codec::Opus, &frame).unwrap(), vec![0x78, 1, 2, 3]);
        assert_eq!(b.decrypt("A|mic", Codec::Opus, &frame), Err("replay"));
        assert_eq!(b.decrypt("A|cam", Codec::Opus, &frame), Err("unauthenticated"), "a slot has its own key");

        // C joins: a new epoch for B and C; it becomes active after the delay.
        a.set_roster(&roster(&["A", "B", "C"]), t0 + Duration::from_secs(2));
        let controls = a.tick(t0 + Duration::from_secs(3));
        assert_eq!(controls.len(), 2);
        assert_eq!(a.send_epoch(), first);
        assert!(a.tick(t0 + Duration::from_secs(10)).is_empty());
        let second = a.send_epoch();
        assert!(second >= first + 2);
        // B without the new key cannot decrypt, with it it can.
        let frame = a.encrypt_mic(&[0x78, 9], 7, 1920).unwrap();
        assert_eq!(b.decrypt("A|mic", Codec::Opus, &frame), Err("nokey"));
        b.control(&json!({"sender": "u-A", "senderDevice": "dev-A", "body": controls[0].1}), t0);
        assert_eq!(b.decrypt("A|mic", Codec::Opus, &frame).unwrap(), vec![0x78, 9]);
        // An old control can never come back.
        let before = b.log.len();
        b.control(&json!({"sender": "u-A", "senderDevice": "dev-A", "body": controls[0].1}), t0);
        assert_eq!(b.log[before]["reason"], "stale");

        // C leaves: removal epoch, only for B.
        a.set_roster(&roster(&["A", "B"]), t0 + Duration::from_secs(20));
        let controls = a.tick(t0 + Duration::from_secs(21));
        assert_eq!(controls.len(), 1);
        a.tick(t0 + Duration::from_secs(23));
        assert!(a.send_epoch() >= second + 2);
    }

    /// A sender that announces "r1" may switch to epoch+1 without waiting:
    /// the receiver has derived that key already.
    #[test]
    fn predicted_successor_decrypts() {
        let t0 = Instant::now();
        let (mut a, mut b) = (Keys::new(member("A"), 1), Keys::new(member("B"), 1));
        a.set_roster(&roster(&["A", "B"]), t0);
        b.set_roster(&roster(&["A", "B"]), t0);
        let controls = a.tick(t0 + Duration::from_secs(1));
        b.control(&json!({"sender": "u-A", "senderDevice": "dev-A", "body": controls[0].1}), t0);
        let data = &controls[0].1["data"];
        let mic = B64.decode(data["keys"]["mic"].as_str().unwrap()).unwrap();
        let next = crypto::derive(&crypto::ratchet(&mic, "mic"));
        let kid = (data["kid"].as_u64().unwrap() as u8 + 1) % 16;
        let frame = crypto::encrypt_opus(&next, kid, &[0x78, 5, 5], 7, 960, 1);
        assert_eq!(b.decrypt("A|mic", Codec::Opus, &frame).unwrap(), vec![0x78, 5, 5]);
    }
}
