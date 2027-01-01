#![forbid(unsafe_code)]

//! Confirming a linked device: the verified badge comes from signatures this
//! device checked, never from the server's flags or from the dialog.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_auth::{generate_identity_key_pair, sign_challenge, verify_challenge};
use noxa_client::e2ee::{DeviceWarning, DmEntry, device_key_number, open_history_chunk};
use noxa_client::identity::{Identity, IdentityManager};
use noxa_client::ratchet::{
    RATCHET_PROTOCOL, RatchetRecord, ratchet_chat_body, ratchet_chat_body_with,
    ratchet_semantic_key,
};
use noxa_client::runtime::{
    ConnCapabilities, ConnConfig, ConnManager, DialedStream, TransportKind, read_frame_async,
    write_frame_async,
};
use noxa_client::settings::Settings;
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_netproto::{
    DEVICE_ACTION_ENDORSE, DEVICE_ACTION_HISTORY_PUT, DEVICE_ACTION_LIST, DEVICE_ACTION_REVOKE,
    DEVICE_REVOCATION_REASON_USER, DeviceInfo, DeviceRequest, DeviceResult, DmDevice, KeyRequest,
    KeyResponse, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_ERROR, MSG_KEY_REQUEST,
    MSG_KEY_RESPONSE, MessageType, decode, device_approval_transcript, device_key_claim_ref,
    device_key_claim_transcript, device_revocation_transcript, encode, key_fingerprint,
};
use noxa_ui::{LinkedDeviceEntry, ServerTabState, SettingsTab, UiAction};

/// The phone as the test server lists it.
#[derive(Clone, Default)]
struct Phone {
    ed25519: String,
    x25519: String,
    claim: Vec<u8>,
    approval: Vec<u8>,
    /// Shown in the device list instead of the real signing key.
    listed_ed25519: Option<String>,
    /// Lists these devices instead of this desktop's real entry.
    desktop_rows: Option<fn(DeviceInfo) -> Vec<DeviceInfo>>,
    /// The ID, if not "phone".
    id: Option<String>,
    /// The device list, or the signed directory too, leaves it out.
    unlisted: bool,
    undirected: bool,
    /// A device the server made up.
    fake: Option<DeviceInfo>,
    /// Refuses a confirmation.
    refuses: bool,
    /// Answers a confirmation with success without keeping it.
    drops_approvals: bool,
    endorsements: usize,
    /// The revocations this server got; it refuses all of them.
    revocations: Vec<DeviceRequest>,
    /// The parts of a history copy; all after the first are refused.
    history: Vec<DeviceRequest>,
    /// Opens what is encrypted for this phone.
    private: [u8; 32],
}

fn new_phone(principal: &str) -> Phone {
    let (ed25519, private) = generate_identity_key_pair().unwrap();
    let (x25519, x25519_private) = Identity::generate("phone").unwrap().x25519().unwrap();
    let x25519 = STANDARD.encode(x25519);
    let transcript =
        device_key_claim_transcript(&device_key_claim_ref(principal), &ed25519, &x25519);
    let claim = sign_challenge(&private, &transcript).unwrap().to_vec();
    Phone {
        ed25519,
        x25519,
        claim,
        private: x25519_private,
        ..Phone::default()
    }
}

/// `own` with a signing key that is not the one of this desktop.
fn swapped(own: DeviceInfo) -> DeviceInfo {
    let (ed25519_public, _) = generate_identity_key_pair().unwrap();
    DeviceInfo {
        fingerprint: key_fingerprint(&ed25519_public),
        ed25519_public,
        ..own
    }
}

async fn serve(
    mut io: tokio::io::DuplexStream,
    desktop: Identity,
    principal: String,
    phone: Arc<Mutex<Phone>>,
) {
    let desktop_x = STANDARD.encode(desktop.x25519_public().unwrap());
    while let Ok(frame) = read_frame_async(&mut io).await {
        let mt = MessageType(frame.msg_type);
        let reply = if mt == MSG_KEY_REQUEST {
            let req = decode::<KeyRequest>(Some(&frame)).unwrap();
            assert_eq!(req.unique_id, principal);
            let p = phone.lock().unwrap().clone();
            let undirected = p.undirected;
            encode(
                MSG_KEY_RESPONSE,
                &KeyResponse {
                    unique_id: principal.clone(),
                    devices: vec![
                        DmDevice {
                            device_id: "desktop".to_owned(),
                            kind: "desktop".to_owned(),
                            ed25519_public: desktop.public_key.clone(),
                            x25519_public: desktop_x.clone(),
                            first_device: true,
                            ..Default::default()
                        },
                        DmDevice {
                            device_id: p.id.unwrap_or("phone".to_owned()),
                            kind: "web".to_owned(),
                            ed25519_public: p.ed25519,
                            x25519_public: p.x25519,
                            approved_by: "desktop".to_owned(),
                            approval_signature: p.approval,
                            ..Default::default()
                        },
                    ]
                    .into_iter()
                    .filter(|d| d.first_device || !undirected)
                    .collect(),
                    ..Default::default()
                },
            )
        } else if mt == MSG_DEVICE_REQUEST {
            let req = decode::<DeviceRequest>(Some(&frame)).unwrap();
            let mut p = phone.lock().unwrap();
            let shown = p.listed_ed25519.clone().unwrap_or(p.ed25519.clone());
            let info = DeviceInfo {
                device_id: p.id.clone().unwrap_or("phone".to_owned()),
                name: "Phone".to_owned(),
                kind: "web".to_owned(),
                fingerprint: key_fingerprint(&shown),
                ed25519_public: shown,
                x25519_public: p.x25519.clone(),
                key_claim: p.claim.clone(),
                // The server always claims the phone is fine.
                confirmed: true,
                ..Default::default()
            };
            let mut res = DeviceResult {
                action: req.action.clone(),
                ..Default::default()
            };
            if req.action == DEVICE_ACTION_LIST {
                let own = DeviceInfo {
                    device_id: "desktop".to_owned(),
                    kind: "desktop".to_owned(),
                    fingerprint: key_fingerprint(&desktop.public_key),
                    ed25519_public: desktop.public_key.clone(),
                    x25519_public: desktop_x.clone(),
                    first_device: true,
                    current: true,
                    ..Default::default()
                };
                let rows = p.desktop_rows.unwrap_or(|own| vec![own]);
                res.devices = rows(own);
                if !p.unlisted {
                    res.devices.push(info);
                }
                res.devices.extend(p.fake.clone());
            } else if req.action == DEVICE_ACTION_REVOKE {
                p.revocations.push(req);
                res.action = "refused".to_owned();
            } else if req.action == DEVICE_ACTION_HISTORY_PUT {
                if !p.history.is_empty() {
                    res.action = "refused".to_owned();
                }
                p.history.push(req);
            } else {
                assert_eq!(req.action, DEVICE_ACTION_ENDORSE);
                assert_eq!(req.device_id, "phone");
                let transcript =
                    device_approval_transcript(&principal, "desktop", &p.ed25519, &p.x25519);
                verify_challenge(&desktop.public_key, &transcript, &req.signature).unwrap();
                if !p.drops_approvals {
                    p.approval = req.signature;
                }
                p.endorsements += 1;
                res.device = Some(info);
            }
            if p.refuses && res.action == DEVICE_ACTION_ENDORSE {
                let refusal = noxa_netproto::Error {
                    code: 403,
                    message: "not now".to_owned(),
                    origin_type: MSG_DEVICE_REQUEST.0,
                    ..Default::default()
                };
                encode(MSG_ERROR, &refusal)
            } else {
                encode(MSG_DEVICE_RESULT, &res)
            }
        } else {
            continue;
        };
        if write_frame_async(&mut io, &reply.unwrap()).await.is_err() {
            return;
        }
    }
}

async fn wait_for(bridge: &mut ClientUiBridge, what: &str, done: impl Fn(&ClientUiBridge) -> bool) {
    for _ in 0..1000 {
        bridge.drain_events();
        if done(bridge) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn phone_row(bridge: &ClientUiBridge) -> Option<&LinkedDeviceEntry> {
    let rows = &bridge.ui_state().settings_draft.linked_devices;
    rows.iter().find(|d| d.device_id == "phone")
}

fn toasts(bridge: &ClientUiBridge, title: &str) -> usize {
    let all = &bridge.ui_state().toasts;
    all.iter().filter(|t| t.title == title).count()
}

async fn reload(bridge: &mut ClientUiBridge) {
    bridge.ui_state_mut().settings_draft.linked_devices.clear();
    bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::DevicesE2eeTrust));
    wait_for(bridge, "the device list", |b| {
        !b.ui_state().settings_draft.linked_devices.is_empty()
    })
    .await;
}

fn verify(bridge: &mut ClientUiBridge, fingerprint: &str) {
    bridge.dispatch_ui_action(UiAction::VerifyDeviceSafetyNumber {
        device_id: "phone".to_owned(),
        fingerprint: fingerprint.to_owned(),
    });
}

async fn copy_history(bridge: &mut ClientUiBridge) -> String {
    bridge.dispatch_ui_action(UiAction::CopyHistoryToDevice {
        device_id: "phone".to_owned(),
        days: -1,
    });
    assert!(bridge.ui_state().history_copy.is_some());
    wait_for(bridge, "the end of the copy", |b| {
        b.ui_state().history_copy.is_none()
    })
    .await;
    let all = &bridge.ui_state().toasts;
    let told = all.iter().rfind(|t| t.title == "Copy history").unwrap();
    told.body.clone()
}

/// A private message with Bob as the archive of a secure session keeps it.
fn archived(sender: &str, own: bool, id: &str, body: Vec<u8>) -> RatchetRecord {
    RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        scope: "direct".to_owned(),
        purpose: "chat".to_owned(),
        peer: "bob".to_owned(),
        sender: sender.to_owned(),
        logical_id: id.to_owned(),
        key: ratchet_semantic_key(sender, id),
        is_self: own,
        status: if own { "accepted" } else { "" }.to_owned(),
        sent_at: 1_700_000_000.0,
        body,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_device_is_verified_only_by_this_accounts_signature_over_its_keys() {
    let dir = std::env::temp_dir().join(format!("noxa-device-confirm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ids = IdentityManager::new(&dir, "default", "off", None);
    let (desktop, _) = ids.active_identity().unwrap();
    let principal = desktop.unique_id().unwrap();
    let own_public = desktop.public_key.clone();
    let own_private = desktop.private_key.clone();
    let own_x = STANDARD.encode(desktop.x25519_public().unwrap());
    let own_number = device_key_number(&own_public);
    let hooks = HostE2eeHooks::new(&dir, ids.deletion_fence());
    let mut cfg = BridgeConfig::with_host(
        Arc::new(HeadlessWindowHost::default()) as Arc<dyn DesktopWindowHost>
    )
    .with_e2ee_hooks(hooks);
    cfg.app_config.config_dir = Some(dir.clone());
    cfg.app_config.identity_manager = Some(ids);
    let mut bridge = ClientUiBridge::new(cfg);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-1".to_owned(),
        identity: Some(desktop.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-1",
        &principal,
        "desktop",
        "legacy",
        ConnCapabilities {
            devices: true,
            dm_devices: true,
            ..ConnCapabilities::default()
        },
    );
    cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::TcpTls,
        remote_addr: Some("127.0.0.1:9987".to_owned()),
    });
    let tab_id =
        bridge
            .app()
            .register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Alice", "", true);
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: tab_id.clone(),
        connected: true,
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;

    let phone = Arc::new(Mutex::new(new_phone(&principal)));
    let server = tokio::spawn(serve(
        server_io,
        desktop,
        principal.clone(),
        Arc::clone(&phone),
    ));

    // The server's "confirmed" is not enough, and the number is the whole one.
    reload(&mut bridge).await;
    let shown = device_key_number(&phone.lock().unwrap().ed25519);
    assert_eq!(shown.split(' ').count(), 12);
    let row = phone_row(&bridge).unwrap();
    assert!(!row.verified);
    assert_eq!(row.fingerprint, shown);
    let rows = &bridge.ui_state().settings_draft.linked_devices;
    assert!(rows.iter().any(|d| d.is_current && d.verified));

    // No private message goes to a device that is not confirmed.
    let entry = DmEntry {
        from_unique_id: "bob".to_owned(),
        body: "secret words".to_owned(),
        enc_verified: true,
        enc_mode: "e2e".to_owned(),
        ..Default::default()
    };
    let app = Arc::clone(bridge.app());
    app.dm_history_append("bob", "Bob", entry).unwrap();
    let told = copy_history(&mut bridge).await;
    assert!(told.contains("not confirmed"), "{told}");
    assert!(phone.lock().unwrap().history.is_empty());

    // Another number than the one that belongs to the key: nothing is signed.
    // Nor for the short code of older versions, though it is of this key.
    let short = key_fingerprint(&phone.lock().unwrap().ed25519);
    for (i, other) in ["00000 00000", &short, ""].iter().enumerate() {
        verify(&mut bridge, other);
        assert!(!phone_row(&bridge).unwrap().verified);
        assert_eq!(toasts(&bridge, "Device not confirmed"), i + 1);
    }

    // The server swaps the phone's keys after the user compared the number.
    *phone.lock().unwrap() = new_phone(&principal);
    verify(&mut bridge, &shown);
    assert!(!phone_row(&bridge).unwrap().verified);
    wait_for(&mut bridge, "the refusal", |b| {
        toasts(b, "Device not confirmed") == 4
    })
    .await;
    assert_eq!(phone.lock().unwrap().endorsements, 0);

    // The same while the user revokes it: a signature could hit another device.
    reload(&mut bridge).await;
    let other = new_phone(&principal);
    let other_number = device_key_number(&other.ed25519);
    *phone.lock().unwrap() = other;
    bridge.dispatch_ui_action(UiAction::RevokeDevice("phone".to_owned()));
    // The list is loaded again, with the new number to compare.
    wait_for(&mut bridge, "the refused revocation", |b| {
        toasts(b, "Device revocation failed") == 1
            && phone_row(b).is_some_and(|d| d.fingerprint == other_number)
    })
    .await;
    assert!(phone.lock().unwrap().revocations.is_empty());
    bridge.ui_state_mut().toasts.clear();

    // The server lists this desktop with a wrong key, so that both sides would
    // compare its numbers, or hides it in another way: this desktop still
    // shows its own number, warns and confirms nothing.
    let lists: [fn(DeviceInfo) -> Vec<DeviceInfo>; 5] = [
        |own| vec![swapped(own)],
        |_| Vec::new(),
        |own| vec![own.clone(), swapped(own)],
        // Another device carries the real key and claims to be this one.
        |own| {
            let other = DeviceInfo {
                device_id: "other".to_owned(),
                ..own.clone()
            };
            let real = DeviceInfo {
                current: false,
                ..swapped(own)
            };
            vec![other, real]
        },
        // Only this desktop has no key, the phone has one.
        |own| {
            vec![DeviceInfo {
                ed25519_public: String::new(),
                fingerprint: String::new(),
                ..own
            }]
        },
    ];
    for rows in lists {
        phone.lock().unwrap().desktop_rows = Some(rows);
        reload(&mut bridge).await;
        let draft = &bridge.ui_state().settings_draft;
        assert_eq!(draft.own_key_warning.as_ref(), Some(&own_number));
        assert_eq!(draft.own_device_number, own_number);
        for d in &draft.linked_devices {
            assert_eq!(d.is_current, d.device_id == "desktop");
            assert!(!d.is_current || (d.fingerprint.is_empty() && !d.verified));
        }
        let refused = toasts(&bridge, "Device not confirmed");
        let shown = phone_row(&bridge).unwrap().fingerprint.clone();
        verify(&mut bridge, &shown);
        assert_eq!(toasts(&bridge, "Device not confirmed"), refused + 1);
        // Nor when the list was still right as it was shown.
        let (ed25519, x25519) = {
            let p = phone.lock().unwrap();
            (p.ed25519.clone(), p.x25519.clone())
        };
        let app = Arc::clone(bridge.app());
        let direct = app.confirm_device_for_tab(&tab_id, "phone", &ed25519, &x25519);
        assert!(direct.await.unwrap_err().contains("wrong key"));
        assert_eq!(phone.lock().unwrap().endorsements, 0);
    }
    {
        let mut p = phone.lock().unwrap();
        p.desktop_rows = None;
        p.drops_approvals = true;
    }

    // The warning belongs to one server: it goes with that server's list.
    assert!(bridge.ui_state().settings_draft.own_key_warning.is_some());
    bridge.dispatch_ui_action(UiAction::SelectServerTab(0));
    let draft = &bridge.ui_state().settings_draft;
    assert!(draft.own_key_warning.is_none() && draft.linked_devices.is_empty());

    // A refused confirmation is not recorded: the phone would count as hidden
    // as soon as it is gone.
    phone.lock().unwrap().refuses = true;
    bridge.ui_state_mut().toasts.clear();
    reload(&mut bridge).await;
    let shown = phone_row(&bridge).unwrap().fingerprint.clone();
    let refused = toasts(&bridge, "Device not confirmed");
    verify(&mut bridge, &shown);
    wait_for(&mut bridge, "the refused confirmation", |b| {
        toasts(b, "Device not confirmed") == refused + 1
    })
    .await;
    phone.lock().unwrap().unlisted = true;
    let list = bridge.app().list_devices_for_tab(&tab_id).await.unwrap();
    assert!(list.devices.iter().all(|v| !v.is_hidden()));
    {
        let mut p = phone.lock().unwrap();
        (p.refuses, p.unlisted, p.endorsements) = (false, false, 0);
    }

    // The server says yes but does not keep the signature: no success.
    reload(&mut bridge).await;
    assert_eq!(bridge.ui_state().settings_draft.own_key_warning, None);
    let shown = phone_row(&bridge).unwrap().fingerprint.clone();
    let refused = toasts(&bridge, "Device not confirmed");
    verify(&mut bridge, &shown);
    wait_for(&mut bridge, "the unproven confirmation", |b| {
        toasts(b, "Device not confirmed") == refused + 1
    })
    .await;
    assert_eq!(toasts(&bridge, "Device confirmed"), 0);
    assert!(!phone_row(&bridge).unwrap().verified);
    {
        let mut p = phone.lock().unwrap();
        assert_eq!(p.endorsements, 1);
        (p.drops_approvals, p.endorsements) = (false, 0);
    }

    // Compared and confirmed: signed once, then verified from the signature.
    reload(&mut bridge).await;
    let shown = phone_row(&bridge).unwrap().fingerprint.clone();
    verify(&mut bridge, &shown);
    wait_for(&mut bridge, "the confirmation", |b| {
        toasts(b, "Device confirmed") == 1 && phone_row(b).is_some_and(|d| d.verified)
    })
    .await;
    assert_eq!(phone.lock().unwrap().endorsements, 1);

    let signed = phone.lock().unwrap().clone();

    // Most messages are only in the archive of the secure session. What was
    // deleted or has a timer is not copied.
    let mut deletion = archived("bob", false, "change", Vec::new());
    deletion.purpose = "delete".to_owned();
    deletion.reference = "deleted".to_owned();
    let archive = [
        archived(&principal, true, "own", ratchet_chat_body("own words")),
        archived("bob", false, "his", ratchet_chat_body("words of Bob")),
        archived("bob", false, "deleted", ratchet_chat_body("deleted words")),
        deletion,
        archived(
            "bob",
            false,
            "timed",
            ratchet_chat_body_with("timed words", 1_700_000_000.0, 3600, None),
        ),
    ];
    let identity = cm.identity().unwrap();
    app.project_ratchet_records(&identity, "server", &archive, false);

    // Now it gets the messages, readable with its own key only.
    let told = copy_history(&mut bridge).await;
    assert!(told.starts_with("Copied 3 messages"), "{told}");
    let part = phone.lock().unwrap().history[0].history.clone().unwrap();
    assert_eq!((part.seq, part.total), (0, 1));
    let sender: [u8; 32] = STANDARD.decode(&own_x).unwrap().try_into().unwrap();
    let opened = open_history_chunk(&part.data, &sender, &signed.private).unwrap();
    let opened = String::from_utf8_lossy(&opened);
    for copied in ["secret words", "own words", "words of Bob"] {
        assert!(opened.contains(copied), "{copied}");
    }
    for kept in ["deleted words", "timed words"] {
        assert!(!opened.contains(kept), "{kept}");
    }
    let other = new_phone(&principal).private;
    assert!(open_history_chunk(&part.data, &sender, &other).is_err());
    // A refused part is an error, not a smaller copy.
    let told = copy_history(&mut bridge).await;
    assert!(told.contains("failed: part 1 of 1"), "{told}");

    // New keys under the old signature lose the badge.
    {
        let mut p = phone.lock().unwrap();
        let approval = p.approval.clone();
        *p = Phone {
            approval,
            ..new_phone(&principal)
        };
    }
    reload(&mut bridge).await;
    assert!(!phone_row(&bridge).unwrap().verified);

    // A second computer has the account's own key. With another key listed and
    // the revocation refused, the reason is that key, not "the keys changed",
    // and nothing is blocked here.
    bridge.ui_state_mut().toasts.clear();
    let transcript = device_approval_transcript(&principal, "desktop", &own_public, &own_x);
    *phone.lock().unwrap() = Phone {
        approval: sign_challenge(&own_private, &transcript).unwrap().to_vec(),
        listed_ed25519: Some(new_phone(&principal).ed25519),
        ed25519: own_public.clone(),
        x25519: own_x,
        ..Phone::default()
    };
    reload(&mut bridge).await;
    assert!(phone_row(&bridge).unwrap().warning.is_some());
    bridge.dispatch_ui_action(UiAction::RevokeDevice("phone".to_owned()));
    wait_for(&mut bridge, "the refusal for a second computer", |b| {
        toasts(b, "Device revocation failed") == 1
    })
    .await;
    let all = &bridge.ui_state().toasts;
    assert!(all.iter().any(|t| t.body.contains("all computers of your")));
    assert_eq!(phone.lock().unwrap().revocations.len(), 1);
    reload(&mut bridge).await;
    assert!(phone_row(&bridge).unwrap().warning.is_some());

    // The list shows another key than the one that was signed: only a
    // comparison, with the number of the signed key, and never a confirmation.
    bridge.ui_state_mut().toasts.clear();
    let mut signed = signed;
    signed.listed_ed25519 = Some(new_phone(&principal).ed25519);
    signed.endorsements = 0;
    *phone.lock().unwrap() = signed.clone();
    reload(&mut bridge).await;
    let row = phone_row(&bridge).unwrap().clone();
    assert!(row.warning.is_some() && !row.verified);
    assert_eq!(row.fingerprint, device_key_number(&signed.ed25519));
    let refused = toasts(&bridge, "Device not confirmed");
    verify(&mut bridge, &row.fingerprint);
    assert_eq!(toasts(&bridge, "Device not confirmed"), refused + 1);
    assert_eq!(phone.lock().unwrap().endorsements, 0);

    // Its revocation names the signed key. The server refuses, so the user is
    // told that others may still send to it; this desktop stops at once.
    bridge.dispatch_ui_action(UiAction::RevokeDevice("phone".to_owned()));
    wait_for(&mut bridge, "the revocation", |b| {
        toasts(b, "Device revocation failed") == 1
            && phone_row(b).is_some_and(|d| d.warning.is_none())
    })
    .await;
    let all = &bridge.ui_state().toasts;
    assert!(all.iter().any(|t| t.body.contains("may still send to it")));
    let revocation = phone.lock().unwrap().revocations.pop().unwrap();
    let transcript = device_revocation_transcript(
        &principal,
        "desktop",
        "phone",
        &signed.ed25519,
        &signed.x25519,
        revocation.revoked_at,
        DEVICE_REVOCATION_REASON_USER,
    );
    verify_challenge(&own_public, &transcript, &revocation.signature).unwrap();
    assert!(!phone_row(&bridge).unwrap().verified);

    // A tablet was confirmed. Then the server hides it: from the list, and from
    // the signed directory as well. It stays visible, with its own number.
    bridge.ui_state_mut().toasts.clear();
    let tablet = new_phone(&principal);
    let transcript =
        device_approval_transcript(&principal, "desktop", &tablet.ed25519, &tablet.x25519);
    let tablet = Phone {
        id: Some("tablet".to_owned()),
        approval: sign_challenge(&own_private, &transcript).unwrap().to_vec(),
        ..tablet
    };
    *phone.lock().unwrap() = tablet.clone();
    reload(&mut bridge).await;
    let hidden = format!("hidden:{}", device_key_number(&tablet.ed25519));
    let row = |b: &ClientUiBridge| {
        let rows = &b.ui_state().settings_draft.linked_devices;
        rows.iter().find(|d| d.device_id == hidden).cloned()
    };
    assert_eq!(row(&bridge), None);
    phone.lock().unwrap().unlisted = true;
    reload(&mut bridge).await;
    let shown = row(&bridge).unwrap();
    assert_eq!(shown.warning, Some(DeviceWarning::Hidden));
    assert_eq!(shown.fingerprint, device_key_number(&tablet.ed25519));
    phone.lock().unwrap().undirected = true;
    reload(&mut bridge).await;
    let warning = row(&bridge).unwrap().warning;
    assert_eq!(warning, Some(DeviceWarning::HiddenGone));
    // The user was told once for each new warning, not with every list.
    assert_eq!(toasts(&bridge, "Check your devices"), 2);

    // The server makes up a device with the ID of that row: it is not shown, and
    // the revocation below still goes to the tablet.
    phone.lock().unwrap().fake = Some(DeviceInfo {
        device_id: hidden.clone(),
        kind: "web".to_owned(),
        ed25519_public: new_phone(&principal).ed25519,
        ..Default::default()
    });
    reload(&mut bridge).await;
    let rows = &bridge.ui_state().settings_draft.linked_devices;
    let same: Vec<_> = rows.iter().filter(|d| d.device_id == hidden).collect();
    assert!(same.len() == 1 && same[0].warning == Some(DeviceWarning::HiddenGone));
    assert_eq!(toasts(&bridge, "Linked devices"), 1);
    assert_eq!(toasts(&bridge, "Check your devices"), 2);

    // Nor after a restart, which keeps only the settings, until a week is over.
    let days_later = |bridge: &ClientUiBridge, days: i64| {
        let change = |s: &mut Settings| {
            let times = s.told_device_warnings.values_mut();
            times.for_each(|at| *at -= days * 86_400);
        };
        bridge.app().update_settings(change).unwrap();
    };
    days_later(&bridge, 6);
    reload(&mut bridge).await;
    assert_eq!(toasts(&bridge, "Check your devices"), 2);
    days_later(&bridge, 1);
    reload(&mut bridge).await;
    reload(&mut bridge).await;
    assert_eq!(toasts(&bridge, "Check your devices"), 3);

    // Its revocation is signed over the keys it was confirmed with.
    bridge.dispatch_ui_action(UiAction::RevokeDevice(hidden.clone()));
    wait_for(&mut bridge, "the revocation of the hidden tablet", |b| {
        toasts(b, "Device revocation failed") == 1 && row(b).is_none()
    })
    .await;
    let revocation = phone.lock().unwrap().revocations.pop().unwrap();
    assert_eq!(revocation.device_id, "tablet");
    let transcript = device_revocation_transcript(
        &principal,
        "desktop",
        "tablet",
        &tablet.ed25519,
        &tablet.x25519,
        revocation.revoked_at,
        DEVICE_REVOCATION_REASON_USER,
    );
    verify_challenge(&own_public, &transcript, &revocation.signature).unwrap();

    server.abort();
    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
