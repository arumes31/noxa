//! Messages that wait for the undo time or for the server.
#![forbid(unsafe_code)]

mod support;

use std::sync::{Arc, Mutex};

use noxa_client::app::RatchetAppHook;
use noxa_client::runtime::{BoxFuture, ConnManager};
use noxa_cmd_client::bridge::ClientUiBridge;
use noxa_netproto::*;
use noxa_ui::{ChatToolAction, ComposerScope, DialogState, OutboxState, ServerTabState, UiAction};
use support::{CHANNEL, Reply, TestClient, TestServer};

async fn start(prefix: &str) -> (TestClient, TestServer, String) {
    start_with(TestClient::new(prefix)).await
}

async fn start_with(mut client: TestClient) -> (TestClient, TestServer, String) {
    let (server, tab) = client.connect(|_| {}).await;
    let cm = client.bridge.app().tab_cm_by_id(&tab).unwrap();
    cm.set_last_subscriptions_for_test(format!(r#"{{"channel_ids":[{CHANNEL}]}}"#));
    cm.scope_keys().put(CHANNEL, 1, [7; 32]);
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    let accept = |frame: &Frame| {
        let sent = decode::<ChatSend>(Some(frame)).unwrap();
        let accepted = ChatAccepted {
            client_msg_id: sent.client_msg_id,
            channel_id: sent.channel_id,
            disposition: CHAT_STORED.to_owned(),
            message_id: 1,
            ..Default::default()
        };
        encode(MSG_CHAT_ACCEPTED, &accepted).unwrap()
    };
    server
        .script
        .on(MSG_CHAT_SEND, Reply::With(Box::new(accept)));
    (client, server, tab)
}

fn srv(bridge: &ClientUiBridge) -> &ServerTabState {
    bridge.ui_state().active_server().unwrap()
}

fn send(client: &mut TestClient, text: &str) {
    client.bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: CHANNEL,
        dm_id: None,
        scope: ComposerScope::Channel,
        text: text.to_owned(),
        reply_to_id: None,
    });
}

fn tool(client: &mut TestClient, action: ChatToolAction) {
    client.bridge.dispatch_ui_action(UiAction::ChatTool(action));
}

/// Waits for the only message of the outbox and returns its number.
async fn waiting(client: &mut TestClient, state: OutboxState) -> String {
    client
        .until(
            "the message in the outbox",
            20,
            |b| matches!(&srv(b).outbox[..], [item] if item.state == state),
        )
        .await;
    srv(&client.bridge).outbox[0].id.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_can_be_taken_back_or_sent_early_during_the_undo_time() {
    let (mut client, server, tab) = start("outbox-undo").await;
    let app = Arc::clone(client.bridge.app());
    app.update_settings(|s| s.chat_undo_seconds = 30).unwrap();

    send(&mut client, "oops");
    let id = waiting(&mut client, OutboxState::Held).await;
    tool(&mut client, ChatToolAction::CancelOutbox { id, edit: true });
    client
        .until("the text in the composer", 20, |b| {
            srv(b).composer_text == "oops" && srv(b).outbox.is_empty()
        })
        .await;
    assert_eq!(server.script.count(MSG_CHAT_SEND), 0);

    send(&mut client, "better");
    let id = waiting(&mut client, OutboxState::Held).await;
    assert_eq!(server.script.count(MSG_CHAT_SEND), 0);
    tool(&mut client, ChatToolAction::SendOutbox(id.clone()));
    client
        .until("the message to leave", 20, |b| srv(b).outbox.is_empty())
        .await;
    let seen = server.script.seen.lock().unwrap().clone();
    let sent: Vec<_> = seen.iter().filter(|(mt, _)| *mt == MSG_CHAT_SEND).collect();
    assert_eq!(sent.len(), 1);
    let sent: serde_json::Value = serde_json::from_slice(&sent[0].1).unwrap();
    assert_eq!(sent["client_msg_id"], id.as_str());

    // A damaged file is shown, and set aside when the user says so.
    let cm = app.tab_cm_by_id(&tab).unwrap();
    let path = app.outbox_store(&cm).unwrap().path;
    std::fs::write(&path, "damaged").unwrap();
    client
        .until("the error", 20, |b| srv(b).outbox_error.is_some())
        .await;
    tool(&mut client, ChatToolAction::ResetOutbox);
    client
        .until("an empty outbox", 20, |b| srv(b).outbox_error.is_none())
        .await;
    let files = std::fs::read_dir(path.parent().unwrap()).unwrap().flatten();
    let backups = files.filter(|f| f.file_name().to_string_lossy().contains(".backup-"));
    assert_eq!(backups.count(), 1);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_is_queued_offline_only_when_the_user_says_so() {
    let (mut client, server, _) = start("outbox-offline").await;
    server.stop().await;
    client
        .until("the lost connection", 20, |b| !srv(b).connected)
        .await;
    send(&mut client, "later");
    client
        .until("the text to come back", 20, |b| {
            srv(b).send_error.is_some() && srv(b).composer_text == "later"
        })
        .await;
    assert!(srv(&client.bridge).outbox.is_empty());

    tool(&mut client, ChatToolAction::QueueWhenOnline);
    let id = waiting(&mut client, OutboxState::Queued).await;
    assert_eq!(srv(&client.bridge).composer_text, "");
    tool(&mut client, ChatToolAction::OpenOutbox);
    assert_eq!(client.bridge.ui_state().dialog, DialogState::Outbox);
    tool(
        &mut client,
        ChatToolAction::CancelOutbox { id, edit: false },
    );
    client
        .until("the message to go", 20, |b| srv(b).outbox.is_empty())
        .await;
    assert_eq!(srv(&client.bridge).composer_text, "");
    assert_eq!(server.script.count(MSG_CHAT_SEND), 0);
    client.close().await;
}

/// Secure messages whose first answer gets lost.
#[derive(Default)]
struct LostAnswer(Mutex<Vec<String>>);

impl RatchetAppHook for LostAnswer {
    fn check_outbox_cancelable<'a>(
        &'a self,
        _: &'a ConnManager,
        _: &'a noxa_client::app::chat_tools::ChatOutboxEntry,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("may still be delivered".into()) })
    }

    fn is_configured(&self, _: &ConnManager) -> bool {
        true
    }

    fn is_ready<'a>(&'a self, _: &'a ConnManager) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn send_direct<'a>(
        &'a self,
        _: &'a ConnManager,
        _: Option<u64>,
        operation_id: &'a str,
        _: &'a str,
        _: &'a str,
        _: i64,
    ) -> BoxFuture<'a, Result<(), (String, bool)>> {
        Box::pin(async move {
            let mut sent = self.0.lock().unwrap();
            sent.push(operation_id.to_owned());
            if sent.len() == 1 {
                return Err(("no answer".to_owned(), true));
            }
            Ok(())
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfirmed_private_message_has_one_retry_and_no_copy_in_the_composer() {
    let hook = Arc::new(LostAnswer::default());
    let ratchet = Arc::clone(&hook) as Arc<dyn RatchetAppHook>;
    let client = TestClient::with("outbox-unsure", |cfg| {
        cfg.app_config.settings.reconnect_on_loss = false;
        cfg.app_config.ratchet_hook = Some(ratchet);
    });
    let (mut client, server, _) = start_with(client).await;
    client.bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: Some("bob".to_owned()),
        scope: ComposerScope::Direct,
        text: "once".to_owned(),
        reply_to_id: None,
    });
    let id = waiting(&mut client, OutboxState::Uncertain).await;
    client
        .until("the notification", 20, |b| {
            let mut toasts = b.ui_state().toasts.iter();
            toasts.any(|t| t.title == "Message not confirmed")
        })
        .await;
    let tab = srv(&client.bridge);
    assert_eq!(tab.composer_text, "");
    assert!(tab.failed_sends.is_empty());
    assert!(
        tab.drafts
            .values()
            .all(|d| d.text.is_empty() && d.failed_sends.is_empty())
    );

    tool(&mut client, ChatToolAction::SendOutbox(id.clone()));
    client
        .until("the message to leave", 20, |b| srv(b).outbox.is_empty())
        .await;
    assert_eq!(*hook.0.lock().unwrap(), [id.clone(), id]);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_an_uncertain_message_restores_the_text_after_confirmation() {
    let client = TestClient::with("outbox-edit", |cfg| {
        cfg.app_config.ratchet_hook = Some(Arc::new(LostAnswer::default()));
    });
    let (mut client, server, _) = start_with(client).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenMemberDm("bob".into()));
    client.bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: Some("bob".into()),
        scope: ComposerScope::Direct,
        text: "keep me".into(),
        reply_to_id: None,
    });
    let id = waiting(&mut client, OutboxState::Uncertain).await;
    tool(
        &mut client,
        ChatToolAction::CancelOutbox {
            id: id.clone(),
            edit: true,
        },
    );
    client
        .until("confirmation", 10, |b| {
            matches!(b.ui_state().dialog, DialogState::Confirm(_))
        })
        .await;
    client
        .bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult {
            id,
            confirmed: true,
        });
    client
        .until("text restored", 10, |b| srv(b).composer_text == "keep me")
        .await;
    assert!(srv(&client.bridge).outbox.is_empty());
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_message_lines_up_behind_a_waiting_one() {
    let (mut client, server, _) = start("outbox-order").await;
    let app = Arc::clone(client.bridge.app());
    app.update_settings(|s| s.chat_undo_seconds = 30).unwrap();
    send(&mut client, "one");
    send(&mut client, "next");
    client
        .until("two submissions", 20, |b| srv(b).outbox.len() == 2)
        .await;
    let queued = &srv(&client.bridge).outbox;
    assert_eq!((&*queued[0].text, &*queued[1].text), ("one", "next"));
    let one = queued[0].id.clone();
    app.update_settings(|s| s.chat_undo_seconds = 0).unwrap();
    send(&mut client, "two");
    client
        .until("all in the outbox", 20, |b| srv(b).outbox.len() == 3)
        .await;
    assert_eq!(server.script.count(MSG_CHAT_SEND), 0);
    let outbox = &srv(&client.bridge).outbox;
    assert_eq!((&outbox[0].id, &*outbox[2].text), (&one, "two"));
    client.close().await;
    server.stop().await;
}
