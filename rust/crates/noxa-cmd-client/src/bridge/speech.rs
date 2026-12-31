//! Queue of spoken announcements: which event may speak, what replaces what,
//! and which recording plays. Pure logic; `cues.rs` owns clock and playback.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use noxa_client::Settings;
use noxa_ui::{SpeechCue, SpeechLocale, find_speech_cue};

/// How long an announcement waits for a name recording still being fetched.
const NAME_WAIT_MS: u64 = 1200;
const EXPIRES_MS: u64 = 8000;
const MAX_PENDING: usize = 3;
const MAX_SCOPES: usize = 128;
pub(super) const DEFAULT_DELAY_MS: u64 = 150;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Application,
    Audio,
    Connection,
    Admin,
    Channel,
    Notification,
}

struct SpeechEvent {
    id: &'static str,
    priority: u8,
    category: Category,
    /// Legacy sound switch that also silences the announcement.
    effect: &'static str,
    /// Row of the notification matrix, empty when none applies.
    matrix: &'static str,
    cooldown_ms: u64,
}

const fn ev(
    id: &'static str,
    priority: u8,
    category: Category,
    effect: &'static str,
    matrix: &'static str,
    cooldown_ms: u64,
) -> SpeechEvent {
    SpeechEvent {
        id,
        priority,
        category,
        effect,
        matrix,
        cooldown_ms,
    }
}

#[rustfmt::skip]
const SPEECH_EVENTS: &[SpeechEvent] = {
    use Category::{Admin, Application, Audio, Channel, Connection, Notification};
    &[
        ev("microphone_muted", 3, Audio, "mic_off", "", 0),
        ev("microphone_unmuted", 3, Audio, "mic_on", "", 0),
        ev("sound_muted", 3, Audio, "deafen_on", "", 0),
        ev("sound_unmuted", 3, Audio, "deafen_off", "", 0),
        ev("client_closing", 8, Application, "", "", 10_000),
        ev("client_updating", 8, Application, "", "", 10_000),
        ev("banned", 7, Admin, "ban", "kick", 10_000),
        ev("kicked", 6, Admin, "kick", "kick", 10_000),
        ev("kicked_channel", 6, Admin, "kick", "kick", 10_000),
        ev("server_shutdown", 6, Connection, "connection_disconnected", "", 10_000),
        ev("reconnect_failed", 6, Connection, "connection_failed", "", 10_000),
        ev("connection_lost", 5, Connection, "connection_lost", "", 10_000),
        ev("connection_reconnected", 3, Connection, "connection_reconnected", "", 1000),
        ev("connection_connected", 2, Connection, "connection_connected", "", 100),
        ev("connection_disconnected", 2, Connection, "connection_disconnected", "", 100),
        ev("connection_reconnecting", 1, Connection, "connection_reconnecting", "", 5000),
        ev("connection_failed", 3, Connection, "connection_failed", "", 3000),
        ev("disconnect_failed", 3, Connection, "connection_failed", "", 3000),
        ev("server_error", 3, Admin, "server_error", "", 3000),
        ev("moved_by_admin", 4, Admin, "own_channel_switch", "", 0),
        ev("permission_denied", 4, Admin, "server_error", "", 10_000),
        ev("user_kicked", 3, Admin, "kick", "kick", 1000),
        ev("user_kicked_channel", 3, Admin, "kick", "kick", 1000),
        ev("channel_join", 2, Channel, "own_channel_join", "", 1000),
        ev("channel_leave", 2, Channel, "own_channel_leave", "", 1000),
        ev("user_moved_out", 2, Channel, "user_move_out", "join_leave", 1000),
        ev("user_join", 1, Channel, "user_join", "join_leave", 1000),
        ev("user_leave", 1, Channel, "user_leave", "join_leave", 1000),
        ev("user_disconnected", 1, Channel, "user_leave", "join_leave", 1000),
        ev("user_connection_lost", 1, Channel, "user_leave", "join_leave", 1000),
        ev("user_reconnected", 1, Channel, "user_join", "join_leave", 1000),
        ev("user_moved", 1, Channel, "user_move_out", "join_leave", 1000),
        ev("poke", 2, Notification, "poke", "poke", 5000),
        ev("buddy_online", 1, Notification, "buddy_online", "buddy_online", 5000),
        ev("channel_watch", 0, Notification, "channel_watch", "channel_watch", 10_000),
        ev("stream_watch_started", 1, Notification, "stream_watch_started", "", 3000),
    ]
};

/// Announcements that may start with the spoken name of the other user.
const NAMED_EVENTS: &[&str] = &[
    "user_join",
    "user_leave",
    "user_disconnected",
    "user_connection_lost",
    "user_reconnected",
    "user_moved",
    "user_moved_out",
    "user_kicked",
    "user_kicked_channel",
    "buddy_online",
];

const VARIED_EVENTS: &[&str] = &[
    "user_disconnected",
    "user_moved",
    "user_moved_out",
    "user_kicked",
    "user_kicked_channel",
    "buddy_online",
    "stream_watch_started",
];

const VARIANTS_PER_EVENT: u32 = 10;
/// `client_closing` plus its numbered alternatives.
const CLOSING_VARIANTS: u64 = 20;

/// Speech event of an action whose short sound effect was retired.
pub(super) fn spoken_action(effect: &str) -> Option<&'static str> {
    Some(match effect {
        "mic_off" => "microphone_muted",
        "mic_on" => "microphone_unmuted",
        "deafen_on" => "sound_muted",
        "deafen_off" => "sound_unmuted",
        "connection_lost" => "connection_lost",
        "connection_reconnected" => "connection_reconnected",
        "connection_connected" => "connection_connected",
        "connection_disconnected" => "connection_disconnected",
        "connection_reconnecting" => "connection_reconnecting",
        "connection_failed" => "connection_failed",
        "server_error" => "server_error",
        "own_channel_join" | "own_channel_switch" => "channel_join",
        "own_channel_leave" => "channel_leave",
        "user_join" | "user_move_in" | "join_leave" => "user_join",
        "user_leave" => "user_leave",
        "user_move_out" => "user_moved",
        "kick" => "kicked",
        "ban" => "banned",
        "poke" => "poke",
        "buddy_online" => "buddy_online",
        "channel_watch" => "channel_watch",
        "stream_watch_started" => "stream_watch_started",
        _ => return None,
    })
}

/// Key every observer derives identically, so all hear the same variant.
pub(super) fn presence_speech_key(client_id: &str, token: &str, channel_id: i64) -> String {
    if client_id.is_empty() {
        return String::new();
    }
    let token = if token.is_empty() { "0" } else { token };
    serde_json::json!([client_id, token, channel_id]).to_string()
}

fn varied_clip(event: &'static str, key: &str) -> String {
    if key.is_empty() || !VARIED_EVENTS.contains(&event) {
        return event.to_owned();
    }
    let mut hash = 2_166_136_261u32;
    for ch in format!("presence-v1:{event}:{key}").chars() {
        // The first UTF-16 unit of each character, as every other client does.
        let unit = ch.encode_utf16(&mut [0; 2])[0];
        hash = (hash ^ u32::from(unit)).wrapping_mul(16_777_619);
    }
    match hash % VARIANTS_PER_EVENT {
        0 => event.to_owned(),
        n => format!("{event}_v{n:02}"),
    }
}

/// Language of announcements: the explicit choice, else the app language,
/// else the operating system's.
pub(super) fn speech_locale(settings: &Settings, system: &str) -> SpeechLocale {
    let code = match settings.speech_language.as_str() {
        "en" | "de" => settings.speech_language.as_str(),
        _ if settings.language.is_empty() || settings.language == "system" => system,
        _ => settings.language.as_str(),
    };
    SpeechLocale::from_code(code)
}

/// Recording of a user's name.
#[derive(Debug, PartialEq)]
pub(super) struct NameClip {
    pub wav: Vec<u8>,
    pub duration_ms: u64,
}

/// What is known about the name recording of the user an event is about.
#[derive(Clone)]
pub(super) enum SpokenName {
    None,
    Ready(Arc<NameClip>),
    /// Being fetched; [`SpeechQueue::resolve_name`] answers with this key.
    Pending(String),
}

/// State an announcement is judged by, read freshly for every call.
pub(super) struct SpeechContext<'a> {
    pub settings: &'a Settings,
    /// Server tab the announcement belongs to.
    pub scope: &'a str,
    pub dnd: bool,
    pub replaying: bool,
    pub silenced: bool,
    pub locale: SpeechLocale,
    pub now: u64,
}

pub(super) struct Announcement<'a> {
    pub event: &'static str,
    pub effect: Option<&'a str>,
    pub key: &'a str,
    pub name: SpokenName,
    pub delay_ms: u64,
}

pub(super) enum SpeechOutput {
    Clip(&'static SpeechCue),
    Name(Arc<NameClip>),
    /// Stop the clip that is playing.
    Stop,
}

struct Item {
    def: &'static SpeechEvent,
    effect: String,
    clip: String,
    scope: String,
    ready: u64,
    expires: u64,
    name: SpokenName,
    name_deadline: u64,
}

struct Playing {
    def: &'static SpeechEvent,
    effect: String,
    scope: String,
    ends: u64,
    /// Follows the name recording.
    phrase: Option<&'static SpeechCue>,
}

#[derive(Default)]
pub(super) struct SpeechQueue {
    pending: Vec<Item>,
    current: Option<Playing>,
    last: VecDeque<(String, &'static str, u64)>,
    reconnecting: HashSet<String>,
    connection_state: HashMap<String, &'static str>,
}

fn duration_ms(cue: &SpeechCue) -> u64 {
    (cue.duration_secs * 1000.0).ceil() as u64
}

fn allowed(def: &SpeechEvent, effect: &str, ctx: &SpeechContext<'_>) -> bool {
    let s = ctx.settings;
    let sound_on = |key: &str| s.event_sounds.get(key) != Some(&false);
    if ctx.dnd || !s.spoken_messages || !s.play_sounds || s.speech_volume <= 0 {
        return false;
    }
    if ctx.replaying && def.category != Category::Application {
        return false;
    }
    if ctx.silenced && def.id != "poke" && def.category != Category::Audio {
        return false;
    }
    let speech_on = s.speech_events.get(def.id).copied();
    if !speech_on.unwrap_or_else(|| sound_on(effect)) {
        return false;
    }
    if !def.matrix.is_empty()
        && (s.notify_matrix.get(def.matrix).is_some_and(|r| !r.sound) || !sound_on(def.matrix))
    {
        return false;
    }
    let removal = matches!(
        def.id,
        "banned" | "kicked" | "kicked_channel" | "user_kicked" | "user_kicked_channel"
    );
    if (def.id == "permission_denied" && !s.speech_permissions) || (removal && !s.speech_removal) {
        return false;
    }
    match def.category {
        Category::Connection => s.speech_connection,
        Category::Channel => s.speech_channel,
        Category::Admin => s.speech_admin,
        Category::Application | Category::Audio | Category::Notification => true,
    }
}

impl SpeechQueue {
    pub(super) fn enqueue(
        &mut self,
        say: Announcement<'_>,
        ctx: &SpeechContext<'_>,
        out: &mut Vec<SpeechOutput>,
    ) -> bool {
        let Some(def) = SPEECH_EVENTS.iter().find(|d| d.id == say.event) else {
            return false;
        };
        let (now, scope) = (ctx.now, ctx.scope);
        let cooling = self
            .last
            .iter()
            .any(|(s, e, at)| s == scope && *e == def.id && now - at < def.cooldown_ms);
        if def.category == Category::Connection {
            if def.id == "connection_reconnecting" {
                // Retries of one outage are reported once, however long it lasts.
                if self.reconnecting.contains(scope) {
                    return false;
                }
            } else {
                let repeated_loss = def.id == "connection_lost"
                    && self.connection_state.get(scope) == Some(&def.id);
                if repeated_loss && cooling {
                    return false;
                }
                if !repeated_loss {
                    self.reconnecting.remove(scope);
                }
                self.connection_state.insert(scope.to_owned(), def.id);
                // A new state outdates the old announcement even when it is
                // muted itself; a loss never displaces a shutdown notice.
                let obsolete = |d: &SpeechEvent, s: &str| {
                    s == scope
                        && d.category == Category::Connection
                        && d.id != def.id
                        && (def.id != "connection_lost" || d.priority <= def.priority)
                };
                self.pending.retain(|i| !obsolete(i.def, &i.scope));
                if self
                    .current
                    .as_ref()
                    .is_some_and(|c| obsolete(c.def, &c.scope))
                {
                    self.stop_current(out);
                }
            }
        }
        let effect = say.effect.unwrap_or(def.effect);
        if !allowed(def, effect, ctx) || find_speech_cue(ctx.locale, def.id).is_none() {
            return false;
        }
        let named = ctx.settings.speech_names
            && NAMED_EVENTS.contains(&def.id)
            && find_speech_cue(ctx.locale, &format!("{}_named", def.id)).is_some();
        let name = if named { say.name } else { SpokenName::None };
        let current = self
            .current
            .as_ref()
            .filter(|c| c.scope == scope)
            .map(|c| (c.def.priority, c.def.category));
        if cooling || current.is_some_and(|(p, _)| p > def.priority) {
            return false;
        }
        self.last.retain(|(s, e, _)| s != scope || *e != def.id);
        self.last.push_back((scope.to_owned(), def.id, now));
        if self.last.len() > MAX_SCOPES {
            self.last.pop_front();
        }
        if def.id == "connection_reconnecting" {
            self.reconnecting.insert(scope.to_owned());
        }
        // An item waiting for its name would already be playing without the
        // wait, so an equal newcomer queues behind it.
        self.pending.retain(|i| {
            i.scope != scope
                || i.def.priority > def.priority
                || (i.name_deadline > now && i.def.priority == def.priority)
        });
        let same_family =
            |c: Category| c == def.category && matches!(c, Category::Audio | Category::Connection);
        if current.is_some_and(|(p, c)| def.priority > p || same_family(c)) {
            self.stop_current(out);
        }
        let clip = match (def.id, now % CLOSING_VARIANTS) {
            ("client_closing", n) if n > 0 => format!("client_closing_v{n:02}"),
            _ => varied_clip(def.id, say.key),
        };
        self.pending.push(Item {
            def,
            effect: effect.to_owned(),
            clip,
            scope: scope.to_owned(),
            ready: now + say.delay_ms,
            expires: now + EXPIRES_MS,
            name_deadline: match name {
                SpokenName::Pending(_) => now + NAME_WAIT_MS,
                _ => 0,
            },
            name,
        });
        self.pending
            .sort_by_key(|i| std::cmp::Reverse(i.def.priority));
        self.pending.truncate(MAX_PENDING);
        self.pump(ctx, out);
        true
    }

    /// Plays whatever is due. Call again at the latest at [`Self::next_due`].
    pub(super) fn pump(&mut self, ctx: &SpeechContext<'_>, out: &mut Vec<SpeechOutput>) {
        let now = ctx.now;
        if let Some(cur) = self.current.as_mut() {
            if cur.ends > now {
                return;
            }
            if let Some(phrase) = cur.phrase.take() {
                cur.ends = now + duration_ms(phrase);
                out.push(SpeechOutput::Clip(phrase));
                return;
            }
            self.current = None;
        }
        while let Some(item) = self.pending.first() {
            if item.expires < now
                || item.scope != ctx.scope
                || !allowed(item.def, &item.effect, ctx)
            {
                self.pending.remove(0);
                continue;
            }
            if item.ready > now || item.name_deadline > now {
                return;
            }
            let item = self.pending.remove(0);
            let phrase = find_speech_cue(ctx.locale, &format!("{}_named", item.def.id));
            let playing = match (&item.name, phrase) {
                (SpokenName::Ready(name), Some(phrase)) if ctx.settings.speech_names => {
                    out.push(SpeechOutput::Name(Arc::clone(name)));
                    Some((name.duration_ms, Some(phrase)))
                }
                _ => find_speech_cue(ctx.locale, &item.clip).map(|cue| {
                    out.push(SpeechOutput::Clip(cue));
                    (duration_ms(cue), None)
                }),
            };
            if let Some((length, phrase)) = playing {
                self.current = Some(Playing {
                    def: item.def,
                    effect: item.effect,
                    scope: item.scope,
                    ends: now + length,
                    phrase,
                });
                return;
            }
        }
    }

    /// Answers every announcement waiting for the name recording `key`.
    pub(super) fn resolve_name(&mut self, key: &str, clip: Option<&Arc<NameClip>>) {
        for item in &mut self.pending {
            if matches!(&item.name, SpokenName::Pending(k) if k == key) {
                item.name_deadline = 0;
                item.name = clip.map_or(SpokenName::None, |c| SpokenName::Ready(Arc::clone(c)));
            }
        }
    }

    /// Drops everything queued or playing.
    pub(super) fn clear(&mut self, out: &mut Vec<SpeechOutput>) {
        self.pending.clear();
        self.stop_current(out);
    }

    pub(super) fn clear_connection(&mut self, out: &mut Vec<SpeechOutput>) {
        self.pending
            .retain(|i| i.def.category != Category::Connection);
        if self
            .current
            .as_ref()
            .is_some_and(|c| c.def.category == Category::Connection)
        {
            self.stop_current(out);
        }
    }

    /// Applies changed settings, mute or do-not-disturb to queued speech.
    pub(super) fn reconcile(&mut self, ctx: &SpeechContext<'_>, out: &mut Vec<SpeechOutput>) {
        self.pending.retain(|i| allowed(i.def, &i.effect, ctx));
        if self
            .current
            .as_ref()
            .is_some_and(|c| !allowed(c.def, &c.effect, ctx))
        {
            self.stop_current(out);
        }
        self.pump(ctx, out);
    }

    /// Forgets a closed tab.
    pub(super) fn forget(&mut self, scope: &str) {
        self.last.retain(|(s, _, _)| s != scope);
        self.reconnecting.remove(scope);
        self.connection_state.remove(scope);
    }

    pub(super) fn next_due(&self) -> Option<u64> {
        if let Some(cur) = &self.current {
            return Some(cur.ends);
        }
        self.pending.first().map(|i| i.ready.max(i.name_deadline))
    }

    fn stop_current(&mut self, out: &mut Vec<SpeechOutput>) {
        if self.current.take().is_some() {
            out.push(SpeechOutput::Stop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        q: SpeechQueue,
        settings: Settings,
        now: u64,
        silenced: bool,
        out: Vec<SpeechOutput>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                q: SpeechQueue::default(),
                settings: Settings {
                    speech_language: "en".to_owned(),
                    ..noxa_client::default_settings()
                },
                now: 1_000_000,
                silenced: false,
                out: Vec::new(),
            }
        }

        fn with<R>(
            &mut self,
            f: impl FnOnce(&mut SpeechQueue, &SpeechContext<'_>, &mut Vec<SpeechOutput>) -> R,
        ) -> R {
            let ctx = SpeechContext {
                settings: &self.settings,
                scope: "tab",
                dnd: false,
                replaying: false,
                silenced: self.silenced,
                locale: speech_locale(&self.settings, "en"),
                now: self.now,
            };
            f(&mut self.q, &ctx, &mut self.out)
        }

        fn say(&mut self, event: &'static str) -> bool {
            self.say_named(event, SpokenName::None)
        }

        fn say_named(&mut self, event: &'static str, name: SpokenName) -> bool {
            self.with(|q, ctx, out| {
                let say = Announcement {
                    event,
                    effect: None,
                    key: "",
                    name,
                    delay_ms: DEFAULT_DELAY_MS,
                };
                q.enqueue(say, ctx, out)
            })
        }

        /// Runs the clock for `ms` and returns what played or stopped.
        fn run(&mut self, ms: u64) -> Vec<&'static str> {
            let end = self.now + ms;
            while let Some(due) = self.q.next_due().filter(|d| *d <= end) {
                self.now = self.now.max(due);
                self.with(|q, ctx, out| q.pump(ctx, out));
            }
            self.now = end;
            self.out
                .drain(..)
                .map(|o| match o {
                    SpeechOutput::Clip(cue) => cue.id,
                    SpeechOutput::Name(_) => "NAME",
                    SpeechOutput::Stop => "STOP",
                })
                .collect()
        }
    }

    #[test]
    fn every_announcement_has_a_recording_in_both_languages() {
        for locale in [SpeechLocale::En, SpeechLocale::De] {
            let has = |id: &str| assert!(find_speech_cue(locale, id).is_some(), "{locale:?} {id}");
            SPEECH_EVENTS.iter().for_each(|def| has(def.id));
            NAMED_EVENTS
                .iter()
                .for_each(|id| has(&format!("{id}_named")));
            for id in VARIED_EVENTS {
                (1..VARIANTS_PER_EVENT).for_each(|n| has(&format!("{id}_v{n:02}")));
            }
            (1..CLOSING_VARIANTS).for_each(|n| has(&format!("client_closing_v{n:02}")));
        }
    }

    #[test]
    fn higher_priority_replaces_and_lower_is_refused() {
        let mut r = Rig::new();
        assert!(r.say("user_join"));
        assert_eq!(r.run(150), ["user_join"]);
        assert!(r.say("moved_by_admin"));
        assert_eq!(r.run(150), ["STOP", "moved_by_admin"]);
        assert!(!r.say("user_leave"));
        assert!(r.run(10_000).is_empty());
        assert!(r.say("user_leave"));
        assert_eq!(r.run(150), ["user_leave"]);
    }

    #[test]
    fn cooldown_refuses_a_repeat() {
        let mut r = Rig::new();
        assert!(r.say("poke"));
        r.run(4900);
        assert!(!r.say("poke"));
        r.run(200);
        assert!(r.say("poke"));
    }

    #[test]
    fn a_reconnect_outdates_the_loss_and_retries_speak_once() {
        let mut r = Rig::new();
        assert!(r.say("connection_lost"));
        assert!(r.say("connection_reconnected"));
        assert_eq!(r.run(5000), ["connection_reconnected"]);
        assert!(r.say("connection_reconnecting"));
        r.run(60_000);
        assert!(!r.say("connection_reconnecting"));
        // The loss is news again and re-arms the retry announcement.
        assert!(r.say("connection_lost"));
        r.run(10_000);
        assert!(r.say("connection_reconnecting"));
    }

    #[test]
    fn a_loss_does_not_displace_the_shutdown_notice() {
        let mut r = Rig::new();
        assert!(r.say("server_shutdown"));
        assert_eq!(r.run(200), ["server_shutdown"]);
        assert!(!r.say("connection_lost"));
        assert!(r.run(10).is_empty());
    }

    #[test]
    fn mute_silences_all_but_pokes_and_mute_feedback() {
        let mut r = Rig::new();
        r.silenced = true;
        assert!(!r.say("user_join"));
        assert!(r.say("sound_muted"));
        r.run(5000);
        assert!(r.say("poke"));
    }

    #[test]
    fn switches_and_matrix_are_respected() {
        let mut r = Rig::new();
        r.settings
            .event_sounds
            .insert("user_join".to_owned(), false);
        assert!(!r.say("user_join"));
        // The explicit speech switch wins over the legacy sound switch.
        r.settings
            .speech_events
            .insert("user_join".to_owned(), true);
        assert!(r.say("user_join"));
        r.settings.speech_admin = false;
        assert!(!r.say("server_error"));
        let silent = noxa_client::settings::NotifyChannels {
            toast: true,
            ..Default::default()
        };
        r.settings.notify_matrix.insert("poke".to_owned(), silent);
        assert!(!r.say("poke"));
        r.settings.speech_volume = 0;
        assert!(!r.say("channel_join"));
    }

    #[test]
    fn named_announcement_waits_then_falls_back() {
        let clip = Arc::new(NameClip {
            wav: Vec::new(),
            duration_ms: 500,
        });
        let mut r = Rig::new();
        assert!(r.say_named("user_join", SpokenName::Ready(Arc::clone(&clip))));
        assert_eq!(r.run(5000), ["NAME", "user_join_named"]);

        let wait = || SpokenName::Pending("k".to_owned());
        assert!(r.say_named("user_join", wait()));
        assert!(r.run(1100).is_empty());
        r.q.resolve_name("k", Some(&clip));
        assert_eq!(r.run(5000), ["NAME", "user_join_named"]);

        assert!(r.say_named("user_join", wait()));
        assert_eq!(r.run(1300), ["user_join"]);
    }

    #[test]
    fn german_follows_the_app_or_system_language() {
        let mut s = noxa_client::default_settings();
        s.speech_language = String::new();
        s.language = "system".to_owned();
        assert_eq!(speech_locale(&s, "de"), SpeechLocale::De);
        s.language = "en".to_owned();
        assert_eq!(speech_locale(&s, "de"), SpeechLocale::En);
        s.speech_language = "de".to_owned();
        assert_eq!(speech_locale(&s, "en"), SpeechLocale::De);
    }

    #[test]
    fn variant_matches_the_web_client() {
        // Expected clips computed with client/frontend/src/speech-variation.js.
        for (event, id, token, channel, clip) in [
            ("user_moved", "c1", "t1", 5, "user_moved_v05"),
            (
                "user_disconnected",
                "abc-ä😀",
                "",
                7,
                "user_disconnected_v06",
            ),
            ("buddy_online", "c-9", "42", 0, "buddy_online_v03"),
            ("user_kicked", "x\"y", "z", 3, "user_kicked_v01"),
        ] {
            assert_eq!(
                varied_clip(event, &presence_speech_key(id, token, channel)),
                clip
            );
        }
        assert_eq!(varied_clip("user_join", "x"), "user_join");
        assert_eq!(varied_clip("user_moved", ""), "user_moved");
    }
}
