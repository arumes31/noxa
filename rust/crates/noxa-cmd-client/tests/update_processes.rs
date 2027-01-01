#![forbid(unsafe_code)]
#![cfg(target_os = "windows")]
//! Update hand-over between real processes, in temporary folders and with
//! instance names of their own. Never touches an installed client.

use std::future::Future;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use noxa_client::desktop::{FileSingleInstanceLock, UPDATE_SUPERVISOR_ARGUMENT};
use noxa_client_updater::{
    AppliedClientUpdate, CancelToken, ChildProcess, Error, ProcessLauncher, RecoveryManager,
    UPDATE_HANDOVER_ENV, UPDATE_READY_ADDRESS_ENV, UPDATE_READY_NONCE_ENV, UPDATE_RESTORED_ENV,
    UpdateReadiness, confirm_update_readiness, hash_update_executable,
};
use noxa_client_win32::{InstanceLink, ProcessIdentity, current_process_identity};
use noxa_cmd_client::instance::instance_id;
use noxa_cmd_client::{UpdateSupervisorPlan, run_update_supervisor_with};

const CLIENT: &str = env!("CARGO_BIN_EXE_noxa-client");
const ROLE_ENV: &str = "NOXA_TEST_ROLE";

/// Ends only the process this test started.
struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("noxa-proc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn client(data_dir: &Path) -> Command {
    let mut cmd = Command::new(CLIENT);
    cmd.arg("--data-dir").arg(data_dir).stdout(Stdio::piped());
    cmd
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<i32> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// The part of the installed Go client that cannot change: readiness first,
/// then one 41-byte signal (`client/updater_handover.go`).
fn go_parent(listener: &TcpListener, nonce: &[u8; 32]) -> (u64, u8) {
    let ack = |stream: &mut TcpStream| stream.write_all(&[1]).unwrap();
    let (mut ready, _) = listener.accept().unwrap();
    let mut frame = [0u8; 40];
    ready.read_exact(&mut frame).unwrap();
    assert_eq!(&frame[..32], nonce);
    ready
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(
        ready.read(&mut [0u8; 1]).is_err(),
        "a longer frame would be a signal before readiness"
    );
    ack(&mut ready);
    let pid = u64::from_be_bytes(frame[32..].try_into().unwrap());

    let (mut signal, _) = listener.accept().unwrap();
    let mut frame = [0u8; 41];
    signal.read_exact(&mut frame).unwrap();
    assert_eq!(&frame[..32], nonce);
    assert_eq!(u64::from_be_bytes(frame[32..40].try_into().unwrap()), pid);
    ack(&mut signal);
    (pid, frame[40])
}

#[test]
fn live_handover_from_the_go_client_is_answered_at_once() {
    let dir = TempDir::new("go-handover");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let nonce = [7u8; 32];
    let config = format!(
        r#"{{"version":1,"previous":"C:\\x\\.noxa-previous-1.exe","old_hash":"{}","browser_args":""}}"#,
        "00".repeat(32)
    );
    let mut child = Owned(
        client(&dir.0)
            .env(
                UPDATE_READY_ADDRESS_ENV,
                listener.local_addr().unwrap().to_string(),
            )
            .env(UPDATE_READY_NONCE_ENV, "07".repeat(32))
            .env(UPDATE_HANDOVER_ENV, config)
            .spawn()
            .unwrap(),
    );
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(go_parent(&listener, &nonce)));
    let (pid, kind) = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the Go client stops the update when no signal arrives");
    assert_eq!(pid, u64::from(child.0.id()));
    assert_eq!(kind, 3, "abandoned: the Go client then restarts normally");
    assert_eq!(wait_exit(&mut child.0, Duration::from_secs(10)), Some(0));
    assert!(
        !dir.0.join("noxa-client.lock").exists(),
        "the declined process must not touch the client's data"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn updated_client_takes_the_lock_when_the_previous_version_closes() {
    let dir = TempDir::new("adopt");
    let lock = dir.0.join("noxa-client.lock");
    // All that v0.7.60 holds.
    let previous = FileSingleInstanceLock::try_acquire(&lock).unwrap().unwrap();

    let readiness = UpdateReadiness::bind().await.unwrap();
    let mut updated = Owned(
        client(&dir.0)
            .args(["--headless", "--max-frames", "0"])
            .env(UPDATE_READY_ADDRESS_ENV, readiness.address())
            .env(UPDATE_READY_NONCE_ENV, readiness.nonce())
            .spawn()
            .unwrap(),
    );
    readiness
        .wait(
            // A busy computer starts the client slowly.
            &CancelToken::with_timeout(Duration::from_secs(120)),
            u64::from(updated.0.id()),
        )
        .await
        .expect("must become ready while the previous version still runs");

    drop(previous);
    let end = Instant::now() + Duration::from_secs(10);
    while FileSingleInstanceLock::try_acquire(&lock)
        .unwrap()
        .is_some()
    {
        assert!(Instant::now() < end, "the lock was never taken over");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(updated.0.try_wait().unwrap().is_none());

    let second = client(&dir.0).arg("--headless").output().unwrap();
    let out = String::from_utf8_lossy(&second.stdout).into_owned();
    assert!(second.status.success());
    assert!(out.contains("frames=0"), "a second client ran: {out}");
}

#[test]
fn start_beside_a_running_go_client_is_forwarded() {
    let dir = TempDir::new("go-running");
    let id = instance_id(Some(&dir.0));
    let (tx, rx) = mpsc::channel();
    // The Go client holds its mutex and window, but no lock file.
    let _go = InstanceLink::try_acquire(&id, Arc::new(move |launch| tx.send(launch).unwrap()))
        .unwrap()
        .unwrap();
    let out = client(&dir.0)
        .args(["--headless", "noxa://voice.example.org:9000"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("frames=0"));
    let launch = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        launch
            .args
            .contains(&"noxa://voice.example.org:9000".to_owned())
    );
}

// --- Supervisor ------------------------------------------------------------

/// Not a test: the body of the processes started below.
#[test]
#[ignore = "started by the other tests"]
fn helper_process() {
    match std::env::var(ROLE_ENV).as_deref() {
        // The old client: names itself, then runs until its input closes.
        Ok("old") => {
            let id = current_process_identity().unwrap();
            println!("\nidentity {} {}", id.pid, id.created);
            let _ = std::io::stdin().read(&mut [0u8; 1]);
        }
        Ok("client") => {
            let var = |name: &str| std::env::var(name).unwrap();
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(confirm_update_readiness(
                    &var(UPDATE_READY_ADDRESS_ENV),
                    &var(UPDATE_READY_NONCE_ENV),
                    u64::from(std::process::id()),
                ))
                .unwrap();
            std::thread::sleep(Duration::from_secs(3));
        }
        Ok("broken") | Err(_) => {}
        Ok(other) => panic!("unknown role {other}"),
    }
}

fn helper(exe: &Path, role: &str) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "helper_process", "--ignored", "--nocapture"])
        .env(ROLE_ENV, role);
    cmd
}

/// Copies this test program twice, as the running old client and the installed
/// new one, with different contents.
fn install(dir: &Path) -> (PathBuf, PathBuf) {
    let bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let target = dir.join("noxa-client.exe");
    let previous = dir.join(".noxa-previous-12345.exe");
    std::fs::write(&target, &bytes).unwrap();
    std::fs::write(&previous, [bytes.as_slice(), b"old"].concat()).unwrap();
    (target, previous)
}

fn start_old(previous: &Path) -> (Owned, ProcessIdentity) {
    let mut child = helper(previous, "old")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let line = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .find(|line| line.starts_with("identity "))
        .unwrap();
    let mut parts = line.split(' ').skip(1);
    let identity = ProcessIdentity {
        pid: parts.next().unwrap().parse().unwrap(),
        created: parts.next().unwrap().parse().unwrap(),
    };
    (Owned(child), identity)
}

struct RealChild(tokio::process::Child);

impl ChildProcess for RealChild {
    fn pid(&self) -> u64 {
        u64::from(self.0.id().unwrap())
    }
    fn wait<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = std::io::Result<i32>> + Send + 'a>> {
        Box::pin(async { Ok(self.0.wait().await?.code().unwrap_or(-1)) })
    }
    fn kill<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + 'a>> {
        Box::pin(async { self.0.start_kill() })
    }
}

/// Starts the real executable, as `client` or `broken`.
struct Launcher {
    starts: Arc<AtomicUsize>,
    restored: AtomicUsize,
    updated_role: &'static str,
    failing_restores: usize,
}

impl ProcessLauncher for Launcher {
    fn spawn(&self, exe: &Path, env: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        assert!(
            !exe.to_string_lossy().starts_with(r"\\?\"),
            "the child would register itself under this path: {}",
            exe.display()
        );
        let role = if env.iter().any(|(k, _)| k == UPDATE_RESTORED_ENV) {
            if self.restored.fetch_add(1, Ordering::SeqCst) < self.failing_restores {
                "broken"
            } else {
                "client"
            }
        } else {
            self.updated_role
        };
        let mut cmd = helper(exe, role);
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        Ok(Box::new(RealChild(
            tokio::process::Command::from(cmd).spawn()?,
        )))
    }
}

/// The plan exactly as the Go client writes it: camelCase, hashes as numbers.
fn go_plan(target: &Path, previous: &Path, parent: ProcessIdentity) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "target": target,
        "previous": previous,
        "oldHash": hash_update_executable(previous).unwrap(),
        "newHash": hash_update_executable(target).unwrap(),
        "parent": {"pid": parent.pid, "created": parent.created},
        "browser": {"pid": 1, "created": 1},
        "armedAddress": "",
        "armedNonce": "",
        "startupTimeoutMs": 20_000,
    }))
    .unwrap()
}

async fn supervise(plan: Vec<u8>, target: PathBuf, launcher: Launcher) -> Result<(), String> {
    run_update_supervisor_with(
        &[UPDATE_SUPERVISOR_ARGUMENT.to_owned()],
        &mut plan.as_slice(),
        &target,
        &[],
        &launcher,
        noxa_client_win32::default_exclusive_rename(),
        &mut Vec::new(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_starts_the_new_client_only_after_the_old_one_closed() {
    let dir = TempDir::new("supervisor");
    let (target, previous) = install(&dir.0);
    let (mut old, identity) = start_old(&previous);
    let starts = Arc::new(AtomicUsize::new(0));
    let launcher = Launcher {
        starts: Arc::clone(&starts),
        restored: AtomicUsize::new(0),
        updated_role: "client",
        failing_restores: 0,
    };
    let hashing = Instant::now();
    let plan = go_plan(&target, &previous, identity);
    // The supervisor hashes the same files up to three times before a start.
    let enough = hashing.elapsed() * 5 + Duration::from_secs(2);
    let supervisor = tokio::spawn(supervise(plan, target, launcher));

    tokio::time::sleep(enough).await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        0,
        "old and new client would write the same data"
    );
    drop(old.0.stdin.take());
    supervisor.await.unwrap().unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!previous.exists(), "the backup must be removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_leaves_the_old_client_running_without_the_install_lock() {
    let dir = TempDir::new("locked");
    let (target, previous) = install(&dir.0);
    let (mut old, identity) = start_old(&previous);
    let _other = noxa_client_updater::try_lock_target_install(&dir.0)
        .unwrap()
        .unwrap();
    // The old client quits only once this acknowledgement arrives.
    let armed = UpdateReadiness::bind().await.unwrap();
    let mut plan: serde_json::Value =
        serde_json::from_slice(&go_plan(&target, &previous, identity)).unwrap();
    plan["armedAddress"] = armed.address().into();
    plan["armedNonce"] = armed.nonce().into();
    let starts = Arc::new(AtomicUsize::new(0));
    let launcher = Launcher {
        starts: Arc::clone(&starts),
        restored: AtomicUsize::new(0),
        updated_role: "client",
        failing_restores: 0,
    };
    let cancel = CancelToken::new();
    let pid = u64::from(std::process::id());
    let (result, acknowledged) = tokio::join!(
        async {
            let result = supervise(serde_json::to_vec(&plan).unwrap(), target, launcher).await;
            cancel.cancel();
            result
        },
        armed.wait(&cancel, pid),
    );
    let err = result.unwrap_err();
    assert!(err.contains("another update is in progress"), "{err}");
    assert!(acknowledged.is_err(), "the old client would quit now");
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(old.0.try_wait().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_refuses_another_process_as_the_old_client() {
    let dir = TempDir::new("identity");
    let (target, previous) = install(&dir.0);
    let (_old, mut identity) = start_old(&previous);
    identity.created += 1;
    let starts = Arc::new(AtomicUsize::new(0));
    let launcher = Launcher {
        starts: Arc::clone(&starts),
        restored: AtomicUsize::new(0),
        updated_role: "client",
        failing_restores: 0,
    };
    let plan = go_plan(&target, &previous, identity);
    let err = supervise(plan, target, launcher).await.unwrap_err();
    assert!(err.contains("identity"), "{err}");
    assert_eq!(starts.load(Ordering::SeqCst), 0);
}

/// A second spelling of `dir`, as a short 8.3 name or a `subst` drive would be.
fn junction(dir: &Path) -> PathBuf {
    let alias = dir.join("alias");
    let real = dir.join("real");
    std::fs::create_dir(&real).unwrap();
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([&alias, &real])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(made.success());
    alias
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_knows_the_old_client_by_its_file_not_by_its_spelling() {
    let dir = TempDir::new("spelling");
    let alias = junction(&dir.0);
    let (target, previous) = install(&alias);
    let launcher = || Launcher {
        starts: Arc::default(),
        restored: AtomicUsize::new(0),
        updated_role: "client",
        failing_restores: 0,
    };

    // Same folder, but a really different program.
    let (other, identity) = start_old(&target);
    let plan = go_plan(&target, &previous, identity);
    let err = supervise(plan, target.clone(), launcher())
        .await
        .unwrap_err();
    assert!(err.contains("another executable"), "{err}");
    drop(other);

    let (mut old, identity) = start_old(&previous);
    // Like the old client, quit only once the supervisor watches it.
    let armed = UpdateReadiness::bind().await.unwrap();
    let mut plan: serde_json::Value =
        serde_json::from_slice(&go_plan(&target, &previous, identity)).unwrap();
    plan["armedAddress"] = armed.address().into();
    plan["armedNonce"] = armed.nonce().into();
    let plan = serde_json::to_vec(&plan).unwrap();
    let supervisor = tokio::spawn(supervise(plan, target, launcher()));
    let timeout = CancelToken::with_timeout(Duration::from_secs(60));
    armed
        .wait(&timeout, u64::from(std::process::id()))
        .await
        .unwrap();
    drop(old.0.stdin.take());
    supervisor.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_client_gets_more_than_one_chance_to_start() {
    let dir = TempDir::new("restore");
    let (target, previous) = install(&dir.0);
    let old_hash = hash_update_executable(&previous).unwrap();
    let plan = UpdateSupervisorPlan {
        version: 1,
        target: target.clone(),
        previous: previous.clone(),
        old_hash,
        new_hash: hash_update_executable(&target).unwrap(),
        parent: None,
        armed_address: String::new(),
        armed_nonce: String::new(),
        startup_timeout_ms: Some(20_000),
        startup_stability_ms: None,
        stop_timeout_ms: None,
    };
    let starts = Arc::new(AtomicUsize::new(0));
    let launcher = Launcher {
        starts: Arc::clone(&starts),
        restored: AtomicUsize::new(0),
        updated_role: "broken",
        failing_restores: 1,
    };
    let err = supervise(serde_json::to_vec(&plan).unwrap(), target.clone(), launcher)
        .await
        .unwrap_err();
    assert!(err.contains("confirmed ready"), "{err}");
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    assert_eq!(hash_update_executable(&target).unwrap(), old_hash);
}

#[test]
fn leftovers_are_removed_but_never_a_running_or_locked_client() {
    let dir = TempDir::new("sweep");
    let folder = junction(&dir.0);
    let (target, previous) = install(&folder);
    let failed = folder.join(".noxa-previous-99.exe.failed");
    let unrelated = folder.join("my-noxa-previous-1.exe");
    std::fs::write(&failed, b"x").unwrap();
    std::fs::write(&unrelated, b"x").unwrap();

    let recovery = RecoveryManager::new();
    let installing = noxa_client_updater::try_lock_target_install(&folder)
        .unwrap()
        .unwrap();
    assert_eq!(
        recovery.sweep_stale_backups(&target),
        0,
        "an update is in progress"
    );
    drop(installing);

    let (old, _) = start_old(&previous);
    assert_eq!(recovery.sweep_stale_backups(&target), 1);
    assert!(!failed.exists());
    assert!(previous.exists(), "a running client must keep its image");

    drop(old);
    // Staged, but the user is still in a call.
    recovery.set_pending_for_test(Some(AppliedClientUpdate {
        target: target.clone(),
        previous: previous.clone(),
        old_hash: [0; 32],
        new_hash: [0; 32],
        handoff: false,
        retain_failed_image: false,
    }));
    assert_eq!(recovery.sweep_stale_backups(&target), 0);
    assert!(previous.exists(), "a rollback still needs it");
    recovery.set_pending_for_test(None);
    // Windows can keep the image mapped briefly after the process has exited.
    let deadline = Instant::now() + Duration::from_secs(3);
    while recovery.sweep_stale_backups(&target) == 0 {
        assert!(Instant::now() < deadline, "the old image stayed locked");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!previous.exists());
    assert!(target.exists() && unrelated.exists());
}
