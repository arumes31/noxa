//! Pins of loaded messages and the list of pinned messages.
#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use noxa_cmd_client::bridge::ClientUiBridge;
use noxa_netproto::*;
use noxa_ui::{DialogState, UiAction};
use serde_json::json;
use support::{CHANNEL, Reply, TestClient};

fn entry(id: i64, body: &str) -> ChatHistoryEntry {
    ChatHistoryEntry {
        id,
        from_unique_id: "eve".to_owned(),
        from_nickname: "Eve".to_owned(),
        body: body.to_owned(),
        sent_at: 1_700_000_000 + id,
        version: 1,
        ..Default::default()
    }
}

fn listed(bridge: &ClientUiBridge) -> Option<Vec<u64>> {
    let DialogState::PinnedMessages(dialog) = &bridge.ui_state().dialog else {
        return None;
    };
    let pins = dialog.pins.as_ref()?.as_ref().unwrap();
    Some(pins.iter().map(|(id, _)| *id).collect())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pins_are_known_after_a_restart_and_can_be_taken_back() {
    let mut client = TestClient::new("chat-pins");
    let (server, tab) = client.connect(|_| {}).await;
    let history = ChatHistoryResponse {
        channel_id: CHANNEL,
        messages: vec![entry(8, "Newer")],
        ..Default::default()
    };
    server.script.on(
        MSG_CHAT_HISTORY,
        Reply::Answer(encode(MSG_CHAT_HISTORY_RESPONSE, &history).unwrap()),
    );
    let unpinned = Arc::new(AtomicBool::new(false));
    let gone = Arc::clone(&unpinned);
    let pins = move |_: &Frame| {
        let pin = |id, body| ChatPinEntry {
            message_id: id,
            message: Some(entry(id, body)),
            ..Default::default()
        };
        // Number 3 is older than the loaded history.
        let mut pins = vec![pin(8, "Newer"), pin(3, "Rules")];
        if gone.load(Ordering::Relaxed) {
            pins.pop();
        }
        let answer = ChatPinsResponse {
            channel_id: CHANNEL,
            pins,
            ..Default::default()
        };
        encode(MSG_CHAT_PINS_RESPONSE, &answer).unwrap()
    };
    let script = &server.script;
    script.on(MSG_CHAT_PINS, Reply::With(Box::new(pins)));
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    client
        .until("the mark at the message", 20, |b| {
            let srv = b.ui_state().active_server().unwrap();
            srv.messages.iter().any(|m| m.id == 8 && m.pinned)
        })
        .await;

    client
        .bridge
        .dispatch_ui_action(UiAction::OpenPinnedMessages);
    assert_eq!(listed(&client.bridge), None);
    client
        .until("the list", 20, |b| listed(b) == Some(vec![8, 3]))
        .await;
    // The server refuses it: the reason shows and the list is read again.
    client.bridge.dispatch_ui_action(UiAction::UnpinMessage(3));
    client
        .until("the refusal", 20, |b| {
            let mut toasts = b.ui_state().toasts.iter();
            toasts.any(|t| t.title == "Pin not removed") && listed(b) == Some(vec![8, 3])
        })
        .await;
    // Somebody else takes it back while the list is open.
    unpinned.store(true, Ordering::Relaxed);
    let event = json!({ "type": "chat_unpinned",
        "data": { "message_id": 3, "channel_id": CHANNEL } });
    client
        .bridge
        .apply_app_event_for_tab(Some(&tab), "event", &event);
    client
        .until("the shorter list", 20, |b| listed(b) == Some(vec![8]))
        .await;
    client.close().await;
    server.stop().await;
}
