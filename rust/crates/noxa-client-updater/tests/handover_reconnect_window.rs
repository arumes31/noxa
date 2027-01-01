//! Tests for live session handover-v1 signaling, `HandoverSilence`,
//! `IncomingUpdateHandover`, `UpdaterEngine::apply_and_restart`, reconnect
//! envelopes & stream preferences, `ReconnectCoordinator`, `ReconnectBackoff`,
//! and `UpdateWindowPlacement` / `WindowHandoff`.

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use noxa_client_updater::handover::{
    HandoverPlatform, HandoverSignal, HandoverSilence, IncomingHandoverHooks,
    IncomingUpdateHandover, UPDATE_HANDOVER_ENV, UpdateHandoverConfig, launch_handover_client,
    send_update_handover_signal, serve_update_handover,
};
use noxa_client_updater::reconnect::{
    AudioPrivacyState, ConnectOutcome, HandoverBeginFn, LoginPasswords, ReconnectBackend,
    ReconnectBackoff, ReconnectCoordinator, SecretProtector, UPDATE_RECONNECT_MAX_BYTES,
    UpdateIdentity, UpdateReconnectEnvelope, UpdateStreamCustom, UpdateStreamResume,
    WAITING_FOR_PREVIOUS_VERSION_MESSAGE, check_reconnect_allowed, decode_update_reconnect,
    encode_update_reconnect, valid_update_stream,
};
use noxa_client_updater::recovery::{ChildProcess, ProcessLauncher, StartupVerificationConfig};
use noxa_client_updater::startup::{
    UPDATE_READY_ADDRESS_ENV, UPDATE_READY_NONCE_ENV, UpdateReadiness, confirm_update_readiness,
    update_child_environment,
};
use noxa_client_updater::window::{
    UPDATE_WINDOW_ENV, UpdateWindowPlacement, WindowHandoff, WindowPlacementBackend,
    decode_update_window, encode_update_window,
};
use noxa_client_updater::{
    CancelToken, Error, RestartHooks, TransitionGuard, UpdatePhase, UpdaterConfig, UpdaterEngine,
};

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random");
        let path =
            std::env::temp_dir().join(format!("noxa-updater-ho-{label}-{}", hex::encode(rnd)));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn wrong_nonce(nonce: &str) -> String {
    let mut raw = hex::decode(nonce).unwrap();
    raw[0] ^= 1;
    hex::encode(raw)
}

#[tokio::test]
async fn handover_commit_silences_before_ack_and_handles_abandon_timeout_exit() {
    let r = UpdateReadiness::bind().await.unwrap();
    let addr = r.address();
    let nonce = r.nonce().to_owned();
    let committing = Arc::new(AtomicU32::new(0));
    let committing_cb = Arc::clone(&committing);
    let cancel = CancelToken::with_timeout(Duration::from_secs(5));

    let server = tokio::spawn(async move {
        serve_update_handover(&cancel, &r, 4242, None, move |pid| {
            std::thread::sleep(Duration::from_millis(40));
            if pid == 4242 {
                committing_cb.fetch_add(1, Ordering::SeqCst);
            }
        })
        .await
    });

    // Wrong nonce and wrong PID are rejected.
    assert!(
        send_update_handover_signal(&addr, &wrong_nonce(&nonce), 4242, HandoverSignal::Committed)
            .await
            .is_err()
    );
    assert!(
        send_update_handover_signal(&addr, &nonce, 1, HandoverSignal::Committed)
            .await
            .is_err()
    );

    // Committing ack waits for silence callback to complete.
    send_update_handover_signal(&addr, &nonce, 4242, HandoverSignal::Committing)
        .await
        .expect("committing");
    assert_eq!(committing.load(Ordering::SeqCst), 1);

    // Duplicate committing does not re-silence; Committed moves the session.
    send_update_handover_signal(&addr, &nonce, 4242, HandoverSignal::Committing)
        .await
        .expect("dup committing");
    send_update_handover_signal(&addr, &nonce, 4242, HandoverSignal::Committed)
        .await
        .expect("committed");
    assert!(server.await.unwrap(), "committed handover did not move");
    assert_eq!(committing.load(Ordering::SeqCst), 1);

    // Abandoned keeps session.
    let r2 = UpdateReadiness::bind().await.unwrap();
    let addr2 = r2.address();
    let nonce2 = r2.nonce().to_owned();
    let c2 = CancelToken::with_timeout(Duration::from_secs(2));
    let s2 = tokio::spawn(async move { serve_update_handover(&c2, &r2, 7, None, |_| {}).await });
    send_update_handover_signal(&addr2, &nonce2, 7, HandoverSignal::Committing)
        .await
        .unwrap();
    send_update_handover_signal(&addr2, &nonce2, 7, HandoverSignal::Abandoned)
        .await
        .unwrap();
    assert!(!s2.await.unwrap());

    // Silent child timeout keeps session.
    let r3 = UpdateReadiness::bind().await.unwrap();
    let c3 = CancelToken::with_timeout(Duration::from_millis(80));
    assert!(!serve_update_handover(&c3, &r3, 7, None, |_| {}).await);

    // Exited child keeps session.
    let r4 = UpdateReadiness::bind().await.unwrap();
    let c4 = CancelToken::with_timeout(Duration::from_secs(2));
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(Err(io::Error::other("crashed")));
    assert!(!serve_update_handover(&c4, &r4, 7, Some(rx), |_| {}).await);

    // Lost confirmation after Committing keeps session (restarts safely).
    let r5 = UpdateReadiness::bind().await.unwrap();
    let addr5 = r5.address();
    let nonce5 = r5.nonce().to_owned();
    let c5 = CancelToken::with_timeout(Duration::from_millis(180));
    let s5 = tokio::spawn(async move { serve_update_handover(&c5, &r5, 9, None, |_| {}).await });
    send_update_handover_signal(&addr5, &nonce5, 9, HandoverSignal::Committing)
        .await
        .unwrap();
    assert!(!s5.await.unwrap());
}

#[test]
fn handover_silence_and_config_parsing() {
    let silence = HandoverSilence::new();
    assert!(!silence.defer_disconnect("tab-1"));
    silence.begin("tab-1");
    assert!(!silence.defer_disconnect("tab-2"));
    assert!(silence.defer_disconnect("tab-1"));
    assert_eq!(silence.end(true).as_deref(), Some("tab-1"));

    silence.begin("tab-1");
    assert!(silence.defer_disconnect("tab-1"));
    assert_eq!(silence.end(false), None);

    let hash_hex = "a".repeat(64);
    let valid = format!(
        r#"{{"version":1,"previous":"C:\\noxa\\.noxa-previous-1.exe","old_hash":"{hash_hex}","browser_args":"--x"}}"#
    );
    let env = HashMap::from([
        (UPDATE_HANDOVER_ENV, valid.clone()),
        (UPDATE_READY_ADDRESS_ENV, "127.0.0.1:1".into()),
        (UPDATE_READY_NONCE_ENV, "ab".into()),
    ]);
    let loaded =
        IncomingUpdateHandover::load_from_env(|k| env.get(k).cloned(), true, true, 42).unwrap();
    assert_eq!(loaded.config().browser_args, "--x");
    assert_eq!(loaded.address(), "127.0.0.1:1");
    assert_eq!(loaded.nonce(), "ab");

    // Ordinary launch or unsupported platform never loads handover.
    assert!(
        IncomingUpdateHandover::load_from_env(|k| env.get(k).cloned(), false, true, 42).is_none()
    );
    assert!(
        IncomingUpdateHandover::load_from_env(|k| env.get(k).cloned(), true, false, 42).is_none()
    );

    for bad in [
        "",
        "{",
        r#"{"version":2}"#,
        r#"{"version":1,"old_hash":"zz"}"#,
    ] {
        let mut e = env.clone();
        e.insert(UPDATE_HANDOVER_ENV, bad.into());
        assert!(
            IncomingUpdateHandover::load_from_env(|k| e.get(k).cloned(), true, true, 42).is_none(),
            "accepted {bad}"
        );
    }
}

struct MockIncomingHooks {
    shown: AtomicU32,
    quits: AtomicU32,
    quitting: AtomicBool,
}

impl IncomingHandoverHooks for MockIncomingHooks {
    fn show_window(&self) {
        self.shown.fetch_add(1, Ordering::SeqCst);
    }
    fn quit(&self) {
        self.quitting.store(true, Ordering::SeqCst);
        self.quits.fetch_add(1, Ordering::SeqCst);
    }
    fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn incoming_handover_parent_watch_settled_gate_and_abandon_after_parent_exit() {
    let cfg = UpdateHandoverConfig {
        version: 1,
        previous: "/tmp/.noxa-previous-1.exe".into(),
        old_hash: "a".repeat(64),
        new_hash: "b".repeat(64),
        browser_args: String::new(),
    };

    // Unconfirmed handover blocks ordinary reconnect until parent exits or confirmed.
    let h = Arc::new(IncomingUpdateHandover::new(
        cfg.clone(),
        "127.0.0.1:1".into(),
        "00".repeat(32),
        100,
    ));
    let err = check_reconnect_allowed(Some(&h)).expect_err("must wait");
    assert_eq!(err.to_string(), WAITING_FOR_PREVIOUS_VERSION_MESSAGE);

    // Watch parent shows window on parent exit when not quitting.
    let hooks = Arc::new(MockIncomingHooks {
        shown: AtomicU32::new(0),
        quits: AtomicU32::new(0),
        quitting: AtomicBool::new(false),
    });
    let (tx, rx) = oneshot::channel::<()>();
    h.watch_parent(
        async move {
            let _ = rx.await;
            Ok(())
        },
        hooks.clone(),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(hooks.shown.load(Ordering::SeqCst), 0);
    let _ = tx.send(());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(hooks.shown.load(Ordering::SeqCst), 1);
    assert!(h.settled());
    assert!(check_reconnect_allowed(Some(&h)).is_ok());

    // Abandon after parent already exited stays open and visible (no quit).
    let h2 = Arc::new(IncomingUpdateHandover::new(
        cfg,
        "127.0.0.1:1".into(),
        "00".repeat(32),
        100,
    ));
    h2.mark_parent_gone();
    let hooks2 = MockIncomingHooks {
        shown: AtomicU32::new(0),
        quits: AtomicU32::new(0),
        quitting: AtomicBool::new(false),
    };
    h2.abandon(&hooks2).await;
    assert_eq!(hooks2.quits.load(Ordering::SeqCst), 0);
    assert_eq!(hooks2.shown.load(Ordering::SeqCst), 1);
}

// --- Reconnect envelope, stream preferences, coordinator, backoff -----------

struct PassThroughProtector {
    fail: bool,
}

impl SecretProtector for PassThroughProtector {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if self.fail {
            return Err(Error::msg("OS protection failed"));
        }
        Ok(plaintext.to_vec())
    }
    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
        if self.fail {
            return Err(Error::msg("OS unlock failed"));
        }
        Ok(ciphertext.to_vec())
    }
}

fn sample_envelope() -> UpdateReconnectEnvelope {
    let key = SigningKey::from_bytes(&[9u8; 32]);
    let pub_pem = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        STANDARD.encode(key.verifying_key().as_bytes())
    );
    let priv_pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        STANDARD.encode(key.to_keypair_bytes())
    );
    let mut identity = UpdateIdentity::default();
    identity.public_key = pub_pem;
    identity.private_key = priv_pem;
    UpdateReconnectEnvelope {
        version: 1,
        expires: unix_now() + 300,
        tab_id: "tab-1".into(),
        addr: "127.0.0.1:9443".into(),
        nickname: "account".into(),
        display_name: "Daniel".into(),
        bookmark: "home".into(),
        channel_id: 42,
        identity,
        passwords: LoginPasswords {
            password: "account-secret".into(),
            server_password: "server-secret".into(),
        },
        muted: true,
        deafened: true,
        muted_before_deafen: false,
        stream: None,
        resume_token: "token".into(),
        resume_scope: None,
        others: Vec::new(),
    }
}

#[test]
fn reconnect_envelope_and_stream_validation() {
    let stream = UpdateStreamResume {
        surface: "window".into(),
        preset: "hd".into(),
        custom: UpdateStreamCustom::default(),
        bitrate_ceiling: 6_000_000,
        audio_mode: "application".into(),
    };
    assert!(valid_update_stream(Some(&stream)));

    let invalid_streams = [
        UpdateStreamResume {
            surface: "arbitrary".into(),
            ..stream.clone()
        },
        UpdateStreamResume {
            preset: "invalid".into(),
            ..stream.clone()
        },
        UpdateStreamResume {
            audio_mode: "microphone".into(),
            ..stream.clone()
        },
        UpdateStreamResume {
            bitrate_ceiling: -1,
            ..stream.clone()
        },
        UpdateStreamResume {
            preset: "custom".into(),
            custom: UpdateStreamCustom {
                width: 10000,
                height: 1080,
                fps: 30,
            },
            ..stream.clone()
        },
    ];
    for bad in &invalid_streams {
        assert!(!valid_update_stream(Some(bad)), "accepted {bad:?}");
    }

    let ok_prot = PassThroughProtector { fail: false };
    let fail_prot = PassThroughProtector { fail: true };
    let mut saved = sample_envelope();
    saved.stream = Some(stream);

    let encoded = encode_update_reconnect(&saved, &ok_prot).expect("encode");
    let decoded = decode_update_reconnect(&encoded, unix_now(), &ok_prot).expect("decode");
    assert_eq!(decoded, saved);

    assert!(decode_update_reconnect("not base64!!!", unix_now(), &ok_prot).is_err());
    assert!(
        decode_update_reconnect(
            &"a".repeat(UPDATE_RECONNECT_MAX_BYTES + 1),
            unix_now(),
            &ok_prot
        )
        .is_err()
    );

    let now = unix_now();
    let with_env = |mutate: fn(&mut UpdateReconnectEnvelope, i64)| {
        let mut e = saved.clone();
        mutate(&mut e, now);
        e
    };
    let bad_envelopes = [
        with_env(|e, now| e.expires = now - 60),
        with_env(|e, now| e.expires = now + 3600),
        with_env(|e, _| e.version = 2),
        with_env(|e, _| {
            let mut bad_id = UpdateIdentity::default();
            bad_id.public_key = "invalid".into();
            e.identity = bad_id;
        }),
        with_env(|e, _| e.channel_id = -1),
        with_env(|e, _| e.addr = String::new()),
    ];
    for bad in &bad_envelopes {
        let enc = encode_update_reconnect(bad, &ok_prot).unwrap();
        assert!(decode_update_reconnect(&enc, now, &ok_prot).is_err());
    }

    assert!(encode_update_reconnect(&saved, &fail_prot).is_err());
    assert!(decode_update_reconnect(&encoded, now, &fail_prot).is_err());

    // PrepareUpdateStreamResume validates and attaches stream settings to a prepared envelope.
    let coord = ReconnectCoordinator::new(None, false);
    let backend = MockReconnectBackend {
        tabs: AtomicU32::new(1),
        can_activate: AtomicBool::new(true),
        activate_ok: AtomicBool::new(true),
        connect_connected: true,
        live_connected: AtomicBool::new(true),
        drop_during_join: AtomicBool::new(false),
        handover_committed: false,
        join_warning: None,
        events: Mutex::new(Vec::new()),
        snapshot: Some((sample_envelope(), "sess-1".into())),
    };
    coord
        .prepare_update_reconnect(false, false, false, false, &backend, &ok_prot)
        .unwrap();
    assert!(
        coord
            .prepare_update_stream_resume(false, r#"{"surface":"bad"}"#, &backend, &ok_prot)
            .is_err()
    );
    coord
        .prepare_update_stream_resume(
            false,
            r#"{"surface":"window","preset":"hd","bitrateCeiling":6000000,"audioMode":"application"}"#,
            &backend,
            &ok_prot,
        )
        .expect("valid stream resume");
    let (prepared, _, _) = coord.take_prepared();
    let decoded_with_stream =
        decode_update_reconnect(&prepared.unwrap(), unix_now(), &ok_prot).unwrap();
    assert_eq!(decoded_with_stream.stream.as_ref().unwrap().preset, "hd");
}

#[test]
fn the_other_tabs_travel_along_as_far_as_they_fit() {
    let protector = PassThroughProtector { fail: false };
    let restored = |others: Vec<UpdateReconnectEnvelope>| {
        let mut saved = sample_envelope();
        saved.others = others;
        (saved.muted, saved.deafened) = (false, true);
        saved.muted_before_deafen = true;
        let coord = ReconnectCoordinator::new(None, false);
        let backend = MockReconnectBackend {
            tabs: AtomicU32::new(1),
            can_activate: AtomicBool::new(true),
            activate_ok: AtomicBool::new(true),
            connect_connected: true,
            live_connected: AtomicBool::new(true),
            drop_during_join: AtomicBool::new(false),
            handover_committed: false,
            join_warning: None,
            events: Mutex::new(Vec::new()),
            snapshot: Some((saved, String::new())),
        };
        coord
            .prepare_update_reconnect(false, false, false, false, &backend, &protector)
            .unwrap();
        let (prepared, _, _) = coord.take_prepared();
        decode_update_reconnect(&prepared.unwrap(), unix_now(), &protector).unwrap()
    };
    let kept = restored(Vec::new());
    assert!(
        kept.muted && kept.deafened && kept.muted_before_deafen,
        "the audio of the captured tab counts"
    );
    let mut other = sample_envelope();
    other.expires = 0; // set for all tabs together
    other.addr = "127.0.0.1:9444".into();
    let mut nested = other.clone();
    nested.others.push(other.clone());
    let mut unusable = other.clone();
    unusable.addr = String::new();

    let few = restored(vec![other.clone(), unusable, nested]);
    assert_eq!(few.others.len(), 1);
    assert_eq!(few.others[0].addr, other.addr);
    assert_eq!(few.others[0].expires, few.expires);

    let many = restored(vec![other; 200]).others.len();
    assert!((10..200).contains(&many), "{many} tabs");
}

#[tokio::test]
async fn reconnect_backoff_schedule_budget_and_cancellation() {
    let start = Instant::now();
    let mut bo = ReconnectBackoff::new(
        Duration::from_millis(100),
        Duration::from_millis(350),
        4,
        Duration::from_secs(5),
    );
    assert_eq!(bo.next_delay_at(start), Some(Duration::from_millis(100)));
    assert_eq!(bo.next_delay_at(start), Some(Duration::from_millis(200)));
    assert_eq!(bo.next_delay_at(start), Some(Duration::from_millis(350)));
    assert_eq!(bo.next_delay_at(start), Some(Duration::from_millis(350)));
    assert_eq!(bo.next_delay_at(start), None, "max attempts exceeded");

    bo.reset();
    assert_eq!(bo.attempts(), 0);
    assert_eq!(
        bo.next_delay_at(start + Duration::from_secs(6)),
        Some(Duration::from_millis(100))
    );
    assert_eq!(
        bo.next_delay_at(start + Duration::from_secs(12)),
        None,
        "elapsed budget exceeded"
    );

    // Cancellation interrupts backoff wait immediately.
    let mut bo2 = ReconnectBackoff::new(
        Duration::from_secs(10),
        Duration::from_secs(10),
        3,
        Duration::from_secs(60),
    );
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let waiter = tokio::spawn(async move { bo2.wait_next(&c2).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("did not wake on cancel")
        .unwrap()
        .expect_err("expected cancelled");
    assert!(err.is_cancelled());
}

struct MockReconnectBackend {
    tabs: AtomicU32,
    can_activate: AtomicBool,
    activate_ok: AtomicBool,
    connect_connected: bool,
    live_connected: AtomicBool,
    drop_during_join: AtomicBool,
    handover_committed: bool,
    join_warning: Option<String>,
    events: Mutex<Vec<String>>,
    snapshot: Option<(UpdateReconnectEnvelope, String)>,
}

impl ReconnectBackend for MockReconnectBackend {
    fn snapshot_active_connection(&self) -> Option<(UpdateReconnectEnvelope, String)> {
        self.snapshot.clone()
    }
    fn tab_count(&self) -> usize {
        self.tabs.load(Ordering::SeqCst) as usize
    }
    fn emit_restoring(&self, privacy: AudioPrivacyState) {
        self.events.lock().unwrap().push(format!(
            "restoring:{}:{}:{}",
            privacy.muted, privacy.deafened, privacy.muted_before_deafen
        ));
    }
    fn connect<'a>(
        &'a self,
        _saved: &'a UpdateReconnectEnvelope,
        on_handover_begin: Option<HandoverBeginFn>,
    ) -> Pin<Box<dyn Future<Output = ConnectOutcome> + Send + 'a>> {
        Box::pin(async move {
            if let Some(cb) = on_handover_begin {
                let _ = cb().await;
            }
            self.live_connected
                .store(self.connect_connected, Ordering::SeqCst);
            ConnectOutcome {
                tab_id: "tab-1".into(),
                client_id: "client-1".into(),
                connected: self.connect_connected,
                failure: None,
                handover_committed: self.handover_committed,
            }
        })
    }
    fn join_channel<'a>(
        &'a self,
        _tab_id: &'a str,
        channel_id: i64,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap()
                .push(format!("join:{channel_id}"));
            if self.drop_during_join.load(Ordering::SeqCst) {
                self.live_connected.store(false, Ordering::SeqCst);
            }
            self.join_warning.clone()
        })
    }
    fn is_connected(&self, _tab_id: &str) -> bool {
        self.live_connected.load(Ordering::SeqCst)
    }
    fn can_activate_restored_tab(&self, _tab_id: &str) -> bool {
        self.can_activate.load(Ordering::SeqCst)
    }
    fn activate_restored_tab(
        &self,
        _tab_id: &str,
        _saved: &UpdateReconnectEnvelope,
        _connected: bool,
    ) -> bool {
        let ok = self.activate_ok.load(Ordering::SeqCst);
        self.events
            .lock()
            .unwrap()
            .push(if ok { "activated" } else { "activate_failed" }.into());
        ok
    }
    fn close_tab(&self, tab_id: &str) {
        self.events.lock().unwrap().push(format!("closed:{tab_id}"));
    }
    fn emit_voice_restored(&self, _tab_id: &str, _client_id: &str, channel_id: i64) {
        self.events
            .lock()
            .unwrap()
            .push(format!("voice_restored:{channel_id}"));
    }
    fn emit_disconnected(&self, tab_id: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("disconnected:{tab_id}"));
    }
}

#[tokio::test]
async fn reconnect_coordinator_consumes_once_respects_privacy_and_handover_drops() {
    let prot = PassThroughProtector { fail: false };
    let env = sample_envelope();
    let encoded = encode_update_reconnect(&env, &prot).unwrap();
    let tg = TransitionGuard::new();

    // Blocked while startup handoff is pending; does NOT consume envelope.
    tg.set_startup_pending(true);
    let coord = ReconnectCoordinator::new(Some(encoded.clone()), true);
    let backend = MockReconnectBackend {
        tabs: AtomicU32::new(0),
        can_activate: AtomicBool::new(true),
        activate_ok: AtomicBool::new(true),
        connect_connected: true,
        live_connected: AtomicBool::new(true),
        drop_during_join: AtomicBool::new(false),
        handover_committed: false,
        join_warning: None,
        events: Mutex::new(Vec::new()),
        snapshot: Some((env.clone(), "sess-1".into())),
    };
    let pending_res = coord
        .restore_update_connection(&tg, &backend, &prot, None, None)
        .await;
    assert!(!pending_res.attempted);

    // Once startup pending clears, consumes once with privacy-first ordering.
    tg.set_startup_pending(false);
    let res = coord
        .restore_update_connection(&tg, &backend, &prot, None, None)
        .await;
    assert!(res.attempted);
    assert_eq!(res.tab_id.as_deref(), Some("tab-1"));
    assert!(res.error.is_none());
    let events = backend.events.lock().unwrap().clone();
    assert_eq!(events[0], "restoring:true:true:false");
    assert!(events.contains(&"voice_restored:42".to_owned()));

    // Second call is a no-op.
    let second = coord
        .restore_update_connection(&tg, &backend, &prot, None, None)
        .await;
    assert!(!second.attempted);

    // Moved session that dropped after commit keeps the tab and requests reconnect.
    let r = UpdateReadiness::bind().await.unwrap();
    let addr = r.address();
    let nonce = r.nonce().to_owned();
    let cancel = CancelToken::with_timeout(Duration::from_secs(2));
    let serve =
        tokio::spawn(async move { serve_update_handover(&cancel, &r, 555, None, |_| {}).await });

    let incoming = Arc::new(IncomingUpdateHandover::new(
        UpdateHandoverConfig {
            version: 1,
            previous: "/tmp/.noxa-previous-1.exe".into(),
            old_hash: "a".repeat(64),
            new_hash: "b".repeat(64),
            browser_args: String::new(),
        },
        addr,
        nonce,
        555,
    ));
    let hooks = Arc::new(MockIncomingHooks {
        shown: AtomicU32::new(0),
        quits: AtomicU32::new(0),
        quitting: AtomicBool::new(false),
    });
    let drop_backend = MockReconnectBackend {
        tabs: AtomicU32::new(0),
        can_activate: AtomicBool::new(true),
        activate_ok: AtomicBool::new(true),
        connect_connected: false,
        live_connected: AtomicBool::new(false),
        drop_during_join: AtomicBool::new(false),
        handover_committed: true,
        join_warning: None,
        events: Mutex::new(Vec::new()),
        snapshot: None,
    };
    let coord2 = ReconnectCoordinator::new(Some(encoded), true);
    let drop_res = coord2
        .restore_update_connection(
            &tg,
            &drop_backend,
            &prot,
            Some(incoming.clone()),
            Some(hooks),
        )
        .await;
    assert!(drop_res.attempted);
    assert_eq!(drop_res.tab_id.as_deref(), Some("tab-1"));
    assert!(drop_res.reconnect, "moved tab must request reconnect");
    assert!(drop_res.error.is_none());
    assert!(serve.await.unwrap(), "old process must see Committed");
    assert!(incoming.settled());
}

// --- Window placement handoff tests -----------------------------------------

struct MockWindowBackend {
    capture_res: Mutex<Option<Result<Option<UpdateWindowPlacement>, Error>>>,
    applied: Mutex<Vec<UpdateWindowPlacement>>,
}

impl WindowPlacementBackend for MockWindowBackend {
    fn capture(&self) -> Result<Option<UpdateWindowPlacement>, Error> {
        self.capture_res.lock().unwrap().take().unwrap_or(Ok(None))
    }
    fn apply(&self, placement: UpdateWindowPlacement) -> Result<(), Error> {
        self.applied.lock().unwrap().push(placement);
        Ok(())
    }
}

#[test]
fn window_placement_bounds_and_one_shot_restore() {
    let now = unix_now();
    let valid = UpdateWindowPlacement {
        version: 1,
        expires: now + 60,
        left: 100,
        top: 70,
        right: 1124,
        bottom: 838,
        maximized: false,
    };
    let raw = serde_json::to_string(&valid).unwrap();
    assert_eq!(decode_update_window(&raw, now).unwrap(), valid);

    let invalid_cases = [
        UpdateWindowPlacement {
            expires: now - 60,
            ..valid
        },
        UpdateWindowPlacement {
            expires: now + 3600,
            ..valid
        },
        UpdateWindowPlacement {
            right: valid.left,
            ..valid
        },
        UpdateWindowPlacement {
            bottom: -100,
            ..valid
        },
        UpdateWindowPlacement {
            left: i32::MIN,
            right: i32::MAX,
            ..valid
        },
        UpdateWindowPlacement {
            left: -132_000,
            right: -131_000,
            ..valid
        },
        UpdateWindowPlacement {
            left: 131_000,
            right: 132_000,
            ..valid
        },
        UpdateWindowPlacement {
            version: 2,
            ..valid
        },
    ];
    for bad in invalid_cases {
        let s = serde_json::to_string(&bad).unwrap();
        assert!(decode_update_window(&s, now).is_err(), "accepted {bad:?}");
    }

    // Survives child environment construction.
    let child_env = update_child_environment(
        &[
            (UPDATE_WINDOW_ENV.into(), "encoded".into()),
            (UPDATE_READY_NONCE_ENV.into(), "old".into()),
        ],
        "127.0.0.1:1234",
        "new",
    );
    assert!(child_env.contains(&(UPDATE_WINDOW_ENV.into(), "encoded".into())));
    assert!(child_env.contains(&(UPDATE_READY_NONCE_ENV.into(), "new".into())));

    // Capture failure returns None (never forwards stale value).
    let fail_backend = MockWindowBackend {
        capture_res: Mutex::new(Some(Err(Error::msg("window gone")))),
        applied: Mutex::new(Vec::new()),
    };
    assert!(WindowHandoff::prepare_for_child(&fail_backend).is_none());

    // Normal launch never consumes placement; update launch restores once only.
    let encoded = encode_update_window(
        UpdateWindowPlacement {
            version: 1,
            expires: 0,
            left: -1800,
            top: 80,
            right: -500,
            bottom: 980,
            maximized: true,
        },
        now,
    )
    .unwrap();
    let backend = MockWindowBackend {
        capture_res: Mutex::new(None),
        applied: Mutex::new(Vec::new()),
    };
    let normal = WindowHandoff::new(Some(encoded.clone()), false);
    assert!(!normal.restore_once(&backend).unwrap());
    assert!(backend.applied.lock().unwrap().is_empty());

    let after = WindowHandoff::new(Some(encoded), true);
    assert!(after.restore_once(&backend).unwrap());
    assert!(!after.restore_once(&backend).unwrap());
    assert_eq!(backend.applied.lock().unwrap().len(), 1);
    assert!(backend.applied.lock().unwrap()[0].maximized);
}

// --- UpdaterEngine::apply_and_restart handover vs fallback vs rollback ------

struct SupportedHandoverPlatform;

impl HandoverPlatform for SupportedHandoverPlatform {
    fn is_supported(&self) -> bool {
        true
    }
    fn browser_arguments(&self) -> String {
        "--test".into()
    }
}

struct HandoverTestHooks {
    handover_ok: bool,
    quits: AtomicU32,
    events: Mutex<Vec<String>>,
}

impl RestartHooks for HandoverTestHooks {
    fn handover_possible(&self, _session_id: &str, token: &str) -> bool {
        self.handover_ok && token == "token"
    }
    fn emit_handover_event(&self, stage: &str) {
        self.events.lock().unwrap().push(stage.to_owned());
    }
    fn quit(&self) {
        self.quits.fetch_add(1, Ordering::SeqCst);
    }
    fn base_env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

struct HandoverSimLauncher {
    mode: &'static str,
    launches: AtomicU32,
}

struct SimpleChild {
    pid: u64,
    exit_rx: oneshot::Receiver<io::Result<i32>>,
    exited: Option<i32>,
    kill_tx: Option<oneshot::Sender<()>>,
}

impl ChildProcess for SimpleChild {
    fn pid(&self) -> u64 {
        self.pid
    }
    fn wait<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<i32>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(code) = self.exited {
                return Ok(code);
            }
            let res = (&mut self.exit_rx).await.unwrap_or(Ok(0));
            if let Ok(code) = res {
                self.exited = Some(code);
            }
            res
        })
    }
    fn kill<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(tx) = self.kill_tx.take() {
                let _ = tx.send(());
            }
            Ok(())
        })
    }
}

impl ProcessLauncher for HandoverSimLauncher {
    fn spawn(&self, _exe: &Path, env: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error> {
        let launch_num = self.launches.fetch_add(1, Ordering::SeqCst) + 1;
        let addr = env
            .iter()
            .find(|(k, _)| k == UPDATE_READY_ADDRESS_ENV)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let nonce = env
            .iter()
            .find(|(k, _)| k == UPDATE_READY_NONCE_ENV)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let has_handover = env.iter().any(|(k, _)| k == UPDATE_HANDOVER_ENV);
        let pid = 6000 + u64::from(launch_num);
        let mode = self.mode;

        let (exit_tx, exit_rx) = oneshot::channel();
        let (kill_tx, kill_rx) = oneshot::channel();

        tokio::spawn(async move {
            match (mode, has_handover) {
                ("handover_move", true) => {
                    let _ = confirm_update_readiness(&addr, &nonce, pid).await;
                    let _ =
                        send_update_handover_signal(&addr, &nonce, pid, HandoverSignal::Committing)
                            .await;
                    let _ =
                        send_update_handover_signal(&addr, &nonce, pid, HandoverSignal::Committed)
                            .await;
                    let _ = kill_rx.await;
                    let _ = exit_tx.send(Ok(0));
                }
                ("handover_fallback", true) => {
                    let _ = confirm_update_readiness(&addr, &nonce, pid).await;
                    let _ =
                        send_update_handover_signal(&addr, &nonce, pid, HandoverSignal::Abandoned)
                            .await;
                    let _ = kill_rx.await;
                    let _ = exit_tx.send(Ok(0));
                }
                ("handover_fallback", false) => {
                    let _ = confirm_update_readiness(&addr, &nonce, pid).await;
                    let _ = kill_rx.await;
                    let _ = exit_tx.send(Ok(0));
                }
                ("restart_rollback", _) => {
                    let _ = exit_tx.send(Ok(1));
                }
                _ => {
                    let _ = exit_tx.send(Ok(0));
                }
            }
        });

        Ok(Box::new(SimpleChild {
            pid,
            exit_rx,
            exited: None,
            kill_tx: Some(kill_tx),
        }))
    }
}

/// The built-in rename only works on Linux; other systems inject theirs.
struct TestExclusiveRename;

impl noxa_client_updater::ExclusiveRename for TestExclusiveRename {
    fn rename_no_replace(&self, source: &Path, destination: &Path) -> std::io::Result<()> {
        assert!(!destination.exists());
        fs::rename(source, destination)
    }
}

#[tokio::test]
async fn apply_and_restart_handover_fallback_and_rollback() {
    let prot = PassThroughProtector { fail: false };
    let env = sample_envelope();

    for mode in ["handover_move", "handover_fallback", "restart_rollback"] {
        let tmp = TempTestDir::new("restart");
        let exe = tmp.path().join("noxa.exe");
        fs::write(&exe, b"old binary").unwrap();
        let new_bytes = b"new binary";
        let new_hash: [u8; 32] = Sha256::digest(new_bytes).into();

        let launcher = Arc::new(HandoverSimLauncher {
            mode,
            launches: AtomicU32::new(0),
        });
        let engine = UpdaterEngine::new(UpdaterConfig {
            current_executable: exe.clone(),
            startup_timing: StartupVerificationConfig {
                startup_timeout: Duration::from_secs(2),
                startup_stability: Duration::from_millis(40),
                stop_timeout: Duration::from_secs(2),
            },
            handover_wait: Duration::from_secs(2),
            ..Default::default()
        })
        .with_launcher(launcher.clone())
        .with_exclusive_rename(Arc::new(TestExclusiveRename))
        .with_handover_platform(Arc::new(SupportedHandoverPlatform));

        engine
            .recovery()
            .apply_client_update(&exe, &new_bytes[..], new_hash)
            .unwrap();
        engine.operation().force_phase(UpdatePhase::Ready);

        let coord = ReconnectCoordinator::new(None, false);
        let backend = MockReconnectBackend {
            tabs: AtomicU32::new(1),
            can_activate: AtomicBool::new(true),
            activate_ok: AtomicBool::new(true),
            connect_connected: true,
            live_connected: AtomicBool::new(true),
            drop_during_join: AtomicBool::new(false),
            handover_committed: false,
            join_warning: None,
            events: Mutex::new(Vec::new()),
            snapshot: Some((env.clone(), "sess-1".into())),
        };
        coord
            .prepare_update_reconnect(false, false, false, false, &backend, &prot)
            .unwrap();

        let hooks = HandoverTestHooks {
            handover_ok: mode != "restart_rollback",
            quits: AtomicU32::new(0),
            events: Mutex::new(Vec::new()),
        };

        let res = engine.apply_and_restart(&coord, &hooks).await;
        match mode {
            "handover_move" => {
                assert!(res.is_ok(), "handover_move failed: {res:?}");
                assert_eq!(launcher.launches.load(Ordering::SeqCst), 1);
                assert_eq!(hooks.quits.load(Ordering::SeqCst), 1);
                assert!(engine.transition().is_quit_for_update());
            }
            "handover_fallback" => {
                assert!(res.is_ok(), "handover_fallback failed: {res:?}");
                assert_eq!(launcher.launches.load(Ordering::SeqCst), 2);
                assert_eq!(hooks.quits.load(Ordering::SeqCst), 1);
                assert_eq!(hooks.events.lock().unwrap().as_slice(), ["abandon"]);
            }
            "restart_rollback" => {
                let err = res.expect_err("rollback must return error");
                assert!(err.is_restored(), "expected restored, got {err}");
                assert_eq!(engine.phase(), UpdatePhase::Restored);
                assert_eq!(hooks.quits.load(Ordering::SeqCst), 0);
                assert_eq!(fs::read(&exe).unwrap(), b"old binary");
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn secret_types_redact_sensitive_fields_in_debug() {
    let mut env = sample_envelope();
    env.identity.x25519_private = "x25519-secret-material".into();
    env.resume_token = "super-secret-resume-token".into();

    let id_dbg = format!("{:?}", env.identity);
    assert!(id_dbg.contains("[REDACTED]"), "identity debug: {id_dbg}");
    assert!(!id_dbg.contains("BEGIN PRIVATE KEY"));
    assert!(!id_dbg.contains("x25519-secret-material"));

    let pw_dbg = format!("{:?}", env.passwords);
    assert!(pw_dbg.contains("[REDACTED]"), "passwords debug: {pw_dbg}");
    assert!(!pw_dbg.contains("account-secret"));
    assert!(!pw_dbg.contains("server-secret"));

    let env_dbg = format!("{env:?}");
    assert!(env_dbg.contains("[REDACTED]"), "envelope debug: {env_dbg}");
    assert!(!env_dbg.contains("BEGIN PRIVATE KEY"));
    assert!(!env_dbg.contains("x25519-secret-material"));
    assert!(!env_dbg.contains("account-secret"));
    assert!(!env_dbg.contains("server-secret"));
    assert!(!env_dbg.contains("super-secret-resume-token"));
}

#[tokio::test]
async fn handover_commits_on_activation_failure_and_rechecks_live_connectivity() {
    let prot = PassThroughProtector { fail: false };
    let env = sample_envelope();
    let encoded = encode_update_reconnect(&env, &prot).unwrap();
    let tg = TransitionGuard::new();

    // 1. When moved == true and activate_restored_tab returns false, handover
    //    MUST still commit (never abandon) and emit_disconnected if disconnected.
    let r = UpdateReadiness::bind().await.unwrap();
    let addr = r.address();
    let nonce = r.nonce().to_owned();
    let cancel = CancelToken::with_timeout(Duration::from_secs(2));
    let serve =
        tokio::spawn(async move { serve_update_handover(&cancel, &r, 601, None, |_| {}).await });

    let incoming = Arc::new(IncomingUpdateHandover::new(
        UpdateHandoverConfig {
            version: 1,
            previous: "/tmp/.noxa-previous-1.exe".into(),
            old_hash: "a".repeat(64),
            new_hash: "b".repeat(64),
            browser_args: String::new(),
        },
        addr,
        nonce,
        601,
    ));
    let hooks = Arc::new(MockIncomingHooks {
        shown: AtomicU32::new(0),
        quits: AtomicU32::new(0),
        quitting: AtomicBool::new(false),
    });
    let activate_fail_backend = MockReconnectBackend {
        tabs: AtomicU32::new(0),
        can_activate: AtomicBool::new(true),
        activate_ok: AtomicBool::new(false),
        connect_connected: false,
        live_connected: AtomicBool::new(false),
        drop_during_join: AtomicBool::new(false),
        handover_committed: true,
        join_warning: None,
        events: Mutex::new(Vec::new()),
        snapshot: None,
    };
    let coord = ReconnectCoordinator::new(Some(encoded.clone()), true);
    let res = coord
        .restore_update_connection(
            &tg,
            &activate_fail_backend,
            &prot,
            Some(incoming.clone()),
            Some(hooks.clone()),
        )
        .await;
    assert!(res.error.is_some());
    assert!(
        serve.await.unwrap(),
        "old process must see Committed, not Abandoned"
    );
    assert!(incoming.settled());
    assert_eq!(hooks.quits.load(Ordering::SeqCst), 0);
    assert!(
        activate_fail_backend
            .events
            .lock()
            .unwrap()
            .contains(&"disconnected:tab-1".to_owned())
    );

    // 2. Connection starts connected in connect() but drops during join_channel():
    //    live is_connected() check catches the disconnect instead of trusting stale outcome.connected.
    let r2 = UpdateReadiness::bind().await.unwrap();
    let addr2 = r2.address();
    let nonce2 = r2.nonce().to_owned();
    let cancel2 = CancelToken::with_timeout(Duration::from_secs(2));
    let serve2 =
        tokio::spawn(async move { serve_update_handover(&cancel2, &r2, 602, None, |_| {}).await });

    let incoming2 = Arc::new(IncomingUpdateHandover::new(
        UpdateHandoverConfig {
            version: 1,
            previous: "/tmp/.noxa-previous-1.exe".into(),
            old_hash: "a".repeat(64),
            new_hash: "b".repeat(64),
            browser_args: String::new(),
        },
        addr2,
        nonce2,
        602,
    ));
    let hooks2 = Arc::new(MockIncomingHooks {
        shown: AtomicU32::new(0),
        quits: AtomicU32::new(0),
        quitting: AtomicBool::new(false),
    });
    let live_drop_backend = MockReconnectBackend {
        tabs: AtomicU32::new(0),
        can_activate: AtomicBool::new(true),
        activate_ok: AtomicBool::new(true),
        connect_connected: true,
        live_connected: AtomicBool::new(true),
        drop_during_join: AtomicBool::new(true),
        handover_committed: true,
        join_warning: None,
        events: Mutex::new(Vec::new()),
        snapshot: None,
    };
    let coord2 = ReconnectCoordinator::new(Some(encoded), true);
    let res2 = coord2
        .restore_update_connection(
            &tg,
            &live_drop_backend,
            &prot,
            Some(incoming2.clone()),
            Some(hooks2),
        )
        .await;
    assert!(
        res2.reconnect,
        "live disconnect after join_channel must request reconnect"
    );
    assert_eq!(res2.tab_id.as_deref(), Some("tab-1"));
    assert!(
        !live_drop_backend
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.starts_with("voice_restored"))
    );
    assert!(serve2.await.unwrap());
}

#[tokio::test]
async fn handover_awaits_ack_write_completion_before_returning() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (sig, want_moved) in [
        (HandoverSignal::Committed, true),
        (HandoverSignal::Abandoned, false),
    ] {
        let r = UpdateReadiness::bind().await.unwrap();
        let addr = r.address();
        let nonce_bytes = hex::decode(r.nonce()).unwrap();
        let cancel = CancelToken::with_timeout(Duration::from_secs(2));

        let server =
            tokio::spawn(
                async move { serve_update_handover(&cancel, &r, 777, None, |_| {}).await },
            );

        let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let mut msg = [0u8; 41];
        msg[..32].copy_from_slice(&nonce_bytes);
        msg[32..40].copy_from_slice(&777u64.to_be_bytes());
        msg[40] = sig as u8;
        stream.write_all(&msg).await.unwrap();

        // Wait until serve_update_handover has returned; by the time it returns,
        // the 1-byte ACK MUST already be written and readable on the socket.
        let moved = server.await.unwrap();
        assert_eq!(moved, want_moved);

        let mut ack = [0u8; 1];
        tokio::time::timeout(Duration::from_millis(500), stream.read_exact(&mut ack))
            .await
            .expect("ACK was not written before serve_update_handover returned")
            .expect("read ACK");
        assert_eq!(ack[0], 1);
    }
}

#[tokio::test]
async fn launch_handover_returns_no_fallback_when_recovery_is_busy() {
    use noxa_client_updater::recovery::RecoveryManager;

    let tmp = TempTestDir::new("ho-busy");
    let exe = tmp.path().join("noxa.exe");
    fs::write(&exe, b"old").unwrap();
    let new_bytes = b"new";
    let new_hash: [u8; 32] = Sha256::digest(new_bytes).into();

    let recovery = Arc::new(RecoveryManager::new());
    recovery
        .apply_client_update(&exe, &new_bytes[..], new_hash)
        .unwrap();

    // First handover holds the RecoveryManager lock waiting on a silent child.
    let started = Arc::new(tokio::sync::Notify::new());
    struct SilentLauncher {
        started: Arc<tokio::sync::Notify>,
    }
    impl ProcessLauncher for SilentLauncher {
        fn spawn(
            &self,
            _exe: &Path,
            _env: &[(String, String)],
        ) -> Result<Box<dyn ChildProcess>, Error> {
            self.started.notify_one();
            let (exit_tx, exit_rx) = oneshot::channel();
            let (kill_tx, kill_rx) = oneshot::channel();
            tokio::spawn(async move {
                let _ = kill_rx.await;
                let _ = exit_tx.send(Ok(0));
            });
            Ok(Box::new(SimpleChild {
                pid: 8888,
                exit_rx,
                exited: None,
                kill_tx: Some(kill_tx),
            }))
        }
    }

    let rec1 = Arc::clone(&recovery);
    let exe1 = exe.clone();
    let started1 = Arc::clone(&started);
    let first = tokio::spawn(async move {
        let launcher = SilentLauncher { started: started1 };
        launch_handover_client(
            &rec1,
            &exe1,
            &[],
            &launcher,
            &SupportedHandoverPlatform,
            Duration::from_millis(200),
            Duration::from_millis(200),
            |_| {},
        )
        .await
    });

    started.notified().await;

    // Concurrent handover call while lock is held MUST fail with fallback: false.
    let dummy_launcher = SilentLauncher {
        started: Arc::new(tokio::sync::Notify::new()),
    };
    let busy = launch_handover_client(
        &recovery,
        &exe,
        &[],
        &dummy_launcher,
        &SupportedHandoverPlatform,
        Duration::from_millis(200),
        Duration::from_millis(200),
        |_| {},
    )
    .await;
    assert!(!busy.moved);
    assert!(!busy.fallback, "busy recovery must not allow fallback");
    assert!(matches!(busy.error, Some(Error::OperationBusy(_))));

    let _ = first.await.unwrap();
}

#[tokio::test]
async fn coderabbit_wave7b_regressions_handover_env_watch_hash_and_startup_lock() {
    // 1. update_child_environment strips stale NOXA_UPDATE_HANDOVER.
    let base = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            UPDATE_HANDOVER_ENV.to_owned(),
            r#"{"version":1}"#.to_owned(),
        ),
    ];
    let clean =
        noxa_client_updater::update_child_environment(&base, "127.0.0.1:9999", &"aa".repeat(32));
    assert!(
        !clean
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(UPDATE_HANDOVER_ENV)),
        "update_child_environment must strip stale NOXA_UPDATE_HANDOVER"
    );

    // 2. watch_parent returning Err does NOT mark parent gone or settle handover.
    let cfg = UpdateHandoverConfig {
        version: 1,
        previous: "/tmp/.noxa-previous-err.exe".into(),
        old_hash: "a".repeat(64),
        new_hash: "b".repeat(64),
        browser_args: String::new(),
    };
    let h = Arc::new(IncomingUpdateHandover::new(
        cfg,
        "127.0.0.1:1".into(),
        "00".repeat(32),
        101,
    ));
    let hooks = Arc::new(MockIncomingHooks {
        shown: AtomicU32::new(0),
        quits: AtomicU32::new(0),
        quitting: AtomicBool::new(false),
    });
    h.watch_parent(
        async { Err(Error::msg("cannot open parent handle")) },
        hooks.clone(),
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !h.settled(),
        "failed parent watch must not mark parent gone"
    );
    assert_eq!(hooks.shown.load(Ordering::SeqCst), 0);

    // 3. remove_previous retains backup when installed exe hash mismatches authenticated new_hash.
    let tmp_dir = std::env::temp_dir().join(format!("noxa-w7b-cr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cur = tmp_dir.join("noxa.exe");
    let prev = tmp_dir.join(".noxa-previous-99.exe");
    std::fs::write(&cur, b"tampered-replacement").unwrap();
    std::fs::write(&prev, b"verified-old-binary").unwrap();
    let old_hash = hex::encode(noxa_client_updater::hash_update_executable(&prev).unwrap());
    let wrong_new_hash = "c".repeat(64);
    struct PathHooks(std::path::PathBuf);
    impl IncomingHandoverHooks for PathHooks {
        fn show_window(&self) {}
        fn quit(&self) {}
        fn is_quitting(&self) -> bool {
            false
        }
        fn current_executable(&self) -> Option<std::path::PathBuf> {
            Some(self.0.clone())
        }
    }
    let h_hash = IncomingUpdateHandover::new(
        UpdateHandoverConfig {
            version: 1,
            previous: prev.to_string_lossy().into_owned(),
            old_hash,
            new_hash: wrong_new_hash,
            browser_args: String::new(),
        },
        "127.0.0.1:1".into(),
        "00".repeat(32),
        102,
    );
    h_hash.remove_previous(&PathHooks(cur));
    assert!(
        prev.exists(),
        "backup must be retained when current exe disagrees with authenticated new_hash"
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 4. Concurrent StartupConfirmation::confirm waits for first handshake to finish.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let nonce = "11".repeat(32);
    let (accepted_tx, accepted_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 40];
            let _ = s.read_exact(&mut buf).await;
            let _ = accepted_tx.send(());
            let _ = release_rx.await;
            let _ = s.write_all(&[1u8]).await;
        }
    });
    let sc = Arc::new(noxa_client_updater::StartupConfirmation::from_env(
        |k| match k {
            "NOXA_UPDATE_READY_ADDRESS" => Some(addr.clone()),
            "NOXA_UPDATE_READY_NONCE" => Some(nonce.clone()),
            _ => None,
        },
    ));
    let sc1 = Arc::clone(&sc);
    let c1 = tokio::spawn(async move { sc1.confirm(777).await });
    accepted_rx.await.unwrap();
    let sc2 = Arc::clone(&sc);
    let mut c2 = tokio::spawn(async move { sc2.confirm(777).await });
    // Second caller MUST still be pending while first handshake has not received ack.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut c2)
            .await
            .is_err(),
        "second confirm() must wait for first handshake completion"
    );
    let _ = release_tx.send(());
    c1.await.unwrap().expect("first confirm succeeds");
    c2.await
        .unwrap()
        .expect("second confirm succeeds after first");
    let _ = srv.await;
}
