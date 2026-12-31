#![forbid(unsafe_code)]
//! How server events, presence changes, and sends reach the UI state and the ear.

use std::sync::Arc;

use noxa_cmd_client::bridge::{BridgeAsyncOutcome, BridgeConfig, BridgeEvent, ClientUiBridge};
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_ui::{
    ComposerScope, ConnectionOverlayState, MemberEntry, ReplyPreview, ServerTabState, UiAction,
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

#[allow(dead_code)]
fn member<'a>(bridge: &'a ClientUiBridge, client_id: &str) -> &'a MemberEntry {
    tab(bridge)
        .members
        .iter()
        .find(|m| m.client_id == client_id)
        .expect("member")
}
