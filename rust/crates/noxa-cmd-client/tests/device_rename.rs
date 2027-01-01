//! Renaming a device of the own account: only the server's answer for that
//! device changes the list.
#![forbid(unsafe_code)]

mod support;

use noxa_cmd_client::bridge::ClientUiBridge;
use noxa_netproto::{
    DEVICE_ACTION_LIST, DEVICE_ACTION_RENAME, DeviceInfo, DeviceRequest, DeviceResult, Frame,
    MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, decode, encode,
};
use noxa_ui::{SettingsTab, ToastTone, UiAction};
use support::{Reply, TestClient};

/// Renames what it is asked to, or answers for the device "other".
fn server_answer(frame: &Frame) -> Frame {
    let req = decode::<DeviceRequest>(Some(frame)).unwrap();
    if req.action == DEVICE_ACTION_LIST {
        let list = DeviceResult {
            action: req.action,
            devices: vec![DeviceInfo {
                device_id: "phone".to_owned(),
                name: "Phone".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        return encode(MSG_DEVICE_RESULT, &list).unwrap();
    }
    let wrong = req.name == "Swapped";
    let device = DeviceInfo {
        device_id: if wrong {
            "other"
        } else {
            req.device_id.as_str()
        }
        .to_owned(),
        name: req.name,
        ..Default::default()
    };
    let result = DeviceResult {
        action: req.action,
        device: Some(device),
        ..Default::default()
    };
    encode(MSG_DEVICE_RESULT, &result).unwrap()
}

fn told(bridge: &ClientUiBridge, tone: ToastTone) -> bool {
    let toasts = &bridge.ui_state().toasts;
    toasts
        .iter()
        .any(|t| t.title == "Rename device" && t.tone == tone)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_gets_the_name_that_the_server_confirms_for_it() {
    let mut client = TestClient::new("device-rename");
    let (server, _) = client.connect(|_| {}).await;
    let reply = Reply::With(Box::new(server_answer));
    server.script.on(MSG_DEVICE_REQUEST, reply);
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenSettings(SettingsTab::DevicesE2eeTrust));
    client
        .until("the device list", 10, |b| {
            b.ui_state()
                .settings_draft
                .linked_devices
                .iter()
                .any(|d| d.device_id == "phone")
        })
        .await;
    let draft = &mut client.bridge.ui_state_mut().settings_draft;
    draft.device_rename = Some(("phone".to_owned(), "Kitchen".to_owned()));
    let label = |b: &ClientUiBridge| b.ui_state().settings_draft.linked_devices[0].label.clone();
    let rename = |name: &str| UiAction::RenameDevice {
        device_id: "phone".to_owned(),
        name: name.to_owned(),
    };
    let renames = || {
        let seen = server.script.seen.lock().unwrap();
        let action = DEVICE_ACTION_RENAME.as_bytes();
        seen.iter()
            .filter(|(mt, body)| {
                *mt == MSG_DEVICE_REQUEST && body.windows(action.len()).any(|w| w == action)
            })
            .count()
    };

    for bad in [" \t ".to_owned(), "x".repeat(65)] {
        client.bridge.dispatch_ui_action(rename(&bad));
    }
    assert!(told(&client.bridge, ToastTone::Warn));
    assert_eq!(renames(), 0);

    client.bridge.dispatch_ui_action(rename("Swapped"));
    let refused = |b: &ClientUiBridge| told(b, ToastTone::Error);
    client.until("the refusal", 10, refused).await;
    assert_eq!(label(&client.bridge), "Phone");
    let draft = &client.bridge.ui_state().settings_draft;
    assert!(draft.device_rename.is_some(), "the text is kept");

    client
        .bridge
        .dispatch_ui_action(rename("  Kitchen   tablet "));
    let renamed = |b: &ClientUiBridge| told(b, ToastTone::Success);
    client.until("the new name", 10, renamed).await;
    assert_eq!(label(&client.bridge), "Kitchen tablet");
    let draft = &client.bridge.ui_state().settings_draft;
    assert!(draft.device_rename.is_none());
    assert_eq!(renames(), 2);
    client.close().await;
    server.stop().await;
}
