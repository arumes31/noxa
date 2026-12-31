//! The channel dialog really creates, changes and joins channels, passwords included.
#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;

use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_netproto::*;
use noxa_server::StaticRoleAuthority;
use noxa_state::Channel;
use noxa_ui::{ChannelFormKind, DialogState, PasswordChange, UiAction, UiState};
use serde_json::Value;
use support::{CHANNEL, Reply, TestClient, TestServer};

const LOCKED: i64 = 11;
const SECRET: &str = "channel-secret";

fn sent(server: &TestServer, request: MessageType) -> Vec<Value> {
    let seen = server.script.seen.lock().unwrap();
    seen.iter()
        .filter(|(mt, _)| *mt == request)
        .map(|(_, body)| serde_json::from_slice(body).unwrap())
        .collect()
}

fn ui(client: &mut TestClient) -> &mut UiState {
    client.bridge.ui_state_mut()
}

/// A server with a protected voice channel that answers the dialog's requests.
async fn start(prefix: &str) -> (TestClient, TestServer, String) {
    let mut client = TestClient::new(prefix);
    let (server, tab) = client
        .connect(|deps| {
            deps.state.as_ref().unwrap().add_channel(Channel {
                channel_id: LOCKED,
                name: "Vault".to_owned(),
                password_hash: "set".to_owned(),
                has_password: true,
                ..Default::default()
            });
            let channels = [CHANNEL, LOCKED].map(|channel_id| ChannelPolicy {
                channel_id,
                ..Default::default()
            });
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
                channels: channels.to_vec(),
                ..Default::default()
            })));
        })
        .await;
    let shown = &client.bridge.ui_state().active_server().unwrap().channels;
    assert!(shown.iter().any(|c| c.id == LOCKED && c.password_protected));
    let state = RoleChannelState {
        revision: 7,
        channel_id: LOCKED,
        settings: RoleChannelSettings {
            name: "Vault".to_owned(),
            topic: "Gold".to_owned(),
            max_clients: 5,
            opus_bitrate: 96_000,
            opus_stereo: true,
            ..Default::default()
        },
        supports_text_channels: true,
        can_create_permanent: true,
        ..Default::default()
    };
    let saved = RoleChannelResult {
        revision: 8,
        channel_id: LOCKED,
        ..Default::default()
    };
    server.script.on(
        MSG_ROLE_CHANNEL_QUERY,
        Reply::Answer(encode(MSG_ROLE_CHANNEL_STATE, &state).unwrap()),
    );
    server.script.on(
        MSG_ROLE_CHANNEL_CHANGE,
        Reply::Answer(encode(MSG_ROLE_CHANNEL_RESULT, &saved).unwrap()),
    );
    (client, server, tab)
}

async fn open(client: &mut TestClient, action: UiAction) {
    client.bridge.dispatch_ui_action(action);
    client
        .until("the channel settings", 10, |b| {
            b.ui_state().dialog == DialogState::ChannelForm && b.ui_state().channel_form.loaded
        })
        .await;
}

async fn save(client: &mut TestClient) {
    client
        .bridge
        .dispatch_ui_action(UiAction::SubmitChannelForm);
    assert_eq!(
        client.bridge.ui_state().dialog,
        DialogState::ChannelForm,
        "closed before the answer"
    );
    client
        .until("the dialog to close", 10, |b| {
            b.ui_state().dialog == DialogState::None
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creates_a_protected_channel() {
    let (mut client, server, _) = start("channel-create").await;
    open(&mut client, UiAction::CreateChannelPrompt).await;
    let form = &mut ui(&mut client).channel_form;
    form.name = " Raid ".to_owned();
    form.password = SECRET.to_owned();
    let shown = format!(
        "{:?} {}",
        client.bridge.ui_state().channel_form,
        serde_json::to_string(client.bridge.ui_state()).unwrap()
    );
    assert!(!shown.contains(SECRET), "password left the dialog");
    // After a refusal the second try must still protect the channel.
    let accepted = server
        .script
        .replies
        .lock()
        .unwrap()
        .remove(&MSG_ROLE_CHANNEL_CHANGE);
    client
        .bridge
        .dispatch_ui_action(UiAction::SubmitChannelForm);
    client
        .until("the refusal", 10, |b| {
            b.ui_state().channel_form.error.is_some()
        })
        .await;
    server.script.on(MSG_ROLE_CHANNEL_CHANGE, accepted.unwrap());
    save(&mut client).await;
    let change = &sent(&server, MSG_ROLE_CHANNEL_CHANGE)[1];
    assert_eq!(change["kind"], "channel_create");
    assert_eq!(change["expected_revision"], 7);
    assert_eq!(change["channel_type"], 2);
    assert_eq!(change["settings"]["name"], "Raid");
    assert_eq!(change["password"], SECRET);
    assert!(client.bridge.ui_state().channel_form.password.is_empty());

    // A text channel never carries a password: the server refuses it.
    open(&mut client, UiAction::CreateChannelPrompt).await;
    let form = &mut ui(&mut client).channel_form;
    form.name = "Notes".to_owned();
    form.password = SECRET.to_owned();
    form.text_only = true;
    save(&mut client).await;
    let change = &sent(&server, MSG_ROLE_CHANNEL_CHANGE)[2];
    assert_eq!(change["text_only"], true);
    assert_eq!(change.get("password"), None);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_the_password_and_keeps_the_other_settings() {
    let (mut client, server, _) = start("channel-edit").await;
    for (choice, want_set, want_password) in [
        (PasswordChange::Keep, None, None),
        (PasswordChange::Set, Some(true), Some(SECRET)),
        (PasswordChange::Remove, Some(true), None),
    ] {
        open(&mut client, UiAction::EditChannelPrompt(LOCKED)).await;
        let form = &mut ui(&mut client).channel_form;
        assert_eq!(form.name, "Vault");
        form.topic = "Silver".to_owned();
        form.password_change = choice;
        if choice == PasswordChange::Set {
            assert!(!form.can_submit(), "an empty new password would remove it");
            form.password = SECRET.to_owned();
        }
        save(&mut client).await;
        let all = sent(&server, MSG_ROLE_CHANNEL_CHANGE);
        let change = all.last().unwrap();
        assert_eq!(change["kind"], "channel_edit");
        assert_eq!(change["channel_id"], LOCKED);
        assert_eq!(change["settings"]["topic"], "Silver");
        assert_eq!(change["settings"]["max_clients"], 5);
        assert_eq!(change["settings"]["opus_bitrate"], 96_000);
        assert_eq!(change["settings"]["opus_stereo"], true);
        assert_eq!(
            change.get("set_password").and_then(Value::as_bool),
            want_set
        );
        assert_eq!(
            change.get("password").and_then(Value::as_str),
            want_password
        );
    }
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_change_stays_in_the_dialog() {
    let (mut client, server, _) = start("channel-refuse").await;
    server.script.on(
        MSG_ROLE_CHANNEL_CHANGE,
        Reply::Answer(
            encode(
                MSG_ERROR,
                &noxa_netproto::Error {
                    code: 409,
                    message: "roles changed".to_owned(),
                    origin_type: MSG_ROLE_CHANNEL_CHANGE.0,
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
    );
    open(&mut client, UiAction::EditChannelPrompt(LOCKED)).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::SubmitChannelForm);
    client
        .until("the refusal", 25, |b| {
            b.ui_state().channel_form.error.is_some()
        })
        .await;
    assert_eq!(client.bridge.ui_state().dialog, DialogState::ChannelForm);
    assert!(!client.bridge.ui_state().channel_form.busy);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joining_a_protected_channel_asks_for_its_password() {
    let (mut client, server, tab) = start("channel-join").await;
    let me = client
        .bridge
        .app()
        .tab_cm_by_id(&tab)
        .unwrap()
        .client_id_snapshot();
    // As the sidebar does it.
    ui(&mut client)
        .active_server_mut()
        .unwrap()
        .voice_channel_id = LOCKED;
    client
        .bridge
        .dispatch_ui_action(UiAction::JoinVoiceChannel(LOCKED));
    let state = client.bridge.ui_state();
    assert_eq!(state.dialog, DialogState::ChannelForm);
    assert_eq!(state.channel_form.kind, ChannelFormKind::JoinPassword);
    assert_eq!(state.channel_form.channel_name, "Vault");
    assert_eq!(state.active_server().unwrap().voice_channel_id, 0);
    assert_eq!(server.script.count(MSG_JOIN_CHANNEL), 0);

    // Wrong password: asked again, not joined.
    server.script.on(
        MSG_JOIN_CHANNEL,
        Reply::Answer(
            encode(
                MSG_ERROR,
                &noxa_netproto::Error {
                    code: 403,
                    message: "invalid channel password".to_owned(),
                    origin_type: MSG_JOIN_CHANNEL.0,
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
    );
    ui(&mut client).channel_form.password = "wrong".to_owned();
    client
        .bridge
        .dispatch_ui_action(UiAction::SubmitChannelForm);
    client
        .until("the second question", 25, |b| {
            b.ui_state().channel_form.error.is_some()
                && b.ui_state().dialog == DialogState::ChannelForm
        })
        .await;
    let srv = client.bridge.ui_state().active_server().unwrap();
    assert_eq!(srv.voice_channel_id, 0);
    assert_eq!(TestClient::own_joins_heard(&client.audio), 0);

    server.script.on(
        MSG_JOIN_CHANNEL,
        Reply::Answer(
            encode(
                MSG_CHANNEL_JOINED,
                &ChannelJoined {
                    client_id: me,
                    channel_id: LOCKED,
                },
            )
            .unwrap(),
        ),
    );
    ui(&mut client).channel_form.password = SECRET.to_owned();
    client
        .bridge
        .dispatch_ui_action(UiAction::SubmitChannelForm);
    let script = Arc::clone(&server.script);
    client
        .until("the second try", 10, move |b| {
            script.count(MSG_JOIN_CHANNEL) == 2
                && b.ui_state().dialog == DialogState::None
                && b.ui_state()
                    .active_server()
                    .is_some_and(|s| s.voice_channel_id == LOCKED && s.active_call.is_some())
        })
        .await;
    client.own_client_moved(&tab, LOCKED);
    client.until_own_join_is_heard().await;
    let joins = sent(&server, MSG_JOIN_CHANNEL);
    let given: Vec<_> = joins.iter().map(|j| j["password"].as_str()).collect();
    assert_eq!(given, [Some("wrong"), Some(SECRET)]);

    // An open channel is joined without a question and without the old password.
    client
        .bridge
        .dispatch_ui_action(UiAction::JoinVoiceChannel(CHANNEL));
    let script = Arc::clone(&server.script);
    client
        .until("the third join", 10, move |_| {
            script.count(MSG_JOIN_CHANNEL) == 3
        })
        .await;
    assert_eq!(
        sent(&server, MSG_JOIN_CHANNEL)[2]
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or(""),
        ""
    );
    client.close().await;
    server.stop().await;
}
