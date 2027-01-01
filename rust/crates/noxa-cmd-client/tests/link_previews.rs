//! Which link previews the client really asks a server for.
#![forbid(unsafe_code)]

mod support;

use std::time::Duration;

use noxa_cmd_client::bridge::BridgeEvent;
use noxa_netproto::{
    LinkPreviewRequest, LinkPreviewResult, MSG_LINK_PREVIEW_REQUEST, MSG_LINK_PREVIEW_RESULT,
    encode,
};
use noxa_ui::{PreviewEntry, PreviewKey, PreviewProvider, PreviewState, UiAction, VideoPlayer};
use serde_json::json;
use support::{CHANNEL, Reply, TestClient};

const EVE: &str = "uid-eve";

fn page(url: &str) -> PreviewKey {
    PreviewKey {
        provider: PreviewProvider::Web,
        resource: url.to_owned(),
    }
}

fn chat(client: &mut TestClient, tab: &str, id: u64, text: &str) {
    let data = json!({
        "id": id, "from": EVE, "from_unique_id": EVE, "channel_id": CHANNEL, "text": text
    });
    client
        .bridge
        .event_sender()
        .try_send(BridgeEvent::AppEvent {
            origin_tab_id: Some(tab.to_owned()),
            name: "event".to_owned(),
            payload: json!({"type": "chat", "data": data}),
        })
        .expect("queue event");
    client.bridge.drain_events();
}

/// Asks as the chat view does, and gives a request time to reach the server.
async fn ask(client: &mut TestClient, tab: &str, message_id: u64, key: &PreviewKey) {
    client.bridge.dispatch_ui_action(UiAction::LoadLinkPreview {
        tab_id: tab.to_owned(),
        message_id,
        key: key.clone(),
    });
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        client.bridge.drain_events();
    }
}

fn entry<'a>(client: &'a TestClient, key: &PreviewKey) -> Option<&'a PreviewEntry> {
    let srv = client.bridge.ui_state().active_server().unwrap();
    srv.link_previews.entries.get(key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_links_of_shown_messages_reach_the_server() {
    let mut client = TestClient::new("link-previews");
    let (server, tab) = client.connect(|_| {}).await;
    let answer = LinkPreviewResult {
        title: "A page".to_owned(),
        ..Default::default()
    };
    server.script.on(
        MSG_LINK_PREVIEW_REQUEST,
        Reply::Answer(encode(MSG_LINK_PREVIEW_RESULT, &answer).expect("answer")),
    );
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    let (first, second) = (page("https://example.com/1"), page("https://example.com/2"));
    chat(&mut client, &tab, 1, "see https://example.com/1");
    chat(&mut client, &tab, 2, "see https://example.com/2");
    let asked = || server.script.count(MSG_LINK_PREVIEW_REQUEST);

    // A link that the message does not have.
    ask(&mut client, &tab, 1, &second).await;
    assert_eq!(asked(), 0);

    ask(&mut client, &tab, 1, &first).await;
    let want = first.clone();
    client
        .until("the preview", 10, |b| {
            let srv = b.ui_state().active_server().unwrap();
            let entry = srv.link_previews.entries.get(&want);
            entry.is_some_and(|e| matches!(e.state, PreviewState::Ready(_)))
        })
        .await;
    assert_eq!(asked(), 1);
    let wanted = LinkPreviewRequest {
        provider: "web".to_owned(),
        resource: first.resource.clone(),
    };
    let wanted = encode(MSG_LINK_PREVIEW_REQUEST, &wanted).expect("request");
    assert!(
        server
            .script
            .seen
            .lock()
            .unwrap()
            .contains(&(MSG_LINK_PREVIEW_REQUEST, wanted.payload))
    );

    // Messages of blocked people are hidden, so nothing of them is looked up.
    client.bridge.dispatch_ui_action(UiAction::SetUserBlocked {
        unique_id: EVE.to_owned(),
        blocked: true,
    });
    ask(&mut client, &tab, 2, &second).await;
    assert_eq!(asked(), 1);
    client.bridge.dispatch_ui_action(UiAction::SetUserBlocked {
        unique_id: EVE.to_owned(),
        blocked: false,
    });

    // Switched off in the settings.
    let mut settings = client.bridge.app().get_settings();
    settings.link_previews = Some(false);
    client
        .bridge
        .dispatch_ui_action(UiAction::SaveSettings(Box::new(settings)));
    ask(&mut client, &tab, 2, &second).await;
    assert_eq!(asked(), 1);
    assert!(entry(&client, &first).is_none(), "no card stays");

    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_requests_end_with_their_message_and_their_tab() {
    let mut client = TestClient::new("preview-queue");
    let (server, tab) = client.connect(|_| {}).await;
    let answer = encode(MSG_LINK_PREVIEW_RESULT, &LinkPreviewResult::default()).expect("answer");
    server
        .script
        .on(MSG_LINK_PREVIEW_REQUEST, Reply::Answer(answer));
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    let pages: Vec<PreviewKey> = (0..4)
        .map(|i| page(&format!("https://example.com/{i}")))
        .collect();
    for (id, key) in (1..).zip(&pages) {
        chat(&mut client, &tab, id, &key.resource);
    }
    // `drain_events` handles this first, and then the answers. Until then all but the
    // first request wait.
    let deleted = json!({"channel_id": CHANNEL, "message_id": 2});
    client
        .bridge
        .event_sender()
        .try_send(BridgeEvent::AppEvent {
            origin_tab_id: Some(tab.clone()),
            name: "event".to_owned(),
            payload: json!({"type": "chat_deleted", "data": deleted}),
        })
        .expect("queue event");
    for (message_id, key) in (1..).zip(&pages) {
        client.bridge.dispatch_ui_action(UiAction::LoadLinkPreview {
            tab_id: tab.clone(),
            message_id,
            key: key.clone(),
        });
    }
    let loading = |client: &TestClient, key| {
        entry(client, key).is_some_and(|e| e.state == PreviewState::Loading)
    };
    let asked = || server.script.count(MSG_LINK_PREVIEW_REQUEST);
    let settle = || tokio::time::sleep(Duration::from_millis(300));

    // Message 2 is gone before its turn: its card may be asked for again.
    for _ in 0..500 {
        client.bridge.drain_events();
        if !loading(&client, &pages[0]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entry(&client, &pages[1]).is_none());
    assert!(loading(&client, &pages[2]));
    settle().await;
    assert_eq!(asked(), 2);

    // The user looks at another server: the last request is not sent.
    client.bridge.ui_state_mut().active_server_idx += 1;
    client.bridge.drain_events();
    settle().await;
    client.bridge.drain_events();
    assert_eq!(asked(), 2);
    // Back again, the card asks anew.
    client.bridge.ui_state_mut().active_server_idx -= 1;
    client.bridge.drain_events();
    assert!(entry(&client, &pages[3]).is_none());
    ask(&mut client, &tab, 4, &pages[3]).await;
    assert_eq!(asked(), 3);

    client.close().await;
    server.stop().await;
}

/// Whether the video of message 1 still plays after `change`.
fn still_playing(client: &mut TestClient, change: impl FnOnce(&mut TestClient)) -> bool {
    let srv = client.bridge.ui_state_mut().active_server_mut().unwrap();
    let tab_id = srv.tab_id.clone();
    srv.link_previews.player = Some(VideoPlayer {
        message_id: 1,
        video_id: "aqz-KE-bpKQ".to_owned(),
        url: "https://youtu.be/aqz-KE-bpKQ".to_owned(),
    });
    change(client);
    client.bridge.drain_events();
    let ui = client.bridge.ui_state();
    let srv = ui.servers.iter().find(|s| s.tab_id == tab_id).unwrap();
    srv.link_previews.player.is_some()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_video_ends_with_its_channel_its_message_and_the_setting() {
    let mut client = TestClient::new("video-player");
    let (server, tab) = client.connect(|_| {}).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    // A late history of the channel would undo the edits below.
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        client.bridge.drain_events();
    }
    chat(&mut client, &tab, 1, "https://youtu.be/aqz-KE-bpKQ");

    assert!(still_playing(&mut client, |_| {}));
    let go_to = |client: &mut TestClient, id| {
        let ui = client.bridge.ui_state_mut();
        ui.active_server_mut().unwrap().active_channel_id = id;
    };
    assert!(!still_playing(&mut client, |c| go_to(c, CHANNEL + 1)));
    go_to(&mut client, CHANNEL);
    client.bridge.drain_events();
    assert!(!still_playing(&mut client, |c| {
        c.bridge.ui_state_mut().active_server_idx += 1;
    }));
    client.bridge.ui_state_mut().active_server_idx -= 1;
    client.bridge.drain_events();
    let edit = |c: &mut TestClient, text: &str| {
        let srv = c.bridge.ui_state_mut().active_server_mut().unwrap();
        let message = srv.messages.iter_mut().find(|m| m.id == 1).unwrap();
        message.text = text.to_owned();
    };
    assert!(still_playing(&mut client, |c| edit(
        c,
        "look: https://youtu.be/aqz-KE-bpKQ"
    )));
    assert!(!still_playing(&mut client, |c| edit(
        c,
        "https://youtu.be/dQw4w9WgXcQ"
    )));
    edit(&mut client, "https://youtu.be/aqz-KE-bpKQ");
    assert!(!still_playing(&mut client, |c| {
        let srv = c.bridge.ui_state_mut().active_server_mut().unwrap();
        srv.messages.retain(|m| m.id != 1);
    }));

    chat(&mut client, &tab, 1, "https://youtu.be/aqz-KE-bpKQ");
    assert!(!still_playing(&mut client, |c| {
        let mut settings = c.bridge.app().get_settings();
        settings.link_previews = Some(false);
        c.bridge
            .dispatch_ui_action(UiAction::SaveSettings(Box::new(settings)));
    }));
    client.close().await;
    server.stop().await;
}
