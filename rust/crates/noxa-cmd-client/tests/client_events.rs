#![forbid(unsafe_code)]
//! How server events, presence changes, and sends reach the UI state and the ear.

use std::sync::Arc;

use noxa_client::ChannelOverride;
use noxa_client::desktop::{
    ToastActivationCallback, ToastBackend, WinToast, WinToastAppData, WinToastError,
    WinToastUserData,
};
use noxa_cmd_client::audio_cues::RecordingAudioPlayback;
use noxa_cmd_client::bridge::{BridgeAsyncOutcome, BridgeConfig, BridgeEvent, ClientUiBridge};
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_ui::{
    AdminTab, ChatMessageItem, ComposerScope, ConnectionOverlayState, DeliveryReceipt, DialogState,
    MemberEntry, PresenceStatus, ReplyPreview, ServerTabState, UiAction,
};
use serde_json::{Value, json};

const TAB: &str = "tab-a";

fn bridge_with(cfg: impl FnOnce(&mut BridgeConfig)) -> ClientUiBridge {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut config = BridgeConfig::with_host(host as Arc<dyn DesktopWindowHost>);
    cfg(&mut config);
    let mut bridge = ClientUiBridge::new(config);
    // Start-up noise such as hotkey registration.
    bridge.drain_events();
    bridge.ui_state_mut().servers = ["tab-a", "tab-b"]
        .map(|id| ServerTabState {
            tab_id: id.to_owned(),
            addr: format!("{id}.example:1"),
            connected: true,
            ..Default::default()
        })
        .to_vec();
    bridge.ui_state_mut().settings_draft.identity_uid = "me-uid".to_owned();
    bridge
}

fn event(bridge: &mut ClientUiBridge, kind: &str, data: Value) {
    bridge.apply_app_event_for_tab(Some(TAB), "event", &json!({"type": kind, "data": data}));
}

fn snapshot(bridge: &mut ClientUiBridge, channels: Value) {
    bridge.apply_app_event_for_tab(Some(TAB), "snapshot", &json!({"root_channels": channels}));
}

fn tab(bridge: &ClientUiBridge) -> &ServerTabState {
    &bridge.ui_state().servers[0]
}

fn send(tab_scope: ComposerScope, channel_id: i64, text: &str) -> UiAction {
    UiAction::SendMessage {
        channel_id,
        dm_id: None,
        scope: tab_scope,
        text: text.to_owned(),
        reply_to_id: None,
    }
}

#[tokio::test]
async fn channel_send_without_a_channel_is_refused_and_keeps_the_draft() {
    let mut bridge = bridge_with(|_| {});
    let reply = ReplyPreview {
        message_id: 9,
        ..Default::default()
    };
    bridge.ui_state_mut().servers[0].last_submitted_draft =
        Some(("secret".to_owned(), Some(reply.clone())));
    bridge.dispatch_ui_action(send(ComposerScope::Channel, 0, "secret"));
    let srv = tab(&bridge);
    assert_eq!(srv.send_error.as_deref(), Some("Select a channel first."));
    assert_eq!(srv.composer_text, "secret");
    assert_eq!(srv.reply_to, Some(reply));
    // Nothing was handed to the network: no outcome ever arrives.
    tokio::task::yield_now().await;
    assert_eq!(bridge.drain_events(), 0);
    bridge.shutdown().await;
}

#[tokio::test]
async fn send_for_an_unknown_tab_never_touches_another_server() {
    let mut bridge = bridge_with(|_| {});
    bridge.ui_state_mut().servers[0].tab_id.clear();
    bridge.ui_state_mut().servers[0].active_channel_id = 4;
    bridge.dispatch_ui_action(send(ComposerScope::Channel, 4, "for the closed tab"));
    for srv in &bridge.ui_state().servers {
        assert!(srv.send_error.is_none() && srv.messages.is_empty());
        assert!(srv.composer_text.is_empty());
    }
    assert_eq!(
        bridge.ui_state().toasts.last().unwrap().title,
        "Message not sent"
    );
    tokio::task::yield_now().await;
    assert_eq!(bridge.drain_events(), 0);
    bridge.shutdown().await;
}

#[tokio::test]
async fn account_stays_listed_until_its_last_client_leaves() {
    let mut bridge = bridge_with(|_| {});
    snapshot(
        &mut bridge,
        json!([{"id": 1, "name": "A", "clients": [
            {"client_id": "pc", "unique_id": "bob", "nickname": "Bob"},
            {"client_id": "phone", "unique_id": "bob", "nickname": "Bob"}
        ]}]),
    );
    event(
        &mut bridge,
        "speaking_changed",
        json!({"client_id": "phone", "speaking": true}),
    );
    let speaking = |b: &ClientUiBridge| {
        let find = |c: &str| tab(b).members.iter().find(|m| m.client_id == c).cloned();
        (
            find("pc").map(|m| m.speaking),
            find("phone").map(|m| m.speaking),
        )
    };
    assert_eq!(speaking(&bridge), (Some(false), Some(true)));
    event(&mut bridge, "user_left", json!({"client_id": "pc"}));
    assert_eq!(speaking(&bridge), (None, Some(true)));
    event(
        &mut bridge,
        "user_joined",
        json!({"client_id": "pc2", "unique_id": "bob", "nickname": "Bob", "channel_id": 1}),
    );
    event(&mut bridge, "user_left", json!({"client_id": "phone"}));
    assert_eq!(tab(&bridge).members.len(), 1);
    event(&mut bridge, "user_left", json!({"client_id": "pc2"}));
    assert!(tab(&bridge).members.is_empty());
    bridge.shutdown().await;
}

#[tokio::test]
async fn deleting_the_open_channel_drops_its_subtree_and_messages() {
    let mut bridge = bridge_with(|_| {});
    snapshot(
        &mut bridge,
        json!([
            {"id": 1, "name": "Lobby"},
            {"id": 2, "name": "Parent", "children": [{"id": 3, "parent_id": 2, "name": "Child", "clients": [
                {"client_id": "bob", "unique_id": "bob", "nickname": "Bob"}
            ]}]}
        ]),
    );
    event(
        &mut bridge,
        "chat",
        json!({"id": 10, "channel_id": 1, "from": "X", "text": "lobby text"}),
    );
    event(
        &mut bridge,
        "chat",
        json!({"id": 11, "channel_id": 3, "from": "X", "text": "child text"}),
    );
    bridge.dispatch_ui_action(UiAction::SelectChannel(3));
    assert_eq!(tab(&bridge).messages[0].text, "child text");
    bridge.ui_state_mut().servers[0].composer_text = "draft".to_owned();
    event(&mut bridge, "channel_deleted", json!({"channel_id": 2}));
    let srv = tab(&bridge);
    assert_eq!(srv.channels.iter().map(|c| c.id).collect::<Vec<_>>(), [1]);
    assert_eq!(srv.active_channel_id, 1);
    assert_eq!(srv.messages.len(), 1);
    assert_eq!(srv.messages[0].text, "lobby text");
    assert_eq!(srv.members[0].voice_channel_id, 0);
    assert!(srv.send_error.is_some() && srv.composer_text == "draft");
    bridge.shutdown().await;
}

#[tokio::test]
async fn second_disconnect_event_keeps_the_reconnect_countdown() {
    let mut bridge = bridge_with(|_| {});
    bridge.apply_app_event_for_tab(
        Some(TAB),
        "tab_shutdown_hint",
        &json!({"tab_id": TAB, "reconnect_jitter": 12}),
    );
    let overlay = |b: &ClientUiBridge| tab(b).connection_overlay.clone();
    let expected = Some(ConnectionOverlayState::Reconnecting {
        attempt: 1,
        next_retry_secs: Some(17.0),
    });
    bridge.apply_app_event_for_tab(Some(TAB), "tab_disconnected", &json!(TAB));
    assert_eq!(overlay(&bridge), expected);
    bridge.apply_app_event_for_tab(Some(TAB), "disconnected", &json!(null));
    assert_eq!(overlay(&bridge), expected);
    bridge.shutdown().await;
}

const POLL: &str = r#"[noxa-poll:v1]{"question":"Lunch?","options":["Yes","No"],"multiple":true,"closes_at":9999999999}"#;

#[tokio::test]
async fn polls_become_cards_and_show_request_errors() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, json!([{"id": 1, "name": "A"}]));
    event(
        &mut bridge,
        "chat",
        json!({"id": 20, "channel_id": 1, "from": "X", "text": POLL}),
    );
    let poll = |b: &ClientUiBridge| tab(b).messages[0].poll.clone().expect("poll card");
    assert_eq!(poll(&bridge).question, "Lunch?");
    assert!(tab(&bridge).messages[0].text.is_empty() && poll(&bridge).multi_select);
    assert!(poll(&bridge).busy);
    // The app has no such tab, so the request fails and the card says so.
    while poll(&bridge).busy {
        bridge.drain_events();
        tokio::task::yield_now().await;
    }
    assert!(poll(&bridge).error.unwrap().starts_with("Poll failed: "));
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::PollLoaded {
            tab_id: TAB.to_owned(),
            message_id: 20,
            result: Ok(noxa_netproto::PollState {
                counts: vec![2, 1],
                choices: vec![0],
                total_voters: 2,
                version: 4,
                ..Default::default()
            }),
        }))
        .unwrap();
    bridge.drain_events();
    let loaded = poll(&bridge);
    assert_eq!((loaded.options[0].votes, loaded.total_votes), (2, 2));
    assert!(loaded.options[0].voted_by_self && loaded.error.is_none());
    event(&mut bridge, "poll_changed", json!({"message_id": 20}));
    assert!(poll(&bridge).busy);
    bridge.shutdown().await;
}

#[tokio::test]
async fn equal_latency_samples_are_still_counted() {
    let mut bridge = bridge_with(|_| {});
    for _ in 0..2 {
        bridge.apply_app_event_for_tab(Some(TAB), "latency", &json!({"rtt_ms": 40}));
    }
    assert_eq!(tab(&bridge).latency_ms, Some(40));
    assert_eq!(tab(&bridge).latency_sample_seq, 2);
    bridge.shutdown().await;
}

struct PlainProtector;

impl noxa_client::KeyProtector for PlainProtector {
    fn available(&self) -> bool {
        true
    }
    fn protection_name(&self) -> &str {
        "test"
    }
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, noxa_client::KeyProtectError> {
        Ok(plain.to_vec())
    }
    fn unprotect(
        &self,
        blob: &[u8],
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, noxa_client::KeyProtectError> {
        Ok(zeroize::Zeroizing::new(blob.to_vec()))
    }
}

#[tokio::test]
async fn remember_choice_survives_typing_but_not_another_server() {
    use noxa_client::login_passwords::{LoginPasswordStore, LoginPasswords};
    let dir = std::env::temp_dir().join(format!("noxa-remember-{}", std::process::id()));
    let store = LoginPasswordStore::new(dir.clone(), Arc::new(PlainProtector));
    let saved = LoginPasswords {
        password: "pw".to_owned(),
        server_password: String::new(),
    };
    store.save("known:1", "bob", &saved).unwrap();
    let mut bridge = bridge_with(|c| c.login_password_store = Some(store));
    let typed = |b: &mut ClientUiBridge, addr: &str, nick: &str| {
        b.dispatch_ui_action(UiAction::RefreshSavedPasswordHint {
            addr: addr.to_owned(),
            nickname: nick.to_owned(),
        });
        b.ui_state().login.remember_password
    };
    // Ticked while typing the address: it stays ticked.
    bridge.ui_state_mut().login.remember_password = true;
    assert!(typed(&mut bridge, "ne", "bob"));
    assert!(typed(&mut bridge, "new:1", "bob"));
    // A server with saved passwords turns it on, and unticking it holds there.
    bridge.ui_state_mut().login.remember_password = false;
    assert!(typed(&mut bridge, "known:1", "bob"));
    bridge.ui_state_mut().login.remember_password = false;
    assert!(!typed(&mut bridge, "known:1", "bo"));
    assert!(!typed(&mut bridge, "known:1", "bob"));
    assert!(bridge.ui_state().login.has_saved_password);
    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}

/// The box to remember passwords was never shown for the server of the invite.
#[tokio::test]
async fn a_pasted_invite_keeps_the_saved_password() {
    use noxa_client::login_passwords::{LoginPasswordStore, LoginPasswords};
    let dir = std::env::temp_dir().join(format!("noxa-invite-pw-{}", std::process::id()));
    let store = LoginPasswordStore::new(dir.clone(), Arc::new(PlainProtector));
    let saved = LoginPasswords {
        password: "pw".to_owned(),
        server_password: String::new(),
    };
    store.save("127.0.0.1:1", "bob", &saved).unwrap();
    let mut bridge = bridge_with(|c| c.login_password_store = Some(store.clone()));
    let link = format!("noxa://127.0.0.1:1/invite/10#{}", "A".repeat(43));
    let submit = UiAction::ConnectSubmit {
        addr: link.clone(),
        nickname: "bob".to_owned(),
        display_name: String::new(),
        password: String::new(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: false,
    };
    bridge.dispatch_ui_action(submit.clone());
    let kept = || store.load("127.0.0.1:1", "bob").unwrap().password == "pw";
    assert!(bridge.ui_state().login.connecting && kept());

    // The form finds it by the link too; unticking the box then deletes it.
    bridge.dispatch_ui_action(UiAction::RefreshSavedPasswordHint {
        addr: link,
        nickname: "bob".to_owned(),
    });
    assert!(bridge.ui_state().login.has_saved_password);
    assert!(bridge.ui_state().login.remember_password);
    bridge.dispatch_ui_action(submit);
    assert!(!kept());
    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[allow(dead_code)]
fn member<'a>(bridge: &'a ClientUiBridge, client_id: &str) -> &'a MemberEntry {
    tab(bridge)
        .members
        .iter()
        .find(|m| m.client_id == client_id)
        .expect("member")
}

/// Runs the event loop for `ms`, as the frames of the window would.
async fn frames(bridge: &mut ClientUiBridge, ms: u64) {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        bridge.drain_events();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn with_sound() -> (ClientUiBridge, Arc<RecordingAudioPlayback>) {
    let audio = Arc::new(RecordingAudioPlayback::new());
    let playback = Arc::clone(&audio);
    let mut bridge = bridge_with(|cfg| cfg.audio_playback = playback);
    bridge
        .app()
        .update_settings(|s| s.language = "en".into())
        .unwrap();
    bridge.drain_events();
    audio.clear();
    (bridge, audio)
}

fn heard(audio: &RecordingAudioPlayback) -> Vec<String> {
    let cues = audio.played();
    audio.clear();
    cues.into_iter()
        .map(|(cue, _)| {
            let path = cue.relative_asset_path;
            if path.is_empty() {
                cue.id.to_owned()
            } else {
                path
            }
        })
        .collect()
}

fn room(own_channel: i64, bob_channel: Option<i64>) -> Value {
    let mut channels = vec![
        json!({"id": 1, "name": "A", "clients": []}),
        json!({"id": 2, "name": "B", "clients": []}),
    ];
    let mut put = |channel: i64, client: Value| {
        let i = usize::try_from(channel - 1).unwrap();
        channels[i]["clients"].as_array_mut().unwrap().push(client);
    };
    put(
        own_channel,
        json!({"client_id": "me", "unique_id": "me-uid", "nickname": "Me", "is_self": true}),
    );
    if let Some(ch) = bob_channel {
        put(
            ch,
            json!({"client_id": "bob", "unique_id": "bob-uid", "nickname": "Bob"}),
        );
    }
    Value::Array(channels)
}

#[tokio::test]
async fn presence_is_spoken_for_changes_but_not_for_the_first_snapshot() {
    let (mut bridge, audio) = with_sound();
    snapshot(&mut bridge, room(1, Some(1)));
    frames(&mut bridge, 1500).await;
    // Only the own channel is announced, not everyone already in it.
    assert_eq!(heard(&audio), ["speech/en/channel_join.wav"]);
    assert!(bridge.ui_state().notifications.is_empty());

    event(
        &mut bridge,
        "user_moved",
        json!({"client_id": "bob", "unique_id": "bob-uid", "channel_id": 2}),
    );
    frames(&mut bridge, 400).await;
    let left = heard(&audio);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].contains("/en/"), "{left:?}");
    assert_eq!(bridge.ui_state().notifications.len(), 1);

    // The snapshot that confirms the move is no second departure.
    snapshot(&mut bridge, room(1, Some(2)));
    frames(&mut bridge, 400).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert_eq!(bridge.ui_state().notifications.len(), 1);
    bridge.shutdown().await;
}

#[tokio::test]
async fn blocked_users_and_muted_channels_make_no_sound() {
    let (mut bridge, audio) = with_sound();
    bridge
        .app()
        .update_settings(|s| s.blocked_users.push("bob-uid".into()))
        .unwrap();
    snapshot(&mut bridge, room(1, Some(2)));
    frames(&mut bridge, 1500).await;
    heard(&audio);
    event(
        &mut bridge,
        "user_moved",
        json!({"client_id": "bob", "unique_id": "bob-uid", "channel_id": 1}),
    );
    frames(&mut bridge, 400).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert_eq!(bridge.ui_state().notifications.len(), 1);

    let chat = |id: i64, channel: i64| json!({"id": id, "channel_id": channel, "from": "Eve", "from_unique_id": "eve", "text": "x"});
    bridge
        .app()
        .update_settings(|s| {
            let over = ChannelOverride {
                muted: true,
                ..Default::default()
            };
            s.channel_notify.insert("tab-a.example:1#2".into(), over);
        })
        .unwrap();
    event(&mut bridge, "chat", chat(1, 2));
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert_eq!(tab(&bridge).unread_count, 0);
    event(&mut bridge, "chat", chat(2, 1));
    assert_eq!(heard(&audio).len(), 1);
    bridge.shutdown().await;
}

#[tokio::test]
async fn do_not_disturb_lists_a_poke_without_sound_or_popup() {
    let (mut bridge, audio) = with_sound();
    let poke = json!({"from_client_id": "bob", "from_nickname": "Bob", "message": "hey"});
    event(&mut bridge, "poke", poke.clone());
    frames(&mut bridge, 300).await;
    assert_eq!(heard(&audio).len(), 1);
    assert_eq!(bridge.ui_state().incoming_pokes[0].message, "hey");
    assert_eq!(
        bridge.ui_state().notifications[0].body,
        "poke from Bob: hey"
    );

    bridge.dispatch_ui_action(UiAction::DismissPokes);
    bridge.dispatch_ui_action(UiAction::SnoozeNotifications(30));
    event(&mut bridge, "poke", poke);
    frames(&mut bridge, 300).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert!(bridge.ui_state().incoming_pokes.is_empty());
    assert_eq!(bridge.ui_state().notifications.len(), 2);
    // Speech is held back too, but answers to the user's own actions show.
    bridge.ui_state_mut().toasts.clear();
    snapshot(&mut bridge, room(1, Some(2)));
    frames(&mut bridge, 1500).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert!(bridge.ui_state().toasts.is_empty());
    bridge.dispatch_ui_action(UiAction::ToggleDnd);
    assert_eq!(bridge.ui_state().toasts.len(), 1);
    bridge.shutdown().await;
}

#[tokio::test]
async fn typing_shows_in_the_open_channel_until_the_message_arrives() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, Some(1)));
    bridge.dispatch_ui_action(UiAction::SelectChannel(1));
    let typing = |channel: i64, client: &str, uid: &str| json!({"client_id": client, "unique_id": uid, "nickname": uid, "channel_id": channel});
    event(&mut bridge, "typing", typing(1, "bob", "bob-uid"));
    event(&mut bridge, "typing", typing(2, "eve", "eve-uid"));
    event(&mut bridge, "typing", typing(1, "me", "me-uid"));
    assert_eq!(tab(&bridge).channel_typing_peers, ["bob-uid"]);
    event(
        &mut bridge,
        "chat",
        json!({"id": 5, "channel_id": 1, "from": "Bob", "from_unique_id": "bob-uid", "text": "hi"}),
    );
    assert!(tab(&bridge).channel_typing_peers.is_empty());
    bridge.shutdown().await;
}

#[tokio::test]
async fn receipts_move_an_own_direct_message_forward_only() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, None));
    event(
        &mut bridge,
        "chat",
        json!({"id": 7, "direct": true, "from": "Me", "from_unique_id": "me-uid",
            "to_unique_id": "bob-uid", "text": "hi", "client_msg_id": "m1"}),
    );
    bridge.dispatch_ui_action(UiAction::SelectDmConversation("bob-uid".into()));
    let receipt = |b: &ClientUiBridge| tab(b).messages[0].receipt;
    event(
        &mut bridge,
        "dm_delivered",
        json!({"client_msg_id": "other"}),
    );
    assert_ne!(receipt(&bridge), Some(DeliveryReceipt::Delivered));
    event(&mut bridge, "dm_delivered", json!({"client_msg_id": "m1"}));
    assert_eq!(receipt(&bridge), Some(DeliveryReceipt::Delivered));
    event(&mut bridge, "dm_read", json!({"client_msg_id": "m1"}));
    event(&mut bridge, "dm_delivered", json!({"client_msg_id": "m1"}));
    assert_eq!(receipt(&bridge), Some(DeliveryReceipt::Read));
    bridge.shutdown().await;
}

#[tokio::test]
async fn member_events_update_the_roster() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, Some(1)));
    event(
        &mut bridge,
        "status_changed",
        json!({"client_id": "bob", "status": "away", "message": "lunch"}),
    );
    event(
        &mut bridge,
        "nickname_changed",
        json!({"client_id": "bob", "nickname": "Bobby"}),
    );
    event(
        &mut bridge,
        "priority_speaker_changed",
        json!({"client_id": "bob", "channel_id": 1, "active": true}),
    );
    let bob = member(&bridge, "bob");
    assert_eq!(bob.presence, PresenceStatus::Away);
    assert_eq!(
        (bob.status_message.as_str(), bob.nickname.as_str()),
        ("lunch", "Bobby")
    );
    assert!(bob.priority_speaker);
    event(
        &mut bridge,
        "channel_updated",
        json!({"channel_id": 1, "recording": true, "topic": "t"}),
    );
    let ch = &tab(&bridge).channels[0];
    assert_eq!(
        (ch.recording, ch.topic.as_str(), ch.name.as_str()),
        (true, "t", "A")
    );
    event(&mut bridge, "channel_updated", json!({"channel_id": 1}));
    assert!(!tab(&bridge).channels[0].recording);
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_new_device_of_a_contact_is_shown_until_dismissed() {
    let mut bridge = bridge_with(|_| {});
    let device = noxa_client::e2ee::DmTrustedDevice {
        device_id: "phone".to_owned(),
        kind: "web".to_owned(),
        x25519: [1; 32],
        signing: [2; 32],
        first: false,
    };
    let devices = vec![device];
    bridge.apply_app_event_for_tab(
        Some(TAB),
        "contact_new_devices",
        &json!({"unique_id": "bob", "devices": devices}),
    );
    assert_eq!(tab(&bridge).contact_new_devices.get("bob"), Some(&devices));
    bridge.dispatch_ui_action(UiAction::DismissNewDevices("carol".to_owned()));
    assert_eq!(tab(&bridge).contact_new_devices.len(), 1);
    // The UI tab has no manager yet, so acknowledgement fails.
    bridge.dispatch_ui_action(UiAction::DismissNewDevices("bob".to_owned()));
    assert_eq!(tab(&bridge).contact_new_devices.get("bob"), Some(&devices));

    use noxa_client::runtime::{ConnConfig, ConnManager};
    let cm = ConnManager::new(ConnConfig {
        tab_id: TAB.to_owned(),
        ..Default::default()
    });
    bridge
        .app()
        .register_tab_with_cm(cm, "tab-a.example:1", "me", "", true);
    bridge.dispatch_ui_action(UiAction::DismissNewDevices("bob".to_owned()));
    assert!(tab(&bridge).contact_new_devices.is_empty());
    bridge.shutdown().await;
}

#[tokio::test]
async fn dismissed_announcement_stays_away_until_its_text_changes() {
    let mut bridge = bridge_with(|_| {});
    event(&mut bridge, "announcement", json!({"text": "Maintenance"}));
    assert_eq!(tab(&bridge).announcement.as_deref(), Some("Maintenance"));
    bridge.dispatch_ui_action(UiAction::DismissAnnouncement);
    event(&mut bridge, "announcement", json!({"text": "Maintenance"}));
    assert_eq!(tab(&bridge).announcement, None);
    event(&mut bridge, "announcement", json!({"text": "Done"}));
    assert_eq!(tab(&bridge).announcement.as_deref(), Some("Done"));
    event(
        &mut bridge,
        "announcement",
        json!({"text": "Soon", "transient": true}),
    );
    assert_eq!(tab(&bridge).announcement.as_deref(), Some("Done"));
    event(&mut bridge, "announcement", json!({"text": ""}));
    assert_eq!(tab(&bridge).announcement, None);
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_mention_is_one_notification_and_counts_in_the_channel() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, Some(1)));
    event(
        &mut bridge,
        "chat",
        json!({"id": 5, "channel_id": 2, "from": "Bob", "from_unique_id": "bob-uid",
            "text": "@Me hi", "mentions": ["me-uid"]}),
    );
    let ui = bridge.ui_state();
    assert_eq!(ui.notifications.len(), 1);
    assert_eq!(ui.notifications[0].event, "mention");
    let ch = tab(&bridge).channels.iter().find(|c| c.id == 2).unwrap();
    assert_eq!((ch.unread_count, ch.mention_count), (1, 1));
    // Deleting the message takes its notification along.
    event(
        &mut bridge,
        "chat_deleted",
        json!({"message_id": 5, "channel_id": 2}),
    );
    assert!(bridge.ui_state().notifications.is_empty());
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_replayed_tab_lists_history_without_announcing_it() {
    let (mut bridge, audio) = with_sound();
    let app_event = |b: &mut ClientUiBridge, name: &str| {
        b.apply_app_event_for_tab(Some(TAB), name, &json!(TAB));
    };
    app_event(&mut bridge, "tab_reset");
    snapshot(&mut bridge, room(1, Some(2)));
    event(
        &mut bridge,
        "user_moved",
        json!({"client_id": "bob", "unique_id": "bob-uid", "channel_id": 1}),
    );
    event(
        &mut bridge,
        "poke",
        json!({"from_nickname": "Bob", "message": "old"}),
    );
    app_event(&mut bridge, "tab_replay_done");
    frames(&mut bridge, 500).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert!(bridge.ui_state().incoming_pokes.is_empty());
    assert!(bridge.ui_state().toasts.is_empty());
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_ban_names_the_reason_and_stops_reconnecting() {
    let (mut bridge, audio) = with_sound();
    snapshot(&mut bridge, room(1, None));
    event(
        &mut bridge,
        "kicked",
        json!({"client_id": "me", "ban": true, "from_server": true, "reason": "spam"}),
    );
    frames(&mut bridge, 400).await;
    assert_eq!(heard(&audio).len(), 1);
    assert_eq!(
        bridge.ui_state().notifications[0].body,
        "You were banned from the server. Reason: spam"
    );
    bridge.apply_app_event_for_tab(Some(TAB), "tab_disconnected", &json!(TAB));
    assert!(!tab(&bridge).reconnecting);
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_muted_microphone_silences_everything_but_pokes_and_mute_feedback() {
    let (mut bridge, audio) = with_sound();
    snapshot(&mut bridge, room(1, Some(2)));
    frames(&mut bridge, 1500).await;
    heard(&audio);
    bridge.dispatch_ui_action(UiAction::ToggleMicMute);
    // Long enough for the announcement to end; it outranks the poke.
    frames(&mut bridge, 2500).await;
    let feedback = heard(&audio);
    assert_eq!(feedback.len(), 1, "{feedback:?}");

    event(
        &mut bridge,
        "chat",
        json!({"id": 9, "direct": true, "from": "Bob", "from_unique_id": "bob-uid", "text": "hi"}),
    );
    event(
        &mut bridge,
        "user_moved",
        json!({"client_id": "bob", "unique_id": "bob-uid", "channel_id": 1}),
    );
    frames(&mut bridge, 300).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert_eq!(bridge.ui_state().notifications.len(), 2);

    event(&mut bridge, "poke", json!({"from_nickname": "Bob"}));
    frames(&mut bridge, 300).await;
    assert_eq!(heard(&audio).len(), 1);
    bridge.shutdown().await;
}

#[tokio::test]
async fn quiet_hours_silence_sounds_speech_and_popups() {
    let (mut bridge, audio) = with_sound();
    snapshot(&mut bridge, room(1, Some(2)));
    frames(&mut bridge, 1500).await;
    heard(&audio);
    let secs = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let local = secs / 60 + noxa_client_win32::local_offset_minutes(secs);
    let clock = |m: i64| format!("{:02}:{:02}", m.rem_euclid(1440) / 60, m.rem_euclid(60));
    bridge
        .app()
        .update_settings(|s| {
            s.dnd_from = clock(local - 1);
            s.dnd_to = clock(local + 10);
        })
        .unwrap();
    event(
        &mut bridge,
        "user_moved",
        json!({"client_id": "bob", "unique_id": "bob-uid", "channel_id": 1}),
    );
    event(
        &mut bridge,
        "chat",
        json!({"id": 3, "channel_id": 1, "from": "Bob", "from_unique_id": "bob-uid", "text": "x"}),
    );
    event(
        &mut bridge,
        "server_shutdown_scheduled",
        json!({"seconds": 60}),
    );
    frames(&mut bridge, 400).await;
    assert_eq!(heard(&audio), Vec::<String>::new());
    assert!(bridge.ui_state().toasts.is_empty());
    assert_eq!(bridge.ui_state().notifications.len(), 3);
    bridge.shutdown().await;
}

#[tokio::test]
async fn join_and_connection_popups_have_their_own_switches() {
    for on in [true, false] {
        let mut bridge = bridge_with(|_| {});
        bridge
            .app()
            .update_settings(|s| {
                s.notify_join_leave = on;
                s.notify_connection = on;
            })
            .unwrap();
        snapshot(&mut bridge, room(1, Some(2)));
        bridge.ui_state_mut().toasts.clear();
        event(
            &mut bridge,
            "user_moved",
            json!({"client_id": "bob", "unique_id": "bob-uid", "channel_id": 1}),
        );
        assert_eq!(bridge.ui_state().toasts.len(), usize::from(on));
        bridge.apply_app_event_for_tab(Some(TAB), "tab_disconnected", &json!(TAB));
        assert_eq!(bridge.ui_state().toasts.len(), 2 * usize::from(on));
        bridge.shutdown().await;
    }
}

// --- Windows notifications and badges ----------------------------------------------------

#[derive(Default)]
struct Toasts {
    shown: std::sync::Mutex<Vec<String>>,
    removed: std::sync::Mutex<Vec<String>>,
}

impl ToastBackend for Toasts {
    fn set_callback(&self, _: Option<ToastActivationCallback>) {}
    fn register(&self, _: &WinToastAppData) -> Result<(), WinToastError> {
        Ok(())
    }
    fn show(&self, _: &str, toast: &WinToast) -> Result<(), WinToastError> {
        self.shown.lock().unwrap().push(toast.xml.clone());
        Ok(())
    }
    fn remove(&self, _: &str, _: &str, tag: &str) -> Result<(), WinToastError> {
        self.removed.lock().unwrap().push(tag.to_owned());
        Ok(())
    }
    fn clear(&self, _: &str) -> Result<(), WinToastError> {
        Ok(())
    }
}

impl Toasts {
    /// Presses a button of the newest notification.
    fn press(&self, bridge: &mut ClientUiBridge, action: &str, reply: &str) {
        let xml = self.shown.lock().unwrap().last().unwrap().clone();
        let marker = format!("noxa-toast:v1:{action}:");
        let at = xml.find(&marker).expect("the button exists") + marker.len();
        let input = WinToastUserData {
            key: "reply".to_owned(),
            value: reply.to_owned(),
        };
        bridge.toasts().handle_activation(
            &format!("{marker}{}", &xml[at..at + 32]),
            &[input],
            std::time::Instant::now(),
        );
        bridge.drain_events();
    }
}

fn mention(id: u64) -> Value {
    json!({"id": id, "channel_id": 2, "from": "Bob", "from_unique_id": "bob-uid",
        "text": "are you there?", "mentions": ["me-uid"]})
}

#[tokio::test]
async fn a_notification_is_answered_in_the_channel_it_came_from() {
    let toasts = Arc::new(Toasts::default());
    let backend = Arc::clone(&toasts);
    let mut bridge = bridge_with(|cfg| cfg.toast_backend = Some(backend));
    assert!(bridge.toasts().init("noxa-client", ""));
    snapshot(&mut bridge, room(1, None));
    bridge.dispatch_ui_action(UiAction::SelectChannel(1));

    event(&mut bridge, "chat", mention(5));
    assert_eq!(tab(&bridge).unread_count, 1);
    toasts.press(&mut bridge, "read", "");
    assert_eq!(tab(&bridge).unread_count, 0);
    assert_eq!(tab(&bridge).active_channel_id, 1, "reading opens nothing");

    event(&mut bridge, "chat", mention(6));
    toasts.press(&mut bridge, "reply", "on my way");
    let srv = tab(&bridge);
    assert_eq!(srv.composer_scope, ComposerScope::Channel);
    assert_eq!(srv.active_channel_id, 2);
    assert!(
        !toasts.removed.lock().unwrap().is_empty(),
        "the opened conversation takes its notification down"
    );
    // This test has no connection, so the answer comes back to that channel.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while tab(&bridge).composer_text != "on my way" {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        bridge.drain_events();
    }
    bridge.shutdown().await;
}

#[tokio::test]
async fn blocking_somebody_takes_their_channel_message_off_the_screen() {
    let toasts = Arc::new(Toasts::default());
    let backend = Arc::clone(&toasts);
    let mut bridge = bridge_with(|cfg| cfg.toast_backend = Some(backend));
    assert!(bridge.toasts().init("noxa-client", ""));
    snapshot(&mut bridge, room(1, None));
    event(&mut bridge, "chat", mention(5));
    assert_eq!(toasts.shown.lock().unwrap().len(), 1);
    assert!(toasts.removed.lock().unwrap().is_empty());
    bridge.dispatch_ui_action(UiAction::SetUserBlocked {
        unique_id: "bob-uid".to_owned(),
        blocked: true,
    });
    assert_eq!(toasts.removed.lock().unwrap().len(), 1);
    bridge.shutdown().await;
}

fn direct(id: u64, name: &str, uid: &str) -> Value {
    json!({"id": id, "direct": true, "from": name, "from_unique_id": uid,
        "to_unique_id": "me-uid", "text": "hi", "client_msg_id": format!("m{id}")})
}

#[tokio::test]
async fn reading_a_notification_takes_only_its_conversation_out_of_the_badges() {
    let toasts = Arc::new(Toasts::default());
    let backend = Arc::clone(&toasts);
    let mut bridge = bridge_with(|cfg| cfg.toast_backend = Some(backend));
    assert!(bridge.toasts().init("noxa-client", ""));
    snapshot(&mut bridge, room(1, None));
    bridge.dispatch_ui_action(UiAction::SelectChannel(2));
    // The open channel, twice, and somebody else directly.
    event(&mut bridge, "chat", direct(4, "Cleo", "cleo-uid"));
    event(&mut bridge, "chat", mention(5));
    event(&mut bridge, "chat", mention(6));
    assert_eq!(bridge.tray().status().unread, 3);
    toasts.press(&mut bridge, "read", "");
    assert_eq!(bridge.tray().status().unread, 1, "Cleo is still unread");
    assert_eq!(bridge.tray().status().mentions, 1);
    event(&mut bridge, "chat", direct(7, "Cleo", "cleo-uid"));
    toasts.press(&mut bridge, "read", "");
    assert_eq!(bridge.tray().status().unread, 0);
    assert_eq!(bridge.tray().status().mentions, 0);
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_muted_channel_counts_nothing_while_it_is_open() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, None));
    bridge.dispatch_ui_action(UiAction::SelectChannel(2));
    let muted = ChannelOverride {
        muted: true,
        ..Default::default()
    };
    let key = format!("{}#2", tab(&bridge).addr);
    bridge
        .app()
        .update_settings(|s| {
            s.channel_notify.insert(key, muted);
        })
        .unwrap();
    event(&mut bridge, "chat", mention(5));
    assert_eq!(bridge.tray().status().unread, 0);
    bridge.shutdown().await;
}

#[tokio::test]
async fn reading_the_last_mention_takes_the_mark_off_the_server() {
    let toasts = Arc::new(Toasts::default());
    let backend = Arc::clone(&toasts);
    let mut bridge = bridge_with(|cfg| cfg.toast_backend = Some(backend));
    assert!(bridge.toasts().init("noxa-client", ""));
    snapshot(&mut bridge, room(1, None));
    // Another server is in front.
    bridge.ui_state_mut().active_server_idx = 1;
    let in_channel = |id: u64, channel: i64| {
        let mut message = mention(id);
        message["channel_id"] = channel.into();
        message
    };
    event(&mut bridge, "chat", in_channel(5, 1));
    let first = toasts.shown.lock().unwrap().clone();
    event(&mut bridge, "chat", in_channel(6, 2));
    assert!(bridge.ui_state().servers[0].has_mention);
    toasts.press(&mut bridge, "read", "");
    assert!(bridge.ui_state().servers[0].has_mention, "one is left");
    *toasts.shown.lock().unwrap() = first;
    toasts.press(&mut bridge, "read", "");
    assert!(!bridge.ui_state().servers[0].has_mention);
    bridge.shutdown().await;
}

#[tokio::test]
async fn blocking_somebody_takes_only_their_messages_out_of_the_counts() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, None));
    bridge.dispatch_ui_action(UiAction::SelectChannel(2));
    // Read in the list, so no longer counted there.
    event(&mut bridge, "chat", mention(4));
    bridge.dispatch_ui_action(UiAction::OpenNotifications);
    event(&mut bridge, "chat", mention(5));
    let mut from_cleo = mention(6);
    from_cleo["from"] = "Cleo".into();
    from_cleo["from_unique_id"] = "cleo-uid".into();
    event(&mut bridge, "chat", from_cleo);
    assert_eq!(bridge.ui_state().unread_notifications, 2);
    assert_eq!(bridge.tray().status().unread, 3);
    // A deleted message that was read before lowers nothing either.
    event(
        &mut bridge,
        "chat_deleted",
        json!({"id": 4, "channel_id": 2}),
    );
    assert_eq!(bridge.ui_state().notifications.len(), 2);
    assert_eq!(bridge.ui_state().unread_notifications, 2);
    bridge.dispatch_ui_action(UiAction::SetUserBlocked {
        unique_id: "bob-uid".to_owned(),
        blocked: true,
    });
    assert_eq!(bridge.ui_state().unread_notifications, 1);
    assert_eq!(bridge.tray().status().unread, 1);
    bridge.shutdown().await;
}

#[tokio::test]
async fn badges_count_what_arrives_in_the_background_until_the_window_is_back() {
    let mut bridge = bridge_with(|_| {});
    snapshot(&mut bridge, room(1, None));
    bridge.dispatch_ui_action(UiAction::SelectChannel(2));
    event(&mut bridge, "chat", mention(5));
    assert_eq!(tab(&bridge).unread_count, 0, "the conversation is open");
    assert_eq!(bridge.tray().status().unread, 1);
    event(
        &mut bridge,
        "chat",
        json!({"id": 6, "direct": true, "from": "Bob", "from_unique_id": "bob-uid",
            "to_unique_id": "me-uid", "text": "hi", "client_msg_id": "m1"}),
    );
    assert_eq!(bridge.tray().status().unread, 2);
    assert_eq!(bridge.tray().status().mentions, 1);

    // A window that has the focus.
    let window = egui::Context::default();
    let focused = egui::RawInput {
        focused: true,
        ..Default::default()
    };
    window.run_ui(focused, |_| {}).textures_delta.clear();
    bridge.attach_repaint_context(window);
    bridge.drain_events();
    assert_eq!(bridge.tray().status().mentions, 0);
    assert_eq!(bridge.tray().status().unread, 1, "Bob is still unread");
    event(&mut bridge, "chat", mention(7));
    assert_eq!(bridge.tray().status().unread, 1);
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_deleted_encrypted_message_leaves_the_notification_list() {
    let mut bridge = bridge_with(|_| {});
    let chat = noxa_client::ratchet::RatchetRecord {
        protocol: "noxa-olm-v1".to_owned(),
        key: "k1".to_owned(),
        logical_id: "op1".to_owned(),
        scope: "direct".to_owned(),
        peer: "bob".to_owned(),
        sender: "bob".to_owned(),
        purpose: "chat".to_owned(),
        body: noxa_client::ratchet::ratchet_chat_body("the secret"),
        sent_at: 1_700_000_000.0,
        status: "received".to_owned(),
        ..Default::default()
    };
    let delete = noxa_client::ratchet::RatchetRecord {
        key: "k2".to_owned(),
        logical_id: "op2".to_owned(),
        purpose: "delete".to_owned(),
        reference: "op1".to_owned(),
        body: Vec::new(),
        ..chat.clone()
    };
    let send = |bridge: &mut ClientUiBridge, record| {
        let event = BridgeEvent::LocalRatchetMessage {
            tab_id: TAB.to_owned(),
            record: Box::new(record),
            is_new: true,
        };
        bridge.event_sender().try_send(event).unwrap();
        bridge.drain_events();
    };
    send(&mut bridge, chat);
    assert!(bridge.ui_state().notifications[0].body.contains("secret"));
    assert_eq!(bridge.tray().status().mentions, 1);
    send(&mut bridge, delete);
    assert!(bridge.ui_state().notifications.is_empty());
    assert_eq!(bridge.ui_state().unread_notifications, 0);
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_refused_certificate_ends_the_reconnect_of_its_tab() {
    let mut bridge = bridge_with(|_| {});
    let addr = tab(&bridge).addr.clone();
    bridge.ui_state_mut().servers[0].connected = false;
    bridge.dispatch_ui_action(UiAction::RetryTabConnection);
    // Answered here before the task of the real attempt gets to run.
    let result = noxa_client::ConnectTabResult {
        error: format!(
            "TLS fingerprint mismatch (presented: {})",
            ["ab"; 32].join(":")
        ),
        ..Default::default()
    };
    let answer = BridgeAsyncOutcome::ConnectCompleted {
        attempt_id: u64::MAX,
        reconnect_tab_id: Some(TAB.to_owned()),
        addr: addr.clone(),
        nickname: String::new(),
        result,
    };
    let sender = bridge.event_sender();
    sender.try_send(BridgeEvent::AsyncOutcome(answer)).unwrap();
    bridge.drain_events();
    assert!(bridge.ui_state().login.tofu_prompt.is_some());
    let checking = Some(ConnectionOverlayState::Checking);
    assert_eq!(tab(&bridge).connection_overlay, checking);
    bridge.dispatch_ui_action(UiAction::TofuReject { server_addr: addr });
    assert!(!tab(&bridge).reconnecting);
    let ended = Some(ConnectionOverlayState::Disconnected {
        reason: Some("The certificate was not trusted.".to_owned()),
    });
    assert_eq!(tab(&bridge).connection_overlay, ended);
    bridge.shutdown().await;
}

#[tokio::test]
async fn actions_without_a_connection_say_so() {
    let mut bridge = bridge_with(|_| {});
    let srv = &mut bridge.ui_state_mut().servers[0];
    srv.voice_channel_id = 5;
    srv.messages = vec![ChatMessageItem {
        id: 7,
        author_name: "Eve".to_owned(),
        ..Default::default()
    }];
    let confirm = |bridge: &mut ClientUiBridge, question| {
        bridge.dispatch_ui_action(question);
        let DialogState::Confirm(dialog) = bridge.ui_state().dialog.clone() else {
            panic!("no question");
        };
        bridge.dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: dialog.id,
            confirmed: true,
        });
    };
    confirm(&mut bridge, UiAction::DeleteMessage(7));
    let prompt = UiAction::DeleteChannelPrompt {
        channel_id: 5,
        channel_name: "Lobby".to_owned(),
    };
    confirm(&mut bridge, prompt);
    bridge.dispatch_ui_action(UiAction::MoveMemberToMyChannel {
        client_id: "c1".to_owned(),
    });
    let said = |bridge: &ClientUiBridge, title: &str| {
        let toasts = &bridge.ui_state().toasts;
        toasts.iter().any(|toast| toast.title == title)
    };
    let titles = ["Delete message", "Channels", "Move user"];
    for _ in 0..200 {
        bridge.drain_events();
        if titles.iter().all(|title| said(&bridge, title)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    for title in titles {
        assert!(said(&bridge, title), "{title} was silent");
    }

    bridge.dispatch_ui_action(UiAction::LoadAdminTab(AdminTab::Moderation));
    let status = bridge.ui_state().admin_panel.status_message.as_deref();
    assert_eq!(status, Some("Not connected."));

    let srv = &mut bridge.ui_state_mut().servers[0];
    srv.connected = false;
    // As the double click in the view does.
    srv.voice_channel_id = 9;
    bridge.dispatch_ui_action(UiAction::JoinVoiceChannel(9));
    assert!(said(&bridge, "Voice channel"));
    assert_eq!(tab(&bridge).voice_channel_id, 0);
    assert!(tab(&bridge).active_call.is_none());
    bridge.shutdown().await;
}
