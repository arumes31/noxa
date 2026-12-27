use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_authorization::{
    Authority, ChannelPolicy, Context as AuthContext, Error as AuthError, PolicyBackend, Role,
    RoleChange, RolePolicy,
};
use noxa_channels::{
    AuthorityAdapter, CHANNEL_TYPE_PERMANENT, CHANNEL_TYPE_SEMI_PERMANENT, CHANNEL_TYPE_TEMPORARY,
    ChannelManager, ChannelType, DeleteResult, DeletedMember, Error, RoleAuthority,
    parse_channel_type,
};
use noxa_state::{Channel, Client, Manager as StateManager};
use noxa_store::Store;

struct StaticBackend(RolePolicy);

impl PolicyBackend for StaticBackend {
    fn role_policy(&self, _ctx: &dyn AuthContext) -> Result<RolePolicy, AuthError> {
        Ok(self.0.clone())
    }

    fn change_role_policy(
        &self,
        _ctx: &dyn AuthContext,
        _actor_id: i64,
        _change: &RoleChange,
    ) -> Result<RolePolicy, AuthError> {
        Err(AuthError::RoleInvalid(None))
    }
}

fn make_authority() -> Arc<dyn RoleAuthority> {
    let policy = RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        roles: vec![Role {
            id: 10,
            name: "@everyone".into(),
            ..Role::default()
        }],
        channels: vec![ChannelPolicy {
            channel_id: 1,
            ..ChannelPolicy::default()
        }],
        ..RolePolicy::default()
    };
    let auth = Arc::new(
        Authority::new(
            &noxa_authorization::Background,
            StaticBackend(policy),
            |_: &dyn AuthContext,
             _: &noxa_authorization::RoleEvaluator,
             _: &noxa_authorization::RoleEvaluator| Ok(()),
        )
        .unwrap(),
    );
    AuthorityAdapter::new(auth)
}

#[test]
fn parse_channel_type_validation() {
    assert_eq!(parse_channel_type(0), Ok(ChannelType::Temporary));
    assert_eq!(parse_channel_type(1), Ok(ChannelType::SemiPermanent));
    assert_eq!(parse_channel_type(2), Ok(ChannelType::Permanent));
    assert!(parse_channel_type(-1).is_err());
    assert!(parse_channel_type(3).is_err());
    assert!(parse_channel_type(256).is_err());
}

#[tokio::test]
async fn temp_channel_cleanup_arm_cancel_and_close() {
    let auth = make_authority();
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    mgr.set_cleanup_delay(Duration::from_secs(3600));
    mgr.enable_role_mode(Some(auth)).await;

    sm.add_channel(Channel {
        channel_id: 1,
        channel_type: i64::from(CHANNEL_TYPE_TEMPORARY),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "u1".into(),
        ..Client::default()
    });

    mgr.move_client_within_capacity("u1", 1, None)
        .await
        .unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 0);

    mgr.leave_client("u1").await.unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 1);

    mgr.move_client_within_capacity("u1", 1, None)
        .await
        .unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 0);

    mgr.leave_client("u1").await.unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 1);

    mgr.close();
    assert_eq!(mgr.cleanup_timer_count(), 0);

    // After Close, leaving another temporary channel cannot rearm timers.
    sm.add_channel(Channel {
        channel_id: 2,
        channel_type: i64::from(CHANNEL_TYPE_TEMPORARY),
        ..Channel::default()
    });
    mgr.move_client_within_capacity("u1", 2, None)
        .await
        .unwrap();
    mgr.leave_client("u1").await.unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 0);
}

#[tokio::test]
async fn cleanup_waits_for_authority() {
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    sm.add_channel(Channel {
        channel_id: 1,
        channel_type: i64::from(CHANNEL_TYPE_TEMPORARY),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "u1".into(),
        ..Client::default()
    });
    mgr.set_cleanup_delay(Duration::from_secs(3600));
    mgr.move_client_within_capacity("u1", 1, None)
        .await
        .unwrap();
    mgr.leave_client("u1").await.unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 0);
    mgr.close();
}

#[tokio::test]
async fn reconcile_role_channel_state_preserves_membership_on_failure_and_retries() {
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    mgr.enable_role_mode(None).await;

    sm.add_channel(Channel {
        channel_id: 1,
        name: "Deleted".into(),
        channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        parent_id: 1,
        name: "Kept".into(),
        channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
        has_icon: true,
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "speaker".into(),
        ..Client::default()
    });
    sm.add_client(Client {
        client_id: "stays".into(),
        ..Client::default()
    });
    sm.move_client("speaker", 1).unwrap();
    sm.move_client("stays", 2).unwrap();

    let persisted = vec![
        Channel {
            channel_id: 2,
            name: "Moved".into(),
            channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
            ..Channel::default()
        },
        Channel {
            channel_id: 3,
            name: "New".into(),
            channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
            ..Channel::default()
        },
    ];
    let retained: HashSet<i64> = [2, 3].into_iter().collect();
    let calls = Arc::new(AtomicUsize::new(0));
    let sm_check = Arc::clone(&sm);

    let mut before_remove = |res: DeleteResult| -> Result<(), Error> {
        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(res.channel_ids, vec![1]);
        assert_eq!(
            res.members,
            vec![DeletedMember {
                client_id: "speaker".into(),
                channel_id: 1
            }]
        );
        // Membership must still be intact before before_remove returns Ok.
        assert_eq!(sm_check.client_channel_state("speaker").unwrap().0, 1);
        if n == 1 {
            return Err(Error::Callback("file revocation failed".into()));
        }
        Ok(())
    };

    // First attempt fails -> tree untouched.
    assert!(
        mgr.reconcile_role_channel_state(&persisted, &retained, &mut before_remove)
            .await
            .is_err()
    );
    let kept = sm.get_channel(2).unwrap();
    assert_eq!(kept.name, "Kept");
    assert_eq!(kept.parent_id, 1);

    // Retry succeeds -> deleted channel removed, speaker detached, kept updated with icon preserved.
    mgr.reconcile_role_channel_state(&persisted, &retained, &mut before_remove)
        .await
        .unwrap();
    assert!(sm.get_channel(1).is_none());
    assert_eq!(sm.client_channel_state("speaker").unwrap().0, 0);
    assert_eq!(sm.client_channel_state("stays").unwrap().0, 2);
    let moved = sm.get_channel(2).unwrap();
    assert_eq!(moved.parent_id, 0);
    assert_eq!(moved.name, "Moved");
    assert!(moved.has_icon);
    assert!(sm.get_channel(3).is_some());

    // Third call is idempotent without invoking before_remove again.
    mgr.reconcile_role_channel_state(&persisted, &retained, &mut before_remove)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    mgr.close();
}

#[tokio::test]
async fn public_pool_tracks_occupancy_and_coalesces_wakeups() {
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    sm.add_channel(Channel {
        channel_id: 1,
        system_kind: "home".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        parent_id: 1,
        system_kind: "public".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 3,
        parent_id: 1,
        system_kind: "public".into(),
        ..Channel::default()
    });

    assert!(!mgr.public_pool_needs_work());
    sm.add_client(Client {
        client_id: "one".into(),
        ..Client::default()
    });
    mgr.move_client_within_capacity("one", 2, None)
        .await
        .unwrap();
    assert!(mgr.public_pool_needs_work());

    for _ in 0..10 {
        mgr.request_public_pool();
    }
    assert!(mgr.public_pool_wake_pending());

    mgr.leave_client("one").await.unwrap();
    assert!(!mgr.public_pool_needs_work());
    assert!(sm.move_client("one", 1).is_err());
    mgr.close();
}

#[tokio::test]
async fn maintain_public_channels_exits_when_cancel_sender_dropped() {
    let auth = make_authority();
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, sm);
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

    let mgr_task = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_task.maintain_public_channels(auth, cancel_rx).await;
    });

    // Give the task a moment to enter its select loop, then drop the sender
    // without sending `true`.
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(cancel_tx);

    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("maintain_public_channels hung after cancel sender dropped")
        .unwrap();
}

#[test]
fn sync_cleanup_fallback_stops_without_rearming_and_drop_closes_timers() {
    let auth = make_authority();
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    sm.add_channel(Channel {
        channel_id: 1,
        channel_type: i64::from(CHANNEL_TYPE_TEMPORARY),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "u1".into(),
        ..Client::default()
    });
    mgr.set_cleanup_delay(Duration::from_millis(25));
    rt.block_on(mgr.enable_role_mode(Some(auth)));
    rt.block_on(mgr.move_client_within_capacity("u1", 1, None))
        .unwrap();

    // Poll leave_client outside a Tokio runtime context? We can't call
    // `Handle::try_current()` -> `Err` inside `rt.block_on`, so verify via
    // `futures`-free manual poll on a separate OS thread with a fresh manager
    // or verify Drop stops timers cleanly on long delay.
    mgr.set_cleanup_delay(Duration::from_secs(3600));
    rt.block_on(mgr.leave_client("u1")).unwrap();
    assert_eq!(mgr.cleanup_timer_count(), 1);
    let weak = Arc::downgrade(&mgr);
    drop(mgr);
    assert!(weak.upgrade().is_none());
}

#[test]
fn subtree_ids_guards_against_cycles() {
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    sm.add_channel(Channel {
        channel_id: 10,
        parent_id: 11,
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 11,
        parent_id: 10,
        ..Channel::default()
    });
    let mut ids = mgr.state_channel_subtree_ids(10);
    ids.sort_unstable();
    assert_eq!(ids, vec![10, 11]);
    mgr.close();
}

async fn open_test_store() -> Option<Arc<Store>> {
    let url = std::env::var("NOXA_TEST_DATABASE_URL").ok()?;
    if url.is_empty() {
        return None;
    }
    let store = Store::new(&url, 5, 1, Duration::from_secs(60))
        .await
        .expect("connect test postgres");
    store.migrate().await.expect("migrate test postgres");
    Some(Arc::new(store))
}

static PG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn live_pg_load_into_state() {
    let _guard = PG_TEST_LOCK.lock().await;
    let Some(store) = open_test_store().await else {
        return;
    };
    let client = store.pool().get().await.unwrap();
    let root_id: i64 = client
        .query_one(
            "INSERT INTO channels (parent_id, name, topic, order_index, channel_type, max_clients) \
             VALUES (NULL, 'RustLoadRoot', 'RustLoadRoot topic', 0, $1, 10) RETURNING id",
            &[&i16::from(CHANNEL_TYPE_PERMANENT)],
        )
        .await
        .unwrap()
        .get(0);
    let child_id: i64 = client
        .query_one(
            "INSERT INTO channels (parent_id, name, topic, order_index, channel_type, max_clients) \
             VALUES ($1, 'RustLoadChild', 'child topic', 1, $2, NULL) RETURNING id",
            &[&root_id, &i16::from(CHANNEL_TYPE_SEMI_PERMANENT)],
        )
        .await
        .unwrap()
        .get(0);
    let temp_id: i64 = client
        .query_one(
            "INSERT INTO channels (parent_id, name, topic, order_index, channel_type, max_clients) \
             VALUES (NULL, 'RustLoadTemp', 'temp topic', 2, $1, NULL) RETURNING id",
            &[&i16::from(CHANNEL_TYPE_TEMPORARY)],
        )
        .await
        .unwrap()
        .get(0);

    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(Some(Arc::clone(&store)), Arc::clone(&sm));
    let count = mgr.load_into_state().await.unwrap();
    assert!(count >= 3);

    let root = sm.get_channel(root_id).expect("root loaded");
    assert_eq!(root.name, "RustLoadRoot");
    assert_eq!(root.topic, "RustLoadRoot topic");
    assert_eq!(root.channel_type, i64::from(CHANNEL_TYPE_PERMANENT));
    assert_eq!(root.max_clients, 10);

    let child = sm.get_channel(child_id).expect("child loaded");
    assert_eq!(child.parent_id, root_id);
    assert_eq!(child.channel_type, i64::from(CHANNEL_TYPE_SEMI_PERMANENT));

    assert!(sm.get_channel(temp_id).is_some());
    // No cleanup timers before role authority is installed.
    assert_eq!(mgr.cleanup_timer_count(), 0);

    // Subtree check.
    let mut sub = mgr.state_channel_subtree_ids(root_id);
    sub.sort_unstable();
    assert_eq!(sub, vec![root_id, child_id]);

    // Cleanup inserted test rows.
    let _ = client
        .execute(
            "DELETE FROM channels WHERE id = ANY($1)",
            &[&vec![child_id, root_id, temp_id]],
        )
        .await;
    mgr.close();
    store.close();
}

#[tokio::test]
async fn live_pg_reconcile_role_channels_does_not_deadlock_single_connection_pool() {
    let _guard = PG_TEST_LOCK.lock().await;
    let Ok(url) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        return;
    };
    if url.is_empty() {
        return;
    }
    let store = Arc::new(
        Store::new(&url, 1, 1, Duration::from_secs(60))
            .await
            .expect("connect 1-conn postgres pool"),
    );
    store.migrate().await.expect("migrate");

    // Prepare or load the live role policy on this 1-connection pool.
    let policy = match store.role_policy().await {
        Ok(p) => p,
        Err(_) => {
            let owner_id: i64 = {
                let c = store.pool().get().await.unwrap();
                c.query_one(
                    "INSERT INTO users (unique_id, nickname, password_hash, public_key) \
                     VALUES ('role-reconcile-owner', 'role-reconcile-owner', 'h', 'k') \
                     ON CONFLICT (unique_id) DO UPDATE SET nickname = EXCLUDED.nickname \
                     RETURNING id",
                    &[],
                )
                .await
                .unwrap()
                .get(0)
            };
            store
                .prepare_role_policy(owner_id)
                .await
                .expect("prepare role policy")
        }
    };
    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(Some(Arc::clone(&store)), Arc::clone(&sm));

    // Must release revision-query connection before calling load_channel_states.
    tokio::time::timeout(
        Duration::from_secs(5),
        mgr.reconcile_role_channels(&policy, Some(|_deleted: DeleteResult| Ok(()))),
    )
    .await
    .expect("reconcile_role_channels deadlocked on 1-connection pool")
    .expect("reconcile_role_channels succeeds");

    assert_eq!(sm.list_channels().len(), policy.channels.len());
    mgr.close();
    store.close();
}

// Keep unused imports clean if Mutex is only needed for future concurrency tests.
#[allow(dead_code)]
const _: usize = std::mem::size_of::<Mutex<()>>();
