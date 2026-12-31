//! `noxa://` invites connect and join, but only after the user agreed.
#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;

use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_cmd_client::cli::parse_protocol_url;
use noxa_netproto::*;
use noxa_server::StaticRoleAuthority;
use noxa_state::Channel;
use noxa_ui::{CenterViewMode, DialogState, UiAction};
use support::{CHANNEL, Reply, TestClient, TestServer};

const NOTES: i64 = 11;
const TOKEN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn answer(server: &TestServer, channel_id: i64, active: bool) {
    let result = ChannelInviteResult {
        action: "resolve".to_owned(),
        channel_id,
        access: "guest".to_owned(),
        active,
        ..Default::default()
    };
    server.script.on(
        MSG_CHANNEL_INVITE_REQUEST,
        Reply::Answer(encode(MSG_CHANNEL_INVITE_RESULT, &result).unwrap()),
    );
}

/// Starts a server the client already knows and returns an invite to it.
async fn start(prefix: &str) -> (TestClient, TestServer, String) {
    let mut client = TestClient::new(prefix);
    let (server, _) = client.connect(|_| {}).await;
    let addr = &client.bridge.ui_state().active_server().unwrap().addr;
    let link = format!("noxa://{addr}/invite/{CHANNEL}#{TOKEN}");
    // The login form keeps what the user typed for the first login.
    client.bridge.ui_state_mut().login.nickname = "Owner".to_owned();
    (client, server, link)
}

fn assert_token_hidden(client: &TestClient) {
    let state = client.bridge.ui_state();
    let shown = format!("{state:?} {}", serde_json::to_string(state).unwrap());
    assert!(!shown.contains(TOKEN), "the token is visible");
    let settings = serde_json::to_string(&client.bridge.app().get_settings()).unwrap();
    assert!(!settings.contains(TOKEN), "the token is in the settings");
}

fn confirm(client: &mut TestClient, confirmed: bool) {
    let DialogState::Confirm(dialog) = client.bridge.ui_state().dialog.clone() else {
        panic!("no question before joining");
    };
    client
        .bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: dialog.id,
            confirmed,
        });
}

async fn until_sent(client: &mut TestClient, server: &TestServer, what: MessageType) {
    let script = Arc::clone(&server.script);
    client
        .until("the request", 20, move |_| script.count(what) == 1)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_from_the_system_joins_after_the_question() {
    let (mut client, server, link) = start("invite-system").await;
    answer(&server, CHANNEL, true);
    let link = parse_protocol_url(&link).unwrap();

    client.bridge.ui_state_mut().login.password = "typed-for-another-server".to_owned();
    assert!(client.bridge.open_protocol_link(&link));
    assert_token_hidden(&client);
    confirm(&mut client, false);
    assert!(!client.bridge.ui_state().login.connecting);

    assert!(client.bridge.open_protocol_link(&link));
    confirm(&mut client, true);
    assert!(client.bridge.ui_state().login.password.is_empty());
    until_sent(&mut client, &server, MSG_JOIN_CHANNEL).await;
    {
        let seen = server.script.seen.lock().unwrap();
        let body = |mt| {
            let (_, body) = seen.iter().find(|(seen, _)| *seen == mt).unwrap();
            serde_json::from_slice::<serde_json::Value>(body).unwrap()
        };
        assert_eq!(body(MSG_CHANNEL_INVITE_REQUEST)["token"], TOKEN);
        assert_eq!(body(MSG_JOIN_CHANNEL)["channel_id"], CHANNEL);
    }
    assert_eq!(client.bridge.ui_state().servers.len(), 2);
    assert_token_hidden(&client);
    let tab = client
        .bridge
        .ui_state()
        .active_server()
        .unwrap()
        .tab_id
        .clone();
    assert_eq!(TestClient::own_joins_heard(&client.audio), 0);
    client.own_client_moved(&tab, CHANNEL);
    client.until_own_join_is_heard().await;
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pasted_link_works_like_an_address() {
    let (mut client, server, link) = start("invite-paste").await;
    answer(&server, CHANNEL, true);
    let submit = |addr: String| UiAction::ConnectSubmit {
        addr,
        nickname: "Owner".to_owned(),
        display_name: String::new(),
        password: String::new(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: false,
    };
    client
        .bridge
        .dispatch_ui_action(submit(link.replace(TOKEN, "short")));
    // While it is typed the form holds the token, but shows it to nobody.
    client.bridge.ui_state_mut().login.addr = link.clone();
    assert_token_hidden(&client);
    let hint = UiAction::RefreshSavedPasswordHint {
        addr: link.clone(),
        nickname: String::new(),
    };
    let bookmark = UiAction::ToggleBookmark {
        addr: link.clone(),
        nickname: String::new(),
    };
    let shown = format!("{:?} {hint:?} {bookmark:?}", submit(link.clone()));
    assert!(!shown.contains(TOKEN) && shown.contains("/invite/"));
    let login = &client.bridge.ui_state().login;
    assert!(login.error.is_some() && !login.connecting);

    client.bridge.dispatch_ui_action(submit(link.clone()));
    until_sent(&mut client, &server, MSG_JOIN_CHANNEL).await;
    client.bridge.dispatch_ui_action(UiAction::ToggleBookmark {
        addr: link,
        nickname: "Owner".to_owned(),
    });
    assert_token_hidden(&client);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invite_to_a_text_channel_opens_its_chat() {
    let mut client = TestClient::new("invite-text");
    let (server, _) = client
        .connect(|deps| {
            deps.state.as_ref().unwrap().add_channel(Channel {
                channel_id: NOTES,
                name: "Notes".to_owned(),
                text_only: true,
                ..Default::default()
            });
            let channels = [CHANNEL, NOTES].map(|channel_id| ChannelPolicy {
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
    answer(&server, NOTES, true);
    let addr = client
        .bridge
        .ui_state()
        .active_server()
        .unwrap()
        .addr
        .clone();
    client.bridge.ui_state_mut().login.nickname = "Owner".to_owned();
    let link = format!("noxa://{addr}/invite/{NOTES}#{TOKEN}");
    assert!(
        client
            .bridge
            .open_protocol_link(&parse_protocol_url(&link).unwrap())
    );
    confirm(&mut client, true);
    client
        .until("the chat", 20, |b| {
            b.ui_state().servers.len() == 2
                && b.ui_state().active_server().is_some_and(|s| {
                    s.active_channel_id == NOTES && s.center_mode == CenterViewMode::ChannelChat
                })
        })
        .await;
    assert_eq!(server.script.count(MSG_JOIN_CHANNEL), 0);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_invite_does_not_join() {
    let (mut client, server, link) = start("invite-revoked").await;
    answer(&server, CHANNEL, false);
    let link = parse_protocol_url(&link).unwrap();
    assert!(client.bridge.open_protocol_link(&link));
    confirm(&mut client, true);
    client
        .until("the message", 20, |b| {
            b.ui_state()
                .toasts
                .iter()
                .any(|t| t.body.contains("no longer valid"))
        })
        .await;
    assert_eq!(server.script.count(MSG_JOIN_CHANNEL), 0);
    client.close().await;
    server.stop().await;
}

#[test]
fn only_real_invites_are_accepted() {
    let mut client = TestClient::new("invite-parse");
    for bad in [
        "noxa://voice.test".to_owned(),
        "noxa://voice.test/invite/10".to_owned(),
        format!("noxa://voice.test/invite/0#{TOKEN}"),
        format!("noxa://voice.test/invite/+1#{TOKEN}"),
        format!("noxa://voice.test/invite/10?x=1#{TOKEN}"),
        format!("noxa://voice.test/other/10#{TOKEN}"),
        format!("noxa://voice.test/invite/10#{TOKEN}A"),
    ] {
        let link = parse_protocol_url(&bad).unwrap();
        assert!(!client.bridge.open_protocol_link(&link), "{bad}");
    }
    assert_eq!(client.bridge.ui_state().dialog, DialogState::None);
}
