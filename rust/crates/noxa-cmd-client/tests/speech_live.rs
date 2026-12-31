//! What two clients say aloud while they use a real server.
#![forbid(unsafe_code)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_client::settings::{default_settings, load_settings_at};
use noxa_client::{Contact, Settings};
use noxa_cmd_client::audio_cues::{
    AudioCueKind, AudioCueResolver, AudioPlaybackBackend, RecordingAudioPlayback, ResolvedAudioCue,
    default_native_audio_playback,
};
use noxa_server::{
    BanWriteStore, ChatContentExtension, CompositeExtensionDispatcher, ContentStoreError, Deps,
    InMemoryRoleAuthority, RolesAdminExtension,
};
use noxa_state::Channel;
use noxa_ui::{
    DialogState, MemberEntry, ModerationDialog, ModerationKind, UiAction, find_speech_cue,
};
use support::{CHANNEL, TestClient};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const OTHER: i64 = 11;
/// Longer than any announcement of this test and every cooldown in it.
const STEP: Duration = Duration::from_millis(3500);

/// Lets a test pull the network cable of one client.
struct Cable {
    addr: String,
    up: Arc<AtomicBool>,
    cut: watch::Sender<()>,
}

impl Cable {
    async fn new(target: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("proxy port");
        let addr = listener.local_addr().unwrap().to_string();
        let up = Arc::new(AtomicBool::new(true));
        let (cut, _) = watch::channel(());
        let (open, cuts) = (Arc::clone(&up), cut.clone());
        tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                if !open.load(Ordering::SeqCst) {
                    continue;
                }
                let mut cut = cuts.subscribe();
                let target = target.clone();
                tokio::spawn(async move {
                    let mut far = TcpStream::connect(target).await.expect("server");
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                        _ = cut.changed() => {}
                    }
                });
            }
        });
        Self { addr, up, cut }
    }

    fn pull(&self) {
        self.up.store(false, Ordering::SeqCst);
        self.cut.send_replace(());
    }

    fn plug_in(&self) {
        self.up.store(true, Ordering::SeqCst);
    }
}

/// Records what is played and, on request, also plays it quietly.
struct Speaker {
    record: RecordingAudioPlayback,
    device: Option<Arc<dyn AudioPlaybackBackend>>,
}

impl Speaker {
    fn new(audible: bool) -> Arc<Self> {
        Arc::new(Self {
            record: RecordingAudioPlayback::new(),
            device: audible
                .then(|| default_native_audio_playback(AudioCueResolver::discover(None))),
        })
    }

    /// Text of the announcements since the last call.
    fn spoken(&self) -> Vec<&'static str> {
        let played = self.record.played();
        self.record.clear();
        played
            .iter()
            .filter_map(|(cue, _)| match cue.kind {
                AudioCueKind::Speech(locale) => find_speech_cue(locale, cue.id),
                AudioCueKind::Sound => None,
            })
            .map(|cue| cue.id)
            .collect()
    }
}

impl AudioPlaybackBackend for Speaker {
    fn play_cue(&self, cue: &ResolvedAudioCue, gain: f32) -> Result<(), String> {
        if let Some(device) = &self.device {
            device.play_cue(cue, gain * 0.1)?;
        }
        self.record.play_cue(cue, gain)
    }

    fn stop_cue(&self, tag: &'static str) {
        if let Some(device) = &self.device {
            device.stop_cue(tag);
        }
    }

    fn stop_all(&self) {}
}

fn new_client(name: &str, settings: &Settings, speaker: &Arc<Speaker>) -> TestClient {
    TestClient::with(name, |cfg| {
        cfg.app_config.settings = Settings {
            disable_quic: true,
            speech_language: "en".to_owned(),
            ..settings.clone()
        };
        cfg.audio_playback = Arc::clone(speaker) as Arc<dyn AudioPlaybackBackend>;
    })
}

struct Session {
    log: Vec<(&'static str, Vec<&'static str>, Vec<&'static str>)>,
    own_ear: Arc<Speaker>,
    guest_ear: Arc<Speaker>,
}

impl Session {
    async fn step(&mut self, what: &'static str, own: &mut TestClient, guest: &mut TestClient) {
        let end = tokio::time::Instant::now() + STEP;
        while tokio::time::Instant::now() < end {
            own.bridge.drain_events();
            guest.bridge.drain_events();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.log
            .push((what, self.own_ear.spoken(), self.guest_ear.spoken()));
    }
}

/// The announcement without the number of its variant.
fn event_of(clip: &str) -> &str {
    clip.rsplit_once("_v").map_or(clip, |(event, n)| {
        if n.parse::<u32>().is_ok() {
            event
        } else {
            clip
        }
    })
}

/// Two channels, everyday rights, and the owner's administration.
fn real_server(deps: &mut Deps) {
    deps.state.as_ref().unwrap().add_channel(Channel {
        channel_id: OTHER,
        name: "Other".to_owned(),
        ..Default::default()
    });
    let authority = Arc::new(InMemoryRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id: 42,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_owned(),
            permissions: vec![
                Capability::CONNECT,
                Capability::VIEW_CHANNEL,
                Capability::POKE_MEMBERS,
            ],
            ..Default::default()
        }],
        channels: [CHANNEL, OTHER]
            .map(|channel_id| ChannelPolicy {
                channel_id,
                ..Default::default()
            })
            .to_vec(),
        ..Default::default()
    }));
    let mut content = ChatContentExtension::new();
    content.ban_write_store = Some(Arc::new(NoBans));
    // The order of the real server.
    deps.extension_dispatcher = Some(Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::new(RolesAdminExtension::new().with_authority(authority.clone())),
        Arc::new(content),
    ])));
    deps.authority = Some(authority);
}

async fn everyday_events_are_spoken(settings: Settings, audible: bool) {
    let mut say = Session {
        log: Vec::new(),
        own_ear: Speaker::new(audible),
        guest_ear: Speaker::new(false),
    };
    let mut own = new_client("speech-own", &settings, &say.own_ear);
    let mut guest = new_client("speech-guest", &settings, &say.guest_ear);
    let (server, _) = own.connect(real_server).await;
    let act = |client: &mut TestClient, action| client.bridge.dispatch_ui_action(action);

    say.step("connect", &mut own, &mut guest).await;
    act(&mut own, UiAction::JoinVoiceChannel(CHANNEL));
    say.step("join", &mut own, &mut guest).await;
    act(&mut own, UiAction::JoinVoiceChannel(OTHER));
    say.step("switch", &mut own, &mut guest).await;
    act(&mut own, UiAction::DisconnectVoice);
    say.step("leave", &mut own, &mut guest).await;
    act(&mut own, UiAction::JoinVoiceChannel(CHANNEL));
    say.step("join again", &mut own, &mut guest).await;

    let cable = Cable::new(server.addr.clone()).await;
    guest.join(&server, &cable.addr, true).await;
    act(&mut guest, UiAction::JoinVoiceChannel(CHANNEL));
    say.step("guest joins", &mut own, &mut guest).await;
    act(&mut guest, UiAction::JoinVoiceChannel(OTHER));
    say.step("guest switches away", &mut own, &mut guest).await;
    let guest_id = own
        .bridge
        .ui_state()
        .active_server()
        .unwrap()
        .members
        .iter()
        .find(|m| !m.is_self)
        .map(|m| m.client_id.clone())
        .expect("guest in the list");
    act(
        &mut own,
        UiAction::MoveMemberToMyChannel {
            client_id: guest_id,
        },
    );
    say.step("guest is moved here", &mut own, &mut guest).await;
    act(&mut guest, UiAction::DisconnectVoice);
    say.step("guest leaves", &mut own, &mut guest).await;
    act(&mut guest, UiAction::JoinVoiceChannel(CHANNEL));
    say.step("guest joins again", &mut own, &mut guest).await;
    act(&mut own, UiAction::ToggleMicMute);
    say.step("mute", &mut own, &mut guest).await;
    act(&mut own, UiAction::ToggleMicMute);
    say.step("unmute", &mut own, &mut guest).await;
    act(&mut own, UiAction::ToggleDeafen);
    say.step("deafen", &mut own, &mut guest).await;
    act(&mut own, UiAction::ToggleDeafen);
    say.step("undeafen", &mut own, &mut guest).await;
    cable.pull();
    say.step("guest loses the connection", &mut own, &mut guest)
        .await;
    say.step("guest still away", &mut own, &mut guest).await;
    cable.plug_in();
    for _ in 0..12 {
        if guest.bridge.ui_state().active_server().unwrap().connected {
            break;
        }
        say.step("waiting for the guest", &mut own, &mut guest)
            .await;
    }
    // The announcement of the return may fall into the next step.
    say.step("waiting for the guest", &mut own, &mut guest)
        .await;
    act(&mut guest, UiAction::DisconnectCurrentTab);
    say.step("guest disconnects", &mut own, &mut guest).await;
    act(&mut own, UiAction::DisconnectCurrentTab);
    say.step("disconnect", &mut own, &mut guest).await;

    for (what, own, guest) in &say.log {
        println!("{what:28} | {:45} | {}", own.join(", "), guest.join(", "));
    }
    let mut heard: Vec<(&str, Vec<&str>, Vec<&str>)> = say
        .log
        .iter()
        .map(|(what, own, guest)| {
            let events = |clips: &[&'static str]| clips.iter().map(|c| event_of(c)).collect();
            (*what, events(own), events(guest))
        })
        .collect();
    // The waits for the return count as one step.
    heard.dedup_by(|next, first| {
        let same = next.0 == first.0;
        if same {
            first.1.append(&mut next.1);
            first.2.append(&mut next.2);
        }
        same
    });
    // Back in its channel: said only when it arrives before "reconnected" plays.
    if let Some((_, _, guest)) = heard.iter_mut().find(|h| h.0 == "waiting for the guest") {
        guest.retain(|event| *event != "channel_join");
    }
    // The guest joins right after connecting: "connected" is said only when it
    // plays before "channel joined" replaces it.
    if let Some((_, _, guest)) = heard.iter_mut().find(|h| h.0 == "guest joins") {
        guest.retain(|event| *event != "connection_connected");
    }
    let expected = [
        ("connect", vec!["connection_connected"], vec![]),
        ("join", vec!["channel_join"], vec![]),
        ("switch", vec!["channel_join"], vec![]),
        ("leave", vec!["channel_leave"], vec![]),
        ("join again", vec!["channel_join"], vec![]),
        ("guest joins", vec!["user_join"], vec!["channel_join"]),
        (
            "guest switches away",
            vec!["user_leave"],
            vec!["channel_join"],
        ),
        (
            "guest is moved here",
            vec!["user_join"],
            vec!["moved_by_admin"],
        ),
        ("guest leaves", vec!["user_leave"], vec!["channel_leave"]),
        ("guest joins again", vec!["user_join"], vec!["channel_join"]),
        ("mute", vec!["microphone_muted"], vec![]),
        ("unmute", vec!["microphone_unmuted"], vec![]),
        ("deafen", vec!["sound_muted"], vec![]),
        ("undeafen", vec!["sound_unmuted"], vec![]),
        (
            "guest loses the connection",
            vec!["user_connection_lost"],
            vec!["connection_lost", "connection_reconnecting"],
        ),
        ("guest still away", vec![], vec![]),
        (
            "waiting for the guest",
            vec!["user_reconnected"],
            vec!["connection_reconnected"],
        ),
        (
            "guest disconnects",
            vec!["user_disconnected"],
            vec!["connection_disconnected"],
        ),
        ("disconnect", vec!["connection_disconnected"], vec![]),
    ];
    assert_eq!(heard, expected);
    server.stop().await;
    own.close().await;
    guest.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_user_hears_everyday_events() {
    everyday_events_are_spoken(default_settings(), false).await;
}

/// The file the last Go client (v0.7.50) writes for a user who changed nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_of_the_go_client_hears_everyday_events() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/go-default-settings.json");
    everyday_events_are_spoken(load_settings_at(&file), false).await;
}

/// Run by hand on a PC with speakers: the same session, quietly audible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "plays through the default audio device"]
async fn everyday_events_are_audible() {
    everyday_events_are_spoken(default_settings(), true).await;
}

/// Takes every ban; the test only needs its effect on the sessions.
struct NoBans;

#[async_trait::async_trait]
impl BanWriteStore for NoBans {
    async fn insert_ban(
        &self,
        _unique_id: &str,
        _guest_ip: &str,
        _reason: &str,
        _banned_by: Option<i64>,
        _expires_at: Option<time::OffsetDateTime>,
    ) -> Result<(), ContentStoreError> {
        Ok(())
    }
}

/// The only other member in the list of `client`.
fn other(client: &TestClient) -> MemberEntry {
    let srv = client.bridge.ui_state().active_server().unwrap();
    let other = srv.members.iter().find(|m| !m.is_self);
    other.expect("another member").clone()
}

fn remove(own: &mut TestClient, kind: ModerationKind) {
    let who = other(own);
    let tab_id = own
        .bridge
        .ui_state()
        .active_server()
        .unwrap()
        .tab_id
        .clone();
    own.bridge
        .dispatch_ui_action(UiAction::SubmitModeration(ModerationDialog {
            tab_id,
            client_id: who.client_id,
            nickname: who.nickname,
            kind,
            reason: "test".to_owned(),
            ban_seconds: 60,
        }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rare_events_are_spoken() {
    let mut say = Session {
        log: Vec::new(),
        own_ear: Speaker::new(false),
        guest_ear: Speaker::new(false),
    };
    let settings = default_settings();
    let mut own = new_client("speech-own", &settings, &say.own_ear);
    let mut guest = new_client("speech-guest", &settings, &say.guest_ear);
    let (server, _) = own.connect(real_server).await;
    let act = |client: &mut TestClient, action| client.bridge.dispatch_ui_action(action);
    act(&mut own, UiAction::JoinVoiceChannel(CHANNEL));
    guest.join(&server, &server.addr, true).await;
    act(&mut guest, UiAction::JoinVoiceChannel(CHANNEL));
    say.step("start", &mut own, &mut guest).await;
    say.log.clear();

    let target = other(&guest);
    act(
        &mut guest,
        UiAction::OpenPoke {
            client_id: target.client_id.clone(),
            nickname: target.nickname,
        },
    );
    let DialogState::Poke(mut poke) = guest.bridge.ui_state().dialog.clone() else {
        panic!("the poke dialog did not open");
    };
    poke.message = "coffee?".to_owned();
    act(&mut guest, UiAction::PokeMember(poke));
    say.step("guest pokes", &mut own, &mut guest).await;
    assert_eq!(own.bridge.ui_state().incoming_pokes.len(), 1);
    assert_eq!(own.bridge.ui_state().incoming_pokes[0].message, "coffee?");
    let from_channel = || ModerationKind::KickFromChannel {
        channel_id: CHANNEL,
    };
    // A request nobody waits for: the refusal arrives as an error of its own.
    let tab_id = guest
        .bridge
        .ui_state()
        .active_server()
        .unwrap()
        .tab_id
        .clone();
    let cm = guest.bridge.app().tab_cm_by_id(&tab_id).unwrap();
    let kick = noxa_netproto::KickClient {
        client_id: target.client_id,
        from_server: true,
        ..Default::default()
    };
    cm.write(noxa_netproto::MSG_KICK_CLIENT, &kick)
        .await
        .unwrap();
    say.step("guest may not kick", &mut own, &mut guest).await;

    let who = other(&own);
    let watch = Contact {
        unique_id: who.unique_id,
        notify_online: true,
        ..Default::default()
    };
    own.bridge
        .app()
        .update_settings(|s| s.contacts = vec![watch])
        .unwrap();
    // The next look at the member list finds the watched contact.
    act(&mut guest, UiAction::DisconnectVoice);
    say.step("contact is there", &mut own, &mut guest).await;
    act(&mut guest, UiAction::JoinVoiceChannel(CHANNEL));
    say.step("guest joins again", &mut own, &mut guest).await;
    remove(&mut own, from_channel());
    say.step("out of the channel", &mut own, &mut guest).await;
    remove(&mut own, ModerationKind::KickFromServer);
    say.step("out of the server", &mut own, &mut guest).await;
    guest.join(&server, &server.addr, true).await;
    say.step("guest comes back", &mut own, &mut guest).await;
    remove(&mut own, ModerationKind::Ban);
    say.step("ban", &mut own, &mut guest).await;

    // A port nobody listens on.
    let closed = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    act(
        &mut guest,
        UiAction::ConnectSubmit {
            addr: closed,
            nickname: "Guest".to_owned(),
            display_name: "Guest".to_owned(),
            password: String::new(),
            server_password: String::new(),
            remember_password: false,
            guest_mode: true,
        },
    );
    say.step("no server there", &mut own, &mut guest).await;
    tokio::join!(
        server.stop(),
        say.step("server stops", &mut own, &mut guest)
    );
    guest.bridge.app().ready_for_close_notifications();
    act(&mut guest, UiAction::Quit);
    say.step("client closes", &mut own, &mut guest).await;

    for (what, own, guest) in &say.log {
        println!("{what:28} | {:45} | {}", own.join(", "), guest.join(", "));
    }
    let heard: Vec<(&str, Vec<&str>, Vec<&str>)> = say
        .log
        .iter()
        .map(|(what, own, guest)| {
            let events = |clips: &[&'static str]| clips.iter().map(|c| event_of(c)).collect();
            (*what, events(own), events(guest))
        })
        .collect();
    let expected = [
        ("guest pokes", vec!["poke"], vec![]),
        ("guest may not kick", vec![], vec!["permission_denied"]),
        (
            "contact is there",
            vec!["buddy_online"],
            vec!["channel_leave"],
        ),
        ("guest joins again", vec!["user_join"], vec!["channel_join"]),
        // Servers with roles tell the others only that someone left.
        (
            "out of the channel",
            vec!["user_leave"],
            vec!["kicked_channel"],
        ),
        ("out of the server", vec![], vec!["kicked"]),
        ("guest comes back", vec![], vec!["connection_connected"]),
        ("ban", vec![], vec!["banned"]),
        ("no server there", vec![], vec!["connection_failed"]),
        ("server stops", vec!["server_shutdown"], vec![]),
        ("client closes", vec![], vec!["client_closing"]),
    ];
    assert_eq!(heard, expected);
    own.close().await;
    guest.close().await;
}

/// Nothing draws avatars yet, so none may be fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_avatar_is_loaded_before_a_view_draws_it() {
    let mut own = TestClient::new("avatars");
    let (server, _) = own.connect(|_| {}).await;
    let end = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < end {
        own.bridge.drain_events();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.script.count(noxa_netproto::MSG_AVATAR_GET), 0);
    server.stop().await;
    own.close().await;
}
