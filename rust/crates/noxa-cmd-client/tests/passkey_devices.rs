//! After a login this computer confirms the phones that signed in with a
//! passkey of the account, and only those (`approvePasskeyDevices`).
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use noxa_auth::{generate_identity_key_pair, sign_challenge, verify_challenge};
use noxa_client::app::{App, AppConfig};
use noxa_client::identity::{Identity, IdentityManager};
use noxa_client::runtime::{
    ConnCapabilities, ConnConfig, ConnManager, DialedStream, TransportKind, read_frame_async,
    write_frame_async,
};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_netproto::{
    DEVICE_ACTION_ENDORSE, DEVICE_ACTION_LIST, DeviceInfo, DeviceRequest, DeviceResult, DmDevice,
    KeyResponse, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_KEY_REQUEST, MSG_KEY_RESPONSE,
    MessageType, PasskeyCertificate, PasskeyLoginProof, WireEncode as _, decode,
    device_approval_transcript, encode, passkey_device_challenge,
};
use sha2::{Digest as _, Sha256};

fn desktop_device(me: &Identity) -> DmDevice {
    DmDevice {
        device_id: "desktop".to_owned(),
        kind: "desktop".to_owned(),
        ed25519_public: me.public_key.clone(),
        x25519_public: STANDARD.encode(me.x25519_public().unwrap()),
        first_device: true,
        ..DmDevice::default()
    }
}

/// A browser that signed in with a passkey which `me` delegated to `origin`.
/// `change` edits its encryption key before the passkey signs it, `forge` the
/// signature afterwards.
fn phone(
    me: &Identity,
    id: &str,
    origin: &str,
    change: impl Fn(&mut String),
    forge: bool,
) -> DeviceInfo {
    let (passkey, passkey_private) = generate_identity_key_pair().unwrap();
    // The account's key format holds the bare key; WebAuthn wraps it.
    let mut spki = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00".to_vec();
    spki.extend_from_slice(&noxa_auth::load_public_key(&passkey).unwrap()[..]);
    let mut certificate = PasskeyCertificate {
        algorithm: -8,
        principal: me.unique_id().unwrap(),
        issuer: "desktop".to_owned(),
        credential_id: "Y3JlZA".to_owned(),
        public_key: spki,
        rp_id: origin.to_owned(),
        origin: format!("https://{origin}"),
        chain: vec![desktop_device(me)],
        ..PasskeyCertificate::default()
    };
    let transcript = certificate.transcript();
    certificate.signature = sign_challenge(&me.private_key, &transcript)
        .unwrap()
        .to_vec();

    let (ed25519, _) = generate_identity_key_pair().unwrap();
    let keys = Identity::generate("phone").unwrap();
    let mut x25519 = STANDARD.encode(keys.x25519_public().unwrap());
    change(&mut x25519);
    let nonce = vec![0; 32];
    let challenge = passkey_device_challenge(&nonce, &ed25519, &x25519);
    let data = serde_json::json!({
        "type": "webauthn.get",
        "origin": certificate.origin,
        "challenge": URL_SAFE_NO_PAD.encode(challenge),
    })
    .to_string();
    let mut auth = Sha256::digest(origin.as_bytes()).to_vec();
    auth.extend_from_slice(&[5, 0, 0, 0, 1]);
    let signed = [auth.as_slice(), &Sha256::digest(data.as_bytes())].concat();
    let mut signature = sign_challenge(&passkey_private, &signed).unwrap();
    signature[0] ^= u8::from(forge);
    let assertion = serde_json::json!({
        "type": "public-key",
        "rawId": certificate.credential_id,
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&data),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&auth),
            "signature": URL_SAFE_NO_PAD.encode(signature),
        },
    });
    let mut proof = Vec::new();
    PasskeyLoginProof {
        certificate,
        nonce,
        assertion: Some(assertion.to_string().into_bytes()),
    }
    .wire_encode(&mut proof)
    .unwrap();
    DeviceInfo {
        device_id: id.to_owned(),
        kind: "web".to_owned(),
        ed25519_public: ed25519,
        x25519_public: x25519,
        passkey_proof: Some(proof),
        ..DeviceInfo::default()
    }
}

/// Answers for the server; collects the devices this computer confirmed.
async fn serve(
    mut io: tokio::io::DuplexStream,
    me: Identity,
    phones: Vec<DeviceInfo>,
    confirmed: Arc<Mutex<Vec<String>>>,
) {
    let principal = me.unique_id().unwrap();
    while let Ok(frame) = read_frame_async(&mut io).await {
        let kind = MessageType(frame.msg_type);
        let reply = if kind == MSG_KEY_REQUEST {
            let directory = KeyResponse {
                unique_id: principal.clone(),
                devices: vec![desktop_device(&me)],
                ..KeyResponse::default()
            };
            encode(MSG_KEY_RESPONSE, &directory)
        } else if kind == MSG_DEVICE_REQUEST {
            let req = decode::<DeviceRequest>(Some(&frame)).unwrap();
            let mut res = DeviceResult {
                action: req.action.clone(),
                ..DeviceResult::default()
            };
            if req.action == DEVICE_ACTION_LIST {
                res.devices.clone_from(&phones);
            } else if req.action == DEVICE_ACTION_ENDORSE {
                let phone = phones.iter().find(|p| p.device_id == req.device_id);
                let phone = phone.unwrap();
                let keys = (&phone.ed25519_public, &phone.x25519_public);
                let signed = device_approval_transcript(&principal, "desktop", keys.0, keys.1);
                verify_challenge(&me.public_key, &signed, &req.signature).unwrap();
                confirmed.lock().unwrap().push(req.device_id);
                res.device = Some(phone.clone());
            }
            encode(MSG_DEVICE_RESULT, &res)
        } else {
            continue;
        };
        if write_frame_async(&mut io, &reply.unwrap()).await.is_err() {
            return;
        }
    }
}

#[tokio::test]
async fn only_phones_with_a_valid_passkey_proof_are_confirmed_after_the_login() {
    let dir = std::env::temp_dir().join(format!("noxa-passkey-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ids = IdentityManager::new(&dir, "default", "off", None);
    let (me, _) = ids.active_identity().unwrap();
    let hooks = HostE2eeHooks::new(&dir, ids.deletion_fence());
    let app = App::with_config(AppConfig {
        config_dir: Some(dir.clone()),
        settings_path: Some(dir.join("settings.json")),
        identity_manager: Some(ids),
        e2ee_hook: Some(hooks),
        ..AppConfig::default()
    });
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let cm = ConnManager::new(ConnConfig {
        identity: Some(me.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "example.test:9987",
        "cid-1",
        &me.unique_id().unwrap(),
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
        remote_addr: None,
    });
    app.register_tab_with_cm(Arc::clone(&cm), "example.test:9987", "Ada", "", true);

    let other = Identity::generate("other").unwrap();
    let same = |_: &mut String| {};
    // The good one is last, so the others were looked at before it.
    let phones = vec![
        phone(&me, "forged", "example.test", same, true),
        phone(&me, "another-site", "example.org", same, false),
        phone(&other, "another-account", "example.test", same, false),
        phone(
            &me,
            "smuggled-line",
            "example.test",
            |x| x.insert_str(20, "\r\n"),
            false,
        ),
        DeviceInfo {
            passkey_proof: None,
            ..phone(&me, "no-proof", "example.test", same, false)
        },
        phone(&me, "good", "example.test", same, false),
    ];
    let confirmed = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn(serve(server_io, me, phones, Arc::clone(&confirmed)));

    app.notify_authenticated(&cm);
    for _ in 0..500 {
        if !confirmed.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*confirmed.lock().unwrap(), ["good"]);

    // Nothing more once the connection ended.
    cm.close_now();
    app.notify_authenticated(&cm);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*confirmed.lock().unwrap(), ["good"]);
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
