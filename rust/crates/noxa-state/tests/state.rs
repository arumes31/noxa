use noxa_state::{Channel, ChannelUpdate, Client, Error, Manager};

fn make_client(id: &str, unique: &str, nick: &str) -> Client {
    Client {
        client_id: id.into(),
        unique_id: unique.into(),
        nickname: nick.into(),
        ..Client::default()
    }
}

fn make_channel(id: i64, parent: i64, order: i64, name: &str) -> Channel {
    Channel {
        channel_id: id,
        parent_id: parent,
        order_index: order,
        name: name.into(),
        ..Channel::default()
    }
}

#[test]
fn channel_tree_total_order() {
    let m = Manager::new();
    m.add_channel(make_channel(5, 1, 2, "b"));
    m.add_channel(make_channel(3, 1, 2, "a"));
    m.add_channel(make_channel(2, 0, 1, "root2"));
    m.add_channel(make_channel(1, 0, 0, "root1"));
    let ids: Vec<i64> = m
        .channel_tree_ordered()
        .into_iter()
        .map(|c| c.channel_id)
        .collect();
    assert_eq!(ids, vec![1, 2, 3, 5]);
}

#[test]
fn move_within_capacity_and_text_home_rejection() {
    let m = Manager::new();
    let mut full_ch = make_channel(1, 0, 0, "small");
    full_ch.max_clients = 1;
    let mut text_ch = make_channel(2, 0, 1, "text");
    text_ch.text_only = true;
    let mut home_ch = make_channel(3, 0, 2, "home");
    home_ch.system_kind = "home".into();
    m.add_channel(full_ch);
    m.add_channel(text_ch);
    m.add_channel(home_ch);
    m.add_client(make_client("c1", "u1", "A"));
    m.add_client(make_client("c2", "u2", "B"));

    assert_eq!(
        m.move_client_within_capacity("c1", 2),
        Err(Error::TextChannel)
    );
    assert_eq!(
        m.move_client_within_capacity("c1", 3),
        Err(Error::TextChannel)
    );
    m.move_client_within_capacity("c1", 1).unwrap();
    // Moving to same channel is a no-op even when at max_clients.
    m.move_client_within_capacity("c1", 1).unwrap();
    assert_eq!(
        m.move_client_within_capacity("c2", 1),
        Err(Error::ChannelFull)
    );
    // Unbounded MoveClient bypasses capacity.
    m.move_client("c2", 1).unwrap();
    assert_eq!(m.get_channel(1).unwrap().client_count, 2);
}

#[test]
fn voice_queue_fifo_and_clear() {
    let m = Manager::new();
    m.add_channel(make_channel(10, 0, 0, "stage"));
    m.add_client(make_client("a", "ua", "A"));
    m.add_client(make_client("b", "ub", "B"));
    m.move_client("a", 10).unwrap();
    m.move_client("b", 10).unwrap();

    assert_eq!(m.update_voice_queue(10, "b", "raise").unwrap(), "b");
    assert_eq!(m.update_voice_queue(10, "a", "raise").unwrap(), "a");
    // Repeated raise keeps original FIFO order.
    let ord_b = m.get_client("b").unwrap().hand_raised_order;
    assert_eq!(m.update_voice_queue(10, "b", "raise").unwrap(), "b");
    assert_eq!(m.get_client("b").unwrap().hand_raised_order, ord_b);

    assert_eq!(m.update_voice_queue(10, "", "next").unwrap(), "b");
    assert!(m.get_client("b").unwrap().hand_called);
    assert_eq!(m.get_client("b").unwrap().hand_raised_order, 0);

    assert_eq!(m.update_voice_queue(10, "", "next").unwrap(), "a");
    assert!(!m.get_client("b").unwrap().hand_called);
    assert!(m.get_client("a").unwrap().hand_called);

    assert_eq!(m.update_voice_queue(10, "", "clear").unwrap(), "");
    assert!(!m.get_client("a").unwrap().hand_called);
}

#[test]
fn subscriptions_and_remove_channels_atomic() {
    let m = Manager::new();
    m.add_channel(make_channel(1, 0, 0, "one"));
    m.add_channel(make_channel(2, 0, 1, "two"));
    m.add_client(make_client("c1", "u1", "A"));
    m.add_client(make_client("c2", "u2", "B"));
    m.move_client("c1", 1).unwrap();
    m.set_speaking("c1", true);
    m.subscribe("c1", &[1, 2, 999]);
    m.subscribe("c2", &[1]);
    assert_eq!(m.subscriptions("c1"), vec![1, 2]);
    assert!(m.is_subscribed("c2", 1));

    let res = m.remove_channels(&[1]);
    assert_eq!(res.subscriber_ids, vec!["c1", "c2"]);
    assert_eq!(res.members.len(), 1);
    assert_eq!(res.members[0].client_id, "c1");
    assert_eq!(m.get_client("c1").unwrap().channel_id, 0);
    assert!(!m.get_client("c1").unwrap().is_speaking);
    assert_eq!(m.subscriptions("c1"), vec![2]);
    assert!(m.subscriptions("c2").is_empty());
    assert_eq!(m.stats().speaking_count, 0);
    assert!(m.update_channel(
        2,
        ChannelUpdate {
            has_password: Some(true),
            password_hash: Some("secret".into()),
            ..ChannelUpdate::default()
        }
    ));
    let json = serde_json::to_string(&m.get_channel(2).unwrap()).unwrap();
    assert!(json.contains("\"HasPassword\":true"));
    assert!(!json.contains("secret"));
}

#[test]
fn speaking_stop_records_voice_idle_once_and_clones_isolate() {
    let m = Manager::new();
    m.add_channel(make_channel(1, 0, 0, "voice"));
    let mut c = make_client("c1", "u1", "A");
    let mut meta = std::collections::BTreeMap::new();
    meta.insert("k".into(), "v1".into());
    c.metadata = Some(meta);
    m.add_client(c);
    m.move_client("c1", 1).unwrap();

    // Stopping while not speaking leaves last_spoke_at unset.
    m.set_speaking("c1", false);
    assert!(m.get_client("c1").unwrap().last_spoke_at.is_none());

    m.set_speaking("c1", true);
    m.set_speaking("c1", false);
    let first = m.get_client("c1").unwrap().last_spoke_at.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    // Repeated silent updates preserve the end-of-speech timestamp.
    m.set_speaking("c1", false);
    assert_eq!(m.get_client("c1").unwrap().last_spoke_at.unwrap(), first);

    // Mutating a snapshot does not mutate manager state.
    let mut snap = m.get_client("c1").unwrap();
    snap.metadata
        .as_mut()
        .unwrap()
        .insert("k".into(), "mutated".into());
    assert_eq!(
        m.get_client("c1")
            .unwrap()
            .metadata
            .unwrap()
            .get("k")
            .map(String::as_str),
        Some("v1")
    );
}

#[test]
fn concurrent_capacity_reservation_and_access() {
    use std::sync::Arc;
    use std::thread;

    let m = Arc::new(Manager::new());
    let mut ch = make_channel(1, 0, 0, "cap");
    ch.max_clients = 1;
    m.add_channel(ch);
    m.add_channel(make_channel(2, 0, 1, "origin"));

    let n = 12usize;
    for i in 0..n {
        let id = format!("c{i}");
        m.add_client(make_client(&id, &id, &id));
        m.move_client(&id, 2).unwrap();
    }

    let handles: Vec<_> = (0..n)
        .map(|i| {
            let m = Arc::clone(&m);
            thread::spawn(move || m.move_client_within_capacity(&format!("c{i}"), 1))
        })
        .collect();
    let mut moved = 0usize;
    let mut rejected = 0usize;
    for h in handles {
        match h.join().unwrap() {
            Ok(()) => moved += 1,
            Err(Error::ChannelFull) => rejected += 1,
            Err(other) => panic!("unexpected error {other}"),
        }
    }
    assert_eq!(moved, 1);
    assert_eq!(rejected, n - 1);
    assert_eq!(m.get_channel(1).unwrap().client_count, 1);
    assert_eq!(m.get_channel(2).unwrap().client_count, (n - 1) as i64);
}
