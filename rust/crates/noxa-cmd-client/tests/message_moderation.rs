//! Moderators delete messages of others, and are asked every time.
#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;

use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_cmd_client::bridge::ClientUiBridge;
use noxa_netproto::*;
use noxa_server::StaticRoleAuthority;
use noxa_state::Channel;
use noxa_ui::{ChatMessageItem, DialogState, UiAction};
use support::{CHANNEL, Reply, TestClient};

const NOTES: i64 = 11;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moderator_is_always_asked_before_deleting_for_others() {
    let mut client = TestClient::new("message-moderation");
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
    let answer = DiscussionResult {
        action: "list".to_owned(),
        channel_id: NOTES,
        can_moderate: true,
        ..Default::default()
    };
    server.script.on(
        MSG_DISCUSSION_REQUEST,
        Reply::Answer(encode(MSG_DISCUSSION_RESULT, &answer).unwrap()),
    );
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(NOTES));
    client
        .until("the right to moderate", 20, |b| {
            let srv = b.ui_state().active_server().unwrap();
            srv.moderated_channels.iter().eq([&NOTES])
        })
        .await;

    // Both ways to learn of changed roles ask again.
    let rights = |can_moderate| {
        let answer = DiscussionResult {
            can_moderate,
            ..answer.clone()
        };
        let frame = encode(MSG_DISCUSSION_RESULT, &answer).unwrap();
        let script = &server.script;
        script.on(MSG_DISCUSSION_REQUEST, Reply::Answer(frame));
    };
    let moderates = |b: &ClientUiBridge| {
        let srv = b.ui_state().active_server().unwrap();
        srv.moderated_channels.contains(&NOTES)
    };
    rights(false);
    for revision in [1, 2] {
        let mut state = RoleState::default();
        state.policy.revision = revision;
        client.bridge.apply_role_state(&tab, &state);
    }
    client.until("the lost right", 20, |b| !moderates(b)).await;
    rights(true);
    let snapshot = serde_json::json!({
        "own_authority": "administrator",
        "root_channels": [{ "id": CHANNEL, "name": "Lobby" }, { "id": NOTES, "name": "Notes" }],
    });
    client
        .bridge
        .apply_app_event_for_tab(Some(&tab), "snapshot", &snapshot);
    client.until("the new right", 20, moderates).await;

    let app = client.bridge.app();
    app.update_settings(|s| s.skip_own_delete_confirm = true)
        .unwrap();
    client.bridge.ui_state_mut().servers[0].messages = vec![ChatMessageItem {
        id: 7,
        author_name: "Eve".to_owned(),
        ..Default::default()
    }];
    client.bridge.dispatch_ui_action(UiAction::DeleteMessage(7));
    let DialogState::Confirm(dialog) = client.bridge.ui_state().dialog.clone() else {
        panic!("deleted without a question");
    };
    assert!(dialog.body.contains("Eve"), "{}", dialog.body);
    assert_eq!(dialog.dont_ask_again, None);
    assert_eq!(server.script.count(MSG_CHAT_DELETE), 0);
    client
        .bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: dialog.id,
            confirmed: true,
        });
    let script = Arc::clone(&server.script);
    client
        .until("the request", 20, move |_| {
            script.count(MSG_CHAT_DELETE) == 1
        })
        .await;
    client.close().await;
    server.stop().await;
}
