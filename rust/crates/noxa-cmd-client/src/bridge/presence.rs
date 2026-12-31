//! Who joined, left or moved, derived from server snapshots and live events
//! without announcing a refilled roster. Pure logic; `cues.rs` presents it.

use std::collections::{HashMap, HashSet};

/// After an own reconnect the roster refills; those arrivals are not news.
const RECONNECT_SETTLE_MS: u64 = 8000;
/// Members seen before the drop stay quiet when they reappear within this time.
const RECONNECT_KNOWN_MS: u64 = 60_000;
/// The move back into a kept place follows the return within seconds.
const KEPT_PLACE_MOVE_MS: u64 = 15_000;
/// A second drop within this time makes a member "unstable".
const UNSTABLE_REPEAT_MS: u64 = 120_000;
/// An unstable member counts as stable after this long without a drop.
const STABLE_AFTER_MS: u64 = 60_000;
const LAST_CHANNEL_MAX: usize = 200;

/// One connected client as the server disclosed it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PresenceClient {
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub channel_id: i64,
    pub token: String,
    pub updating: bool,
    pub reconnecting: bool,
    /// Dropped without a goodbye: its loss is announced although it keeps its place.
    pub lost_aloud: bool,
}

impl PresenceClient {
    fn announced_loss(&self) -> bool {
        self.reconnecting && self.lost_aloud
    }

    fn kept_cue(&self) -> Option<Cue> {
        if self.updating {
            Some(UPDATING)
        } else if self.announced_loss() {
            Some(LOST)
        } else if self.reconnecting {
            Some(RECONNECTING)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Join,
    Leave,
    Kept,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cue {
    kind: Kind,
    /// Follows the member's name, see [`Cue::message`].
    pub text: &'static str,
    pub effect: &'static str,
    pub speech: &'static str,
    pub quiet: bool,
}

impl Cue {
    pub(super) fn message(&self, name: &str) -> String {
        let gap = if self.text.starts_with('\'') { "" } else { " " };
        format!("{name}{gap}{}", self.text)
    }
}

const fn cue(kind: Kind, text: &'static str, effect: &'static str, speech: &'static str) -> Cue {
    Cue {
        kind,
        text,
        effect,
        speech,
        quiet: speech.is_empty(),
    }
}

const UPDATING: Cue = cue(Kind::Kept, "is updating noXa…", "", "");
const RECONNECTING: Cue = cue(Kind::Kept, "is reconnecting…", "", "");
const LOST: Cue = cue(
    Kind::Leave,
    "lost the connection",
    "user_leave",
    "user_connection_lost",
);
const LEFT_SERVER: Cue = cue(
    Kind::Leave,
    "left the server",
    "user_leave",
    "user_disconnected",
);
const LEFT: Cue = cue(Kind::Leave, "left your channel", "user_leave", "user_leave");
const JOINED: Cue = cue(Kind::Join, "joined your channel", "user_join", "user_join");
const RECONNECTED: Cue = cue(Kind::Join, "reconnected", "user_join", "user_reconnected");
const MOVED_OUT: &str = "moved out of your channel";

/// The cue for a member leaving; `None` when the same device is already back.
fn departure_cue(reason: &str, moved: bool) -> Option<Cue> {
    match reason {
        "replaced" => None,
        "updating" => Some(UPDATING),
        "reconnecting" => Some(RECONNECTING),
        "connection_lost" => Some(LOST),
        "disconnected" => Some(LEFT_SERVER),
        _ if moved => Some(Cue {
            text: MOVED_OUT,
            ..LEFT
        }),
        _ => Some(LEFT),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PresenceNews {
    /// The own channel changed: speech event and the switch that mutes it.
    Own(&'static str, &'static str),
    /// Something happened to `client` in the own channel `channel_id`.
    Member {
        client: PresenceClient,
        channel_id: i64,
        cue: Cue,
    },
    /// Join or leave anywhere on the server, for the chat log.
    Log { name: String, verb: &'static str },
}

/// Presence part of a server snapshot.
#[derive(Default)]
pub(super) struct PresenceSnapshot {
    pub self_id: String,
    pub clients: Vec<PresenceClient>,
    /// Channel of a move of this client and whether someone else caused it.
    pub own_move: Option<(i64, bool)>,
    pub has_home_channel: bool,
    pub departures: HashMap<String, String>,
    pub reconnected: HashSet<String>,
    pub returned: HashSet<String>,
}

pub(super) struct JoinEvent<'a> {
    pub client: PresenceClient,
    pub has_channel: bool,
    pub reconnected: bool,
    pub returned: bool,
    pub resumed: bool,
    pub is_self: bool,
    pub name: &'a str,
}

struct Flap {
    channel_id: i64,
    lost_at: u64,
    unstable: bool,
    nickname: String,
    client_id: String,
}

/// Presence as seen by one server tab.
#[derive(Default)]
pub(super) struct Presence {
    pub self_id: String,
    pub own_channel: i64,
    pub clients: HashMap<String, PresenceClient>,
    pub replaying: bool,
    /// A new tab announces the channel it starts in once.
    initial_cue_pending: bool,
    /// Own client of the last snapshot of this session; empty before the first.
    compared_as: Option<String>,
    has_home_channel: bool,
    departures: HashMap<String, String>,
    returned: HashMap<String, Option<u64>>,
    last_channel: Vec<(String, i64)>,
    before_drop: HashSet<String>,
    known_until: u64,
    quiet_until: u64,
    flaps: HashMap<String, Flap>,
}

impl Presence {
    /// State of a tab whose history is about to be replayed.
    pub(super) fn replaying(new_tab: bool) -> Self {
        Self {
            replaying: true,
            initial_cue_pending: new_tab,
            ..Self::default()
        }
    }

    pub(super) fn replay_done(&mut self) -> Option<PresenceNews> {
        self.replaying = false;
        self.initial_cue()
    }

    fn initial_cue(&mut self) -> Option<PresenceNews> {
        if self.replaying || self.own_channel == 0 || !self.initial_cue_pending {
            return None;
        }
        self.initial_cue_pending = false;
        Some(PresenceNews::Own("channel_join", "own_channel_join"))
    }

    fn set_own_channel(&mut self, next: i64, forced: bool) -> Option<PresenceNews> {
        let previous = std::mem::replace(&mut self.own_channel, next);
        if previous == next {
            return self.initial_cue();
        }
        if self.replaying {
            return None;
        }
        let news = if next > 0 {
            let effect = if previous > 0 {
                "own_channel_switch"
            } else {
                "own_channel_join"
            };
            let event = if forced {
                "moved_by_admin"
            } else {
                "channel_join"
            };
            PresenceNews::Own(event, effect)
        } else if !self.has_home_channel {
            PresenceNews::Own("channel_leave", "own_channel_leave")
        } else {
            return None;
        };
        self.initial_cue_pending = false;
        Some(news)
    }

    pub(super) fn snapshot(&mut self, snap: PresenceSnapshot, now: u64) -> Vec<PresenceNews> {
        let before = std::mem::take(&mut self.clients);
        let channel_before = self.own_channel;
        self.clients = snap
            .clients
            .into_iter()
            .map(|c| (c.client_id.clone(), c))
            .collect();
        self.last_channel.clear();
        self.departures = snap.departures;
        self.returned = snap.returned.into_iter().map(|id| (id, None)).collect();
        self.has_home_channel = snap.has_home_channel;
        self.self_id = snap.self_id;
        let mut news = Vec::new();
        if let Some(me) = self.clients.get(&self.self_id) {
            let channel = me.channel_id;
            let forced = snap.own_move == Some((channel, true));
            news.extend(self.set_own_channel(channel, forced));
        }
        // The first snapshot of a session is a baseline, never news.
        let comparable = self.compared_as.as_ref() == Some(&self.self_id);
        self.compared_as = Some(self.self_id.clone());
        if comparable
            && !self.replaying
            && !self.self_id.is_empty()
            && self.own_channel > 0
            && channel_before == self.own_channel
            && self
                .clients
                .get(&self.self_id)
                .is_some_and(|me| me.channel_id == self.own_channel)
        {
            for (client, cue) in self.changes(&before, &snap.reconnected) {
                news.extend(self.member_news(client, cue, now));
            }
        }
        news
    }

    fn changes(
        &self,
        before: &HashMap<String, PresenceClient>,
        reconnected: &HashSet<String>,
    ) -> Vec<(PresenceClient, Cue)> {
        let here = self.own_channel;
        let mut changes = Vec::new();
        let mut lost_returns = HashSet::new();
        for (id, client) in before {
            if *id == self.self_id || client.channel_id != here {
                continue;
            }
            let next = self.clients.get(id);
            if let Some(next) = next.filter(|n| n.channel_id == here) {
                let kept = next.kept_cue();
                match kept {
                    Some(cue) if client.kept_cue() != kept => changes.push((client.clone(), cue)),
                    None if client.announced_loss() => changes.push((next.clone(), RECONNECTED)),
                    _ => {}
                }
                continue;
            }
            let reason = self.departures.get(id).map_or("", String::as_str);
            let moved = next.is_some_and(|n| n.channel_id > 0);
            if client.announced_loss() {
                if reason == "replaced" && !client.unique_id.is_empty() {
                    lost_returns.insert(client.unique_id.clone());
                }
                // Its loss was announced already; the end of its grace is silent.
                if !moved {
                    continue;
                }
            }
            if let Some(cue) = departure_cue(reason, moved) {
                changes.push((client.clone(), cue));
            }
        }
        for (id, client) in &self.clients {
            if *id == self.self_id
                || client.channel_id != here
                || client.kept_cue().is_some()
                || before.get(id).is_some_and(|b| b.channel_id == here)
            {
                continue;
            }
            if lost_returns.contains(&client.unique_id) {
                changes.push((client.clone(), RECONNECTED));
            } else if !self.returned.contains_key(id) {
                let cue = if reconnected.contains(id) {
                    RECONNECTED
                } else {
                    JOINED
                };
                changes.push((client.clone(), cue));
            }
        }
        changes
    }

    /// Applies the reconnect and unstable-connection rules to a change.
    fn member_news(&mut self, client: PresenceClient, cue: Cue, now: u64) -> Option<PresenceNews> {
        let uid = client.unique_id.clone();
        let known = cue.kind == Kind::Join
            && !uid.is_empty()
            && now < self.known_until
            && self.before_drop.remove(&uid);
        if known || now < self.quiet_until || self.replaying {
            return None;
        }
        let (lost, back) = (cue.speech == LOST.speech, cue.speech == RECONNECTED.speech);
        if cue.kind == Kind::Leave && !lost && !cue.quiet {
            self.flaps.remove(&uid);
        }
        let mut cue = cue;
        if !uid.is_empty() && (lost || back) {
            let flap = self
                .flaps
                .get(&uid)
                .filter(|f| back || f.channel_id == self.own_channel);
            let was_unstable = flap.is_some_and(|f| f.unstable);
            if back && was_unstable {
                return None;
            }
            if lost {
                let repeated = flap.is_some_and(|f| now - f.lost_at < UNSTABLE_REPEAT_MS);
                self.flaps.insert(
                    uid,
                    Flap {
                        channel_id: self.own_channel,
                        lost_at: now,
                        unstable: was_unstable || repeated,
                        nickname: client.nickname.clone(),
                        client_id: client.client_id.clone(),
                    },
                );
                if was_unstable {
                    return None;
                }
                if repeated {
                    cue.text = "has an unstable connection";
                }
            }
        }
        Some(PresenceNews::Member {
            client,
            channel_id: self.own_channel,
            cue,
        })
    }

    /// Ends unstable phases that have been calm long enough.
    pub(super) fn settled(&mut self, now: u64) -> Vec<PresenceNews> {
        let here = self.own_channel;
        let mut news = Vec::new();
        self.flaps.retain(|uid, flap| {
            if flap.channel_id != here {
                return false;
            }
            let calm = if flap.unstable {
                STABLE_AFTER_MS
            } else {
                UNSTABLE_REPEAT_MS
            };
            if now - flap.lost_at < calm {
                return true;
            }
            let devices: Vec<_> = self
                .clients
                .values()
                .filter(|c| c.unique_id == *uid && c.client_id != self.self_id)
                .collect();
            if flap.unstable && devices.iter().any(|c| c.reconnecting) {
                return true;
            }
            if !flap.unstable || here == 0 {
                return false;
            }
            let device = devices
                .iter()
                .find(|c| c.client_id == flap.client_id)
                .or_else(|| devices.iter().find(|c| c.channel_id == here))
                .or_else(|| devices.first());
            // Absence alone proves nothing: the roster may hide where they went.
            let end = match device {
                Some(c) if c.channel_id == here => Some((
                    (*c).clone(),
                    Cue {
                        text: "'s connection is stable again",
                        ..RECONNECTED
                    },
                )),
                Some(_) => None,
                None => self
                    .departures
                    .get(&flap.client_id)
                    .and_then(|reason| departure_cue(reason, false))
                    .filter(|cue| !cue.quiet)
                    .map(|cue| {
                        let client = PresenceClient {
                            client_id: flap.client_id.clone(),
                            unique_id: uid.clone(),
                            nickname: flap.nickname.clone(),
                            ..Default::default()
                        };
                        (client, cue)
                    }),
            };
            news.extend(end.map(|(client, cue)| PresenceNews::Member {
                client,
                channel_id: here,
                cue,
            }));
            false
        });
        news
    }

    pub(super) fn joined(&mut self, ev: JoinEvent<'_>, now: u64) -> Vec<PresenceNews> {
        let id = ev.client.client_id.clone();
        let remembered = self
            .last_channel
            .iter()
            .position(|(c, _)| *c == id)
            .map(|pos| self.last_channel.remove(pos).1);
        let mut client = ev.client;
        if !ev.has_channel {
            client.channel_id = remembered
                .or_else(|| self.clients.get(&id).map(|c| c.channel_id))
                .unwrap_or(0);
        }
        if client.token.is_empty()
            && let Some(old) = self.clients.get(&id)
        {
            client.token.clone_from(&old.token);
        }
        self.clients.insert(id.clone(), client.clone());
        if ev.is_self {
            return Vec::new();
        }
        if ev.returned {
            self.returned.insert(id, Some(now));
        }
        if ev.returned || ev.resumed {
            return Vec::new();
        }
        let (cue, verb) = if ev.reconnected {
            (RECONNECTED, "reconnected")
        } else {
            (JOINED, "joined")
        };
        let mut news = self.log(ev.name, verb);
        if client.channel_id == self.own_channel && self.own_channel > 0 {
            news.extend(self.member_news(client, cue, now));
        }
        news
    }

    fn log(&self, name: &str, verb: &'static str) -> Vec<PresenceNews> {
        if self.replaying {
            return Vec::new();
        }
        vec![PresenceNews::Log {
            name: name.to_owned(),
            verb,
        }]
    }

    pub(super) fn left(&mut self, client_id: &str, reason: &str, now: u64) -> Vec<PresenceNews> {
        let Some(was) = self.clients.remove(client_id) else {
            return Vec::new();
        };
        if was.channel_id > 0 {
            self.last_channel.retain(|(c, _)| c != client_id);
            self.last_channel
                .push((client_id.to_owned(), was.channel_id));
            if self.last_channel.len() > LAST_CHANNEL_MAX {
                self.last_channel.remove(0);
            }
        }
        // Without a reason the session is simply gone: it left the server.
        let reason = if reason.is_empty() {
            "disconnected"
        } else {
            reason
        };
        let Some(cue) = departure_cue(reason, false) else {
            return Vec::new();
        };
        let verb = match reason {
            "updating" => "is updating…",
            "reconnecting" => "is reconnecting…",
            "connection_lost" => "lost the connection",
            _ => "left",
        };
        let mut news = self.log(&was.nickname, verb);
        if client_id != self.self_id && was.channel_id == self.own_channel && self.own_channel > 0 {
            news.extend(self.member_news(was, cue, now));
        }
        news
    }

    pub(super) fn moved(
        &mut self,
        client_id: &str,
        channel_id: i64,
        by_client_id: &str,
        token: &str,
        is_self: bool,
        now: u64,
    ) -> Option<PresenceNews> {
        let before = self.clients.get(client_id).cloned();
        if let Some(c) = self.clients.get_mut(client_id) {
            c.channel_id = channel_id;
            if !token.is_empty() {
                token.clone_into(&mut c.token);
            }
        }
        if is_self {
            client_id.clone_into(&mut self.self_id);
            let forced = channel_id > 0
                && channel_id != self.own_channel
                && !by_client_id.is_empty()
                && by_client_id != client_id;
            return self.set_own_channel(channel_id, forced);
        }
        let returned = self
            .returned
            .remove(client_id)
            .is_some_and(|at| at.is_none_or(|at| now - at <= KEPT_PLACE_MOVE_MS));
        let before = before?;
        let here = self.own_channel;
        if self.replaying || here == 0 || before.channel_id == channel_id {
            return None;
        }
        let (client, cue) = if channel_id == here {
            let cue = Cue {
                text: "moved into your channel",
                quiet: returned,
                ..JOINED
            };
            (self.clients.get(client_id)?.clone(), cue)
        } else if before.channel_id == here {
            let speech = if channel_id == 0 {
                "user_leave"
            } else if !by_client_id.is_empty() && by_client_id != client_id {
                "user_moved_out"
            } else {
                "user_moved"
            };
            let cue = cue(Kind::Leave, MOVED_OUT, "user_move_out", speech);
            (before, cue)
        } else {
            return None;
        };
        Some(PresenceNews::Member {
            client,
            channel_id: here,
            cue,
        })
    }

    pub(super) fn channels_removed(&mut self, removed: &HashSet<i64>) -> Option<PresenceNews> {
        for c in self.clients.values_mut() {
            if removed.contains(&c.channel_id) {
                c.channel_id = 0;
            }
        }
        self.last_channel.retain(|(_, ch)| !removed.contains(ch));
        if !removed.contains(&self.own_channel) {
            return None;
        }
        self.own_channel = 0;
        (!self.replaying).then_some(PresenceNews::Own("channel_leave", "own_channel_leave"))
    }

    /// The own connection dropped: remember who was here, forget the session.
    pub(super) fn connection_lost(&mut self) {
        if self.compared_as.take().is_none() && self.own_channel == 0 {
            return;
        }
        let here = self.own_channel;
        self.before_drop = self
            .clients
            .values()
            .filter(|c| here > 0 && c.channel_id == here && !c.unique_id.is_empty())
            .map(|c| c.unique_id.clone())
            .collect();
        self.known_until = 0;
        self.quiet_until = 0;
        self.own_channel = 0;
        self.self_id.clear();
    }

    pub(super) fn connection_restored(&mut self, now: u64) {
        self.quiet_until = now + RECONNECT_SETTLE_MS;
        self.known_until = now + RECONNECT_KNOWN_MS;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_000_000;

    fn client(id: &str, channel: i64) -> PresenceClient {
        PresenceClient {
            client_id: id.to_owned(),
            unique_id: format!("uid-{id}"),
            nickname: id.to_owned(),
            channel_id: channel,
            ..Default::default()
        }
    }

    fn snap(clients: &[PresenceClient]) -> PresenceSnapshot {
        PresenceSnapshot {
            self_id: "me".to_owned(),
            clients: clients.to_vec(),
            ..Default::default()
        }
    }

    fn departed(mut s: PresenceSnapshot, id: &str, reason: &str) -> PresenceSnapshot {
        s.departures.insert(id.to_owned(), reason.to_owned());
        s
    }

    /// `name:text:speech` per member cue, `own:event` per own one.
    fn show(news: impl IntoIterator<Item = PresenceNews>) -> Vec<String> {
        news.into_iter()
            .filter_map(|n| match n {
                PresenceNews::Own(event, _) => Some(format!("own:{event}")),
                PresenceNews::Member { client, cue, .. } => {
                    let speech = if cue.quiet { "-" } else { cue.speech };
                    Some(format!("{}:{}:{speech}", client.client_id, cue.text))
                }
                PresenceNews::Log { .. } => None,
            })
            .collect()
    }

    /// In channel 5 together with `a`.
    fn settled_tab() -> Presence {
        let mut p = Presence::default();
        p.snapshot(snap(&[client("me", 5), client("a", 5)]), T0);
        p
    }

    fn joined(p: &mut Presence, c: PresenceClient, now: u64) -> Vec<String> {
        let name = c.nickname.clone();
        let ev = JoinEvent {
            client: c,
            has_channel: true,
            reconnected: false,
            returned: false,
            resumed: false,
            is_self: false,
            name: &name,
        };
        show(p.joined(ev, now))
    }

    #[test]
    fn first_snapshot_announces_only_the_own_channel() {
        let mut p = Presence::default();
        let news = p.snapshot(snap(&[client("me", 5), client("a", 5)]), T0);
        assert_eq!(show(news), ["own:channel_join"]);
    }

    #[test]
    fn snapshots_reveal_joins_leaves_and_moves() {
        let mut p = settled_tab();
        let news = p.snapshot(snap(&[client("me", 5), client("a", 6), client("b", 5)]), T0);
        let mut got = show(news);
        got.sort();
        assert_eq!(
            got,
            [
                "a:moved out of your channel:user_leave",
                "b:joined your channel:user_join"
            ]
        );
        let gone = departed(snap(&[client("me", 5)]), "b", "disconnected");
        assert_eq!(
            show(p.snapshot(gone, T0)),
            ["b:left the server:user_disconnected"]
        );
        // Unchanged snapshots stay silent.
        assert!(show(p.snapshot(snap(&[client("me", 5)]), T0)).is_empty());
    }

    #[test]
    fn own_moves_tell_apart_forced_and_chosen() {
        let mut p = settled_tab();
        let mut s = snap(&[client("me", 6)]);
        s.own_move = Some((6, true));
        assert_eq!(show(p.snapshot(s, T0)), ["own:moved_by_admin"]);
        assert_eq!(
            show(p.moved("me", 7, "me", "", true, T0)),
            ["own:channel_join"]
        );
        // The snapshot that follows the event is no second move.
        assert!(show(p.snapshot(snap(&[client("me", 7)]), T0)).is_empty());
        assert_eq!(
            show(p.moved("me", 0, "", "", true, T0)),
            ["own:channel_leave"]
        );
    }

    #[test]
    fn replay_is_silent_and_a_new_tab_speaks_once() {
        let mut p = Presence::replaying(true);
        assert!(p.snapshot(snap(&[client("me", 5)]), T0).is_empty());
        assert!(joined(&mut p, client("a", 5), T0).is_empty());
        assert_eq!(show(p.replay_done()), ["own:channel_join"]);
        assert!(p.replay_done().is_none());

        let mut old = Presence::replaying(false);
        old.snapshot(snap(&[client("me", 5)]), T0);
        assert!(old.replay_done().is_none());
    }

    #[test]
    fn reconnect_refills_the_roster_quietly() {
        let mut p = settled_tab();
        p.connection_lost();
        p.connection_restored(T0);
        let news = p.snapshot(snap(&[client("me", 5)]), T0);
        assert_eq!(show(news), ["own:channel_join"]);
        // A stranger within the settling time and a known member later: quiet.
        assert!(joined(&mut p, client("b", 5), T0 + 1000).is_empty());
        assert!(joined(&mut p, client("a", 5), T0 + 20_000).is_empty());
        // Afterwards the same member is news again.
        assert_eq!(show(p.left("a", "", T0 + 21_000)).len(), 1);
        assert_eq!(joined(&mut p, client("a", 5), T0 + 22_000).len(), 1);
    }

    #[test]
    fn kept_places_are_quiet_unless_lost_aloud() {
        let mut p = settled_tab();
        let mut a = client("a", 5);
        a.updating = true;
        let news = p.snapshot(snap(&[client("me", 5), a.clone()]), T0);
        assert_eq!(show(news), ["a:is updating noXa…:-"]);
        a.updating = false;
        assert!(
            p.snapshot(snap(&[client("me", 5), a.clone()]), T0)
                .is_empty()
        );
        a.reconnecting = true;
        a.lost_aloud = true;
        let news = p.snapshot(snap(&[client("me", 5), a.clone()]), T0);
        assert_eq!(show(news), ["a:lost the connection:user_connection_lost"]);
        let back = p.snapshot(snap(&[client("me", 5), client("a", 5)]), T0);
        assert_eq!(show(back), ["a:reconnected:user_reconnected"]);
        // Expiry of an announced loss says nothing more.
        p.snapshot(snap(&[client("me", 5), a]), T0 + 500_000);
        let gone = departed(snap(&[client("me", 5)]), "a", "connection_lost");
        assert!(p.snapshot(gone, T0 + 500_000).is_empty());
    }

    #[test]
    fn repeated_drops_become_one_unstable_notice() {
        let mut p = settled_tab();
        let drop_and_return = |p: &mut Presence, at: u64| {
            let mut got = show(p.left("a", "connection_lost", at));
            let ev = JoinEvent {
                client: client("a", 5),
                has_channel: true,
                reconnected: true,
                returned: false,
                resumed: false,
                is_self: false,
                name: "a",
            };
            got.extend(show(p.joined(ev, at + 1000)));
            got
        };
        assert_eq!(drop_and_return(&mut p, T0).len(), 2);
        assert_eq!(
            drop_and_return(&mut p, T0 + 30_000),
            ["a:has an unstable connection:user_connection_lost"]
        );
        assert!(drop_and_return(&mut p, T0 + 60_000).is_empty());
        assert!(p.settled(T0 + 100_000).is_empty());
        assert_eq!(
            show(p.settled(T0 + 125_000)),
            ["a:'s connection is stable again:user_reconnected"]
        );
        assert!(p.settled(T0 + 130_000).is_empty());
    }

    #[test]
    fn live_moves_of_others() {
        let mut p = settled_tab();
        assert_eq!(
            show(p.moved("a", 6, "admin", "", false, T0)),
            ["a:moved out of your channel:user_moved_out"]
        );
        assert!(p.moved("a", 7, "a", "", false, T0).is_none());
        assert_eq!(
            show(p.moved("a", 5, "a", "", false, T0)),
            ["a:moved into your channel:user_join"]
        );
        assert_eq!(
            show(p.moved("a", 6, "a", "", false, T0)),
            ["a:moved out of your channel:user_moved"]
        );
    }

    #[test]
    fn a_return_from_an_update_silences_its_move_back() {
        let mut p = settled_tab();
        p.left("a", "updating", T0);
        let ev = JoinEvent {
            client: client("a", 0),
            has_channel: true,
            reconnected: false,
            returned: true,
            resumed: false,
            is_self: false,
            name: "a",
        };
        assert!(p.joined(ev, T0).is_empty());
        assert_eq!(
            show(p.moved("a", 5, "", "", false, T0 + 2000)),
            ["a:moved into your channel:-"]
        );
    }

    #[test]
    fn a_deleted_channel_moves_its_members_out() {
        let mut p = settled_tab();
        assert_eq!(
            show(p.channels_removed(&HashSet::from([5]))),
            ["own:channel_leave"]
        );
        assert_eq!(p.clients["a"].channel_id, 0);
    }
}
