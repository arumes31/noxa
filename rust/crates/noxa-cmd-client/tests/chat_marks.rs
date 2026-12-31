//! What the chat shows and sends stays true when the server refuses, when
//! numbers repeat between conversations and when a text is sent again.
#![forbid(unsafe_code)]

mod support;

use noxa_cmd_client::bridge::ClientUiBridge;
use noxa_netproto::*;
use noxa_ui::{CenterViewMode, ChatMessageItem, ComposerScope, DmConversationItem, UiAction};
use serde_json::{Value, json};
use support::{CHANNEL, TestClient, TestServer};

async fn start(prefix: &str) -> (TestClient, TestServer, String) {
    let mut client = TestClient::new(prefix);
    let (server, tab) = client.connect(|_| {}).await;
    let cm = client.bridge.app().tab_cm_by_id(&tab).unwrap();
    cm.scope_keys().put(CHANNEL, 1, [7; 32]);
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    (client, server, tab)
}

fn event(client: &mut TestClient, tab: &str, kind: &str, data: Value) {
    let event = json!({ "type": kind, "data": data });
    client
        .bridge
        .apply_app_event_for_tab(Some(tab), "event", &event);
}

fn arrives(client: &mut TestClient, tab: &str, id: u64) {
    let data = json!({ "id": id, "channel_id": CHANNEL.to_string(), "from": "Eve",
        "from_unique_id": "eve", "text": "Hello", "version": 1 });
    event(client, tab, "chat", data);
}

fn shown(bridge: &ClientUiBridge, id: u64) -> &ChatMessageItem {
    let srv = bridge.ui_state().active_server().unwrap();
    srv.messages.iter().find(|m| m.id == id).unwrap()
}

/// The bodies of all requests of one kind.
fn sent(server: &TestServer, kind: MessageType) -> Vec<Value> {
    let seen = server.script.seen.lock().unwrap();
    let mine = seen.iter().filter(|(mt, _)| *mt == kind);
    mine.map(|(_, body)| serde_json::from_slice(body).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_pins_and_reactions_disappear_again() {
    let (mut client, server, tab) = start("marks-refused").await;
    arrives(&mut client, &tab, 7);
    let emoji = "👍".to_owned();
    client.bridge.dispatch_ui_action(UiAction::ToggleReaction {
        message_id: 7,
        emoji,
    });
    assert_eq!(shown(&client.bridge, 7).reactions.len(), 1);
    client
        .bridge
        .dispatch_ui_action(UiAction::TogglePinMessage(7));
    assert!(shown(&client.bridge, 7).pinned);
    client
        .until("both to go back", 20, |b| {
            let message = shown(b, 7);
            !message.pinned && message.reactions.is_empty()
        })
        .await;
    let toasts = &client.bridge.ui_state().toasts;
    for title in ["Reaction not saved", "Pin not saved"] {
        assert!(toasts.iter().any(|t| t.title == title), "{toasts:?}");
    }
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_names_the_version_it_is_based_on() {
    let (mut client, server, tab) = start("marks-version").await;
    arrives(&mut client, &tab, 7);
    let edited = json!({ "message_id": 7, "channel_id": CHANNEL, "body": "Newer", "version": 4 });
    event(&mut client, &tab, "chat_edited", edited);
    assert_eq!(shown(&client.bridge, 7).text, "Newer");
    client.bridge.dispatch_ui_action(UiAction::EditMessage {
        message_id: 7,
        new_text: "Mine".to_owned(),
    });
    let script = std::sync::Arc::clone(&server.script);
    client
        .until("the edit", 20, move |_| script.count(MSG_CHAT_EDIT) == 1)
        .await;
    assert_eq!(sent(&server, MSG_CHAT_EDIT)[0]["expected_version"], 4);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_event_leaves_a_group_message_with_the_same_number_alone() {
    let (mut client, server, tab) = start("marks-numbers").await;
    arrives(&mut client, &tab, 7);
    let srv = &mut client.bridge.ui_state_mut().servers[0];
    srv.dm_conversations.push(DmConversationItem {
        id: "team".to_owned(),
        title: "Team".to_owned(),
        is_group: true,
        ..Default::default()
    });
    let group = json!({ "id": 7, "dm_id": "team", "direct": true, "from": "Zoe",
        "from_unique_id": "zoe", "text": "In the group" });
    event(&mut client, &tab, "chat", group);
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectDmConversation("team".to_owned()));
    let srv = client.bridge.ui_state().active_server().unwrap();
    assert_eq!(srv.center_mode, CenterViewMode::DirectMessages);
    assert_eq!(shown(&client.bridge, 7).text, "In the group");

    let channel = json!({ "message_id": 7, "channel_id": CHANNEL, "body": "Changed" });
    event(&mut client, &tab, "chat_edited", channel.clone());
    event(&mut client, &tab, "chat_pinned", channel.clone());
    let message = shown(&client.bridge, 7);
    assert_eq!(message.text, "In the group");
    assert!(!message.pinned && !message.edited);
    // The server would pin the channel message with this number.
    client
        .bridge
        .dispatch_ui_action(UiAction::TogglePinMessage(7));
    assert!(!shown(&client.bridge, 7).pinned);
    assert_eq!(server.script.count(MSG_CHAT_PIN), 0);
    event(&mut client, &tab, "chat_deleted", channel);
    assert_eq!(shown(&client.bridge, 7).text, "In the group");

    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    let srv = client.bridge.ui_state().active_server().unwrap();
    assert!(srv.messages.iter().all(|m| m.id != 7), "deleted there");
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_retry_of_the_same_text_keeps_its_number() {
    let (mut client, server, _) = start("marks-retry").await;
    for (count, text) in ["Hello", "Hello", "Hello you", "Hello"].iter().enumerate() {
        client.bridge.dispatch_ui_action(UiAction::SendMessage {
            channel_id: CHANNEL,
            dm_id: None,
            scope: ComposerScope::Channel,
            text: (*text).to_owned(),
            reply_to_id: None,
        });
        // The server refuses each one.
        client
            .until("the failure", 20, |b| {
                let toasts = b.ui_state().toasts.iter();
                toasts.filter(|t| t.title == "Message not sent").count() > 0
                    && sent(&server, MSG_CHAT_SEND).len() == count + 1
            })
            .await;
        client.bridge.ui_state_mut().toasts.clear();
    }
    let sent = sent(&server, MSG_CHAT_SEND);
    let number = |i: usize| sent[i]["client_msg_id"].as_str().unwrap();
    assert!(!number(0).is_empty());
    assert_eq!(number(0), number(1), "a retry");
    assert_ne!(number(1), number(2), "a changed text");
    assert_ne!(number(0), number(3), "a new message");
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_refused_clicks_show_what_the_server_has() {
    let (mut client, server, tab) = start("marks-twice").await;
    arrives(&mut client, &tab, 7);
    let react = || UiAction::ToggleReaction {
        message_id: 7,
        emoji: "👍".to_owned(),
    };
    for _ in 0..2 {
        client.bridge.dispatch_ui_action(react());
        client
            .bridge
            .dispatch_ui_action(UiAction::TogglePinMessage(7));
    }
    client
        .until("all four refusals", 20, |b| {
            let toasts = b.ui_state().toasts.iter();
            toasts.filter(|t| t.title.ends_with("not saved")).count() == 4
        })
        .await;
    let message = shown(&client.bridge, 7);
    assert!(!message.pinned && message.reactions.is_empty());

    // Somebody else pins it while the own click is on its way.
    client
        .bridge
        .dispatch_ui_action(UiAction::TogglePinMessage(7));
    let pinned = json!({ "message_id": 7, "channel_id": CHANNEL });
    event(&mut client, &tab, "chat_pinned", pinned);
    client
        .until("the last refusal", 20, |b| {
            let toasts = b.ui_state().toasts.iter();
            toasts.filter(|t| t.title == "Pin not saved").count() == 3
        })
        .await;
    assert!(shown(&client.bridge, 7).pinned);
    client.close().await;
    server.stop().await;
}
