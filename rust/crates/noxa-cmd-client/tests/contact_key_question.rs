#![forbid(unsafe_code)]

//! The question about a contact's new key: whom it names, which numbers it
//! shows, and that an open one does not keep the program alive.

use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client::e2ee::ContactIdentityChange;
use noxa_client::identity_local_data::DeletionFence;
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_ui::{DialogState, MemberEntry, ServerTabState, UiAction};

fn bridge(name: &str) -> (ClientUiBridge, Arc<HostE2eeHooks>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("noxa-key-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let hooks = HostE2eeHooks::new(&dir, Arc::new(DeletionFence::new()));
    let mut cfg = BridgeConfig::with_host(
        Arc::new(HeadlessWindowHost::default()) as Arc<dyn DesktopWindowHost>
    )
    .with_e2ee_hooks(Arc::clone(&hooks));
    cfg.app_config.config_dir = Some(dir.clone());
    (ClientUiBridge::new(cfg), hooks, dir)
}

fn change(server: &str) -> ContactIdentityChange {
    ContactIdentityChange {
        server: server.to_owned(),
        contact: "contact-uid".to_owned(),
        old_fingerprint: "aaaa".repeat(16),
        new_fingerprint: "bbbb".repeat(16),
        old_number: "11111 11111".to_owned(),
        new_number: "22222 22222".to_owned(),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_question_names_the_contact_of_its_server_and_shows_the_shared_numbers() {
    let (mut bridge, hooks, dir) = bridge("question");
    let server = |addr: &str, nickname: &str| ServerTabState {
        tab_id: addr.to_owned(),
        addr: addr.to_owned(),
        members: vec![MemberEntry {
            unique_id: "contact-uid".to_owned(),
            nickname: nickname.to_owned(),
            ..Default::default()
        }],
        ..Default::default()
    };
    bridge.ui_state_mut().servers = vec![
        server("first.invalid:9987", "Mallory"),
        server("second.invalid:9987", "Ben"),
    ];
    let questions = hooks.trust_store().confirmations();
    for (addr, named) in [
        ("second.invalid:9987", "Ben"),
        ("closed.invalid:9987", "contact-"),
    ] {
        let (_, answer) = questions.open(change(addr)).unwrap();
        bridge.drain_events();
        let DialogState::Confirm(dialog) = bridge.ui_state().dialog.clone() else {
            panic!("no question: {:?}", bridge.ui_state().dialog);
        };
        assert!(dialog.title.contains(named), "{}", dialog.title);
        assert!(!dialog.title.contains("Mallory") && !dialog.body.contains("Mallory"));
        assert!(dialog.body.contains("New safety number: 22222 22222"));
        assert!(dialog.body.contains("Previous safety number: 11111 11111"));
        assert!(!dialog.body.contains("aaaa") && !dialog.body.contains("bbbb"));
        bridge.dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: dialog.id,
            confirmed: false,
        });
        assert_eq!(answer.try_recv(), Ok(false));
    }

    // Without a number there is nothing to compare, so nobody is asked.
    let long = Duration::from_secs(600);
    let ask = questions.numbered_confirmer(Arc::new(|_| {}), long, |_, key| {
        (key == "old").then(|| "11111 11111".to_owned())
    });
    assert!(!ask("server", "uid", "old", "new"));
    assert!(questions.first().is_none());
    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_open_question_does_not_keep_the_closing_program_alive() {
    for orderly in [true, false] {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (waiting, dir) = runtime.block_on(async {
            let (mut bridge, hooks, dir) = bridge("closing");
            let long = Duration::from_secs(600);
            let questions = hooks.trust_store().confirmations().clone();
            let ask = questions.frontend_confirmer(Arc::new(|_| {}), long);
            let waiting = tokio::task::spawn_blocking(move || ask("server", "uid", "old", "new"));
            while questions.first().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if orderly {
                bridge.shutdown().await;
            }
            drop(bridge);
            // Nor does one that comes up while closing.
            assert!(questions.open(change("server")).is_none());
            (waiting, dir)
        });
        let start = Instant::now();
        assert!(!runtime.block_on(waiting).unwrap());
        // Waits for every blocking task.
        drop(runtime);
        assert!(start.elapsed() < Duration::from_secs(60));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
