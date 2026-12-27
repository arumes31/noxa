//! The tests of internal/rules/rules_test.go plus async cancellation tests.
//! The full settings/database matrix is in tests/golden.rs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use noxa_rules::{Acceptance, Error, Pending, SETTING_KEY, Service, Settings, StoreError, hash};
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct MemSettings {
    values: Arc<Mutex<HashMap<String, String>>>,
}

impl Settings for MemSettings {
    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), StoreError> {
        Ok((
            self.values
                .lock()
                .expect("lock")
                .get(key)
                .cloned()
                .unwrap_or_default(),
            0,
        ))
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        _key_id: u32,
    ) -> Result<(), StoreError> {
        self.values
            .lock()
            .expect("lock")
            .insert(key.into(), value.into());
        Ok(())
    }
}

/// Panics if touched, verifying the "no rules configured" paths return early.
#[derive(Clone, Default)]
struct UntouchedAcceptance;

impl Acceptance for UntouchedAcceptance {
    async fn accepted(&self, _user_id: i64) -> Result<Option<String>, StoreError> {
        panic!("acceptance table must not be touched when no rules are configured")
    }

    async fn accept(&self, _user_id: i64, _hash: &str) -> Result<(), StoreError> {
        panic!("acceptance table must not be touched")
    }

    async fn count(&self, _hash: &str) -> Result<usize, StoreError> {
        panic!("acceptance table must not be touched when no rules are configured")
    }
}

#[test]
fn hash_identifies_the_wording() {
    assert_ne!(hash("be nice"), hash("be nicer"));
    assert_eq!(hash("be nice"), hash("be nice"));
    assert_eq!(hash("be nice").len(), 64);
    for blank in ["", "   ", "\n\t"] {
        assert_eq!(hash(blank), "", "blank rules {blank:?} produced a hash");
    }
}

#[tokio::test]
async fn text_and_set_round_trip() {
    let settings = MemSettings::default();
    let svc = Service::new(settings.clone(), UntouchedAcceptance);

    assert_eq!(svc.text().await.unwrap(), (String::new(), String::new()));

    svc.set("be nice").await.unwrap();
    assert_eq!(
        settings
            .values
            .lock()
            .expect("lock")
            .get(SETTING_KEY)
            .map(String::as_str),
        Some("be nice")
    );
    assert_eq!(
        svc.text().await.unwrap(),
        ("be nice".to_string(), hash("be nice"))
    );
}

#[tokio::test]
async fn pending_without_rules() {
    let svc = Service::new(MemSettings::default(), UntouchedAcceptance);
    assert_eq!(svc.pending(1).await.unwrap(), Pending::default());
}

#[tokio::test]
async fn accept_rejects_stale_wording() {
    let svc = Service::new(MemSettings::default(), UntouchedAcceptance);
    assert!(matches!(svc.accept(1, "").await, Err(Error::NoRules)));

    svc.set("be nice").await.unwrap();
    assert!(matches!(
        svc.accept(1, &hash("be nicer")).await,
        Err(Error::Changed)
    ));
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct BlockingSettings {
    gate: Arc<Notify>,
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

impl Settings for BlockingSettings {
    async fn get_server_setting(&self, _key: &str) -> Result<(String, u32), StoreError> {
        let _guard = DropFlag(Arc::clone(&self.dropped));
        self.entered.notify_one();
        self.gate.notified().await;
        Ok(("be nice".into(), 0))
    }

    async fn set_server_setting(
        &self,
        _key: &str,
        _value: &str,
        _key_id: u32,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct CountingAcceptance {
    calls: Arc<AtomicUsize>,
    gate: Arc<Notify>,
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

impl Acceptance for CountingAcceptance {
    async fn accepted(&self, _user_id: i64) -> Result<Option<String>, StoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _guard = DropFlag(Arc::clone(&self.dropped));
        self.entered.notify_one();
        self.gate.notified().await;
        Ok(None)
    }

    async fn accept(&self, _user_id: i64, _hash: &str) -> Result<(), StoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn count(&self, _hash: &str) -> Result<usize, StoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_future_cancels_in_flight_calls_and_is_send() {
    // 1. Cancelling accept() while settings read is in flight drops the
    //    settings future and never reaches the acceptance table.
    let settings = BlockingSettings {
        gate: Arc::new(Notify::new()),
        entered: Arc::new(Notify::new()),
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let acceptance = CountingAcceptance::default();
    let svc = Arc::new(Service::new(settings.clone(), acceptance.clone()));

    let task = {
        let svc = Arc::clone(&svc);
        let entered = Arc::clone(&settings.entered);
        tokio::spawn(async move {
            let expected = hash("be nice");
            let fut = svc.accept(42, &expected);
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should not complete while blocked"),
                () = entered.notified() => {}
            }
        })
    };
    task.await.unwrap();
    assert!(settings.dropped.load(Ordering::SeqCst));
    assert_eq!(acceptance.calls.load(Ordering::SeqCst), 0);

    // 2. Cancelling pending() while acceptance read is in flight drops the
    //    acceptance future cleanly.
    let mem = MemSettings::default();
    let svc2 = Arc::new(Service::new(mem, acceptance.clone()));
    svc2.set("be nice").await.unwrap();

    let task2 = {
        let svc2 = Arc::clone(&svc2);
        let entered = Arc::clone(&acceptance.entered);
        tokio::spawn(async move {
            let fut = svc2.pending(7);
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should not complete while blocked"),
                () = entered.notified() => {}
            }
        })
    };
    task2.await.unwrap();
    assert!(acceptance.dropped.load(Ordering::SeqCst));
    assert_eq!(acceptance.calls.load(Ordering::SeqCst), 1);

    // Verify std::error::Error::source() exposes underlying store errors.
    let err = Error::Reading("db timeout".into());
    assert_eq!(
        std::error::Error::source(&err).map(ToString::to_string),
        Some("db timeout".to_owned())
    );
}
