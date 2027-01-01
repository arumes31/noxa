//! Private messages and voice keys with the current protocol, through the real
//! server.
#![forbid(unsafe_code)]

mod real_server;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_client::e2ee::{
    DmHistoryStore, MEDIA_KEY_CONTROL_KIND, MediaControlScope, MediaKeyEvent,
    MediaKeyFailureLimiter, MediaKeyRequest, media_key_event_from_control,
    ratchet_body_disappearing, send_media_key_with,
};
use noxa_client::ratchet::{
    RatchetIntent, RatchetSessionManager, new_client_msg_id, ratchet_chat_body_with,
};
use noxa_ui::{DialogState, UiAction};
use real_server::{Client, LONG, Server, World, login, secure, started, until};

/// Sends and waits until everyone listed shows the text exactly once.
async fn exchange(server: &Server, clients: &mut [Client], from: usize, peer: &str, text: &str) {
    clients[from].send(peer, text);
    until(text, server, clients, |all| {
        all.iter()
            .all(|c| c.texts().iter().filter(|t| **t == text).count() == 1)
    })
    .await;
}

fn key_request(principal: &str, device: &str) -> MediaKeyRequest {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    MediaKeyRequest {
        logical_id: new_client_msg_id(),
        principal: principal.to_owned(),
        device: device.to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: MediaControlScope {
            scope_type: "channel-media".to_owned(),
            id: "1".to_owned(),
        },
        epoch: 7,
        expires_at: now.as_secs() as i64 + 120,
        data: br#"{"key":"test"}"#.to_vec(),
    }
}

fn send_key(ratchet: &RatchetSessionManager, request: &MediaKeyRequest) {
    // Match the media engine's first retry on temporary unavailability.
    // Reuse the logical ID so an uncertain response cannot duplicate delivery.
    let send = || {
        send_media_key_with(
            request,
            &MediaKeyFailureLimiter::new(),
            Instant::now(),
            |_| Ok(()),
            |intent| ratchet.send_ratchet_control(intent),
        )
    };
    let (result, sent) = match send() {
        (result, Err(_)) if result.code == "unavailable" => {
            std::thread::sleep(Duration::from_secs(10));
            send()
        }
        outcome => outcome,
    };
    sent.unwrap_or_else(|err| panic!("media key: {err} {result:?}"));
}

/// Media keys travel over the same requests.
async fn media_key(from: &Client, to: &Client, principal: &str) {
    let heard: Arc<Mutex<Vec<MediaKeyEvent>>> = Arc::default();
    let store = Arc::clone(&heard);
    to.ratchet()
        .await
        .on_ratchet_control(Arc::new(move |control| {
            let event = media_key_event_from_control(&control);
            store.lock().unwrap().extend(event);
        }));
    let device = to.cm().session_snapshot().device_id;
    let request = key_request(principal, &device);
    let ratchet = from.ratchet().await;
    tokio::task::spawn_blocking(move || send_key(&ratchet, &request))
        .await
        .unwrap();
    let end = Instant::now() + LONG;
    while heard.lock().unwrap().is_empty() {
        assert!(Instant::now() < end, "the media key did not arrive");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let heard = heard.lock().unwrap();
    assert_eq!(
        heard[0].sender_device,
        from.cm().session_snapshot().device_id
    );
    assert_eq!((heard.len(), heard[0].epoch), (1, 7));
    assert_eq!(heard[0].data.as_ref().unwrap().get(), r#"{"key":"test"}"#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_messages_reach_the_other_side_through_the_real_server() {
    let Some(world) = World::new().await else {
        return;
    };
    // Two identities the server has never seen.
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    clients[0].open(&world.ben.0);
    clients[1].open(&world.ada.0);

    // Both directions, twice: a first message sets up the session, the next uses it.
    exchange(&world.server, &mut clients, 0, &world.ben.0, "one from Ada").await;
    exchange(&world.server, &mut clients, 1, &world.ada.0, "one from Ben").await;
    exchange(&world.server, &mut clients, 0, &world.ben.0, "two from Ada").await;
    exchange(&world.server, &mut clients, 1, &world.ada.0, "two from Ben").await;
    media_key(&clients[0], &clients[1], &world.ben.0).await;
    media_key(&clients[1], &clients[0], &world.ada.0).await;

    // The server keeps no text, as text or as bytes, in any table.
    let database_client = world.store.pool().get().await.unwrap();
    let tables = database_client
        .query(
            "SELECT format('%I', tablename) FROM pg_tables WHERE schemaname = 'public'",
            &[],
        )
        .await
        .unwrap();
    for table in tables {
        let table: String = table.get(0);
        let mut found = format!("SELECT count(*) FROM {table} t WHERE false");
        for text in ["from Ada", "from Ben"] {
            let bytes: String = text.bytes().map(|b| format!("{b:02x}")).collect();
            found += &format!(" OR t::text LIKE '%{text}%' OR t::text LIKE '%{bytes}%'");
        }
        let found: i64 = database_client.query_one(&found, &[]).await.unwrap().get(0);
        assert_eq!(found, 0, "{table} has the text of a private message");
    }
    drop(database_client);

    // Restart one side: what was read is still there and the session goes on.
    let ben_client = clients.pop().unwrap();
    ben_client.hooks.close_all();
    drop(ben_client);
    clients.push(world.client("ben", "Ben"));
    login(&world.server, &mut clients, 1).await;
    secure(&world.server, &mut clients, 1).await;
    clients[1].open(&world.ada.0);
    until("the history is back", &world.server, &mut clients, |all| {
        let texts = all[1].texts();
        [
            "one from Ada",
            "one from Ben",
            "two from Ada",
            "two from Ben",
        ]
        .iter()
        .all(|t| texts.iter().filter(|shown| *shown == t).count() == 1)
    })
    .await;
    exchange(
        &world.server,
        &mut clients,
        0,
        &world.ben.0,
        "after the restart, Ada",
    )
    .await;
    exchange(
        &world.server,
        &mut clients,
        1,
        &world.ada.0,
        "after the restart, Ben",
    )
    .await;

    media_key(&clients[0], &clients[1], &world.ben.0).await;
    media_key(&clients[1], &clients[0], &world.ada.0).await;

    // A second device of Ada, approved by the first one. A linked phone leaves
    // the account's key alone; this test has none and puts the key back.
    clients.push(world.client("ada-second", "Ada"));
    let first = clients[0].cm().session_snapshot().device_id;
    world.approve_second_device(first, "ada-second").await;
    let sql = world.store.pool().get().await.unwrap();
    let get = "SELECT e2e_public_key FROM users WHERE id = $1";
    let set = "UPDATE users SET e2e_public_key = $1 WHERE id = $2";
    let id = world.ada.1;
    let key: String = sql.query_one(get, &[&id]).await.unwrap().get(0);
    login(&world.server, &mut clients, 2).await;
    secure(&world.server, &mut clients, 2).await;
    let other: String = sql.query_one(get, &[&id]).await.unwrap().get(0);
    assert_ne!(key, other);
    sql.execute(set, &[&key, &id]).await.unwrap();
    clients[2].open(&world.ben.0);
    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    exchange(&world.server, &mut clients, 1, &ada, "to both devices").await;
    media_key(&clients[1], &clients[2], &ada).await;

    // The first device still sends. The second cannot prove that it belongs to
    // the account key, which is not its own, so it sends nothing.
    clients[0].send(&ben, "from the first");
    clients[2].send(&ben, "from the second");
    until(
        "one sent, one refused",
        &world.server,
        &mut clients,
        |all| {
            let refused = &all[2].bridge.ui_state().toasts;
            all[..2]
                .iter()
                .all(|c| c.texts().contains(&"from the first"))
                && refused.iter().any(|t| t.body.contains("untrusted_device"))
        },
    )
    .await;
    assert!(!clients[1].texts().contains(&"from the second"));

    // The account gets another key. Ben trusts the old one: nothing is sent.
    sql.execute(set, &[&other, &id]).await.unwrap();
    drop(sql);
    clients[1] = world.client("ben", "Ben");
    login(&world.server, &mut clients, 1).await;
    secure(&world.server, &mut clients, 1).await;
    clients[1].open(&ada);
    clients[1].send(&ada, "to a changed key");
    until(
        "the changed key is refused",
        &world.server,
        &mut clients,
        |all| {
            let toasts = &all[1].bridge.ui_state().toasts;
            toasts.iter().any(|t| t.body.contains("identity_changed"))
        },
    )
    .await;
    assert!(!clients[0].texts().contains(&"to a changed key"));
    assert!(!clients[2].texts().contains(&"to a changed key"));
}

/// Ben deletes the history while the server is not connected. At the next
/// connection its archive must not bring the messages back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_deleted_without_the_server_stays_deleted() {
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    clients[0].open(&ben);
    clients[1].open(&ada);
    exchange(&world.server, &mut clients, 0, &ben, "old from Ada").await;
    exchange(&world.server, &mut clients, 1, &ada, "old from Ben").await;

    let gone = clients.pop().unwrap();
    let folder = world.dir.join("ben").join("dmhistory");
    let identity = gone.cm().identity().unwrap();
    let fence = Arc::clone(gone.bridge.app().deletion_fence());
    gone.hooks.close_all();
    drop(gone);
    let log = DmHistoryStore::for_identity(folder, &identity, fence).unwrap();
    let bodies = || -> Vec<String> {
        let log = log.load(&ada).unwrap();
        log.messages.into_iter().map(|m| m.body).collect()
    };
    assert_eq!(bodies(), ["old from Ada", "old from Ben"]);
    log.clear_locked(&Mutex::new(()), &ada).unwrap();
    // The clock was an hour ahead. Ben's own later messages are kept anyway.
    let mut wrong = log.load(&ada).unwrap();
    wrong.cleared_at += 3600.0;
    log.save(wrong).unwrap();

    clients.push(world.client("ben", "Ben"));
    login(&world.server, &mut clients, 1).await;
    secure(&world.server, &mut clients, 1).await;
    clients[1].open(&ada);
    exchange(&world.server, &mut clients, 0, &ben, "new from Ada").await;
    exchange(&world.server, &mut clients, 1, &ada, "new from Ben").await;
    assert_eq!(clients[1].texts(), ["new from Ada", "new from Ben"]);
    assert_eq!(bodies(), ["new from Ada", "new from Ben"]);

    // The text also leaves the archive.
    let consumer = started(&world.server, &mut clients, 1).await;
    let end = Instant::now() + LONG;
    loop {
        let reader = Arc::clone(&consumer);
        let records = tokio::task::spawn_blocking(move || reader.history().unwrap());
        let records = records.await.unwrap();
        let text = |r: &noxa_client::ratchet::RatchetRecord| {
            String::from_utf8_lossy(&r.body).contains("old from")
        };
        if !records.iter().any(text) {
            break;
        }
        assert!(Instant::now() < end, "the archive keeps the deleted text");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The time to live of the message `text` in the archive of `client`.
async fn ttl_of(server: &Server, clients: &mut [Client], i: usize, text: &str) -> i64 {
    let consumer = started(server, clients, i).await;
    let records = tokio::task::spawn_blocking(move || consumer.history().unwrap())
        .await
        .unwrap();
    let quoted = format!("\"{text}\"");
    let record = records
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains(&quoted))
        .unwrap_or_else(|| panic!("{text} is not in the archive"));
    ratchet_body_disappearing(&record.body).0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_messages_carry_the_timer_of_the_chat() {
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    clients[0].open(&ben);
    clients[1].open(&ada);
    exchange(&world.server, &mut clients, 0, &ben, "before").await;
    assert_eq!(ttl_of(&world.server, &mut clients, 1, "before").await, 0);

    // Ben turns the timer on: it counts for the messages of both.
    clients[1].bridge.dispatch_ui_action(UiAction::SetDmTimer {
        peer: ada.clone(),
        seconds: 300,
    });
    clients[1].send(&ada, "while pending");
    let draft = clients[1].bridge.ui_state().active_server().unwrap();
    assert_eq!(draft.composer_text, "while pending");
    assert!(draft.send_error.is_some());
    until("the timer", &world.server, &mut clients, |all| {
        all.iter().all(|c| {
            c.bridge
                .ui_state()
                .active_server()
                .and_then(|s| s.active_dm())
                .is_some_and(|dm| dm.disappearing_ttl_secs == Some(300))
        })
    })
    .await;
    exchange(&world.server, &mut clients, 0, &ben, "timed from Ada").await;
    exchange(&world.server, &mut clients, 1, &ada, "timed from Ben").await;
    for i in 0..2 {
        for text in ["timed from Ada", "timed from Ben"] {
            assert_eq!(ttl_of(&world.server, &mut clients, i, text).await, 300);
        }
    }

    // Ada cannot read the log of this chat: the text stays with Ada.
    let (identity, fence) = (
        clients[0].cm().identity().unwrap(),
        Arc::clone(clients[0].bridge.app().deletion_fence()),
    );
    let folder = world.dir.join("ada").join("dmhistory");
    let log = DmHistoryStore::for_identity(&folder, &identity, fence).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(log.path(&ben), b"damaged").unwrap();
    clients[0].send(&ben, "must not leave");
    until(
        "the message is refused",
        &world.server,
        &mut clients,
        |all| {
            let toasts = &all[0].bridge.ui_state().toasts;
            toasts.iter().any(|t| t.body.contains("could not be read"))
        },
    )
    .await;
    exchange(&world.server, &mut clients, 1, &ada, "after").await;
    assert!(!clients[1].texts().contains(&"must not leave"));
}

/// Ben deletes the history with the button. Its text leaves the screen, the local
/// log and the archive, and does not come back at the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_delete_button_also_erases_the_archive() {
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    clients[0].open(&ben);
    clients[1].open(&ada);
    exchange(&world.server, &mut clients, 0, &ben, "old from Ada").await;
    exchange(&world.server, &mut clients, 1, &ada, "old from Ben").await;
    let consumer = started(&world.server, &mut clients, 1).await;

    let bridge = &mut clients[1].bridge;
    bridge.dispatch_ui_action(UiAction::ClearDmHistory(ada.clone()));
    let DialogState::Confirm(question) = bridge.ui_state().dialog.clone() else {
        panic!("no question");
    };
    bridge.dispatch_ui_action(UiAction::ConfirmDialogResult {
        id: question.id,
        confirmed: true,
    });
    until("the chat is empty", &world.server, &mut clients, |all| {
        all[1].texts().is_empty()
    })
    .await;
    let end = Instant::now() + LONG;
    loop {
        let reader = Arc::clone(&consumer);
        let records = tokio::task::spawn_blocking(move || reader.history().unwrap());
        let records = records.await.unwrap();
        let text = |r: &noxa_client::ratchet::RatchetRecord| {
            String::from_utf8_lossy(&r.body).contains("old from")
        };
        if !records.iter().any(text) {
            break;
        }
        assert!(Instant::now() < end, "the archive keeps the deleted text");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(consumer);

    let gone = clients.pop().unwrap();
    gone.hooks.close_all();
    drop(gone);
    clients.push(world.client("ben", "Ben"));
    login(&world.server, &mut clients, 1).await;
    secure(&world.server, &mut clients, 1).await;
    clients[1].open(&ada);
    exchange(&world.server, &mut clients, 0, &ben, "new from Ada").await;
    assert_eq!(clients[1].texts(), ["new from Ada"]);
    let stored = clients[1].bridge.app().dm_history_load(&ada).unwrap();
    let stored: Vec<&str> = stored.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(stored, ["new from Ada"]);
    // Only this computer was cleared.
    assert!(clients[0].texts().contains(&"old from Ada"));
}

/// A message with a timer goes on both sides: from the screen, the local log and
/// the archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disappearing_message_leaves_no_text_on_either_side() {
    const GONE: &str = "This message disappeared";
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    let (ada, ben) = (world.ada.0.clone(), world.ben.0.clone());
    clients[0].open(&ben);
    clients[1].open(&ada);
    exchange(&world.server, &mut clients, 0, &ben, "this stays").await;
    let consumers = [
        started(&world.server, &mut clients, 0).await,
        started(&world.server, &mut clients, 1).await,
    ];

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let intent = RatchetIntent {
        logical_id: new_client_msg_id(),
        scope: "direct".to_owned(),
        peer: ben.clone(),
        purpose: "chat".to_owned(),
        body: ratchet_chat_body_with("short-lived", now.as_secs_f64(), 2, None),
        ..Default::default()
    };
    let sender = Arc::clone(&consumers[0]);
    tokio::task::spawn_blocking(move || sender.send(intent).unwrap())
        .await
        .unwrap();
    // Ben's window has no focus yet, so Ben's copy waits.
    until("gone at Ada", &world.server, &mut clients, |all| {
        all[0].texts() == ["this stays", GONE] && all[1].texts() == ["this stays", "short-lived"]
    })
    .await;
    let window = egui::Context::default();
    let focused = egui::RawInput {
        focused: true,
        ..Default::default()
    };
    window.run_ui(focused, |_| {}).textures_delta.clear();
    clients[1].bridge.attach_repaint_context(window);
    until("gone at Ben", &world.server, &mut clients, |all| {
        all[1].texts() == ["this stays", GONE]
    })
    .await;

    for (i, (folder, peer)) in [("ada", &ben), ("ben", &ada)].into_iter().enumerate() {
        let store = DmHistoryStore::for_identity(
            world.dir.join(folder).join("dmhistory"),
            &clients[i].cm().identity().unwrap(),
            Arc::clone(clients[i].bridge.app().deletion_fence()),
        )
        .unwrap();
        let log = store.load(peer).unwrap();
        let bodies: Vec<&str> = log.messages.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["this stays", ""], "{folder}");
        let end = Instant::now() + LONG;
        loop {
            let reader = Arc::clone(&consumers[i]);
            let records = tokio::task::spawn_blocking(move || reader.history().unwrap());
            let records = records.await.unwrap();
            let text = |text: &str| {
                let has = |body: &[u8]| String::from_utf8_lossy(body).contains(text);
                records.iter().any(|r| has(&r.body))
            };
            assert!(text("this stays"), "{folder}");
            if !text("short-lived") {
                break;
            }
            assert!(Instant::now() < end, "{folder}: the archive keeps the text");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Eight people join a voice channel: everybody sends everybody a key at once.
/// Private messages of the same time wait for none of that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_messages_get_through_while_eight_people_join_voice() {
    const PEOPLE: [&str; 8] = ["Ada", "Ben", "Cleo", "Dan", "Eve", "Finn", "Gina", "Hugo"];
    let Some(world) = World::with_people(&PEOPLE).await else {
        return;
    };
    let mut clients = Vec::new();
    for (i, name) in PEOPLE.into_iter().enumerate() {
        clients.push(world.client(name, name));
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    let people: Vec<(String, String)> = clients
        .iter()
        .map(|c| c.cm().session_snapshot())
        .map(|s| (s.unique_id, s.device_id))
        .collect();
    clients[0].open(&world.ben.0);
    clients[1].open(&world.ada.0);
    exchange(&world.server, &mut clients[..2], 0, &world.ben.0, "before").await;

    let mut joins = Vec::new();
    for (i, client) in clients.iter().enumerate() {
        let ratchet = client.ratchet().await;
        let mut others = people.clone();
        others.remove(i);
        joins.push(tokio::task::spawn_blocking(move || {
            // As often as a channel needs new keys while everybody arrives.
            for _ in 0..3 {
                for (principal, device) in &others {
                    send_key(&ratchet, &key_request(principal, device));
                }
            }
        }));
    }
    let mut worst = Duration::ZERO;
    let mut during = 0;
    while !joins.iter().all(tokio::task::JoinHandle::is_finished) {
        let (from, to) = [(0, &world.ben.0), (1, &world.ada.0)][during % 2];
        let start = Instant::now();
        let text = format!("during {during}");
        exchange(&world.server, &mut clients[..2], from, to, &text).await;
        worst = worst.max(start.elapsed());
        during += 1;
    }
    for join in joins {
        join.await.unwrap();
    }
    println!("{during} messages meanwhile, the slowest took {worst:?}");
    assert!(during > 0);
    for client in &clients[..2] {
        let toasts = &client.bridge.ui_state().toasts;
        let refused = toasts.iter().find(|t| t.body.contains("unavailable"));
        assert!(refused.is_none(), "{refused:?}");
    }
}

/// A device keeps only 40 keys of messages it skipped, so more than that must
/// come nearly in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everything_sent_while_the_other_side_was_away_can_be_read() {
    const COUNT: usize = 60;
    let Some(world) = World::new().await else {
        return;
    };
    let mut clients = vec![world.client("ada", "Ada"), world.client("ben", "Ben")];
    for i in 0..2 {
        login(&world.server, &mut clients, i).await;
        secure(&world.server, &mut clients, i).await;
    }
    clients[0].open(&world.ben.0);
    clients[1].open(&world.ada.0);
    exchange(&world.server, &mut clients, 0, &world.ben.0, "hello").await;

    let ben_client = clients.pop().unwrap();
    ben_client.hooks.close_all();
    drop(ben_client);

    let sql = world.store.pool().get().await.unwrap();
    let waiting = "SELECT count(*) FROM olm_deliveries WHERE state = 'pending'";
    for i in 0..COUNT {
        clients[0].send(&world.ben.0, &format!("while away {i}"));
        let end = Instant::now() + LONG;
        loop {
            let count: i64 = sql.query_one(waiting, &[]).await.unwrap().get(0);
            if count > i as i64 {
                break;
            }
            assert!(Instant::now() < end, "message {i} was not accepted");
            clients[0].bridge.drain_events();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    drop(sql);

    clients.push(world.client("ben", "Ben"));
    login(&world.server, &mut clients, 1).await;
    let consumer = started(&world.server, &mut clients, 1).await;
    let (locked, records) = tokio::task::spawn_blocking(move || {
        let locked = consumer.drain().unwrap();
        (locked, consumer.history().unwrap())
    })
    .await
    .unwrap();
    assert!(locked.is_empty(), "{} cannot be read", locked.len());
    let bodies: Vec<_> = records
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body))
        .collect();
    let missing: Vec<usize> = (0..COUNT)
        .filter(|i| {
            let text = format!("while away {i}\"");
            !bodies.iter().any(|body| body.contains(&text))
        })
        .collect();
    assert!(missing.is_empty(), "missing: {missing:?}");
}
