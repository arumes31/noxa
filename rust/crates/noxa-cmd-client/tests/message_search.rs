//! The search dialog looks through the history of all channels.
#![forbid(unsafe_code)]

mod support;

use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_client::app::SavedMessageReference;
use noxa_client::e2ee::seal_scope;
use noxa_netproto::*;
use noxa_server::StaticRoleAuthority;
use noxa_state::Channel;
use noxa_ui::UiAction;
use std::sync::Arc;
use support::{CHANNEL, Reply, TestClient};

const NOTES: i64 = 11;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_channels_are_searched_and_a_hit_leads_to_its_message() {
    let mut client = TestClient::new("message-search");
    let (server, tab) = client
        .connect(|deps| {
            deps.state.as_ref().unwrap().add_channel(Channel {
                channel_id: NOTES,
                name: "Notes".to_owned(),
                ..Default::default()
            });
            let policy = |channel_id| ChannelPolicy {
                channel_id,
                ..Default::default()
            };
            deps.authority = Some(Arc::new(StaticRoleAuthority::new(RolePolicy {
                revision: 1,
                owner_id: 42,
                everyone_id: 1,
                roles: vec![Role {
                    id: 1,
                    name: "@everyone".to_owned(),
                    permissions: vec![Capability::CONNECT, Capability::VIEW_CHANNEL],
                    ..Default::default()
                }],
                channels: vec![policy(CHANNEL), policy(NOTES)],
                ..Default::default()
            })));
        })
        .await;
    assert!(
        client
            .bridge
            .ui_state()
            .active_server()
            .unwrap()
            .channels
            .iter()
            .any(|ch| ch.id == NOTES)
    );
    let cm = client.bridge.app().tab_cm_by_id(&tab).unwrap();
    cm.scope_keys().put(NOTES, 1, [7; 32]);
    let sealed = |id: i64, text: &str| ChatHistoryEntry {
        id,
        from_unique_id: "eve".to_owned(),
        from_nickname: "Eve".to_owned(),
        sent_at: 1_700_000_000 + id,
        version: 1,
        body_enc: seal_scope(text, &[7; 32]).unwrap(),
        key_id: 1,
        ..Default::default()
    };
    let messages = vec![sealed(8, "The Harbour at night"), sealed(7, "Nothing")];
    let history = move |frame: &Frame| {
        let asked: ChatHistory = decode(Some(frame)).unwrap();
        let notes = asked.channel_id == NOTES;
        let answer = ChatHistoryResponse {
            channel_id: asked.channel_id,
            messages: if notes { messages.clone() } else { Vec::new() },
            ..Default::default()
        };
        encode(MSG_CHAT_HISTORY_RESPONSE, &answer).unwrap()
    };
    let script = &server.script;
    script.on(MSG_CHAT_HISTORY, Reply::With(Box::new(history)));
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));

    let search = |client: &mut TestClient, words: &str| {
        client.bridge.ui_state_mut().unified_search.query = words.to_owned();
        client.bridge.dispatch_ui_action(UiAction::SearchMessages);
    };
    // The second search replaces the first one.
    search(&mut client, "nothing");
    search(&mut client, " harbour ");
    client
        .until("the end of the search", 20, |b| {
            !b.ui_state().unified_search.searching
        })
        .await;
    let found = client.bridge.ui_state().unified_search.clone();
    assert_eq!(found.hits.len(), 1, "{found:?}");
    let hit = &found.hits[0];
    assert_eq!(
        (hit.snippet.as_str(), hit.channel_name.as_str()),
        ("The Harbour at night", "Notes")
    );
    assert!(found.status.starts_with("1 found in 2"), "{}", found.status);
    let target = SavedMessageReference {
        kind: "channel".to_owned(),
        channel_id: NOTES,
        message_id: 8,
        ..Default::default()
    };
    assert_eq!(hit.target, target);
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenSavedMessage(target));
    client
        .until("the message", 20, |b| {
            let srv = b.ui_state().active_server().unwrap();
            srv.active_channel_id == NOTES && srv.highlighted_msg_id == Some(8)
        })
        .await;
    client.bridge.drain_events();
    assert!(client.bridge.ui_state().unified_search.hits.is_empty());
    client.close().await;
    server.stop().await;
}
