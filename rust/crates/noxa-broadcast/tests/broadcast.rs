use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_broadcast::{
    Broadcaster, CLIENT_BUFFER_BYTES, CLIENT_BUFFER_SIZE, Error, Observers, build_snapshot,
};
use noxa_state::{Channel, Client, Manager};

#[tokio::test]
async fn register_broadcast_event_tap_and_close() {
    let sm = Arc::new(Manager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "general".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        name: "other".into(),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "c1".into(),
        unique_id: "u1".into(),
        nickname: "Alice".into(),
        ..Client::default()
    });
    sm.add_client(Client {
        client_id: "c2".into(),
        unique_id: "u2".into(),
        nickname: "Bob".into(),
        ..Client::default()
    });
    sm.move_client("c1", 1).unwrap();
    sm.move_client("c2", 2).unwrap();

    let backlogs = Arc::new(Mutex::new(Vec::new()));
    let b = Broadcaster::new(
        Some(Arc::clone(&sm)),
        Observers {
            observe_client_backlog: Some({
                let backlogs = Arc::clone(&backlogs);
                Arc::new(move |d| backlogs.lock().unwrap().push(d))
            }),
        },
    );

    let tapped = Arc::new(Mutex::new(Vec::new()));
    b.set_event_tap(Some({
        let tapped = Arc::clone(&tapped);
        Arc::new(move |ev, payload| {
            tapped
                .lock()
                .unwrap()
                .push((ev.to_owned(), String::from_utf8_lossy(payload).into_owned()));
        })
    }));

    assert_eq!(b.client_count(), 0);
    let mut rx = b.register("c1").unwrap();
    let mut rx2 = b.register("c2").unwrap();
    assert_eq!(b.client_count(), 2);
    assert_eq!(b.register("c1").unwrap_err(), Error::AlreadyRegistered);
    assert_eq!(
        b.broadcast_to_client("missing", b"{}"),
        Err(Error::NotRegistered)
    );

    // Channel-scoped broadcast reaches only channel 1.
    b.broadcast_to_channel(1, b"hello");
    assert_eq!(*rx.recv().await.unwrap(), *b"hello");
    assert!(rx2.try_recv().is_err());

    // Event envelope compacts whitespace and HTML-escapes like Go's encoding/json.
    b.broadcast_event("ping", br#"{ "tag" : "<a>&b" }"#);
    let ev = rx.recv().await.unwrap();
    assert_eq!(
        String::from_utf8(ev.to_vec()).unwrap(),
        r#"{"type":"ping","data":{"tag":"\u003ca\u003e\u0026b"}}"#
    );
    assert_eq!(
        String::from_utf8(rx2.recv().await.unwrap().to_vec()).unwrap(),
        r#"{"type":"ping","data":{"tag":"\u003ca\u003e\u0026b"}}"#
    );
    // Empty payload marshals as null, matching Go's json.RawMessage(nil).
    b.broadcast_event("empty", b"");
    assert_eq!(
        String::from_utf8(rx.recv().await.unwrap().to_vec()).unwrap(),
        r#"{"type":"empty","data":null}"#
    );
    let _ = rx2.recv().await.unwrap();

    assert_eq!(tapped.lock().unwrap().len(), 2);
    assert_eq!(b.stats().delivered, 5);
    assert!(!backlogs.lock().unwrap().is_empty());

    b.unregister("c2");
    assert_eq!(b.client_count(), 1);
    assert!(rx2.recv().await.is_none());

    b.close();
    b.close();
    assert_eq!(b.client_count(), 0);
    assert_eq!(b.register("c3").unwrap_err(), Error::Closed);
    assert_eq!(b.broadcast_to_client("c1", b"{}"), Err(Error::Closed));
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn telemetry_observers_run_after_locks_and_report_full_depth() {
    let b_slot: Arc<Mutex<Option<Broadcaster>>> = Arc::new(Mutex::new(None));
    let depths = Arc::new(Mutex::new(Vec::new()));
    let b = Broadcaster::new(
        None,
        Observers {
            observe_client_backlog: Some({
                let b_slot = Arc::clone(&b_slot);
                let depths = Arc::clone(&depths);
                Arc::new(move |d| {
                    depths.lock().unwrap().push(d);
                    if d == CLIENT_BUFFER_SIZE {
                        // Re-entering Broadcaster must not deadlock.
                        let _ = b_slot.lock().unwrap().as_ref().unwrap().client_count();
                    }
                })
            }),
        },
    );
    *b_slot.lock().unwrap() = Some(b.clone());

    let _rx = b.register("c1").unwrap();
    for _ in 0..CLIENT_BUFFER_SIZE {
        b.broadcast_to_client("c1", b"m").unwrap();
    }
    assert_eq!(
        b.broadcast_to_client("c1", b"drop"),
        Err(Error::ChannelFull)
    );
    let got = depths.lock().unwrap().clone();
    let mut want: Vec<usize> = (1..=CLIENT_BUFFER_SIZE).collect();
    want.push(CLIENT_BUFFER_SIZE);
    assert_eq!(got, want);
}

#[tokio::test]
async fn concurrent_broadcasts_preserve_consistent_order() {
    let b = Broadcaster::new(None, Observers::default());
    let mut rx1 = b.register("c1").unwrap();
    let mut rx2 = b.register("c2").unwrap();

    let mut handles = Vec::new();
    for i in 0..8 {
        let b = b.clone();
        handles.push(tokio::spawn(async move {
            b.broadcast_event("seq", format!(r#"{{"i":{i}}}"#).as_bytes());
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let mut seen1 = Vec::new();
    let mut seen2 = Vec::new();
    for _ in 0..8 {
        seen1.push(rx1.recv().await.unwrap());
        seen2.push(rx2.recv().await.unwrap());
    }
    assert_eq!(seen1, seen2);
}

#[tokio::test]
async fn overflow_single_shot_resync_moving_lossy_and_unregister() {
    let b = Broadcaster::new(None, Observers::default());
    b.set_overflow_grace(Duration::from_millis(30));

    let overflowed = Arc::new(Mutex::new(Vec::new()));
    let resynced = Arc::new(Mutex::new(Vec::new()));
    b.set_overflow_handler(Some({
        let overflowed = Arc::clone(&overflowed);
        Arc::new(move |id| overflowed.lock().unwrap().push(id.to_owned()))
    }));
    b.set_resync_handler(
        Some({
            let resynced = Arc::clone(&resynced);
            Arc::new(move |id| resynced.lock().unwrap().push(id.to_owned()))
        }),
        Some(Arc::new(|_, payload| payload == b"snapshot")),
    );

    // 1. Stuck client fires overflow once even after further drops.
    let _stuck_rx = b.register("stuck").unwrap();
    for _ in 0..CLIENT_BUFFER_SIZE {
        b.broadcast_to_client("stuck", b"m").unwrap();
    }
    assert_eq!(
        b.broadcast_to_client("stuck", b"d1"),
        Err(Error::ChannelFull)
    );
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(
        b.broadcast_to_client("stuck", b"d2"),
        Err(Error::ChannelFull)
    );
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(
        overflowed
            .lock()
            .unwrap()
            .iter()
            .filter(|x| *x == "stuck")
            .count(),
        1
    );

    // 2. Recoverable burst that drains triggers resync twice across two bursts.
    let mut fast_rx = b.register("fast").unwrap();
    for _ in 0..2 {
        for _ in 0..CLIENT_BUFFER_SIZE {
            b.broadcast_to_client("fast", b"snapshot").unwrap();
        }
        assert_eq!(
            b.broadcast_to_client("fast", b"snapshot"),
            Err(Error::ChannelFull)
        );
        while fast_rx.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
    assert_eq!(
        resynced
            .lock()
            .unwrap()
            .iter()
            .filter(|x| *x == "fast")
            .count(),
        2
    );

    // 3. Lossy drop (recovers == false) triggers overflow instead of resync even after draining.
    let mut lossy_rx = b.register("lossy").unwrap();
    for _ in 0..CLIENT_BUFFER_SIZE {
        b.broadcast_to_client("lossy", b"snapshot").unwrap();
    }
    assert_eq!(
        b.broadcast_to_client("lossy", b"critical-event"),
        Err(Error::ChannelFull)
    );
    let _ = lossy_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(
        overflowed
            .lock()
            .unwrap()
            .iter()
            .filter(|x| *x == "lossy")
            .count(),
        1
    );
    assert_eq!(
        resynced
            .lock()
            .unwrap()
            .iter()
            .filter(|x| *x == "lossy")
            .count(),
        0
    );

    // 4. Queue that keeps moving but stays full across OVERFLOW_ROUNDS (3) triggers overflow.
    let mut slow_rx = b.register("slow").unwrap();
    for _ in 0..CLIENT_BUFFER_SIZE {
        b.broadcast_to_client("slow", b"snapshot").unwrap();
    }
    assert_eq!(
        b.broadcast_to_client("slow", b"snapshot"),
        Err(Error::ChannelFull)
    );
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = slow_rx.try_recv();
        let _ = b.broadcast_to_client("slow", b"snapshot");
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        overflowed
            .lock()
            .unwrap()
            .iter()
            .filter(|x| *x == "slow")
            .count(),
        1
    );

    // 5. Unregistering during watch immediately closes rx (no 2s hang) and suppresses callbacks.
    b.set_overflow_grace(Duration::from_secs(5));
    let mut gone_rx = b.register("gone").unwrap();
    for _ in 0..CLIENT_BUFFER_SIZE {
        b.broadcast_to_client("gone", b"m").unwrap();
    }
    assert_eq!(b.broadcast_to_client("gone", b"d"), Err(Error::ChannelFull));
    b.unregister("gone");
    // Drain buffered messages then confirm rx closes immediately (well under 5s grace).
    for _ in 0..CLIENT_BUFFER_SIZE {
        assert!(gone_rx.recv().await.is_some());
    }
    let closed = tokio::time::timeout(Duration::from_millis(100), gone_rx.recv())
        .await
        .expect("rx did not close immediately on unregister");
    assert!(closed.is_none());

    // 6. Dropped receiver does not increment dropped or trigger resync/overflow.
    let before_dropped = b.stats().dropped;
    let dead_rx = b.register("dead").unwrap();
    drop(dead_rx);
    assert_eq!(b.broadcast_to_client("dead", b"x"), Err(Error::ChannelFull));
    assert_eq!(b.stats().dropped, before_dropped);
}

#[test]
fn snapshot_visibility_ranks_wire_fields_and_lobby_privacy() {
    assert_eq!(build_snapshot(None, true, "").total_channels, 0);

    let sm = Manager::new();
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".into(),
        order_index: 3,
        system_kind: "home".into(),
        password_hash: "test-hash".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        parent_id: 1,
        name: "Public1".into(),
        system_kind: "public".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 99,
        parent_id: 777,
        name: "Orphan".into(),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "c1".into(),
        unique_id: "u1".into(),
        user_id: 10,
        nickname: "Alice".into(),
        is_bot: true,
        ..Client::default()
    });
    sm.add_client(Client {
        client_id: "c2".into(),
        unique_id: "u2".into(),
        nickname: "Ghost".into(),
        status: "invisible".into(),
        ..Client::default()
    });
    sm.add_client(Client {
        client_id: "c3".into(),
        unique_id: "u3".into(),
        user_id: 20,
        nickname: "HiddenLobby".into(),
        channel_id: 1,
        hide_lobby_presence: true,
        ..Client::default()
    });
    sm.move_client("c1", 2).unwrap();
    sm.move_client("c2", 2).unwrap();
    sm.update_voice_queue(2, "c2", "raise").unwrap();
    sm.update_voice_queue(2, "c1", "raise").unwrap();

    // Non-admin u1 does not see invisible u2 or hidden-lobby u3.
    let s_user = build_snapshot(Some(&sm), false, "u1");
    assert_eq!(s_user.total_clients, 1);
    assert_eq!(s_user.root_channels.len(), 2); // Lobby + Orphan
    assert!(s_user.root_channels[0].channel.has_password);
    let c1_info = &s_user.root_channels[0].children[0].clients[0];
    assert_eq!(c1_info.hand_raised_order, 1);
    assert!(!c1_info.is_guest);
    assert!(c1_info.is_bot);
    let token1 = c1_info.presence_token.clone();
    assert!(!token1.is_empty());

    // Wire JSON field names match Go: OrderIndex, ParentID, HasPassword, SystemKind, no Conn or hash leak.
    let raw = serde_json::to_string(&s_user).unwrap();
    assert!(!raw.contains("test-hash"));
    assert!(!raw.contains("\"Conn\""));
    assert!(!raw.contains("\"user_id\""));
    assert!(raw.contains("\"HasPassword\":true"));
    assert!(raw.contains("\"is_bot\":true"));
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let root0 = parsed["root_channels"][0].as_object().unwrap();
    assert_eq!(root0["OrderIndex"], 3);
    assert_eq!(root0["ParentID"], 0);
    assert_eq!(root0["SystemKind"], "home");
    assert_eq!(root0["children"][0]["SystemKind"], "public");

    // Admin sees all three; u2 is guest with rank 1 and u1 is rank 2.
    let s_admin = build_snapshot(Some(&sm), true, "admin");
    assert_eq!(s_admin.total_clients, 3);
    let ranks: BTreeMap<&str, (u64, bool)> = s_admin.root_channels[0].children[0]
        .clients
        .iter()
        .map(|c| (c.client_id.as_str(), (c.hand_raised_order, c.is_guest)))
        .collect();
    assert_eq!(ranks["c1"], (2, false));
    assert_eq!(ranks["c2"], (1, true));

    // Presence token rotates across channel leave + rejoin without exposing epoch.
    sm.leave_channel("c1").unwrap();
    sm.move_client("c1", 2).unwrap();
    let token2 = &build_snapshot(Some(&sm), false, "u1").root_channels[0].children[0].clients[0]
        .presence_token;
    assert_ne!(token2, &token1);

    // Moving c3 out of home lobby to voice channel makes c3 visible to u1.
    sm.move_client("c3", 2).unwrap();
    assert_eq!(build_snapshot(Some(&sm), false, "u1").total_clients, 2);
}

#[test]
fn snapshot_json_preserves_go_rfc3339_timestamps() {
    use std::time::{Duration, UNIX_EPOCH};

    let fixed_connected = UNIX_EPOCH + Duration::new(1_735_260_000, 123_456_000);
    let fixed_generated = UNIX_EPOCH + Duration::new(1_735_260_005, 0);

    let sm = Manager::new();
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".into(),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "c1".into(),
        unique_id: "u1".into(),
        nickname: "Alice".into(),
        connected_at: Some(fixed_connected),
        ..Client::default()
    });
    sm.add_client(Client {
        client_id: "c2".into(),
        unique_id: "u2".into(),
        nickname: "Bob".into(),
        connected_at: None,
        ..Client::default()
    });
    sm.move_client("c1", 1).unwrap();
    sm.move_client("c2", 1).unwrap();

    let mut snap = build_snapshot(Some(&sm), true, "admin");
    snap.generated_at = Some(fixed_generated);

    let raw = serde_json::to_string(&snap).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["generated_at"], "2024-12-27T00:40:05Z");
    let clients = v["root_channels"][0]["clients"].as_array().unwrap();
    let by_id: BTreeMap<&str, &str> = clients
        .iter()
        .map(|c| {
            (
                c["client_id"].as_str().unwrap(),
                c["connected_at"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(by_id["c1"], "2024-12-27T00:40:00.123456Z");
    assert_eq!(by_id["c2"], "0001-01-01T00:00:00Z");

    let roundtrip: noxa_broadcast::TreeSnapshot = serde_json::from_str(&raw).unwrap();
    assert_eq!(roundtrip.generated_at, Some(fixed_generated));
    let rt_by_id: BTreeMap<&str, Option<std::time::SystemTime>> = roundtrip.root_channels[0]
        .clients
        .iter()
        .map(|c| (c.client_id.as_str(), c.connected_at))
        .collect();
    assert_eq!(rt_by_id["c1"], Some(fixed_connected));
    assert_eq!(rt_by_id["c2"], None);
}

#[test]
fn unrecoverable_drop_without_runtime_still_marks_lossy() {
    let b = Broadcaster::new(None, Observers::default());
    b.set_overflow_grace(Duration::from_millis(20));

    let overflowed = Arc::new(Mutex::new(Vec::<String>::new()));
    let resynced = Arc::new(Mutex::new(Vec::<String>::new()));
    let ov_clone = Arc::clone(&overflowed);
    let rs_clone = Arc::clone(&resynced);
    b.set_overflow_handler(Some(Arc::new(move |id| {
        ov_clone.lock().unwrap().push(id.to_owned());
    })));
    b.set_resync_handler(
        Some(Arc::new(move |id| {
            rs_clone.lock().unwrap().push(id.to_owned());
        })),
        Some(Arc::new(|_, payload| payload == b"snapshot")),
    );

    let mut rx = b.register("c1").unwrap();
    for _ in 0..CLIENT_BUFFER_SIZE {
        b.broadcast_to_client("c1", b"fill").unwrap();
    }
    // Drop a non-recoverable event while outside any tokio runtime.
    assert_eq!(
        b.broadcast_to_client("c1", b"critical-event"),
        Err(Error::ChannelFull)
    );

    // Later inside a tokio runtime, a recoverable drop starts the watcher;
    // draining the queue must still invoke overflow (never resync).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        assert_eq!(
            b.broadcast_to_client("c1", b"snapshot"),
            Err(Error::ChannelFull)
        );
        for _ in 0..CLIENT_BUFFER_SIZE {
            let _ = rx.try_recv();
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    });

    assert_eq!(*overflowed.lock().unwrap(), vec!["c1".to_owned()]);
    assert!(resynced.lock().unwrap().is_empty());
}

/// Recipients share one copy, and a client that reads nothing keeps at most
/// `CLIENT_BUFFER_BYTES`, however few events that is.
#[tokio::test]
async fn queue_shares_payloads_and_limits_bytes() {
    let b = Broadcaster::new(None, Observers::default());
    let (mut one, mut two) = (b.register("one").unwrap(), b.register("two").unwrap());
    let big = noxa_broadcast::Payload::from(vec![7u8; CLIENT_BUFFER_BYTES / 4]);
    for _ in 0..4 {
        b.share_with_client("one", &big).unwrap();
        b.share_with_client("two", &big).unwrap();
    }
    assert_eq!(b.share_with_client("one", &big), Err(Error::ChannelFull));
    for rx in [&mut one, &mut two] {
        assert!(std::sync::Arc::ptr_eq(&rx.recv().await.unwrap(), &big));
    }
    b.share_with_client("one", &big).unwrap();
    while one.try_recv().is_ok() {}
    // An event above the limit still gets through on its own.
    b.broadcast_to_client("one", &vec![1; CLIENT_BUFFER_BYTES + 1])
        .unwrap();
    assert_eq!(b.broadcast_to_client("one", b"x"), Err(Error::ChannelFull));
}
