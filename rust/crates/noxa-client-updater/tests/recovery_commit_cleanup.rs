//! Tests for single-flight `UpdateOperation` & `TransitionGuard`, staged
//! commit hash refusal, reservation identity cleanup, atomic no-replace rename,
//! verified backup cleanup, startup readiness handshake, and full
//! `RecoveryManager::launch_updated_client` rollback & recovery scenarios.

use std::collections::HashMap;
use std::fs::{self, File};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use noxa_client_updater::cleanup::{capture_update_backup, finish_update_backup_cleanup};
use noxa_client_updater::commit::{
    CommitOptions, CommitStepError, WINDOWS_SHARING_VIOLATION_ERRNO, apply_staged_binary,
    capture_reservation_identity, commit_binary, is_retryable_commit_rename,
    remove_client_update_reservation,
};
use noxa_client_updater::recovery::{
    AppliedClientUpdate, ChildProcess, ProcessLauncher, RecoveryManager, StartupVerificationConfig,
    complete_client_update_recovery, hash_update_executable, stop_updated_client,
};
use noxa_client_updater::restore_rename::rename_no_replace;
use noxa_client_updater::{
    CancelToken, Error, StartupConfirmation, TransitionGuard, UPDATE_READY_ADDRESS_ENV,
    UPDATE_READY_NONCE_ENV, UPDATE_RESTORED_ENV, UPDATE_STARTUP_PENDING_MESSAGE, UpdateOperation,
    UpdatePhase, UpdateReadiness, confirm_update_readiness, restored_child_environment,
    update_child_environment, update_launched_process,
};

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random");
        let path =
            std::env::temp_dir().join(format!("noxa-updater-rec-{label}-{}", hex::encode(rnd)));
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

#[test]
fn operation_single_flight_cancellation_and_transition_guard() {
    let phases = Arc::new(Mutex::new(Vec::new()));
    let phases_cb = Arc::clone(&phases);
    let op = UpdateOperation::new().with_phase_callback(move |p| {
        phases_cb.lock().unwrap().push(p);
    });

    assert!(!op.cancel(), "idle cancellation must be rejected");
    let (token, guard) = op.begin(Duration::from_secs(30)).expect("begin");
    assert_eq!(op.phase(), UpdatePhase::Downloading);
    assert!(op.snapshot().cancellable);

    // Concurrent begin rejected.
    assert!(op.begin(Duration::from_secs(30)).is_err());

    // Transition to verifying disables cancellation.
    op.set_phase(&token, UpdatePhase::Verifying)
        .expect("verifying");
    assert!(!op.cancel(), "verification must not be cancellable");
    assert!(!token.is_cancelled());
    drop(guard);

    // Cancelled download cannot enter verification.
    let (token2, guard2) = op.begin(Duration::from_secs(30)).expect("begin 2");
    assert!(op.cancel());
    let err = op
        .set_phase(&token2, UpdatePhase::Verifying)
        .expect_err("cancelled download entered verification");
    assert!(err.is_cancelled());
    drop(guard2);

    // Ready state blocks a fresh download until restored.
    op.force_phase(UpdatePhase::Ready);
    assert!(op.begin(Duration::from_secs(30)).is_err());
    op.force_phase(UpdatePhase::Restored);
    let (_t3, g3) = op
        .begin(Duration::from_secs(30))
        .expect("retry after restored");
    drop(g3);

    // TransitionGuard blocks mutations while startup handoff is pending.
    let tg = TransitionGuard::new();
    assert!(tg.check_allowed().is_ok());
    tg.set_startup_pending(true);
    let err = tg.check_allowed().expect_err("must block");
    assert_eq!(err.to_string(), UPDATE_STARTUP_PENDING_MESSAGE);
    tg.set_startup_pending(false);
    assert!(tg.check_allowed().is_ok());
}

#[test]
fn apply_refuses_bytes_other_than_signed_before_staging() {
    let tmp = TempTestDir::new("hash-refuse");
    let exe = tmp.path().join("noxa.exe");
    fs::write(&exe, b"original binary").unwrap();
    let before = hash_update_executable(&exe).unwrap();

    let recovery =
        RecoveryManager::new().with_exclusive_rename(Arc::new(PortableTestExclusiveRename));
    let wrong_signed: [u8; 32] = Sha256::digest(b"signed").into();
    let err = recovery
        .apply_client_update(&exe, &b"swapped"[..], wrong_signed)
        .expect_err("asset with wrong hash was applied");
    assert!(err.to_string().contains("wrong checksum"), "got: {err}");
    assert!(recovery.pending().is_none());
    assert_eq!(hash_update_executable(&exe).unwrap(), before);
    assert!(
        !tmp.path().join(".noxa.exe.new").exists(),
        "staged binary must not be written on hash mismatch"
    );
}

#[test]
fn reservation_cleanup_requires_original_identity() {
    for changed in [false, true] {
        let tmp = TempTestDir::new("res-id");
        let path = tmp.path().join(".noxa-previous-test.exe");
        let file = File::create(&path).unwrap();
        let identity = capture_reservation_identity(&file).unwrap();
        drop(file);

        if changed {
            fs::rename(&path, tmp.path().join("original-reservation")).unwrap();
            fs::write(&path, b"").unwrap();
        }
        remove_client_update_reservation(&path, &identity);
        if changed {
            assert!(
                fs::symlink_metadata(&path).is_ok(),
                "external empty file was removed"
            );
        } else {
            assert!(
                fs::symlink_metadata(&path).is_err(),
                "owned reservation was not removed"
            );
        }
    }
}

#[test]
fn retryable_commit_rename_strictly_scoped() {
    let options = CommitOptions {
        target_path: PathBuf::from("/app/noxa.exe"),
        old_save_path: PathBuf::from("/app/.noxa-previous-1.exe"),
        checksum: [0u8; 32],
        old_save_reservation: None,
    };
    let sharing = CommitStepError {
        op: "rename",
        old: options.target_path.clone(),
        new: options.old_save_path.clone(),
        io_error: io::Error::from_raw_os_error(WINDOWS_SHARING_VIOLATION_ERRNO),
        rollback_error: None,
    };
    assert!(is_retryable_commit_rename(&sharing, &options, true));
    assert!(!is_retryable_commit_rename(&sharing, &options, false));

    let with_rollback = CommitStepError {
        op: "rename",
        old: options.target_path.clone(),
        new: options.old_save_path.clone(),
        io_error: io::Error::from_raw_os_error(WINDOWS_SHARING_VIOLATION_ERRNO),
        rollback_error: Some(io::Error::other("rb")),
    };
    assert!(!is_retryable_commit_rename(&with_rollback, &options, true));

    let second_rename = CommitStepError {
        op: "rename",
        old: PathBuf::from("/app/.noxa.exe.new"),
        new: options.target_path.clone(),
        io_error: io::Error::from_raw_os_error(WINDOWS_SHARING_VIOLATION_ERRNO),
        rollback_error: None,
    };
    assert!(!is_retryable_commit_rename(&second_rename, &options, true));
}

struct PortableTestExclusiveRename;

impl noxa_client_updater::ExclusiveRename for PortableTestExclusiveRename {
    fn rename_no_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
        fs::hard_link(source, destination)?;
        fs::remove_file(source)
    }
}

#[test]
fn recovery_move_does_not_replace_existing_destination() {
    let tmp = TempTestDir::new("noreplace");
    let source = tmp.path().join("source.exe");
    let dest = tmp.path().join("destination.exe");
    fs::write(&source, b"owned").unwrap();
    fs::write(&dest, b"external").unwrap();

    // Test platform-specific default adapter separately.
    let default_err = rename_no_replace(&source, &dest).expect_err("existing dest replaced");
    #[cfg(not(target_os = "linux"))]
    assert_eq!(default_err.kind(), io::ErrorKind::Unsupported);
    #[cfg(target_os = "linux")]
    let _ = default_err;
    assert_eq!(fs::read(&source).unwrap(), b"owned");
    assert_eq!(fs::read(&dest).unwrap(), b"external");

    // Test portable exclusive rename adapter (succeeds on Linux, Windows, macOS).
    let renamer = PortableTestExclusiveRename;
    assert!(
        noxa_client_updater::ExclusiveRename::rename_no_replace(&renamer, &source, &dest).is_err(),
        "existing destination replaced"
    );
    fs::remove_file(&dest).unwrap();
    noxa_client_updater::ExclusiveRename::rename_no_replace(&renamer, &source, &dest)
        .expect("move into absent dest");
    assert!(!source.exists());
    assert_eq!(fs::read(&dest).unwrap(), b"owned");
}

#[test]
fn recovery_completion_rejects_unverified_restored_image() {
    let tmp = TempTestDir::new("complete-verify");
    let target = tmp.path().join("client.exe");
    let failed = tmp.path().join("failed.exe");
    fs::write(&target, b"unexpected replacement").unwrap();
    fs::write(&failed, b"retained failed image").unwrap();

    let pending = AppliedClientUpdate {
        target,
        previous: tmp.path().join(".noxa-previous-1.exe"),
        old_hash: Sha256::digest(b"verified original").into(),
        new_hash: Sha256::digest(b"verified new").into(),
        handoff: false,
        retain_failed_image: false,
    };
    let err = complete_client_update_recovery(&pending, &failed, Error::msg("startup failed"));
    assert!(!err.is_restored(), "uncertain restoration accepted: {err}");
    assert_eq!(fs::read(&failed).unwrap(), b"retained failed image");
}

#[test]
fn backup_cleanup_only_removes_verified_owned_backup() {
    let make_fixture = || {
        let tmp = TempTestDir::new("cleanup");
        let target = tmp.path().join("noxa.exe");
        let previous = tmp.path().join(".noxa-previous-owned.exe");
        fs::write(&target, b"verified new").unwrap();
        fs::write(&previous, b"verified old").unwrap();
        let old_hash: [u8; 32] = Sha256::digest(b"verified old").into();
        let new_hash: [u8; 32] = Sha256::digest(b"verified new").into();
        let backup = capture_update_backup(&target, &previous, old_hash).unwrap();
        (tmp, target, previous, backup, old_hash, new_hash)
    };

    // Happy path: removes only owned backup; keeps unrelated backup & profile.
    {
        let (tmp, target, previous, backup, _, new_hash) = make_fixture();
        let unrelated = tmp.path().join(".noxa-previous-other-session.exe");
        let profile = tmp.path().join("profile.fixture");
        fs::write(&unrelated, b"untouched").unwrap();
        fs::write(&profile, b"untouched").unwrap();

        backup.remove(&target, new_hash).expect("cleanup");
        assert!(!previous.exists());
        assert_eq!(fs::read(&unrelated).unwrap(), b"untouched");
        assert_eq!(fs::read(&profile).unwrap(), b"untouched");
        // Idempotent when already removed.
        backup.remove(&target, new_hash).expect("already removed");
    }

    // Tampered target/backup/identity/missing target all retain backup.
    for scenario in [
        "new contents",
        "old contents",
        "old identity",
        "missing target",
    ] {
        let (_tmp, target, previous, backup, _, new_hash) = make_fixture();
        match scenario {
            "new contents" => fs::write(&target, b"other update").unwrap(),
            "old contents" => fs::write(&previous, b"other backup").unwrap(),
            "old identity" => {
                let saved = previous.with_extension("exe.saved");
                fs::rename(&previous, &saved).unwrap();
                fs::write(&previous, b"verified old").unwrap();
            }
            "missing target" => fs::remove_file(&target).unwrap(),
            _ => unreachable!(),
        }
        assert!(
            backup.remove(&target, new_hash).is_err(),
            "{scenario}: changed transaction accepted"
        );
        assert!(
            fs::symlink_metadata(&previous).is_ok(),
            "{scenario}: unverified backup was removed"
        );
    }

    // Rejects unowned paths and wrong hashes.
    {
        let (_tmp, target, previous, _, old_hash, _) = make_fixture();
        assert!(capture_update_backup(&target, &target, old_hash).is_err());
        assert!(
            capture_update_backup(&target, Path::new(".noxa-previous-owned.exe"), old_hash)
                .is_err()
        );
        assert!(
            capture_update_backup(&target, &target.with_file_name("other.exe"), old_hash).is_err()
        );
        let wrong_hash: [u8; 32] = Sha256::digest(b"wrong").into();
        assert!(capture_update_backup(&target, &previous, wrong_hash).is_err());
    }

    // Multi-snapshot cleanup (independent legacy snapshot + owned backup).
    {
        let (tmp, target, previous, backup, old_hash, new_hash) = make_fixture();
        let snapshot = tmp.path().join(".noxa-previous-bootstrap-independent.exe");
        fs::write(&snapshot, b"verified old").unwrap();
        let second = capture_update_backup(&target, &snapshot, old_hash);
        finish_update_backup_cleanup(&target, new_hash, second);
        finish_update_backup_cleanup(&target, new_hash, Ok(backup));
        assert!(!previous.exists());
        assert!(!snapshot.exists());
    }
}

#[tokio::test]
async fn startup_readiness_handshake_and_concurrent_confirmation() {
    // Rejects untrusted endpoints.
    let zero_nonce = hex::encode([0u8; 32]);
    for addr in [
        "example.com:1234",
        "127.0.0.2:1234",
        "127.0.0.1:0",
        "127.0.0.1:65536",
        "http://127.0.0.1:1234",
    ] {
        assert!(
            confirm_update_readiness(addr, &zero_nonce, 42)
                .await
                .is_err(),
            "accepted untrusted endpoint {addr}"
        );
    }

    // Rejects wrong nonce and wrong PID, accepts exact match.
    let readiness = UpdateReadiness::bind().await.unwrap();
    let addr = readiness.address();
    let nonce = readiness.nonce().to_owned();
    let cancel = CancelToken::with_timeout(Duration::from_secs(2));
    let expected_pid = 1234u64;

    let waiter = tokio::spawn(async move { readiness.wait(&cancel, expected_pid).await });
    assert!(
        confirm_update_readiness(&addr, &zero_nonce, expected_pid)
            .await
            .is_err()
    );
    assert!(
        confirm_update_readiness(&addr, &nonce, expected_pid + 1)
            .await
            .is_err()
    );
    confirm_update_readiness(&addr, &nonce, expected_pid)
        .await
        .expect("exact match");
    waiter.await.unwrap().expect("wait succeeded");

    // Cancellation closes blocked client connection promptly.
    let r2 = UpdateReadiness::bind().await.unwrap();
    let addr2 = r2.address();
    let c2 = CancelToken::new();
    let c2_wait = c2.clone();
    let w2 = tokio::spawn(async move { r2.wait(&c2_wait, 1234).await });
    let _conn = tokio::net::TcpStream::connect(&addr2).await.unwrap();
    c2.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), w2)
        .await
        .expect("wait did not exit on cancel")
        .unwrap()
        .expect_err("cancelled wait succeeded");
    assert!(err.is_cancelled());

    // Environment builders strip stale readiness & restored markers.
    let env = vec![
        ("PATH".into(), "example".into()),
        (UPDATE_READY_ADDRESS_ENV.into(), "stale".into()),
        (UPDATE_READY_NONCE_ENV.into(), "stale".into()),
    ];
    let child = update_child_environment(&env, "127.0.0.1:1234", "new");
    assert_eq!(child.len(), 3);
    assert_eq!(child[0], ("PATH".into(), "example".into()));
    assert_eq!(
        child[1],
        (UPDATE_READY_ADDRESS_ENV.into(), "127.0.0.1:1234".into())
    );
    assert_eq!(child[2], (UPDATE_READY_NONCE_ENV.into(), "new".into()));

    let restored = restored_child_environment(
        &[("PATH".into(), "example".into())],
        "127.0.0.1:1234",
        "new",
    );
    assert_eq!(
        restored.last().unwrap(),
        &(UPDATE_RESTORED_ENV.into(), "1".into())
    );
    let next_child = update_child_environment(&restored, "127.0.0.1:1234", "next");
    assert!(!next_child.iter().any(|(k, _)| k == UPDATE_RESTORED_ENV));

    // update_launched_process requires both variables.
    let mut map = HashMap::new();
    assert!(!update_launched_process(|k| map.get(k).cloned()));
    map.insert(UPDATE_READY_ADDRESS_ENV, "127.0.0.1:1".to_owned());
    assert!(!update_launched_process(|k| map.get(k).cloned()));
    map.insert(UPDATE_READY_NONCE_ENV, "ab".to_owned());
    assert!(update_launched_process(|k| map.get(k).cloned()));

    // 16 concurrent callers acknowledge once and stay idempotent.
    let r3 = UpdateReadiness::bind().await.unwrap();
    let env3 = HashMap::from([
        (UPDATE_READY_ADDRESS_ENV, r3.address()),
        (UPDATE_READY_NONCE_ENV, r3.nonce().to_owned()),
    ]);
    let confirm = Arc::new(StartupConfirmation::from_env(|k| env3.get(k).cloned()));
    assert!(confirm.started_after_update(false));
    assert!(!confirm.started_after_update(true));
    assert!(!confirm.update_restored());

    let c3 = CancelToken::with_timeout(Duration::from_secs(2));
    let w3 = tokio::spawn(async move { r3.wait(&c3, 9999).await });

    let mut handles = Vec::new();
    for _ in 0..16 {
        let cf = Arc::clone(&confirm);
        handles.push(tokio::spawn(async move { cf.confirm(9999).await }));
    }
    for h in handles {
        h.await.unwrap().expect("concurrent confirm");
    }
    w3.await.unwrap().expect("readiness confirmed");
    confirm.confirm(9999).await.expect("idempotent repeat");
}

// --- Full RecoveryManager::launch_updated_client matrix ---------------------

struct SimulatedChild {
    pid: u64,
    exit_rx: oneshot::Receiver<io::Result<i32>>,
    exited: Option<i32>,
    kill_tx: Option<oneshot::Sender<()>>,
}

impl ChildProcess for SimulatedChild {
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

struct SimulatedLauncher {
    mode: &'static str,
    pid: u64,
}

impl ProcessLauncher for SimulatedLauncher {
    fn spawn(&self, _exe: &Path, env: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error> {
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
        let pid = self.pid;
        let mode = self.mode;

        let (exit_tx, exit_rx) = oneshot::channel();
        let (kill_tx, kill_rx) = oneshot::channel();

        tokio::spawn(async move {
            match mode {
                "exit" | "changed backup" => {
                    let _ = exit_tx.send(Ok(17));
                }
                "timeout" => {
                    let _ = kill_rx.await;
                    let _ = exit_tx.send(Ok(-1));
                }
                "wrong nonce" => {
                    let mut raw = hex::decode(&nonce).unwrap();
                    raw[0] ^= 1;
                    let _ = confirm_update_readiness(&addr, &hex::encode(raw), pid).await;
                    let _ = kill_rx.await;
                    let _ = exit_tx.send(Ok(-1));
                }
                "crash after ready" => {
                    let _ = confirm_update_readiness(&addr, &nonce, pid).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = exit_tx.send(Ok(21));
                }
                "ready" => {
                    let _ = confirm_update_readiness(&addr, &nonce, pid).await;
                    let _ = kill_rx.await;
                    let _ = exit_tx.send(Ok(0));
                }
                _ => unreachable!(),
            }
        });

        Ok(Box::new(SimulatedChild {
            pid,
            exit_rx,
            exited: None,
            kill_tx: Some(kill_tx),
        }))
    }
}

#[tokio::test]
async fn recovery_launch_lifecycle_matrix() {
    let original = b"previous working executable bytes".to_vec();
    let payload = b"new verified executable bytes".to_vec();
    let payload_hash: [u8; 32] = Sha256::digest(&payload).into();

    for mode in [
        "ready",
        "exit",
        "timeout",
        "wrong nonce",
        "crash after ready",
        "changed installed",
        "changed backup",
    ] {
        let tmp = TempTestDir::new("lifecycle");
        let exe = tmp.path().join("noxa-copy.exe");
        fs::write(&exe, &original).unwrap();
        let user_data = tmp.path().join("user-data.fixture");
        fs::write(&user_data, b"settings survive").unwrap();

        let recovery =
            RecoveryManager::new().with_exclusive_rename(Arc::new(PortableTestExclusiveRename));
        let applied = recovery
            .apply_client_update(&exe, &payload[..], payload_hash)
            .expect("apply");
        // Duplicate apply rejected while pending.
        assert!(
            recovery
                .apply_client_update(&exe, &payload[..], payload_hash)
                .is_err()
        );

        if mode == "changed installed" {
            fs::write(&exe, b"external replacement must not be overwritten").unwrap();
        }
        if mode == "changed backup" {
            let saved = applied.previous.with_extension("exe.saved");
            fs::rename(&applied.previous, &saved).unwrap();
            fs::write(&applied.previous, b"not the previous executable").unwrap();
        }

        let launcher = SimulatedLauncher { mode, pid: 7777 };
        let timing = StartupVerificationConfig {
            startup_timeout: if mode == "timeout" || mode == "wrong nonce" {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(2)
            },
            startup_stability: Duration::from_millis(100),
            stop_timeout: Duration::from_secs(2),
        };

        let res = recovery
            .launch_updated_client(&exe, &[], &launcher, timing)
            .await;

        assert_eq!(fs::read(&user_data).unwrap(), b"settings survive");

        match mode {
            "ready" => {
                assert!(res.is_ok(), "ready failed: {res:?}");
                assert!(recovery.pending().is_none());
                assert_eq!(fs::read(&exe).unwrap(), payload);
                assert!(
                    !applied.previous.exists(),
                    "owned backup was not cleaned up"
                );
            }
            "changed installed" => {
                let err = res.expect_err("changed installed accepted");
                assert!(!err.is_restored());
                assert_eq!(
                    fs::read(&exe).unwrap(),
                    b"external replacement must not be overwritten"
                );
            }
            "changed backup" => {
                let err = res.expect_err("changed backup accepted");
                assert!(!err.is_restored());
                assert_eq!(fs::read(&exe).unwrap(), payload);
            }
            _ => {
                let err = res.expect_err(&format!("{mode}: unhealthy replacement accepted"));
                assert!(err.is_restored(), "{mode}: expected restored, got {err}");
                assert!(recovery.pending().is_none());
                assert_eq!(fs::read(&exe).unwrap(), original);

                // Verify retry after rollback works cleanly.
                let retry_applied = recovery
                    .apply_client_update(&exe, &payload[..], payload_hash)
                    .expect("retry apply after rollback");
                let rb = noxa_client_updater::restore_failed_client_update_with(
                    &retry_applied,
                    Error::msg("cleanup"),
                    &PortableTestExclusiveRename,
                );
                assert!(rb.is_restored());
                assert_eq!(fs::read(&exe).unwrap(), original);
            }
        }
    }
}

#[test]
fn set_phase_rejects_stale_or_foreign_token_and_idle_operation() {
    let op = UpdateOperation::new();
    let foreign = CancelToken::new();
    assert!(op.set_phase(&foreign, UpdatePhase::Verifying).is_err());
    assert_eq!(op.phase(), UpdatePhase::Idle);

    let (t1, g1) = op.begin(Duration::from_secs(30)).expect("begin 1");
    assert!(op.set_phase(&foreign, UpdatePhase::Verifying).is_err());
    assert_eq!(op.phase(), UpdatePhase::Downloading);
    drop(g1);

    let (t2, g2) = op.begin(Duration::from_secs(30)).expect("begin 2");
    // Stale token from previous operation is cancelled and must not mutate phase.
    assert!(op.set_phase(&t1, UpdatePhase::Verifying).is_err());
    assert_eq!(op.phase(), UpdatePhase::Downloading);
    op.set_phase(&t2, UpdatePhase::Verifying)
        .expect("active token succeeds");
    assert_eq!(op.phase(), UpdatePhase::Verifying);
    drop(g2);
}

#[test]
fn apply_staged_binary_rejects_symlink_and_verifies_reservation_identity() {
    let tmp = TempTestDir::new("stage-sec");
    let target = tmp.path().join("noxa.exe");
    let old_save = tmp.path().join(".noxa-previous-res.exe");
    let payload = b"verified new binary bytes";
    let payload_hash: [u8; 32] = Sha256::digest(payload).into();
    fs::write(&target, b"original exe").unwrap();

    // 1. Symlink at .<target>.new must be rejected without touching symlink target.
    #[cfg(unix)]
    {
        let innocent = tmp.path().join("innocent.txt");
        fs::write(&innocent, b"do not overwrite").unwrap();
        let staged = tmp.path().join(".noxa.exe.new");
        std::os::unix::fs::symlink(&innocent, &staged).unwrap();

        let res_file = File::create(&old_save).unwrap();
        let res_id = capture_reservation_identity(&res_file).unwrap();
        drop(res_file);

        let opts = CommitOptions {
            target_path: target.clone(),
            old_save_path: old_save.clone(),
            checksum: payload_hash,
            old_save_reservation: Some(res_id),
        };
        let err = apply_staged_binary(&payload[..], &opts, 1024 * 1024)
            .expect_err("symlink staged path must be rejected");
        assert_eq!(err.op, "stage");
        assert_eq!(fs::read(&innocent).unwrap(), b"do not overwrite");
        fs::remove_file(&staged).unwrap();
        fs::remove_file(&old_save).unwrap();
    }

    // 2. Replaced reservation at old_save_path must not be deleted by commit_binary
    //    and apply_staged_binary must clean up the staged .new file it created.
    let res_file = File::create(&old_save).unwrap();
    let res_id = capture_reservation_identity(&res_file).unwrap();
    drop(res_file);
    let moved_orig = tmp.path().join("moved-orig-res");
    fs::rename(&old_save, &moved_orig).unwrap();
    fs::write(&old_save, b"unrelated user file").unwrap();

    let opts = CommitOptions {
        target_path: target.clone(),
        old_save_path: old_save.clone(),
        checksum: payload_hash,
        old_save_reservation: Some(res_id),
    };
    let err = apply_staged_binary(&payload[..], &opts, 1024 * 1024)
        .expect_err("replaced reservation must be rejected");
    assert_eq!(err.op, "remove");
    assert_eq!(fs::read(&old_save).unwrap(), b"unrelated user file");
    assert_eq!(fs::read(&target).unwrap(), b"original exe");
    assert!(
        !tmp.path().join(".noxa.exe.new").exists(),
        "staged .new must be cleaned up after commit failure"
    );

    // Direct commit_binary refuses tampered/missing staged file and also refuses replaced reservation.
    let err_missing =
        commit_binary(&opts).expect_err("commit_binary must require verified staged file");
    assert_eq!(err_missing.op, "stage");
    fs::write(tmp.path().join(".noxa.exe.new"), payload).unwrap();
    let err2 = commit_binary(&opts).expect_err("commit_binary must refuse replaced reservation");
    assert_eq!(err2.op, "remove");
    assert_eq!(fs::read(&old_save).unwrap(), b"unrelated user file");
}

#[tokio::test]
async fn stop_updated_client_bounds_hanging_kill_and_skips_already_exited_child() {
    struct HangingKillChild;
    impl ChildProcess for HangingKillChild {
        fn pid(&self) -> u64 {
            9991
        }
        fn wait<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<i32>> + Send + 'a>> {
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(0)
            })
        }
        fn kill<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(())
            })
        }
    }

    let mut hanging = HangingKillChild;
    let res = tokio::time::timeout(
        Duration::from_millis(500),
        stop_updated_client(&mut hanging, Duration::from_millis(80)),
    )
    .await
    .expect("stop_updated_client must bound hanging kill()");
    assert!(res.is_err());

    // Verify launch_updated_client does NOT call kill() if child already exited.
    let kill_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
    struct AlreadyExitedChild {
        kill_calls: Arc<std::sync::atomic::AtomicU32>,
    }
    impl ChildProcess for AlreadyExitedChild {
        fn pid(&self) -> u64 {
            9992
        }
        fn wait<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<i32>> + Send + 'a>> {
            Box::pin(async { Ok(42) })
        }
        fn kill<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
            let calls = Arc::clone(&self.kill_calls);
            Box::pin(async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        }
    }
    struct AlreadyExitedLauncher {
        kill_calls: Arc<std::sync::atomic::AtomicU32>,
    }
    impl ProcessLauncher for AlreadyExitedLauncher {
        fn spawn(
            &self,
            _exe: &Path,
            _env: &[(String, String)],
        ) -> Result<Box<dyn ChildProcess>, Error> {
            Ok(Box::new(AlreadyExitedChild {
                kill_calls: Arc::clone(&self.kill_calls),
            }))
        }
    }

    let tmp = TempTestDir::new("skip-stop");
    let exe = tmp.path().join("noxa.exe");
    fs::write(&exe, b"old").unwrap();
    let new_bytes = b"new";
    let new_hash: [u8; 32] = Sha256::digest(new_bytes).into();
    let recovery =
        RecoveryManager::new().with_exclusive_rename(Arc::new(PortableTestExclusiveRename));
    recovery
        .apply_client_update(&exe, &new_bytes[..], new_hash)
        .unwrap();
    let launcher = AlreadyExitedLauncher {
        kill_calls: Arc::clone(&kill_calls),
    };
    let err = recovery
        .launch_updated_client(
            &exe,
            &[],
            &launcher,
            StartupVerificationConfig {
                startup_timeout: Duration::from_secs(2),
                startup_stability: Duration::from_millis(50),
                stop_timeout: Duration::from_secs(2),
            },
        )
        .await
        .expect_err("exited child must trigger rollback");
    assert!(err.is_restored());
    assert_eq!(
        kill_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "kill() must not be called on a child that already exited"
    );
}
