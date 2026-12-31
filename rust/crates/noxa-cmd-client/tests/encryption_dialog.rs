//! The encryption dialog of a private chat against a real server.
#![forbid(unsafe_code)]

mod support;

use noxa_client::app::ContactVerification;
use noxa_client::e2ee::signed_e2e_key_record;
use noxa_client::identity::Identity;
use noxa_cmd_client::bridge::ClientUiBridge;
use noxa_ui::{DialogState, EncryptionDetails, UiAction};
use support::TestClient;

fn details(bridge: &ClientUiBridge) -> Option<&EncryptionDetails> {
    match &bridge.ui_state().dialog {
        DialogState::Encryption(dialog) => Some(&dialog.details),
        _ => None,
    }
}

/// What the dialog shows once the answer is there: number, state, has a code.
async fn open(client: &mut TestClient) -> (String, ContactVerification, bool) {
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenEncryptionDetails);
    client
        .until("the encryption details", 10, |b| {
            details(b).is_some_and(|d| *d != EncryptionDetails::Loading)
        })
        .await;
    let Some(EncryptionDetails::Loaded(found, state)) = details(&client.bridge) else {
        panic!("{:?}", details(&client.bridge));
    };
    let code = client.bridge.ui_state().safety_qr.is_some();
    (found.safety_number.clone(), *state, code)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contact_is_verified_with_the_number_on_screen() {
    let bob = Identity::generate("bob").unwrap();
    let uid = bob.unique_id().unwrap();
    let mut client = TestClient::with_private_messages("encryption-dialog");
    let (server, _tab) = client.connect(|_| {}).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenMemberDm(uid.clone()));

    let (number, state, code) = open(&mut client).await;
    assert_eq!((number.as_str(), code), ("", false));
    assert_eq!(state, ContactVerification::Unavailable);

    let record = signed_e2e_key_record(&bob, &uid).unwrap();
    server.script.keys.lock().unwrap().insert(uid, record);
    let (number, state, code) = open(&mut client).await;
    assert!(!number.is_empty() && code);
    assert_eq!(state, ContactVerification::Unverified);

    // The number on screen is not the current one any more.
    if let DialogState::Encryption(dialog) = &mut client.bridge.ui_state_mut().dialog
        && let EncryptionDetails::Loaded(found, _) = &mut dialog.details
    {
        found.safety_number = "00000 00000".to_owned();
    }
    client
        .bridge
        .dispatch_ui_action(UiAction::VerifySafetyNumber);
    client
        .until("the refusal", 10, |b| {
            matches!(details(b), Some(EncryptionDetails::Failed(_)))
        })
        .await;
    assert!(client.bridge.ui_state().safety_qr.is_none());

    assert_eq!(open(&mut client).await.1, ContactVerification::Unverified);
    client
        .bridge
        .dispatch_ui_action(UiAction::VerifySafetyNumber);
    client
        .until("the end of the comparison", 10, |b| {
            b.ui_state().dialog == DialogState::None
        })
        .await;
    let again = open(&mut client).await;
    assert_eq!(again, (number, ContactVerification::Verified, true));

    // A channel has no number, and an answer after closing changes nothing.
    client
        .bridge
        .dispatch_ui_action(UiAction::SelectChannel(support::CHANNEL));
    let (number, _, code) = open(&mut client).await;
    assert_eq!((number.as_str(), code), ("", false));
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenEncryptionDetails);
    client.bridge.dispatch_ui_action(UiAction::CloseDialog);
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        client.bridge.drain_events();
    }
    assert_eq!(client.bridge.ui_state().dialog, DialogState::None);
    client.close().await;
    server.stop().await;
}
