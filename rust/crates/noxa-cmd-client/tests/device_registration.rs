//! Secure messaging and voice need the id of this device, which a server that
//! does not know the device yet gives only on request.
#![forbid(unsafe_code)]

mod real_server;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_auth::{generate_identity_key_pair, sign_challenge, verify_challenge};
use noxa_client::e2ee::device_key_number;
use noxa_client::identity::Identity;
use noxa_client::ratchet::ratchet_binding_for;
use noxa_client::runtime::{dial_pinned_tcp, read_frame_async, write_frame_async};
use noxa_client::tofu::KnownServers;
use noxa_netproto::{
    DEVICE_ACTION_LINK_CLAIM, DEVICE_ACTION_LINK_STATUS, DeviceRequest, DeviceResult,
    LINK_STATE_APPROVED, LINK_STATE_CLAIMED, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_ERROR,
    decode, device_approval_transcript, device_key_claim_transcript,
    device_link_binding_transcript, encode,
};
use noxa_ui::{DeviceLinkAction, DeviceLinkStep, UiAction};
use real_server::{Client, LONG, World, login, secure, until};

/// The server answers "no" to every new device while this trigger exists.
const BREAK: &str = "CREATE FUNCTION no_device() RETURNS trigger LANGUAGE plpgsql AS
    $$ BEGIN RAISE EXCEPTION 'broken for a test'; END $$;
    CREATE TRIGGER no_device BEFORE INSERT ON user_devices
    FOR EACH ROW EXECUTE FUNCTION no_device()";
const REPAIR: &str = "DROP TRIGGER no_device ON user_devices";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_identity_is_ready_for_secure_messages_after_its_first_login() {
    let Some(mut world) = World::new().await else {
        return;
    };
    let logins = |world: &World| world.server.log().matches("client authenticated").count();

    let mut clients = vec![world.client("ada", "Ada")];
    login(&world.server, &mut clients, 0).await;
    secure(&world.server, &mut clients, 0).await;
    assert_eq!(logins(&world), 1);
    let ada = clients[0].cm().session_snapshot().device_id;

    // The first attempts fail: the client asks again, without another login.
    let sql = world.store.pool().get().await.unwrap();
    sql.batch_execute(BREAK).await.unwrap();
    clients.push(world.client("ben", "Ben"));
    login(&world.server, &mut clients, 1).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let ben = clients[1].cm();
    assert!(ben.session_snapshot().device_id.is_empty());
    sql.batch_execute(REPAIR).await.unwrap();
    drop(sql);
    secure(&world.server, &mut clients, 1).await;
    assert_eq!(logins(&world), 2);

    // The same device again after a lost connection.
    world.server.stop();
    until("both notice it", &world.server, &mut clients, |all| {
        let tab = |c: &Client| c.bridge.ui_state().active_server().unwrap().connected;
        !all.iter().any(tab)
    })
    .await;
    world.server.start().await;
    until("both are back", &world.server, &mut clients, |all| {
        let tab = |c: &Client| c.bridge.ui_state().active_server().unwrap().connected;
        all.iter().all(tab)
    })
    .await;
    secure(&world.server, &mut clients, 0).await;
    secure(&world.server, &mut clients, 1).await;
    assert_eq!(clients[0].cm().session_snapshot().device_id, ada);

    // A second device of the same account has its own id.
    let second = world.client("ada-second", "Ada");
    world.approve_second_device(ada.clone(), "ada-second").await;
    clients.push(second);
    login(&world.server, &mut clients, 2).await;
    secure(&world.server, &mut clients, 2).await;
    assert_ne!(clients[2].cm().session_snapshot().device_id, ada);
}

/// One request of a browser that has not signed in, on its own connection, and
/// the certificate of the server as the browser saw it.
async fn ask(world: &World, request: &DeviceRequest) -> (DeviceResult, String) {
    let address = world.server.address();
    let servers = Arc::new(KnownServers::load_at(world.dir.join("phone_servers.json")));
    let dialed = dial_pinned_tcp(address, Some(servers), address, LONG).await;
    let mut io = dialed.stream.expect("a connection").stream;
    let frame = encode(MSG_DEVICE_REQUEST, request).unwrap();
    write_frame_async(&mut io, &frame).await.unwrap();
    loop {
        let frame = read_frame_async(&mut io).await.unwrap();
        let text = String::from_utf8_lossy(&frame.payload);
        assert_ne!(frame.msg_type, MSG_ERROR.0, "{text}");
        if frame.msg_type == MSG_DEVICE_RESULT.0 {
            return (decode(Some(&frame)).unwrap(), dialed.fingerprint);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_is_linked_with_the_code_that_the_window_shows() {
    let Some(mut world) = World::new().await else {
        return;
    };
    world.server.stop();
    world.server.with_web_app();
    world.server.start().await;
    let mut clients = vec![world.client("ada", "Ada")];
    login(&world.server, &mut clients, 0).await;
    secure(&world.server, &mut clients, 0).await;
    let step = |c: &[Client]| c[0].bridge.ui_state().device_link.step.clone();
    let act = |c: &mut [Client], action| {
        c[0].bridge.dispatch_ui_action(UiAction::DeviceLink(action));
    };

    act(&mut clients, DeviceLinkAction::Open);
    until("the code", &world.server, &mut clients, |c| {
        matches!(step(c), DeviceLinkStep::Waiting(_))
    })
    .await;
    let DeviceLinkStep::Waiting(offer) = step(&clients) else {
        unreachable!()
    };
    assert!(offer.other_host.is_some(), "the web app has another host");

    let (ed25519, private) = generate_identity_key_pair().unwrap();
    let keys = Identity::generate("phone").unwrap();
    let x25519 = STANDARD.encode(keys.x25519_public().unwrap());
    let code = offer.code.replace('-', "");
    let proof = device_key_claim_transcript(&format!("code:{code}"), &ed25519, &x25519);
    let claim = DeviceRequest {
        action: DEVICE_ACTION_LINK_CLAIM.to_owned(),
        code,
        ed25519_public_key: ed25519.clone(),
        x25519_public_key: x25519.clone(),
        platform: "Phone".to_owned(),
        signature: sign_challenge(&private, &proof).unwrap().to_vec(),
        ..DeviceRequest::default()
    };
    let (claimed, _) = ask(&world, &claim).await;
    assert_eq!(claimed.state, LINK_STATE_CLAIMED);

    // The window shows the number that the phone calculates from its own key.
    let number = device_key_number(&ed25519);
    until(
        "the number",
        &world.server,
        &mut clients,
        |c| matches!(step(c), DeviceLinkStep::Claimed { number: shown, .. } if shown == number),
    )
    .await;
    act(&mut clients, DeviceLinkAction::Approve(number.clone()));
    until("the approval", &world.server, &mut clients, |c| {
        step(c) == DeviceLinkStep::Approved("Phone".to_owned())
    })
    .await;

    // The phone learns of it, with the certificate that this desktop knows.
    let status = DeviceRequest {
        action: DEVICE_ACTION_LINK_STATUS.to_owned(),
        link_id: claimed.link_id,
        ed25519_public_key: ed25519.clone(),
        ..DeviceRequest::default()
    };
    let (decided, certificate) = ask(&world, &status).await;
    assert_eq!(decided.state, LINK_STATE_APPROVED);
    let binding = ratchet_binding_for(&certificate, "").unwrap();
    assert_eq!(decided.server_binding, binding);
    let cm = clients[0].cm();
    let (own, device) = (cm.identity().unwrap(), cm.session_snapshot().device_id);
    let ada = &world.ada.0;
    let bound = device_link_binding_transcript(ada, &device, &ed25519, &x25519, &binding);
    verify_challenge(&own.public_key, &bound, &decided.binding_signature).unwrap();

    // The server keeps the approval that proves the phone to everybody else.
    let devices = world.store.list_devices(ada, false).await.unwrap();
    let phone = devices.iter().find(|d| d.ed25519_public == ed25519);
    let approval = device_approval_transcript(ada, &device, &ed25519, &x25519);
    let signature = &phone.expect("the phone").approval_signature;
    verify_challenge(&own.public_key, &approval, signature).unwrap();
}
