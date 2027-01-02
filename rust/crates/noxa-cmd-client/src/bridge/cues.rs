//! Sound effects, spoken announcements and the one place every user-facing
//! notification passes through: do not disturb, channel overrides, and the
//! notification matrix decide here what is shown and heard.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_client::Settings;
use noxa_client::runtime::media_control::get_spoken_name;
use noxa_client::settings::{NotifyChannels, is_in_dnd_quiet_hours};
use noxa_client_win32::{local_offset_minutes, parse_and_scale_wav_pcm, system_language_code};
use noxa_netproto::SpokenNameData;
use noxa_ui::{NotificationEntry, PokeEntry, ToastTone, find_sound_cue, sanitize_display_text};

use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::{current_unix_ms, format_unix_ms_timestamp};
use super::presence::{Presence, PresenceClient, PresenceNews};
use super::speech::{
    Announcement, DEFAULT_DELAY_MS, NameClip, SpeechContext, SpeechOutput, SpeechQueue, SpokenName,
    presence_speech_key, speech_locale, spoken_action,
};
use super::{ChatScope, ClientUiBridge};

/// Tag of the spoken-name clip for [`crate::audio_cues::AudioPlaybackBackend`].
const NAME_TAG: &str = "spoken_name";
const MAX_EFFECTS: usize = 4;
const DUCK_GAIN: f32 = 0.35;
/// A focused window rings for channel messages at most this often.
const CHANNEL_MESSAGE_QUIET_MS: u64 = 5 * 60 * 1000;
const FLAP_SWEEP_MS: u64 = 5000;
const MAX_NOTIFICATIONS: usize = 50;
const MAX_POKES: usize = 50;
/// A drop this soon after a shutdown notice needs no second alert.
const SHUTDOWN_NOTICE_MS: u64 = 30_000;
const MAX_NAMES: usize = 512;
const MAX_NAME_ATTEMPTS: u32 = 6;
const NAME_RETRY_MS: u64 = 3000;
/// Name requests: burst and refill stay below the server's rate limit, the
/// reserve is kept for names an announcement waits for.
const NAME_BURST: f64 = 38.0;
const NAME_RESERVE: f64 = 8.0;
const NAME_PARALLEL: usize = 2;

struct ActiveEffect {
    id: &'static str,
    priority: u8,
    ends: u64,
}

enum NameState {
    Ready(Arc<NameClip>),
    Fetching,
}

#[derive(Debug, Clone)]
pub struct NameRequest {
    key: String,
    tab_id: String,
    client_id: String,
    nickname: String,
    language: &'static str,
    attempt: u32,
}

#[derive(Default)]
pub(super) struct Unseen {
    /// In the open conversation; others count their unread messages themselves.
    pub(super) open: u32,
    pub(super) mentions: i32,
}

pub(super) struct Cues {
    started: Instant,
    queue: SpeechQueue,
    speaking: Option<&'static str>,
    effects: Vec<ActiveEffect>,
    effect_last: HashMap<&'static str, u64>,
    channel_message_at: Option<u64>,
    flaps_checked: u64,
    pub(super) presence: HashMap<String, Presence>,
    buddies: HashSet<(String, String)>,
    watch_counts: HashMap<(String, i64), usize>,
    shutdown_notice: HashMap<String, u64>,
    names: HashMap<String, NameState>,
    wanted_names: VecDeque<NameRequest>,
    name_tokens: f64,
    name_tokens_at: u64,
    names_in_flight: usize,
    /// The window waits for the goodbye before it closes.
    closing: bool,
    pub(super) updating: bool,
    /// "Disconnected" is still to be said.
    pub(super) farewell: bool,
    pub(super) was_focused: bool,
    pub(super) was_zen: bool,
    pub(super) zen_background: bool,
    /// What came while the window was in the background, by tab,
    /// conversation and author.
    pub(super) unseen: HashMap<(String, ChatScope, String), Unseen>,
    /// Tab and ID of the ringing call that Windows shows.
    pub(super) call_toast: Option<(String, String)>,
}

impl Cues {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            queue: SpeechQueue::default(),
            speaking: None,
            effects: Vec::new(),
            effect_last: HashMap::new(),
            channel_message_at: None,
            flaps_checked: 0,
            presence: HashMap::new(),
            buddies: HashSet::new(),
            watch_counts: HashMap::new(),
            shutdown_notice: HashMap::new(),
            names: HashMap::new(),
            wanted_names: VecDeque::new(),
            name_tokens: NAME_BURST,
            name_tokens_at: 0,
            names_in_flight: 0,
            closing: false,
            updating: false,
            farewell: false,
            was_focused: false,
            was_zen: false,
            zen_background: false,
            unseen: HashMap::new(),
            call_toast: None,
        }
    }

    pub(super) fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn forget_tab(&mut self, tab_id: &str) {
        self.queue.forget(tab_id);
        self.presence.remove(tab_id);
        self.shutdown_notice.remove(tab_id);
        self.buddies.retain(|(t, _)| t != tab_id);
        self.watch_counts.retain(|(t, _), _| t != tab_id);
        self.wanted_names.retain(|r| r.tab_id != tab_id);
    }
}

/// Override class of a notification inside one channel.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum NoticeClass {
    #[default]
    Messages,
    Mentions,
    Joins,
}

/// One user-facing notification before preferences are applied.
#[derive(Default)]
pub(super) struct Notice<'a> {
    pub tab_id: &'a str,
    /// Who caused it, if it was a person.
    pub sender_uid: &'a str,
    /// Row of the notification matrix.
    pub event: &'static str,
    pub title: &'a str,
    pub body: &'a str,
    pub timestamp: &'a str,
    pub class: NoticeClass,
    /// Channel whose override applies; 0 for none.
    pub channel_id: i64,
    pub message_id: u64,
    pub tone: ToastTone,
    /// More precise sound switch than `event`.
    pub effect: Option<&'static str>,
    pub speech: Option<&'static str>,
    pub speech_key: String,
    pub speaker: Option<&'a PresenceClient>,
    pub silent: bool,
    /// Conversation a click on the native notification opens.
    pub conversation: &'a str,
    pub replyable: bool,
    /// ID of the private call that rings, to answer it from the notification.
    pub call: &'a str,
    pub poke: Option<PokeEntry>,
}

/// Outputs of an event the user has not configured.
fn default_matrix_row(event: &str) -> NotifyChannels {
    NotifyChannels {
        toast: true,
        sound: true,
        flash: !matches!(event, "join_leave" | "buddy_online"),
        native: matches!(event, "mention" | "poke" | "dm" | "whisper"),
    }
}

/// Minute of the day at `offset_minutes` east of UTC.
fn minute_of_day(unix_secs: i64, offset_minutes: i64) -> u16 {
    let local = unix_secs.div_euclid(60) + offset_minutes;
    u16::try_from(local.rem_euclid(1440)).unwrap_or(0)
}

/// Minute of the local day, for quiet hours.
fn local_minute_of_day(unix_secs: i64) -> u16 {
    minute_of_day(unix_secs, local_offset_minutes(unix_secs))
}

/// Snooze, do not disturb, or quiet hours in local time.
pub(super) fn dnd_active(settings: &Settings, unix_ms: i64) -> bool {
    settings.dnd_enabled
        || settings.notification_snooze_until > unix_ms
        || is_in_dnd_quiet_hours(
            &settings.dnd_from,
            &settings.dnd_to,
            local_minute_of_day(unix_ms.div_euclid(1000)),
        )
}

/// The keyword of `words` that `text` contains as a whole word.
pub(super) fn match_keyword<'a>(text: &str, words: &'a [String]) -> Option<&'a str> {
    // Anything that is neither letter, digit nor symbol separates words.
    let boundary = |c: Option<char>| {
        c.is_none_or(|c| c.is_whitespace() || (!c.is_alphanumeric() && is_punctuation(c)))
    };
    let text = text.to_lowercase();
    words.iter().map(String::as_str).find(|word| {
        let needle = word.to_lowercase();
        !needle.is_empty()
            && text.match_indices(&needle).any(|(at, _)| {
                boundary(text[..at].chars().next_back())
                    && boundary(text[at + needle.len()..].chars().next())
            })
    })
}

fn is_punctuation(c: char) -> bool {
    if c.is_ascii() {
        // Unicode counts these ASCII characters as symbols, not punctuation.
        return c.is_ascii_punctuation() && !"$+<=>^`|~".contains(c);
    }
    matches!(c, '\u{a1}' | '\u{a7}' | '\u{ab}' | '\u{b6}' | '\u{b7}' | '\u{bb}' | '\u{bf}'
        | '\u{2010}'..='\u{2027}' | '\u{2030}'..='\u{205e}' | '\u{3001}'..='\u{3003}'
        | '\u{3008}'..='\u{3011}' | '\u{ff01}'..='\u{ff0f}' | '\u{ff1a}'..='\u{ff20}')
}

impl ClientUiBridge {
    pub(super) fn active_tab_id(&self) -> String {
        self.ui_state
            .active_server()
            .map(|s| s.tab_id.clone())
            .unwrap_or_default()
    }

    fn is_active_tab(&self, tab_id: &str) -> bool {
        self.ui_state.active_server().map_or("", |s| &s.tab_id) == tab_id
    }

    pub(super) fn is_window_focused(&self) -> bool {
        if self.host.is_hidden() {
            return false;
        }
        let ctx = self.repaint_ctx.lock().unwrap_or_else(|e| e.into_inner());
        ctx.as_ref().is_some_and(|c| c.input(|i| i.focused))
    }

    /// Whether a text field of the window in front takes the keys.
    pub(super) fn is_typing_in_window(&self) -> bool {
        let ctx = self.repaint_ctx.lock().unwrap_or_else(|e| e.into_inner());
        let typing = ctx.as_ref().is_some_and(|c| c.text_edit_focused());
        drop(ctx);
        typing && self.is_window_focused()
    }

    fn with_speech<R>(
        &mut self,
        act: impl FnOnce(&mut SpeechQueue, &SpeechContext<'_>, &mut Vec<SpeechOutput>) -> R,
    ) -> R {
        let settings = self.app.get_settings();
        let scope = self.active_tab_id();
        let ctx = SpeechContext {
            settings: &settings,
            scope: &scope,
            dnd: dnd_active(&settings, current_unix_ms()),
            replaying: self.replaying_tabs.contains(&scope),
            silenced: self.is_active_server_silenced(),
            locale: speech_locale(&settings, system_language_code()),
            now: self.cues.now(),
        };
        let mut out = Vec::new();
        let result = act(&mut self.cues.queue, &ctx, &mut out);
        let volume = (settings.speech_volume.clamp(0, 200) as f32) / 100.0;
        for output in out {
            if let Some(tag) = self.cues.speaking.take() {
                self.audio_playback.stop_cue(tag);
            }
            let played = match output {
                SpeechOutput::Stop => Ok(()),
                SpeechOutput::Clip(cue) => {
                    self.cues.speaking = Some(cue.id);
                    match self.audio_cues.resolve_speech_cue(cue) {
                        Some(clip) => self.audio_playback.play_cue(&clip, clip.gain * volume),
                        None => Err("unresolved asset path".to_owned()),
                    }
                }
                SpeechOutput::Name(clip) => {
                    self.cues.speaking = Some(NAME_TAG);
                    self.audio_playback.play_wav(NAME_TAG, &clip.wav, volume)
                }
            };
            if let Err(err) = played {
                tracing::warn!(error = %err, "spoken announcement failed");
            }
        }
        result
    }

    fn is_active_server_silenced(&self) -> bool {
        let Some(srv) = self.ui_state.active_server() else {
            return false;
        };
        match srv.active_call.as_ref() {
            Some(call) => call.mic_muted || call.deafened,
            None => self
                .tab_muted_fallback
                .get(&srv.tab_id)
                .is_some_and(|(muted, deafened)| *muted || *deafened),
        }
    }

    pub(super) fn say(&mut self, event: &'static str) -> bool {
        self.say_with(event, None, "", None, DEFAULT_DELAY_MS)
    }

    pub(super) fn say_with(
        &mut self,
        event: &'static str,
        effect: Option<&str>,
        key: &str,
        speaker: Option<&PresenceClient>,
        delay_ms: u64,
    ) -> bool {
        let name = speaker.map_or(SpokenName::None, |who| self.spoken_name(who));
        self.with_speech(|queue, ctx, out| {
            let say = Announcement {
                event,
                effect,
                key,
                name,
                delay_ms,
            };
            queue.enqueue(say, ctx, out)
        })
    }

    pub(super) fn clear_speech(&mut self) {
        self.with_speech(|queue, _, out| queue.clear(out));
    }

    /// The cue of an action of `tab_id`: its announcement, or its short effect
    /// for the few actions that kept one. Background tabs stay silent.
    pub(super) fn cue_for_tab(&mut self, tab_id: &str, name: &'static str) {
        if !self.is_active_tab(tab_id) {
            return;
        }
        match spoken_action(name) {
            Some(event) => {
                self.say_with(event, Some(name), "", None, DEFAULT_DELAY_MS);
            }
            None => {
                self.play_effect(name);
            }
        }
    }

    pub(super) fn cue(&mut self, name: &'static str) {
        let tab_id = self.active_tab_id();
        self.cue_for_tab(&tab_id, name);
    }

    /// Announces an event of the connection of `tab_id`.
    pub(super) fn connection_cue(&mut self, tab_id: &str, event: &'static str) {
        if !self.is_active_tab(tab_id) {
            return;
        }
        if event == "connection_reconnected" {
            self.with_speech(|queue, _, out| queue.clear_connection(out));
        }
        let delay = if event == "connection_lost" {
            1200
        } else {
            DEFAULT_DELAY_MS
        };
        self.say_with(event, None, "", None, delay);
    }

    fn play_effect(&mut self, name: &str) -> bool {
        let settings = self.app.get_settings();
        let tab_id = self.active_tab_id();
        let Some(cue) = find_sound_cue(name) else {
            tracing::warn!(cue = name, "unknown sound cue key");
            return false;
        };
        if settings.sound_volume <= 0
            || !settings.effects_enabled
            || !settings.play_sounds
            || settings.event_sounds.get(name) == Some(&false)
            || self.is_active_server_silenced()
            || self.replaying_tabs.contains(&tab_id)
            || dnd_active(&settings, current_unix_ms())
        {
            return false;
        }
        let now = self.cues.now();
        let cooling = self
            .cues
            .effect_last
            .get(cue.id)
            .is_some_and(|at| now - at < u64::from(cue.cooldown_ms));
        if cooling {
            return false;
        }
        self.cues.effects.retain(|e| e.ends > now);
        if let Some(pos) = self.cues.effects.iter().position(|e| e.id == cue.id) {
            self.cues.effects.remove(pos);
            self.audio_playback.stop_cue(cue.id);
        } else if self.cues.effects.len() >= MAX_EFFECTS {
            let victim = (0..self.cues.effects.len())
                .min_by_key(|i| self.cues.effects[*i].priority)
                .unwrap_or(0);
            if self.cues.effects[victim].priority > cue.priority {
                return false;
            }
            let victim = self.cues.effects.remove(victim);
            self.audio_playback.stop_cue(victim.id);
        }
        let Some(clip) = self.audio_cues.resolve_sound_cue(cue) else {
            return false;
        };
        let mut gain = clip.gain * (settings.sound_volume.clamp(0, 200) as f32) / 100.0;
        let someone_speaks = self.ui_state.active_server().is_some_and(|s| {
            let here = s.voice_channel_id;
            here > 0
                && s.members
                    .iter()
                    .any(|m| m.speaking && m.voice_channel_id == here)
        });
        if settings.duck_effects_while_speaking && cue.priority < 3 && someone_speaks {
            gain *= DUCK_GAIN;
        }
        if let Err(err) = self.audio_playback.play_cue(&clip, gain) {
            tracing::warn!(cue = name, error = %err, "sound cue playback failed");
            return false;
        }
        self.cues.effect_last.insert(cue.id, now);
        self.cues.effects.push(ActiveEffect {
            id: cue.id,
            priority: cue.priority,
            ends: now + (cue.duration_secs * 1000.0) as u64,
        });
        true
    }

    /// Ends what is audible; used when the user deafens.
    pub(super) fn stop_audio(&mut self) {
        self.clear_speech();
        self.cues.effects.clear();
        self.audio_playback.stop_all();
    }

    // --- Notifications ---------------------------------------------------

    /// Whether the override of `channel_id` lets this class through.
    fn channel_allows(
        settings: &Settings,
        addr: &str,
        channel_id: i64,
        class: NoticeClass,
    ) -> bool {
        let Some(over) = settings.channel_notify.get(&format!("{addr}#{channel_id}")) else {
            return true;
        };
        let choice = match class {
            NoticeClass::Messages => &over.messages,
            NoticeClass::Mentions => &over.mentions,
            NoticeClass::Joins => &over.joins,
        };
        !over.muted && choice != "off"
    }

    pub(super) fn is_channel_muted(&self, tab_id: &str, channel_id: i64) -> bool {
        let addr = self.tab_addr(tab_id);
        self.app
            .get_settings()
            .channel_notify
            .get(&format!("{addr}#{channel_id}"))
            .is_some_and(|o| o.muted)
    }

    pub(super) fn tab_addr(&self, tab_id: &str) -> String {
        self.ui_state
            .servers
            .iter()
            .find(|s| s.tab_id == tab_id)
            .map(|s| s.addr.clone())
            .unwrap_or_default()
    }

    /// Records a notification and presents it as far as the user allows.
    pub(super) fn notify(&mut self, mut notice: Notice<'_>) {
        let replaying = self.replaying_tabs.contains(notice.tab_id);
        self.record_notification(&notice, replaying);
        // Replayed history is only listed; it was news before.
        if replaying {
            return;
        }
        let settings = self.app.get_settings();
        if dnd_active(&settings, current_unix_ms()) {
            return;
        }
        if notice.channel_id != 0 {
            let addr = self.tab_addr(notice.tab_id);
            if !Self::channel_allows(&settings, &addr, notice.channel_id, notice.class) {
                return;
            }
        }
        let row = settings
            .notify_matrix
            .get(notice.event)
            .cloned()
            .unwrap_or_else(|| default_matrix_row(notice.event));
        if row.toast {
            if let Some(poke) = notice.poke.take() {
                let pokes = &mut self.ui_state.incoming_pokes;
                pokes.push(poke);
                if pokes.len() > MAX_POKES {
                    pokes.remove(0);
                }
            } else if notice.event != "join_leave" || settings.notify_join_leave {
                self.push_toast(notice.title, notice.body, notice.tone);
            }
        }
        let blocked = notice
            .speaker
            .is_some_and(|who| settings.blocked_users.contains(&who.unique_id));
        if row.sound
            && !notice.silent
            && !blocked
            && self.is_active_tab(notice.tab_id)
            && settings.event_sounds.get(notice.event) != Some(&false)
        {
            self.notice_sound(&notice);
        }
        if row.flash {
            self.host.flash();
        }
        if row.native && !self.is_window_focused() {
            self.maybe_show_native_toast(&notice);
        }
    }

    fn notice_sound(&mut self, notice: &Notice<'_>) {
        let effect = notice.effect.unwrap_or(notice.event);
        if let Some(event) = notice.speech.or_else(|| spoken_action(effect)) {
            self.say_with(
                event,
                Some(effect),
                &notice.speech_key,
                notice.speaker,
                DEFAULT_DELAY_MS,
            );
        } else if effect == "channel_message" {
            let now = self.cues.now();
            let quiet = self.is_window_focused()
                && self
                    .cues
                    .channel_message_at
                    .is_some_and(|at| now - at < CHANNEL_MESSAGE_QUIET_MS);
            if !quiet && self.play_effect(effect) {
                self.cues.channel_message_at = Some(now);
            }
        } else {
            self.play_effect(effect);
        }
    }

    /// Lists something in the history without a sound or toast.
    pub(super) fn record_only(
        &mut self,
        tab_id: &str,
        event: &'static str,
        title: &str,
        body: &str,
    ) {
        self.record_notification(
            &Notice {
                tab_id,
                event,
                title,
                body,
                ..Default::default()
            },
            false,
        );
    }

    fn record_notification(&mut self, notice: &Notice<'_>, replaying: bool) {
        let title = sanitize_display_text(notice.title);
        let body = sanitize_display_text(notice.body);
        let list = &mut self.ui_state.notifications;
        // A tab switch replays what may be listed already.
        if replaying
            && list.iter().any(|n| {
                n.tab_id == notice.tab_id
                    && n.message_id == notice.message_id
                    && n.title == title
                    && n.body == body
            })
        {
            return;
        }
        let timestamp = if notice.timestamp.is_empty() {
            format_unix_ms_timestamp(current_unix_ms())
        } else {
            sanitize_display_text(notice.timestamp)
        };
        let id = self
            .next_toast_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        list.insert(
            0,
            NotificationEntry {
                id,
                title,
                body,
                timestamp,
                unread: true,
                tab_id: notice.tab_id.to_owned(),
                event: notice.event.to_owned(),
                message_id: notice.message_id,
                sender_uid: notice.sender_uid.to_owned(),
            },
        );
        list.truncate(MAX_NOTIFICATIONS);
        self.ui_state.unread_notifications = self.ui_state.unread_notifications.saturating_add(1);
    }

    /// A deleted message disappears from the notification history as well.
    /// Channels and private chats can use the same number.
    pub(super) fn forget_notification(&mut self, tab_id: &str, message_id: u64, private: bool) {
        if message_id > 0 {
            self.take_notifications(|n| {
                n.tab_id == tab_id && n.message_id == message_id && (n.event == "dm") == private
            });
        }
    }

    pub(super) fn take_notifications(
        &mut self,
        gone: impl Fn(&NotificationEntry) -> bool,
    ) -> Vec<NotificationEntry> {
        let ui = &mut self.ui_state;
        // Entries keep `unread` after the list was opened; the newest ones count.
        let unread = ui
            .notifications
            .iter()
            .take(ui.unread_notifications as usize)
            .filter(|n| gone(n))
            .count();
        ui.unread_notifications = ui.unread_notifications.saturating_sub(unread as u32);
        let (removed, kept) = std::mem::take(&mut ui.notifications)
            .into_iter()
            .partition(|n| gone(n));
        ui.notifications = kept;
        removed
    }

    pub(super) fn notify_message(
        &mut self,
        tab_id: &str,
        conversation: &str,
        title: &str,
        body: &str,
        timestamp: &str,
        sender_uid: &str,
    ) {
        self.note_unseen(tab_id, ChatScope::Dm(conversation.to_owned()), sender_uid);
        self.notify(Notice {
            tab_id,
            event: "dm",
            title,
            body,
            timestamp,
            sender_uid,
            conversation,
            replyable: true,
            ..Default::default()
        });
    }

    // --- Presence ----------------------------------------------------------

    pub(super) fn presence_mut(&mut self, tab_id: &str) -> &mut Presence {
        self.cues.presence.entry(tab_id.to_owned()).or_default()
    }

    pub(super) fn announce_presence(
        &mut self,
        tab_id: &str,
        news: impl IntoIterator<Item = PresenceNews>,
    ) {
        for item in news {
            match item {
                PresenceNews::Own(event, effect) => {
                    if self.is_active_tab(tab_id) {
                        self.say_with(event, Some(effect), "", None, DEFAULT_DELAY_MS);
                    }
                }
                PresenceNews::Member {
                    client,
                    channel_id,
                    cue,
                } => {
                    let name = display_name(&client);
                    self.notify(Notice {
                        tab_id,
                        event: "join_leave",
                        title: "Channel",
                        body: &cue.message(&name),
                        class: NoticeClass::Joins,
                        channel_id,
                        effect: (!cue.quiet).then_some(cue.effect),
                        speech: (!cue.quiet).then_some(cue.speech),
                        speech_key: presence_speech_key(
                            &client.client_id,
                            &client.token,
                            client.channel_id,
                        ),
                        speaker: Some(&client),
                        silent: cue.quiet,
                        ..Default::default()
                    });
                }
                PresenceNews::Log { name, verb } => self.log_join_leave(tab_id, &name, verb),
            }
        }
        self.check_watches(tab_id);
        self.prefetch_names(tab_id);
    }

    /// Watched contacts coming online and watched channels filling up.
    fn check_watches(&mut self, tab_id: &str) {
        let Some(presence) = self.cues.presence.get(tab_id) else {
            return;
        };
        if presence.replaying || !self.is_active_tab(tab_id) {
            return;
        }
        let settings = self.app.get_settings();
        let mut online = Vec::new();
        for contact in settings.contacts.iter().filter(|c| c.notify_online) {
            if let Some(client) = presence
                .clients
                .values()
                .find(|c| c.unique_id == contact.unique_id && c.client_id != presence.self_id)
                && self
                    .cues
                    .buddies
                    .insert((tab_id.to_owned(), contact.unique_id.clone()))
            {
                let label = if contact.label.is_empty() {
                    display_name(client)
                } else {
                    contact.label.clone()
                };
                online.push((label, client.clone()));
            }
        }
        let prefix = format!("{}#", self.tab_addr(tab_id));
        let mut filled = Vec::new();
        for (key, over) in &settings.channel_notify {
            let Some(channel_id) = key.strip_prefix(&prefix).and_then(|id| id.parse().ok()) else {
                continue;
            };
            let threshold = usize::try_from(over.watch_threshold).unwrap_or(0);
            if threshold == 0 {
                continue;
            }
            let count = presence
                .clients
                .values()
                .filter(|c| c.channel_id == channel_id)
                .count();
            // The first look is the baseline.
            let before = self
                .cues
                .watch_counts
                .insert((tab_id.to_owned(), channel_id), count)
                .unwrap_or(count);
            if before < threshold && count >= threshold {
                filled.push((channel_id, count));
            }
        }
        for (label, client) in online {
            self.notify(Notice {
                tab_id,
                event: "buddy_online",
                title: "Contacts",
                body: &format!("{label} is online"),
                class: NoticeClass::Joins,
                speech_key: presence_speech_key(
                    &client.client_id,
                    &client.token,
                    client.channel_id,
                ),
                speaker: Some(&client),
                ..Default::default()
            });
        }
        for (channel_id, count) in filled {
            let name = self
                .ui_state
                .servers
                .iter()
                .find(|s| s.tab_id == tab_id)
                .and_then(|s| s.channels.iter().find(|c| c.id == channel_id))
                .map_or_else(|| channel_id.to_string(), |c| c.name.clone());
            self.notify(Notice {
                tab_id,
                event: "channel_watch",
                title: "Channel watch",
                body: &format!("#{name} now has {count} user(s)"),
                class: NoticeClass::Joins,
                channel_id,
                ..Default::default()
            });
        }
    }

    /// Lets the next connection of the tab announce watched contacts again.
    pub(super) fn reset_watches(&mut self, tab_id: &str) {
        self.cues.buddies.retain(|(t, _)| t != tab_id);
    }

    pub(super) fn arm_shutdown_notice(&mut self, tab_id: &str) {
        let until = self.cues.now() + SHUTDOWN_NOTICE_MS;
        self.cues.shutdown_notice.insert(tab_id.to_owned(), until);
    }

    /// Whether the drop of `tab_id` was announced by the server; asks once.
    pub(super) fn take_shutdown_notice(&mut self, tab_id: &str) -> bool {
        let now = self.cues.now();
        self.cues
            .shutdown_notice
            .remove(tab_id)
            .is_some_and(|until| now <= until)
    }

    // --- Clock ---------------------------------------------------------------

    /// Plays what is due and asks for the next frame it needs.
    pub(super) fn pump_cues(&mut self) {
        if self.cues.farewell && !self.replaying_tabs.contains(&self.active_tab_id()) {
            self.cues.farewell = false;
            self.say_with("connection_disconnected", None, "", None, 0);
        }
        self.with_speech(|queue, ctx, out| queue.reconcile(ctx, out));
        let now = self.cues.now();
        if now - self.cues.flaps_checked >= FLAP_SWEEP_MS {
            self.cues.flaps_checked = now;
            let tab_id = self.active_tab_id();
            if let Some(presence) = self.cues.presence.get_mut(&tab_id)
                && !presence.replaying
            {
                let news = presence.settled(now);
                if !news.is_empty() {
                    self.announce_presence(&tab_id, news);
                }
            }
        }
        self.fetch_wanted_names();
        let due = self.cues.queue.next_due();
        if self.cues.closing && due.is_none() {
            self.cues.closing = false;
            self.app.complete_close();
        }
        if let Some(due) = due {
            let ctx = self.repaint_ctx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ctx) = ctx.as_ref() {
                ctx.request_repaint_after(std::time::Duration::from_millis(
                    due.saturating_sub(now).max(1),
                ));
            }
        }
    }

    /// Speaks the goodbye; the window closes once it has been said.
    pub(super) fn say_goodbye(&mut self) -> bool {
        self.clear_speech();
        self.cues.closing =
            !self.cues.updating && self.say_with("client_closing", None, "", None, 0);
        self.cues.closing
    }

    /// Announces the restart into an update and returns how long it takes.
    pub(super) fn say_updating(&mut self) -> std::time::Duration {
        self.clear_speech();
        self.cues.updating = true;
        self.say_with("client_updating", None, "", None, 0);
        let now = self.cues.now();
        let left = self
            .cues
            .queue
            .next_due()
            .map_or(0, |due| due.saturating_sub(now));
        std::time::Duration::from_millis(left.min(7500))
    }

    // --- Spoken names ------------------------------------------------------------

    fn name_request(&self, tab_id: &str, who: &PresenceClient) -> Option<NameRequest> {
        let settings = self.app.get_settings();
        if !settings.speech_names
            || !settings.spoken_messages
            || who.client_id.is_empty()
            || who.nickname.is_empty()
            || !self
                .app
                .tab_cm_by_id(tab_id)
                .is_some_and(|cm| cm.capabilities().spoken_names)
        {
            return None;
        }
        let language = speech_locale(&settings, system_language_code()).code();
        Some(NameRequest {
            key: format!("{tab_id}\0{language}\0{}", who.nickname),
            tab_id: tab_id.to_owned(),
            client_id: who.client_id.clone(),
            nickname: who.nickname.clone(),
            language,
            attempt: 1,
        })
    }

    fn spoken_name(&mut self, who: &PresenceClient) -> SpokenName {
        let tab_id = self.active_tab_id();
        let Some(request) = self.name_request(&tab_id, who) else {
            return SpokenName::None;
        };
        match self.cues.names.get(&request.key) {
            Some(NameState::Ready(clip)) => return SpokenName::Ready(Arc::clone(clip)),
            Some(NameState::Fetching) => return SpokenName::Pending(request.key),
            None => {}
        }
        self.refill_name_tokens();
        let key = request.key.clone();
        self.cues.wanted_names.retain(|r| r.key != key);
        if self.cues.name_tokens >= 1.0 && self.fetch_name(request) {
            SpokenName::Pending(key)
        } else {
            SpokenName::None
        }
    }

    /// Names are fetched before they are needed: a session that is gone can no
    /// longer be asked for, and a first join should not say "a user".
    fn prefetch_names(&mut self, tab_id: &str) {
        let Some(presence) = self.cues.presence.get(tab_id) else {
            return;
        };
        if presence.replaying || !self.is_active_tab(tab_id) {
            return;
        }
        let own = presence.own_channel;
        let mut wanted: Vec<_> = presence
            .clients
            .values()
            .filter(|c| c.client_id != presence.self_id)
            .collect();
        wanted.sort_by_key(|c| (own == 0 || c.channel_id != own, c.channel_id == 0));
        self.cues.wanted_names = wanted
            .into_iter()
            .filter_map(|c| self.name_request(tab_id, c))
            .filter(|r| !self.cues.names.contains_key(&r.key))
            .take(MAX_NAMES)
            .collect();
        self.fetch_wanted_names();
    }

    fn refill_name_tokens(&mut self) {
        let now = self.cues.now();
        let earned = (now - self.cues.name_tokens_at) as f64 / 1000.0;
        self.cues.name_tokens = (self.cues.name_tokens + earned).min(NAME_BURST);
        self.cues.name_tokens_at = now;
    }

    fn fetch_wanted_names(&mut self) {
        if self.cues.wanted_names.is_empty() {
            return;
        }
        self.refill_name_tokens();
        while self.cues.names_in_flight < NAME_PARALLEL
            && self.cues.name_tokens >= NAME_RESERVE + 1.0
            && let Some(request) = self.cues.wanted_names.pop_front()
        {
            if !self.cues.names.contains_key(&request.key) {
                self.fetch_name(request);
            }
        }
    }

    fn fetch_name(&mut self, request: NameRequest) -> bool {
        let Some(cm) = self.app.tab_cm_by_id(&request.tab_id) else {
            return false;
        };
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let key = request.key.clone();
        let spawned = self.spawn_task(async move {
            if request.attempt > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(NAME_RETRY_MS)).await;
            }
            let result = get_spoken_name(&cm, &request.client_id, request.language).await;
            let outcome = BridgeAsyncOutcome::SpokenNameLoaded { request, result };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
        if spawned {
            if self.cues.names.len() >= MAX_NAMES {
                self.cues
                    .names
                    .retain(|_, state| matches!(state, NameState::Fetching));
            }
            self.cues.names.insert(key, NameState::Fetching);
            self.cues.names_in_flight += 1;
            self.cues.name_tokens -= 1.0;
        }
        spawned
    }

    pub(super) fn outcome_spoken_name_loaded(
        &mut self,
        mut request: NameRequest,
        result: Result<SpokenNameData, String>,
    ) {
        self.cues.names_in_flight = self.cues.names_in_flight.saturating_sub(1);
        self.cues.names.remove(&request.key);
        let key = request.key.clone();
        let clip = match result {
            Ok(data) if data.nickname != request.nickname => None,
            Ok(data) if data.pending => {
                // Still being generated: speak without it now, ask again later.
                self.cues.queue.resolve_name(&key, None);
                request.attempt += 1;
                if request.attempt <= MAX_NAME_ATTEMPTS {
                    self.fetch_name(request);
                }
                return;
            }
            Ok(data) => name_clip(&data.data_base64),
            Err(err) => {
                tracing::debug!(error = %err, "spoken name unavailable");
                None
            }
        };
        self.cues.queue.resolve_name(&key, clip.as_ref());
        if let Some(clip) = clip {
            self.cues.names.insert(key, NameState::Ready(clip));
        }
    }
}

fn name_clip(data_base64: &str) -> Option<Arc<NameClip>> {
    let wav = BASE64_STD.decode(data_base64).ok()?;
    let duration_ms = parse_and_scale_wav_pcm(&wav, 1.0).ok()?.duration_ms();
    Some(Arc::new(NameClip { wav, duration_ms }))
}

pub(super) fn display_name(client: &PresenceClient) -> String {
    if client.nickname.is_empty() {
        "someone".to_owned()
    } else {
        sanitize_display_text(&client.nickname)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_hours_follow_local_time_and_snooze_expires() {
        let secs = 1_750_000_000i64;
        let local = local_minute_of_day(secs);
        let at = |m: u16| format!("{:02}:{:02}", (m % 1440) / 60, m % 60);
        let mut s = noxa_client::default_settings();
        s.dnd_from = at(local);
        s.dnd_to = at(local + 2);
        assert!(dnd_active(&s, secs * 1000));
        s.dnd_from = at(local + 5);
        s.dnd_to = at(local + 10);
        assert!(!dnd_active(&s, secs * 1000));
        s.notification_snooze_until = secs * 1000 + 1;
        assert!(dnd_active(&s, secs * 1000));
        assert!(!dnd_active(&s, secs * 1000 + 1));
        assert_eq!(
            i64::from(local),
            (secs / 60 + local_offset_minutes(secs)).rem_euclid(1440)
        );
    }

    #[test]
    fn quiet_hours_cross_midnight_in_summer_and_winter_time() {
        let quiet =
            |secs, offset| is_in_dnd_quiet_hours("22:00", "08:00", minute_of_day(secs, offset));
        // 2025-01-15 and 2025-07-15, 00:00 UTC, in Central Europe.
        for (midnight, offset) in [(1_736_899_200i64, 60), (1_752_537_600, 120)] {
            let at = |h: i64, m: i64| midnight + (h * 60 + m - offset) * 60;
            assert!(!quiet(at(21, 59), offset));
            assert!(quiet(at(22, 0), offset));
            assert!(quiet(at(24, 30), offset));
            assert!(quiet(at(31, 59), offset));
            assert!(!quiet(at(32, 0), offset));
        }
    }

    #[test]
    fn keywords_match_whole_words_only() {
        let words = ["noxa".to_owned(), "C++".to_owned(), String::new()];
        assert_eq!(match_keyword("Is NOXA, up?", &words), Some("noxa"));
        assert_eq!(match_keyword("noxas and unnoxa", &words), None);
        assert_eq!(match_keyword("noxas or noxa", &words), Some("noxa"));
        assert_eq!(match_keyword("I like c++!", &words), Some("C++"));
        assert_eq!(match_keyword("über-noxa„", &words), Some("noxa"));
    }
}
