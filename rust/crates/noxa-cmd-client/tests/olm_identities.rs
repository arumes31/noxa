//! The same account on another computer, with its identity or with a new one,
//! through the real server.
#![forbid(unsafe_code)]

mod real_server;

use noxa_ui::{DialogState, UiAction};
use real_server::{Client, Server, World, login, secure, started, until};

/// `from` sends `text`; it shows once on both sides.
async fn exchange(server: &Server, clients: &mut [Client], from: usize, peer: &str, text: &str) {
    clients[from].send(peer, text);
    until(text, server, clients, |all| {
        all.iter()
            .all(|c| c.texts().iter().filter(|t| **t == text).count() == 1)
    })
    .await;
}

async fn two_who_talk(world: &World) -> Vec<Client> {
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    clients[0].open(&world.ben.0);
    clients[1].open(&world.ada.0);
    exchange(&world.server, &mut clients, 0, &world.ben.0, "hello Ben").await;
    exchange(&world.server, &mut clients, 1, &world.ada.0, "hello Ada").await;
    clients
}

fn confirm(client: &mut Client, title: &str) {
    let DialogState::Confirm(dialog) = client.bridge.ui_state().dialog.clone() else {
        panic!("no question: {:?}", client.bridge.ui_state().dialog);
    };
    assert!(dialog.title.contains(title), "{}", dialog.title);
    client
        .bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: dialog.id,
            confirmed: true,
        });
}

fn told(client: &Client, text: &str) -> bool {
    let toasts = &client.bridge.ui_state().toasts;
    toasts.iter().any(|t| t.body.contains(text))
}

/// An identity backup makes another computer the same device. Its message keys
/// did not come along, so it gets new ones, but only when the user asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restored_identity_writes_from_another_computer() {
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = two_who_talk(&world).await;
    let device = clients[0].cm().session_snapshot().device_id;
    world.restore_identity("ada", "ada-restored");
    clients[0] = world.client("ada-restored", "Ada");
    login(&world.server, &mut clients, 0).await;
    until("the same device", &world.server, &mut clients, |all| {
        all[0].cm().session_snapshot().device_id == device
    })
    .await;

    started(&world.server, &mut clients, 0).await;

    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    clients[0].open(&ben);
    clients[0].send(&ben, "without keys");
    until("told what to do", &world.server, &mut clients, |all| {
        told(&all[0], "Recover secure messaging")
    })
    .await;
    assert!(!clients[1].texts().contains(&"without keys"));

    let recover = UiAction::RecoverSecureMessaging;
    clients[0].bridge.dispatch_ui_action(recover);
    confirm(&mut clients[0], "Recover secure messaging");
    until("recovered", &world.server, &mut clients, |all| {
        told(&all[0], "Secure messaging recovered")
    })
    .await;
    exchange(&world.server, &mut clients, 0, &ben, "from the restored").await;
    exchange(&world.server, &mut clients, 1, &ada, "to the restored").await;
}

/// The contact stays blocked until the user compared the new key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_identity_of_a_contact_needs_consent() {
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = two_who_talk(&world).await;
    let device = clients[0].cm().session_snapshot().device_id;
    // Ada signs this device out and starts again without a backup.
    world.sign_out(&device).await;
    clients[0] = world.client("ada-new", "Ada");
    login(&world.server, &mut clients, 0).await;
    secure(&world.server, &mut clients, 0).await;
    assert_ne!(clients[0].cm().session_snapshot().device_id, device);

    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    clients[0].open(&ben);
    clients[1].send(&ada, "before the consent");
    until("asked", &world.server, &mut clients, |all| {
        matches!(all[1].bridge.ui_state().dialog, DialogState::Confirm(_))
    })
    .await;
    // Time for anything that would go out anyway.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    until("nothing is sent", &world.server, &mut clients, |all| {
        assert!(!all[0].texts().contains(&"before the consent"));
        std::time::Instant::now() > end
    })
    .await;

    // The server may still know the old session and call her "Ada#2".
    confirm(&mut clients[1], "Security key of Ada");
    exchange(&world.server, &mut clients, 1, &ada, "after the consent").await;
    exchange(&world.server, &mut clients, 0, &ben, "from the new key").await;
    assert!(!clients[0].texts().contains(&"before the consent"));
}
