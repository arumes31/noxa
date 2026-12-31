//! Secure messaging and voice need the id of this device, which a server that
//! does not know the device yet gives only on request.
#![forbid(unsafe_code)]

mod real_server;

use std::time::Duration;

use real_server::{Client, World, login, secure, until};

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
