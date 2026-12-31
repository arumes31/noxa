//! A picture that cannot be cleaned is only sent after a question.
#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;

use noxa_ui::{AttachmentSource, ComposerScope, DialogState, PendingAttachment, UiAction};
use support::{CHANNEL, TestClient};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_that_keeps_its_details_waits_for_the_answer() {
    let mut client = TestClient::new("picture-details");
    let (server, _) = client.connect(|_| {}).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(CHANNEL));
    let raw = b"II*\0a camera raw file";
    let srv = &mut client.bridge.ui_state_mut().servers[0];
    srv.outgoing_attachments.push(PendingAttachment {
        id: 1,
        name: "holiday.dng".to_owned(),
        size_bytes: raw.len() as u64,
        source: AttachmentSource::Bytes(Arc::from(&raw[..])),
    });
    client.bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: CHANNEL,
        dm_id: None,
        scope: ComposerScope::Channel,
        text: String::new(),
        reply_to_id: None,
    });
    client
        .until("the question", 20, |b| {
            matches!(b.ui_state().dialog, DialogState::Confirm(_))
        })
        .await;
    let DialogState::Confirm(dialog) = client.bridge.ui_state().dialog.clone() else {
        unreachable!();
    };
    assert!(dialog.body.contains("holiday.dng"), "{}", dialog.body);
    let error = |b: &noxa_cmd_client::bridge::ClientUiBridge| {
        b.ui_state().servers[0].uploads[0].error.clone()
    };
    let before = error(&client.bridge).unwrap();
    client
        .bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: dialog.id,
            confirmed: true,
        });
    // Now it goes on to the server, which takes no files in this test.
    client
        .until("the upload", 20, |b| error(b).is_some_and(|e| e != before))
        .await;
    assert_eq!(client.bridge.ui_state().dialog, DialogState::None);
    client.close().await;
    server.stop().await;
}
