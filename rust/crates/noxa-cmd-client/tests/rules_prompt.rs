//! A rules prompt belongs to one server; its buttons must not act on another.
#![forbid(unsafe_code)]

mod support;

use noxa_ui::UiAction;
use serde_json::json;
use support::TestClient;

fn ask_rules(client: &mut TestClient, tab: &str) {
    client.bridge.apply_app_event_for_tab(
        Some(tab),
        "server_rules",
        &json!({ "hash": "v1", "text": "Be kind.", "accepted": false }),
    );
    assert!(client.bridge.ui_state().login.rules_prompt.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declined_rules_disconnect_only_their_own_server() {
    let mut client = TestClient::new("rules-decline");
    let (first, tab1) = client.connect(|_| {}).await;
    let (second, tab2) = client.connect(|_| {}).await;
    let (third, tab3) = client.connect(|_| {}).await;
    assert_eq!(client.bridge.ui_state().active_server_idx, 2);

    // The prompt of a background server.
    ask_rules(&mut client, &tab1);
    client
        .bridge
        .dispatch_ui_action(UiAction::DeclineServerRules);
    let gone = tab1.clone();
    client
        .until("the first server to disconnect", 10, move |b| {
            !b.app().tab_cm_by_id(&gone).is_some_and(|cm| cm.connected())
        })
        .await;
    assert!(client.tab_connected(&tab2) && client.tab_connected(&tab3));
    assert!(client.bridge.ui_state().login.rules_prompt.is_none());

    // The active server changes while the prompt is open.
    ask_rules(&mut client, &tab3);
    let ui = client.bridge.ui_state_mut();
    ui.active_server_idx = ui.servers.iter().position(|s| s.tab_id == tab2).unwrap();
    client
        .bridge
        .dispatch_ui_action(UiAction::DeclineServerRules);
    let gone = tab3.clone();
    client
        .until("the third server to disconnect", 10, move |b| {
            !b.app().tab_cm_by_id(&gone).is_some_and(|cm| cm.connected())
        })
        .await;
    assert!(client.tab_connected(&tab2));

    client.close().await;
    for server in [first, second, third] {
        server.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_are_not_accepted_without_the_server() {
    let mut client = TestClient::new("rules-accept");
    let (first, tab1) = client.connect(|_| {}).await;
    let (second, tab2) = client.connect(|_| {}).await;
    second.stop().await;
    let gone = tab2.clone();
    client
        .until("the second server to disconnect", 10, move |b| {
            !b.app().tab_cm_by_id(&gone).is_some_and(|cm| cm.connected())
        })
        .await;
    // The active server is offline, the prompt belongs to the other one, which refuses.
    ask_rules(&mut client, &tab1);
    client.bridge.ui_state_mut().toasts.clear();
    client
        .bridge
        .dispatch_ui_action(UiAction::AcceptServerRules {
            version: "v1".to_owned(),
        });
    assert!(
        client.bridge.ui_state().login.rules_prompt.is_some(),
        "the prompt must stay until the server has answered"
    );
    client.close().await;
    first.stop().await;
}
