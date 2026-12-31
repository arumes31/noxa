//! The admin panel must not show a change before the server has confirmed it.
#![forbid(unsafe_code)]

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use noxa_authorization::{Capability, Role, RolePolicy};
use noxa_netproto::{
    ChannelInviteResult, MSG_CHANNEL_INVITE_REQUEST, MSG_CHANNEL_INVITE_RESULT,
    MSG_ROLE_BAN_REMOVE, MSG_ROLE_BAN_REMOVED, MSG_ROLE_CHANGE, MSG_WEBHOOK_REQUEST,
    MSG_WEBHOOK_RESULT, RoleBanRemoved, RoleState, WebhookResult, encode,
};
use noxa_server::{BackendError, BanAdminStore};
use noxa_ui::{AdminTab, BanEntry, ToastTone, UiAction};
use support::{CHANNEL, Reply, TestClient};

const INVITE_URL: &str = "noxa://server/invite/10#token";

fn show_ban_and_invite(client: &mut TestClient) {
    let panel = &mut client.bridge.ui_state_mut().admin_panel;
    panel.bans = vec![BanEntry {
        id: "5".to_owned(),
        target_name: "Mallory".to_owned(),
        ..Default::default()
    }];
    panel.invite_channel_id = CHANNEL;
    panel.invite_url = INVITE_URL.to_owned();
    panel.invite_active = true;
    panel.invite_link_access = "guest".to_owned();
}

fn revoke_both(client: &mut TestClient) {
    let b = &mut client.bridge;
    b.dispatch_ui_action(UiAction::RevokeBan("5".to_owned()));
    b.dispatch_ui_action(UiAction::RevokeChannelInvite {
        channel_id: CHANNEL,
    });
}

fn assert_both_shown(client: &TestClient, when: &str) {
    let panel = &client.bridge.ui_state().admin_panel;
    assert_eq!(panel.bans.len(), 1, "ban hidden {when}");
    assert_eq!(panel.invite_url, INVITE_URL, "invite hidden {when}");
    assert!(panel.invite_active, "invite inactive {when}");
}

fn errors(client: &TestClient) -> usize {
    let toasts = &client.bridge.ui_state().toasts;
    toasts.iter().filter(|t| t.tone == ToastTone::Error).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_revocations_keep_the_ban_and_the_invite() {
    let mut client = TestClient::new("admin-refuse");
    let (server, _) = client.connect(|_| {}).await;
    show_ban_and_invite(&mut client);
    revoke_both(&mut client);
    assert_both_shown(&client, "before the answer");
    client
        .until("both refusals", 10, |b| {
            b.ui_state()
                .toasts
                .iter()
                .filter(|t| t.tone == ToastTone::Error)
                .count()
                == 2
        })
        .await;
    assert_both_shown(&client, "after a refusal");
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswered_revocations_keep_the_ban_and_the_invite() {
    let mut client = TestClient::new("admin-timeout");
    let (server, _) = client.connect(|_| {}).await;
    server.script.on(MSG_ROLE_BAN_REMOVE, Reply::Silence);
    server.script.on(MSG_CHANNEL_INVITE_REQUEST, Reply::Silence);
    show_ban_and_invite(&mut client);
    revoke_both(&mut client);
    client
        .until("both timeouts", 25, |b| {
            b.ui_state()
                .toasts
                .iter()
                .filter(|t| t.tone == ToastTone::Error)
                .count()
                == 2
        })
        .await;
    assert_both_shown(&client, "after a timeout");
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_keeps_the_ban_and_the_invite() {
    let mut client = TestClient::new("admin-drop");
    let (server, _) = client.connect(|_| {}).await;
    server.script.on(MSG_ROLE_BAN_REMOVE, Reply::Silence);
    server.script.on(MSG_CHANNEL_INVITE_REQUEST, Reply::Silence);
    show_ban_and_invite(&mut client);
    revoke_both(&mut client);
    let script = Arc::clone(&server.script);
    client
        .until("both requests", 10, move |_| {
            script.count(MSG_ROLE_BAN_REMOVE) == 1 && script.count(MSG_CHANNEL_INVITE_REQUEST) == 1
        })
        .await;
    server.stop().await;
    client
        .until("both errors", 10, |b| {
            b.ui_state()
                .toasts
                .iter()
                .filter(|t| t.tone == ToastTone::Error)
                .count()
                >= 2
        })
        .await;
    assert_both_shown(&client, "after the connection was lost");

    // Clicking again while offline says so instead of doing nothing.
    client.bridge.ui_state_mut().toasts.clear();
    revoke_both(&mut client);
    client.bridge.dispatch_ui_action(UiAction::CreateWebhook {
        name: "ci".to_owned(),
    });
    assert_both_shown(&client, "while offline");
    assert_eq!(errors(&client), 3);
    client.close().await;
}

/// One ban that the scripted removal takes away.
#[derive(Default)]
struct Bans(Mutex<Vec<noxa_store::BanRecord>>);

#[async_trait]
impl BanAdminStore for Bans {
    async fn ban_issuer(&self, _id: i64) -> Result<Option<i64>, BackendError> {
        Ok(None)
    }

    async fn list_bans(&self) -> Result<Vec<noxa_store::BanRecord>, BackendError> {
        Ok(self.0.lock().unwrap().clone())
    }

    async fn delete_ban(&self, _id: i64) -> Result<(), BackendError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_changes_are_shown() {
    let mut client = TestClient::new("admin-confirm");
    let (server, _) = client
        .connect(|deps| deps.ban_admin = Some(Arc::new(Bans::default())))
        .await;
    let removed = encode(MSG_ROLE_BAN_REMOVED, &RoleBanRemoved { ban_id: 5 }).unwrap();
    server
        .script
        .on(MSG_ROLE_BAN_REMOVE, Reply::Answer(removed));
    let revoked = ChannelInviteResult {
        action: "revoke".to_owned(),
        channel_id: CHANNEL,
        ..Default::default()
    };
    let revoked = encode(MSG_CHANNEL_INVITE_RESULT, &revoked).unwrap();
    server
        .script
        .on(MSG_CHANNEL_INVITE_REQUEST, Reply::Answer(revoked));
    show_ban_and_invite(&mut client);
    revoke_both(&mut client);
    client
        .until("the ban and the invite to go", 10, |b| {
            let panel = &b.ui_state().admin_panel;
            panel.bans.is_empty() && panel.invite_url.is_empty() && !panel.invite_active
        })
        .await;
    assert!(
        client
            .bridge
            .ui_state()
            .admin_panel
            .invite_link_access
            .is_empty()
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_webhook_belongs_to_the_channel_on_screen() {
    let mut client = TestClient::new("admin-webhook");
    let (server, _) = client.connect(|_| {}).await;
    client
        .bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_channel_id = CHANNEL;
    let b = &mut client.bridge;
    b.dispatch_ui_action(UiAction::OpenAdminPanel(AdminTab::Webhooks));
    let created = WebhookResult {
        action: "create".to_owned(),
        channel_id: CHANNEL,
        id: 3,
        token: "t".repeat(43),
        ..Default::default()
    };
    let script = Arc::clone(&server.script);
    client
        .until("the webhook list", 10, move |_| {
            script.count(MSG_WEBHOOK_REQUEST) == 1
        })
        .await;
    let created = encode(MSG_WEBHOOK_RESULT, &created).unwrap();
    server
        .script
        .on(MSG_WEBHOOK_REQUEST, Reply::Answer(created));
    // A click on a notification can open another channel behind the dialog.
    client
        .bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_channel_id = 11;
    client.bridge.dispatch_ui_action(UiAction::CreateWebhook {
        name: "ci".to_owned(),
    });
    let script = Arc::clone(&server.script);
    client
        .until("the webhook to be created", 10, move |_| {
            script.count(MSG_WEBHOOK_REQUEST) >= 2
        })
        .await;
    let request: serde_json::Value = {
        let seen = server.script.seen.lock().unwrap();
        let mut requests = seen.iter().filter(|(mt, _)| *mt == MSG_WEBHOOK_REQUEST);
        serde_json::from_slice(&requests.nth(1).unwrap().1).unwrap()
    };
    assert_eq!(request["action"], "create");
    assert_eq!(request["channel_id"], CHANNEL);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_role_permissions_go_back_to_what_the_server_has() {
    let mut client = TestClient::new("admin-roles");
    let (server, tab) = client.connect(|_| {}).await;
    let state = RoleState {
        policy: RolePolicy {
            revision: 1,
            owner_id: 42,
            everyone_id: 1,
            roles: vec![Role {
                id: 2,
                name: "Moderator".to_owned(),
                permissions: vec![Capability::CONNECT],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let before = vec![("connect".to_owned(), true)];
    let after = vec![("connect".to_owned(), false)];
    let save = UiAction::SaveRolePermissions {
        role_id: "2".to_owned(),
        capabilities: after.clone(),
    };
    client.bridge.apply_role_state(&tab, &state);
    // The switches in the dialog change the row itself before Save is clicked.
    client.bridge.ui_state_mut().admin_panel.roles[0].capabilities = after.clone();
    client.bridge.dispatch_ui_action(save.clone());
    client
        .until("the refusal", 10, |b| {
            b.ui_state()
                .toasts
                .iter()
                .any(|t| t.tone == ToastTone::Error)
        })
        .await;
    assert_eq!(server.script.count(MSG_ROLE_CHANGE), 1);
    let shown = &client.bridge.ui_state().admin_panel.roles[0].capabilities;
    assert_eq!(shown, &before);

    server.stop().await;
    let tab_id = tab.clone();
    client
        .until("the disconnect", 10, move |b| {
            !b.app()
                .tab_cm_by_id(&tab_id)
                .is_some_and(|cm| cm.connected())
        })
        .await;
    client.bridge.apply_role_state(&tab, &state);
    client.bridge.ui_state_mut().admin_panel.roles[0].capabilities = after;
    client.bridge.dispatch_ui_action(save);
    let shown = &client.bridge.ui_state().admin_panel.roles[0].capabilities;
    assert_eq!(shown, &before, "an offline save must not look saved");
    client.close().await;
}
