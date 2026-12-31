//! A passkey signs a device in, but never confirms it. A server can have the
//! user's passkey sign a challenge over its own keys, and this computer cannot
//! know what the browser checked. So nothing is signed after the login or when a
//! device signs in, not even with a proof that is valid in itself.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use noxa_auth::{generate_identity_key_pair, sign_challenge};
use noxa_client::app::App;
use noxa_client::identity::{Identity, IdentityManager};
use noxa_client::runtime::{
    ConnCapabilities, ConnConfig, ConnManager, DialedStream, EventSink, TransportKind,
    read_frame_async, write_frame_async,
};
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_netproto::{
    DEVICE_ACTION_ENDORSE, DEVICE_ACTION_LIST, DEVICE_EVENT_LINKED, DeviceEvent, DeviceInfo,
    DeviceRequest, DeviceResult, DmDevice, KeyResponse, MSG_DEVICE_EVENT, MSG_DEVICE_REQUEST,
    MSG_DEVICE_RESULT, MSG_KEY_REQUEST, MSG_KEY_RESPONSE, MessageType, PasskeyCertificate,
    PasskeyLoginProof, WireEncode as _, decode, encode, passkey_device_challenge,
};
use serde_json::Value;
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

/// A browser that signed in with a passkey which `me` delegated to the server.
fn phone(me: &Identity) -> DeviceInfo {
    let origin = "example.test";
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
    let x25519 = STANDARD.encode(keys.x25519_public().unwrap());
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
    let signature = sign_challenge(&passkey_private, &signed).unwrap();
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
        device_id: "phone".to_owned(),
        kind: "web".to_owned(),
        ed25519_public: ed25519,
        x25519_public: x25519,
        passkey_proof: Some(proof),
        ..DeviceInfo::default()
    }
}

/// Hands the events of the connection to its tab.
#[derive(Default)]
struct Relay(Mutex<Option<(Weak<App>, String)>>);

impl EventSink for Relay {
    fn emit(&self, name: &str, payload: Value) {
        if let Some((app, tab_id)) = &*self.0.lock().unwrap() {
            app.upgrade()
                .unwrap()
                .relay_tab_event_from(tab_id, None, name, payload);
        }
    }
}

/// Answers for the server, tells about the new phone and collects what this
/// computer signs.
async fn serve(
    mut io: tokio::io::DuplexStream,
    me: Identity,
    phone: DeviceInfo,
    signed: Arc<Mutex<Vec<String>>>,
) {
    let linked = DeviceEvent {
        event: DEVICE_EVENT_LINKED.to_owned(),
        device: Some(phone.clone()),
        ..DeviceEvent::default()
    };
    let linked = encode(MSG_DEVICE_EVENT, &linked).unwrap();
    write_frame_async(&mut io, &linked).await.unwrap();
    while let Ok(frame) = read_frame_async(&mut io).await {
        let kind = MessageType(frame.msg_type);
        let reply = if kind == MSG_KEY_REQUEST {
            let directory = KeyResponse {
                unique_id: me.unique_id().unwrap(),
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
                res.devices = vec![phone.clone()];
            } else if req.action == DEVICE_ACTION_ENDORSE {
                signed.lock().unwrap().push(req.device_id);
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
async fn a_passkey_never_confirms_a_device() {
    let dir = std::env::temp_dir().join(format!("noxa-passkey-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ids = IdentityManager::new(&dir, "default", "off", None);
    let (me, _) = ids.active_identity().unwrap();
    let hooks = HostE2eeHooks::new(&dir, ids.deletion_fence());
    let mut cfg = BridgeConfig::with_host(
        Arc::new(HeadlessWindowHost::default()) as Arc<dyn DesktopWindowHost>
    )
    .with_e2ee_hooks(hooks);
    cfg.app_config.config_dir = Some(dir.clone());
    cfg.app_config.identity_manager = Some(ids);
    let mut bridge = ClientUiBridge::new(cfg);
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let sink = Arc::new(Relay::default());
    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-1".to_owned(),
        sink: Some(sink.clone()),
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
    let app = Arc::clone(bridge.app());
    let tab_id = app.register_tab_with_cm(Arc::clone(&cm), "example.test:9987", "Ada", "", true);
    *sink.0.lock().unwrap() = Some((Arc::downgrade(&app), tab_id));
    cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::TcpTls,
        remote_addr: None,
    });
    let signed = Arc::new(Mutex::new(Vec::new()));
    let phone = phone(&me);
    let server = tokio::spawn(serve(server_io, me, phone, Arc::clone(&signed)));

    app.notify_authenticated(&cm);
    let told = |bridge: &ClientUiBridge| {
        let toasts = &bridge.ui_state().toasts;
        toasts.iter().filter(|t| t.title == "New device").count()
    };
    for _ in 0..500 {
        bridge.drain_events();
        if told(&bridge) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(told(&bridge), 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(*signed.lock().unwrap(), Vec::<String>::new());
    cm.close_now();
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
