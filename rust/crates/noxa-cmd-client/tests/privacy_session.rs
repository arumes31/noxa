//! Blocked people, file keys, moderation and lobby presence against a real server.
#![forbid(unsafe_code)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_authorization::Capability;
use noxa_client::e2ee::DmEntry;
use noxa_client::ratchet::{
    RATCHET_PROTOCOL, RatchetRecord, ratchet_chat_body, ratchet_chat_body_with,
    ratchet_semantic_key,
};
use noxa_cmd_client::bridge::{
    BridgeAsyncOutcome, BridgeEvent, ClientUiBridge, LocalRatchetBridgeEvent,
};
use noxa_netproto::{
    ChatHistoryEntry, ChatHistoryResponse, ClientRemoved, Conversation, ConversationMember,
    ConversationResult, KickClient, MSG_CHAT_HISTORY, MSG_CHAT_HISTORY_RESPONSE,
    MSG_CLIENT_REMOVED, MSG_KICK_CLIENT, MSG_ROLE_QUERY, RoleState, decode, encode,
};
use noxa_state::Manager as StateManager;
use noxa_ui::{
    ChatMessageItem, DialogState, MemberEntry, ModerationKind, ServerTabState, ToastTone, UiAction,
};
use serde_json::{Value, json};
use support::{CHANNEL, Reply, TestClient, TestServer};

const EVE: &str = "uid-eve";
const BOB: &str = "uid-bob";
const HIDDEN: &str = "Message hidden from blocked member";
const KEY: &str = "c2VjcmV0LWtleQ==";

fn server(client: &TestClient) -> &ServerTabState {
    client.bridge.ui_state().active_server().expect("server")
}

fn block(client: &mut TestClient, uid: &str, blocked: bool) {
    client.bridge.dispatch_ui_action(UiAction::SetUserBlocked {
        unique_id: uid.to_owned(),
        blocked,
    });
}

fn add_eve(client: &mut TestClient) {
    let srv = client.bridge.ui_state_mut().active_server_mut().unwrap();
    srv.members.push(MemberEntry {
        unique_id: EVE.to_owned(),
        client_id: "c-eve".to_owned(),
        nickname: "Eve".to_owned(),
        voice_channel_id: CHANNEL,
        ..Default::default()
    });
}

fn event(client: &mut TestClient, tab: &str, name: &str, payload: Value) {
    client
        .bridge
        .event_sender()
        .try_send(BridgeEvent::AppEvent {
            origin_tab_id: Some(tab.to_owned()),
            name: name.to_owned(),
            payload,
        })
        .expect("queue event");
    client.bridge.drain_events();
}

fn channel_chat(client: &mut TestClient, tab: &str, id: u64, uid: &str, text: &str) {
    let data =
        json!({"id": id, "from": uid, "from_unique_id": uid, "channel_id": CHANNEL, "text": text});
    event(client, tab, "event", json!({"type": "chat", "data": data}));
}

/// A decrypted private message, or a group message when `group` is set.
fn private(client: &mut TestClient, tab: &str, key: &str, uid: &str, group: &str, text: &str) {
    let record = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: key.to_owned(),
        logical_id: key.to_owned(),
        scope: if group.is_empty() { "direct" } else { "group" }.to_owned(),
        peer: if group.is_empty() { uid } else { "" }.to_owned(),
        conversation: group.to_owned(),
        sender: uid.to_owned(),
        purpose: "chat".to_owned(),
        body: ratchet_chat_body(text),
        sent_at: 1_700_000_000.0,
        status: "received".to_owned(),
        ..Default::default()
    };
    client
        .bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id: tab.to_owned(),
            record: Box::new(record),
            is_new: true,
        })
        .expect("queue private message");
    client.bridge.drain_events();
}

fn texts(messages: &[ChatMessageItem]) -> Vec<&str> {
    messages.iter().map(|m| m.text.as_str()).collect()
}

fn ids(messages: &[ChatMessageItem]) -> Vec<u64> {
    messages.iter().map(|m| m.id).collect()
}

fn preview<'a>(client: &'a TestClient, dm: &str) -> &'a str {
    let srv = server(client);
    let dm = srv.dm_conversations.iter().find(|d| d.id == dm);
    &dm.expect("conversation").last_preview
}

fn alerts(client: &TestClient) -> (usize, usize, u32) {
    let ui = client.bridge.ui_state();
    let toasts = ui.toasts.iter().filter(|t| t.title != "Block").count();
    (ui.notifications.len(), toasts, server(client).unread_count)
}

fn history(entries: &[(i64, &str, &str)]) -> Reply {
    let messages = entries
        .iter()
        .map(|(id, uid, body)| ChatHistoryEntry {
            id: *id,
            from_unique_id: (*uid).to_owned(),
            from_nickname: (*uid).to_owned(),
            body: (*body).to_owned(),
            sent_at: 1_700_000_000 + id,
            ..Default::default()
        })
        .collect();
    answer(
        MSG_CHAT_HISTORY_RESPONSE,
        &ChatHistoryResponse {
            channel_id: CHANNEL,
            messages,
            ..Default::default()
        },
    )
}

fn answer<T: noxa_netproto::WireEncode>(kind: noxa_netproto::MessageType, body: &T) -> Reply {
    Reply::Answer(encode(kind, body).expect("encode answer"))
}

/// Opens the channel until its history is shown. A load that started while
/// connecting may still be on its way to a refusal and blocks the next one.
async fn open_channel(client: &mut TestClient, messages: usize) {
    for _ in 0..500 {
        client
            .bridge
            .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
        client.bridge.drain_events();
        if server(client).messages.len() == messages {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the history did not load");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_hides_a_channel_member_and_unblocking_brings_the_messages_back() {
    let mut client = TestClient::new("privacy-channel");
    let (server_, tab) = client.connect(|_| {}).await;
    server_.script.on(
        MSG_CHAT_HISTORY,
        history(&[(1, EVE, "old eve"), (2, BOB, "old bob")]),
    );
    open_channel(&mut client, 2).await;
    add_eve(&mut client);

    block(&mut client, EVE, true);
    assert_eq!(ids(&server(&client).messages), [2]);
    assert!(
        server(&client)
            .members
            .iter()
            .any(|m| m.unique_id == EVE && m.blocked)
    );
    let before = alerts(&client);
    channel_chat(&mut client, &tab, 3, EVE, "live eve");
    assert_eq!(alerts(&client), before);
    channel_chat(&mut client, &tab, 4, BOB, "live bob");
    assert_eq!(ids(&server(&client).messages), [2, 4]);
    let before = alerts(&client);
    // A channel that is not open would count as unread.
    let data = json!({"id": 5, "from_unique_id": EVE, "channel_id": 99, "text": "elsewhere"});
    let chat = json!({"type": "chat", "data": data});
    event(&mut client, &tab, "event", chat);
    assert_eq!(alerts(&client), before);

    let saved = std::fs::read_to_string(client.dir.join("settings.json")).expect("settings");
    assert!(saved.contains(EVE), "the block list must survive a restart");

    server_.script.on(
        MSG_CHAT_HISTORY,
        history(&[
            (1, EVE, "old eve"),
            (2, BOB, "old bob"),
            (3, EVE, "live eve"),
        ]),
    );
    block(&mut client, EVE, false);
    client
        .until("the messages of the unblocked person", 10, |b| {
            let shown = ids(&b.ui_state().active_server().unwrap().messages);
            [1, 2, 3, 4].iter().all(|id| shown.contains(id))
        })
        .await;
    assert!(server(&client).members.iter().all(|m| !m.blocked));
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_and_group_messages_of_a_blocked_person_are_hidden_without_alerts() {
    let mut client = TestClient::new("privacy-dm");
    let (server_, tab) = client.connect(|_| {}).await;
    private(&mut client, &tab, "k1", EVE, "", "first");
    assert_eq!(server(&client).unread_count, 1);

    block(&mut client, EVE, true);
    assert_eq!(server(&client).unread_count, 0);
    assert_eq!(preview(&client, EVE), HIDDEN);
    let before = alerts(&client);
    private(&mut client, &tab, "k2", EVE, "", "second");
    private(&mut client, &tab, "k3", EVE, "group-1", "in the group");
    assert_eq!(alerts(&client), before);
    assert_eq!(preview(&client, "group-1"), HIDDEN);

    private(&mut client, &tab, "k4", BOB, "group-1", "hello");
    assert_eq!(preview(&client, "group-1"), "hello");
    assert_eq!(alerts(&client).2, 1, "other members still count as unread");
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectDmConversation("group-1".to_owned()));
    assert_eq!(texts(&server(&client).messages), [HIDDEN, "hello"]);

    block(&mut client, EVE, false);
    assert_eq!(texts(&server(&client).messages), ["in the group", "hello"]);
    assert_eq!(preview(&client, EVE), "second");
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_in_the_log_and_in_the_archive_is_shown_once() {
    let record = |id: &str, purpose: &str, of: &str, at: f64, text: &str| RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: ratchet_semantic_key(EVE, id),
        logical_id: id.to_owned(),
        scope: "direct".to_owned(),
        peer: EVE.to_owned(),
        sender: EVE.to_owned(),
        purpose: purpose.to_owned(),
        reference: of.to_owned(),
        body: ratchet_chat_body(text),
        sent_at: at,
        ..Default::default()
    };
    let replay = |client: &mut TestClient, tab: &str, record: &RatchetRecord, is_new: bool| {
        let event = LocalRatchetBridgeEvent {
            tab_id: tab.to_owned(),
            record: Box::new(record.clone()),
            is_new,
        };
        client.bridge.local_ratchet_sender().send(event).unwrap();
        client.bridge.drain_events();
    };
    let first = record("m1", "chat", "", 1_700_000_000.6, "first");
    let second = record("m2", "chat", "", 1_700_000_010.0, "second");

    let mut client = TestClient::new("log-and-archive");
    let app = Arc::clone(client.bridge.app());
    let me = app.active_identity().unwrap();
    let logged = [first.clone(), second.clone()];
    app.project_ratchet_records(&me, "server", &logged, true);
    let (server_, tab) = client.connect(|_| {}).await;
    client
        .until("the local log", 15, |b| {
            let srv = b.ui_state().active_server();
            srv.is_some_and(|s| s.dm_conversations.iter().any(|d| d.id == EVE))
        })
        .await;
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectDmConversation(EVE.to_owned()));
    assert_eq!(texts(&server(&client).messages), ["first", "second"]);

    // The archive repeats both and has an older one that the log lost.
    let older = record("m0", "chat", "", 1_600_000_000.0, "older");
    for r in [&older, &first, &second] {
        replay(&mut client, &tab, r, false);
    }
    let shown = ["older", "first", "second"];
    assert_eq!(texts(&server(&client).messages), shown);
    assert_eq!(preview(&client, EVE), "second");
    assert_eq!(server(&client).unread_count, 0);

    // Changes find the message that came from the log.
    let edit = record("m3", "edit", "m1", 1_700_000_020.0, "first, edited");
    replay(&mut client, &tab, &edit, true);
    let delete = record("m4", "delete", "m2", 1_700_000_030.0, "");
    replay(&mut client, &tab, &delete, true);
    let shown = ["older", "first, edited"];
    assert_eq!(texts(&server(&client).messages), shown);

    // An erased record is no empty message.
    let mut erased = record("m5", "chat", "", 1_700_000_040.0, "");
    erased.body = br#"{"expired":true}"#.to_vec();
    replay(&mut client, &tab, &erased, false);
    assert_eq!(texts(&server(&client).messages), shown);
    client.close().await;
    server_.stop().await;
}

/// Messages that are due leave the screen, the last line of the chat list and
/// what is being edited. A received one waits until somebody looks at it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disappearing_message_leaves_the_screen() {
    const GONE: &str = "This message disappeared";
    let mut client = TestClient::new("disappearing");
    let app = Arc::clone(client.bridge.app());
    let me = app.active_identity().unwrap();
    let my_id = me.unique_id().unwrap();
    let (server_, tab) = client.connect(|_| {}).await;
    let record = |id: &str, own: bool, sent_at: f64, ttl: i64| {
        let sender = if own { my_id.as_str() } else { EVE };
        RatchetRecord {
            protocol: RATCHET_PROTOCOL.to_owned(),
            key: ratchet_semantic_key(sender, id),
            logical_id: id.to_owned(),
            scope: "direct".to_owned(),
            peer: EVE.to_owned(),
            sender: sender.to_owned(),
            is_self: own,
            status: if own { "accepted" } else { "" }.to_owned(),
            purpose: "chat".to_owned(),
            body: ratchet_chat_body_with(id, sent_at, ttl, None),
            sent_at,
            ..Default::default()
        }
    };
    let receive = |client: &mut TestClient, record: RatchetRecord| {
        app.project_ratchet_records(&me, "server", std::slice::from_ref(&record), true);
        let event = LocalRatchetBridgeEvent {
            tab_id: tab.clone(),
            record: Box::new(record),
            is_new: true,
        };
        client.bridge.local_ratchet_sender().send(event).unwrap();
        client.bridge.drain_events();
    };
    receive(&mut client, record("stays", true, 1_500_000_000.0, 0));
    receive(&mut client, record("theirs", false, 1_600_000_000.0, 2));
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectDmConversation(EVE.to_owned()));
    // Sent long ago, for example while this computer was off.
    let old = record("mine", true, 1_700_000_000.0, 30);
    receive(&mut client, old.clone());
    let edited = server(&client).messages.last().unwrap().id;
    let srv = client.bridge.ui_state_mut().active_server_mut().unwrap();
    srv.editing_msg_id = Some(edited);
    srv.editing_msg_text = "mine, better".to_owned();

    client
        .until("the own message is gone", 30, |b| {
            let srv = b.ui_state().active_server();
            srv.is_some_and(|s| s.messages.iter().any(|m| m.text == GONE))
        })
        .await;
    assert_eq!(texts(&server(&client).messages), ["stays", "theirs", GONE]);
    assert_eq!(preview(&client, EVE), GONE);
    let srv = server(&client);
    assert!(srv.editing_msg_id.is_none() && srv.editing_msg_text.is_empty());
    assert!(srv.messages[2].read_only && srv.messages[2].unquotable);

    // The archive repeats it, or an edit comes late: no text comes back.
    receive(&mut client, old);
    let mut edit = record("edit", true, 1_700_000_001.0, 0);
    edit.purpose = "edit".to_owned();
    edit.reference = "mine".to_owned();
    receive(&mut client, edit);
    assert_eq!(texts(&server(&client).messages), ["stays", "theirs", GONE]);

    // The window gets the focus: now the received message was seen.
    let window = egui::Context::default();
    let focused = egui::RawInput {
        focused: true,
        ..Default::default()
    };
    window.run_ui(focused, |_| {}).textures_delta.clear();
    client.bridge.attach_repaint_context(window);
    client
        .until("the received message is gone", 30, |b| {
            let srv = b.ui_state().active_server();
            srv.is_some_and(|s| s.messages[1].text == GONE)
        })
        .await;
    assert_eq!(texts(&server(&client).messages), ["stays", GONE, GONE]);
    client.close().await;
    server_.stop().await;
}

/// The local record of a copy that could not be decrypted.
fn unreadable(client: &mut TestClient, tab: &str, change: impl FnOnce(&mut RatchetRecord)) {
    let mut record = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "unreadable:d1".to_owned(),
        scope: "direct".to_owned(),
        peer: EVE.to_owned(),
        sender: EVE.to_owned(),
        purpose: "unreadable".to_owned(),
        reason: "lost_key".to_owned(),
        sent_at: 1_600_000_000.0,
        ..Default::default()
    };
    change(&mut record);
    let is_new = record.status.is_empty();
    client
        .bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id: tab.to_owned(),
            record: Box::new(record),
            is_new,
        })
        .expect("queue unreadable message");
    client.bridge.drain_events();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_message_shows_a_line_and_counts_once() {
    const LOST: &str = "A message could not be read. Ask this person to send it again.";
    const LOST_2: &str = "2 messages could not be read. Ask this person to send them again.";
    const LOST_3: &str = "3 messages could not be read. Ask this person to send them again.";
    let mut client = TestClient::new("unreadable");
    let (server_, tab) = client.connect(|_| {}).await;
    let open = |client: &mut TestClient, id: &str| {
        let action = UiAction::SelectDmConversation(id.to_owned());
        client.bridge.dispatch_ui_action(action);
    };

    // The first thing ever heard of this chat.
    unreadable(&mut client, &tab, |_| {});
    unreadable(&mut client, &tab, |_| {});
    assert_eq!(preview(&client, EVE), LOST);
    let dms = &server(&client).dm_conversations;
    assert_eq!((dms.len(), dms[0].unread_count), (1, 1));
    assert_eq!(server(&client).unread_count, 1);

    // More of them in a row are one line and one unread message.
    for id in ["unreadable:d5", "unreadable:d6"] {
        unreadable(&mut client, &tab, |r| {
            r.key = id.to_owned();
            r.sent_at = 1_610_000_000.0;
        });
    }
    assert_eq!(preview(&client, EVE), LOST_3);
    assert_eq!(server(&client).dm_conversations[0].unread_count, 1);
    assert_eq!(server(&client).unread_count, 1);
    unreadable(&mut client, &tab, |r| {
        r.key = "unreadable:d6".to_owned();
        r.status = "readable".to_owned();
    });
    assert_eq!(preview(&client, EVE), LOST_2);

    // It stands where it was sent, before the later message.
    private(&mut client, &tab, "k1", EVE, "", "later");
    unreadable(&mut client, &tab, |r| {
        r.key = "unreadable:d2".to_owned();
        r.sent_at = 1_650_000_000.0;
    });
    assert_eq!(preview(&client, EVE), "later");
    open(&mut client, EVE);
    assert_eq!(texts(&server(&client).messages), [LOST_3, "later"]);
    let line = &server(&client).messages[0];
    assert!(line.is_system && line.author_uid.is_empty() && line.author_name.is_empty());
    assert_eq!(server(&client).unread_count, 0);

    // One can be read after all; what never was shown cannot go.
    for id in ["unreadable:d2", "unreadable:other"] {
        unreadable(&mut client, &tab, |r| {
            r.key = id.to_owned();
            r.status = "readable".to_owned();
        });
    }
    assert_eq!(texts(&server(&client).messages), [LOST_2, "later"]);
    unreadable(&mut client, &tab, |r| {
        r.key = "unreadable:d5".to_owned();
        r.status = "readable".to_owned();
    });
    assert_eq!(texts(&server(&client).messages), [LOST, "later"]);

    // Behind a normal message a new line starts; another reason has its own.
    for (id, reason) in [
        ("d7", "lost_key"),
        ("d8", "identity_changed"),
        ("d9", "lost_key"),
    ] {
        unreadable(&mut client, &tab, |r| {
            r.key = format!("unreadable:{id}");
            r.reason = reason.to_owned();
            r.sent_at = 1_900_000_000.0;
        });
    }
    let shown = texts(&server(&client).messages);
    assert_eq!((shown.len(), shown[2]), (4, LOST_2));
    assert!(shown[3].starts_with("A message cannot be read yet"));

    // Own messages and those of blocked people show without an alert.
    let before = alerts(&client);
    unreadable(&mut client, &tab, |r| {
        r.key = "unreadable:d3".to_owned();
        r.peer = BOB.to_owned();
        r.is_self = true;
    });
    assert_eq!(alerts(&client), before);
    // Blocking takes her earlier alerts back; a new message brings none.
    block(&mut client, EVE, true);
    let before = alerts(&client);
    unreadable(&mut client, &tab, |r| {
        r.key = "unreadable:d4".to_owned();
    });
    assert_eq!(alerts(&client), before);
    assert!(preview(&client, BOB).starts_with("A message you sent"));
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_ends_a_reply_and_offers_none() {
    let mut client = TestClient::with_private_messages("privacy-reply");
    let (server_, tab) = client.connect(|_| {}).await;
    private(&mut client, &tab, "k1", EVE, "", "her words");
    let ui = &mut client.bridge;
    ui.dispatch_ui_action(UiAction::SelectDmConversation(EVE.to_owned()));
    let id = server(&client).messages[0].id;
    let reply = UiAction::ReplyToMessage(id);
    client.bridge.dispatch_ui_action(reply.clone());
    assert!(server(&client).reply_to.is_some());

    block(&mut client, EVE, true);
    client.bridge.drain_events();
    assert_eq!(server(&client).reply_to, None);
    client.bridge.dispatch_ui_action(reply);
    assert_eq!(server(&client).reply_to, None);
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_decrypted_after_its_sender_was_blocked_stays_silent() {
    let mut client = TestClient::new("privacy-decrypt");
    let (server_, tab) = client.connect(|_| {}).await;
    let decrypted = |client: &mut TestClient, id: u64, text: &str| {
        let payload = json!({"id": id, "from": "Eve", "from_unique_id": EVE, "to_unique_id": "me"});
        let outcome = BridgeAsyncOutcome::MultiDeviceDmDecrypted {
            tab_id: tab.clone(),
            payload,
            result: Ok(text.to_owned()),
        };
        let sent = client.bridge.event_sender();
        sent.try_send(BridgeEvent::AsyncOutcome(outcome))
            .expect("queue decrypted message");
        client.bridge.drain_events();
    };
    decrypted(&mut client, 7, "before");
    assert_eq!(alerts(&client).2, 1);

    block(&mut client, EVE, true);
    let before = alerts(&client);
    decrypted(&mut client, 8, "after");
    assert_eq!(alerts(&client), before);
    assert_eq!(preview(&client, EVE), HIDDEN);

    block(&mut client, EVE, false);
    assert_eq!(preview(&client, EVE), "after", "nothing is lost");
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_removes_the_notifications_of_that_person() {
    let mut client = TestClient::new("privacy-notified");
    let (server_, tab) = client.connect(|_| {}).await;
    // Tells whose the client ID is that the poke comes from.
    let eve = json!({"client_id": "c-eve", "unique_id": EVE, "nickname": "Eve"});
    event(&mut client, &tab, "user_joined", eve);
    client.bridge.ui_state_mut().notifications.clear();
    private(&mut client, &tab, "k1", EVE, "", "old words");
    client.bridge.ui_state_mut().unread_notifications = 0;
    private(&mut client, &tab, "k2", BOB, "", "hello");
    private(&mut client, &tab, "k3", EVE, "group-1", "new words");
    let said = json!({"id": 90, "channel_id": CHANNEL, "from": "Eve",
        "from_unique_id": EVE, "text": "words for all"});
    let poke = json!({"from_client_id": "c-eve", "from_nickname": "Eve", "message": "words"});
    for (kind, data) in [("chat", said), ("poke", poke)] {
        let payload = json!({"type": kind, "data": data});
        event(&mut client, &tab, "event", payload);
    }
    let ui = client.bridge.ui_state();
    assert_eq!(ui.unread_notifications, 4);
    assert_eq!(ui.incoming_pokes.len(), 1);

    block(&mut client, EVE, true);
    let ui = client.bridge.ui_state();
    let left: Vec<&str> = ui.notifications.iter().map(|n| n.body.as_str()).collect();
    assert_eq!(left, ["hello"]);
    assert_eq!(ui.unread_notifications, 1);
    assert!(ui.toasts.iter().all(|t| !t.body.contains("words")));
    assert!(ui.incoming_pokes.is_empty());
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_invitations_from_a_blocked_person_are_not_listed() {
    let mut client = TestClient::new("privacy-invite");
    let (server_, tab) = client.connect(|_| {}).await;
    let me = client.bridge.app().identity_uid();
    let group = |id: &str, owner: &str, pending| Conversation {
        id: id.to_owned(),
        name: id.to_owned(),
        owner: owner.to_owned(),
        members: vec![ConversationMember {
            unique_id: me.clone(),
            pending,
            ..Default::default()
        }],
        ..Default::default()
    };
    let list = ConversationResult {
        conversations: vec![
            group("invited-by-eve", EVE, true),
            group("joined-with-eve", EVE, false),
            group("invited-by-bob", BOB, true),
        ],
        ..Default::default()
    };
    block(&mut client, EVE, true);
    client
        .bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::ConversationsLoaded {
                tab_id: tab,
                result: Ok(list),
            },
        ))
        .expect("queue list");
    client.bridge.drain_events();
    let ids: Vec<&str> = server(&client)
        .dm_conversations
        .iter()
        .map(|d| d.id.as_str())
        .collect();
    assert_eq!(ids, ["joined-with-eve", "invited-by-bob"]);
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_of_blocked_people_names_them_and_removes_them() {
    let mut client = TestClient::new("privacy-list");
    let (server_, _) = client.connect(|_| {}).await;
    add_eve(&mut client);
    let me = client.bridge.app().identity_uid();
    block(&mut client, &me, true);
    block(&mut client, "", true);
    assert!(client.bridge.app().blocked_users().is_empty());
    block(&mut client, EVE, true);
    block(&mut client, EVE, true);
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenBlockedPeople);
    let ui = client.bridge.ui_state();
    assert_eq!(ui.dialog, DialogState::BlockedPeople);
    assert_eq!(ui.blocked_people.len(), 1);
    assert_eq!(ui.blocked_people[0].name, "Eve");
    block(&mut client, EVE, false);
    assert!(client.bridge.ui_state().blocked_people.is_empty());
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_keys_never_reach_previews_notifications_or_message_text() {
    let mut client = TestClient::new("privacy-filekey");
    let (server_, tab) = client.connect(|_| {}).await;
    let token = format!("[file:f1#{KEY}#photo.png] look");
    private(&mut client, &tab, "k1", EVE, "", &token);
    let payload = json!({"id": 7, "from": "Bob", "from_unique_id": BOB, "to_unique_id": "me"});
    client
        .bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::MultiDeviceDmDecrypted {
                tab_id: tab.clone(),
                payload,
                result: Ok(token.clone()),
            },
        ))
        .expect("queue multi-device message");
    client.bridge.drain_events();
    let data = json!({"id": 8, "from": "Zoe", "from_unique_id": "uid-zoe", "to_unique_id": "me",
        "direct": true, "text": token});
    event(
        &mut client,
        &tab,
        "event",
        json!({"type": "chat", "data": data}),
    );

    for dm in [EVE, BOB, "uid-zoe"] {
        assert_eq!(preview(&client, dm), "look photo.png");
    }
    let ui = client.bridge.ui_state();
    assert_eq!(ui.notifications.len(), 3);
    assert!(ui.notifications.iter().all(|n| !n.body.contains(KEY)));
    assert!(ui.toasts.iter().all(|t| !t.body.contains(KEY)));
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectDmConversation(BOB.to_owned()));
    let message = &server(&client).messages[0];
    assert_eq!(message.text, "look");
    assert_eq!(message.attachments[0].file_name, "photo.png");
    client.close().await;
    server_.stop().await;
}

fn last_kick(server: &TestServer) -> KickClient {
    let seen = server.script.seen.lock().unwrap();
    let (_, payload) = seen
        .iter()
        .rev()
        .find(|(kind, _)| *kind == MSG_KICK_CLIENT)
        .expect("kick request");
    let mut frame = encode(MSG_KICK_CLIENT, &KickClient::default()).unwrap();
    frame.payload.clone_from(payload);
    decode(Some(&frame)).expect("kick payload")
}

/// Fills in the open dialog and confirms it.
fn submit(client: &mut TestClient, reason: &str, seconds: i64) -> ModerationKind {
    let DialogState::Moderation(mut dialog) = client.bridge.ui_state().dialog.clone() else {
        panic!("no moderation dialog");
    };
    dialog.reason = reason.to_owned();
    dialog.ban_seconds = seconds;
    let kind = dialog.kind;
    client
        .bridge
        .dispatch_ui_action(UiAction::SubmitModeration(dialog));
    kind
}

async fn moderation_toast(client: &mut TestClient, tone: ToastTone) -> String {
    client
        .until("the moderation result", 10, |b| {
            let toasts = &b.ui_state().toasts;
            toasts
                .iter()
                .any(|t| t.title == "Moderation" && t.tone == tone)
        })
        .await;
    let toasts = &mut client.bridge.ui_state_mut().toasts;
    let pos = toasts.iter().position(|t| t.title == "Moderation").unwrap();
    toasts.remove(pos).body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kick_and_ban_send_reason_and_duration_and_show_the_servers_answer() {
    let mut client = TestClient::new("privacy-kick");
    let (server_, _) = client.connect(|_| {}).await;
    add_eve(&mut client);

    client.bridge.dispatch_ui_action(UiAction::BanMember {
        client_id: "c-eve".to_owned(),
        nickname: "Eve".to_owned(),
    });
    assert_eq!(server_.script.count(MSG_KICK_CLIENT), 0, "asks first");
    assert_eq!(submit(&mut client, " spam ", 3600), ModerationKind::Ban);
    let refusal = moderation_toast(&mut client, ToastTone::Error).await;
    assert!(refusal.contains("refused by the test server"), "{refusal}");
    let ban = last_kick(&server_);
    assert_eq!(
        (
            ban.client_id.as_str(),
            ban.ban,
            ban.reason.as_str(),
            ban.duration_seconds
        ),
        ("c-eve", true, "spam", 3600)
    );

    server_.script.on(
        MSG_KICK_CLIENT,
        answer(
            MSG_CLIENT_REMOVED,
            &ClientRemoved {
                client_id: "c-eve".to_owned(),
                from_server: true,
                ..Default::default()
            },
        ),
    );
    client
        .bridge
        .dispatch_ui_action(UiAction::KickMemberFromServer {
            client_id: "c-eve".to_owned(),
            nickname: "Eve".to_owned(),
        });
    submit(&mut client, "calm down", 300);
    let done = moderation_toast(&mut client, ToastTone::Success).await;
    assert_eq!(done, "Kicked Eve from the server");
    let kick = last_kick(&server_);
    assert_eq!(
        (kick.ban, kick.reason.as_str(), kick.duration_seconds),
        (false, "calm down", 0)
    );

    client
        .bridge
        .dispatch_ui_action(UiAction::KickMemberFromChannel {
            client_id: "c-eve".to_owned(),
        });
    submit(&mut client, "wrong room", 0);
    moderation_toast(&mut client, ToastTone::Error).await;
    let kick = last_kick(&server_);
    assert_eq!(
        (
            kick.from_server,
            kick.expected_channel_id,
            kick.reason.as_str()
        ),
        (false, CHANNEL, "wrong room")
    );
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rights_follow_the_role_state_and_stay_unknown_without_one() {
    let mut client = TestClient::new("privacy-rights");
    let (server_, tab) = client.connect(|_| {}).await;
    client
        .until("the refused role query", 10, |_| {
            server_.script.count(MSG_ROLE_QUERY) > 0
        })
        .await;
    let srv = server(&client);
    assert!(srv.moderation_rights.is_none() && srv.may_kick() && srv.may_ban());
    let errors = client.bridge.ui_state().toasts.iter();
    assert_eq!(errors.filter(|t| t.tone == ToastTone::Error).count(), 0);

    let mut state = RoleState {
        grantable_capabilities: vec![Capability::MANAGE_ROLES, Capability::KICK_MEMBERS],
        ..Default::default()
    };
    state.policy.revision = 1;
    client
        .bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::RoleStateLoaded {
                tab_id: tab,
                result: Ok(state),
            },
        ))
        .expect("queue role state");
    client.bridge.drain_events();
    assert!(server(&client).may_kick() && !server(&client).may_ban());
    client.close().await;
    server_.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hiding_in_the_lobby_reaches_connected_servers() {
    let mut client = TestClient::new("privacy-lobby");
    let state = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&state);
    let (server_, _) = client
        .connect(|deps| *slot.lock().unwrap() = deps.state.clone())
        .await;
    let state = state.lock().unwrap().take().expect("server state");
    for hidden in [true, false] {
        let mut settings = client.bridge.app().get_settings();
        settings.hide_lobby_presence = hidden;
        client
            .bridge
            .dispatch_ui_action(UiAction::SaveSettings(Box::new(settings)));
        client
            .until("the server to apply the choice", 10, |_| {
                let clients = state.list_clients();
                clients.len() == 1 && clients[0].hide_lobby_presence == hidden
            })
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.close().await;
    server_.stop().await;
}

/// The status of the only person on a server.
fn status_on(state: &StateManager) -> String {
    let clients = state.list_clients();
    assert_eq!(clients.len(), 1);
    clients[0].status.clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_status_ends_on_its_own_server_while_another_tab_is_open() {
    let mut client = TestClient::new("status-expiry");
    let mut states = Vec::new();
    let mut servers = Vec::new();
    for _ in 0..2 {
        let connected = client
            .connect(|deps| states.extend(deps.state.clone()))
            .await;
        servers.push(connected.0);
        client.bridge.dispatch_ui_action(UiAction::SetStatus {
            status: "busy".to_owned(),
            message: "in a meeting".to_owned(),
            expires_at: i64::MAX,
        });
        let count = servers.len();
        let saved = move |b: &ClientUiBridge| b.app().get_settings().status_expiry.len() == count;
        client.until("the end of the status", 10, saved).await;
    }
    assert_eq!(status_on(&states[0]), "busy");
    let first = servers[0].addr.clone();
    let end_first = |s: &mut noxa_client::Settings| {
        let record = s.status_expiry.iter_mut().find(|r| r.server == first);
        record.unwrap().expires_at = 1;
    };
    client.bridge.app().update_settings(end_first).unwrap();
    let one_left = |b: &ClientUiBridge| b.app().get_settings().status_expiry.len() == 1;
    client.until("the first status to end", 10, one_left).await;
    assert_eq!(status_on(&states[0]), "");
    assert_eq!(status_on(&states[1]), "busy");
    client.close().await;
}

fn answer_question(client: &mut TestClient, confirmed: bool) {
    let DialogState::Confirm(dialog) = client.bridge.ui_state().dialog.clone() else {
        panic!("no question");
    };
    assert!(dialog.danger && dialog.body.contains("the stored history with"));
    assert!(dialog.body.contains("Only this computer is cleared."));
    let id = dialog.id;
    client
        .bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult { id, confirmed });
}

fn told(bridge: &ClientUiBridge, tone: ToastTone) -> bool {
    let toasts = &bridge.ui_state().toasts;
    toasts
        .iter()
        .any(|t| t.title == "Direct messages" && t.tone == tone)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_history_is_deleted_only_after_the_question_and_only_for_its_owner() {
    let mut client = TestClient::new("clear-history");
    let (server_, tab) = client.connect(|_| {}).await;
    private(&mut client, &tab, "k1", BOB, "", "old words");
    private(&mut client, &tab, "k2", EVE, "", "other chat");
    let app = Arc::clone(client.bridge.app());
    for peer in [BOB, EVE] {
        let entry = DmEntry {
            from_unique_id: peer.to_owned(),
            body: "stored words".to_owned(),
            ..Default::default()
        };
        app.dm_history_append(peer, peer, entry).unwrap();
    }
    let stored = |peer: &str| app.dm_history_load(peer).unwrap().len();
    let select = UiAction::SelectDmConversation(BOB.to_owned());
    client.bridge.dispatch_ui_action(select);
    let owner = app.dm_history_context_for_tab(&tab).unwrap();
    assert!(
        app.dm_history_clear_confirmed(&owner, BOB, std::time::UNIX_EPOCH)
            .is_err()
    );
    assert_eq!(stored(BOB), 1);
    let ask = || UiAction::ClearDmHistory(BOB.to_owned());

    client.bridge.dispatch_ui_action(ask());
    answer_question(&mut client, false);
    // The view changed hands between the question and the answer.
    client.bridge.dispatch_ui_action(ask());
    app.set_active_tab("");
    app.set_active_tab(&tab);
    answer_question(&mut client, true);
    let refused = |b: &ClientUiBridge| told(b, ToastTone::Warn);
    client.until("the refusal", 10, refused).await;
    assert_eq!((stored(BOB), stored(EVE)), (1, 1));
    assert!(texts(&server(&client).messages).contains(&"old words"));
    assert!(!told(&client.bridge, ToastTone::Info));

    client.bridge.dispatch_ui_action(ask());
    answer_question(&mut client, true);
    private(&mut client, &tab, "k3", BOB, "", "new words");
    let deleted = |b: &ClientUiBridge| told(b, ToastTone::Info);
    client.until("the deletion", 10, deleted).await;
    assert_eq!((stored(BOB), stored(EVE)), (0, 1));
    assert_eq!(texts(&server(&client).messages), ["new words"]);
    assert_eq!(preview(&client, BOB), "new words");
    let notes = &client.bridge.ui_state().notifications;
    assert!(!notes.iter().any(|n| n.body == "old words"));
    assert!(notes.iter().any(|n| n.body == "other chat"));
    client.close().await;
    server_.stop().await;
}
