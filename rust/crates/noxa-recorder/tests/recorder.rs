//! Comprehensive unit, security, channel-coordination, and retention tests for
//! `noxa-recorder`, matching Go's `recorder_test.go`, `recorder_security_test.go`,
//! `channel_test.go`, and `retention_test.go`.

use std::collections::HashSet;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use noxa_gocompat_time::Time;
use noxa_recorder::channel::MAX_CAPTURE_TRACKS;
use noxa_recorder::recorder::{Signal, StdinWriter, WaitOutcome};
use noxa_recorder::{
    BufferedTap, CancelToken, CaptureManifest, CaptureTrack, ChannelRecorder, Command, Config,
    ErrorKind, MAX_PRUNE_FILES, Observers, OsCommand, Recorder, RecorderError, RecordingRoot, Tap,
    TapRouter, build_sdp, build_stream_sdp, create_recording_paths, default_exec,
    format_rfc3339_nano_utc, open_recording_root, parse_rfc3339, secure_recording_output,
    verify_recording_root,
};
use noxa_webrtc::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaDelivery, MediaWriteError, RtpHeader,
    RtpPacket, SECOND, SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, ScopedTrackWriter,
    TrackWriter, allow_media_commit, now_time,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        // The recorder syncs its manifest to disk for every source; on a busy
        // disk that takes longer than the limits these tests check.
        let shm = Path::new("/dev/shm");
        let base = if shm.is_dir() {
            shm.to_owned()
        } else {
            std::env::temp_dir()
        };
        let path = base.join(format!("noxa-rec-test-{label}-{hex}"));
        fs::create_dir_all(&path).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn test_config(dir: &Path) -> Config {
    Config {
        enabled: true,
        dir: dir.to_string_lossy().into_owned(),
        windows_acl_ready: true,
        ..Config::default()
    }
}

// --- Fake collaborators ---

struct FakeStdin {
    data: Mutex<Vec<u8>>,
    quit_sig: Signal,
    wedged_started: Option<Signal>,
    wedged_release: Option<Signal>,
}

impl FakeStdin {
    fn new(quit_sig: Signal) -> Self {
        Self {
            data: Mutex::new(Vec::new()),
            quit_sig,
            wedged_started: None,
            wedged_release: None,
        }
    }

    fn wedged(started: Signal, release: Signal) -> Self {
        Self {
            data: Mutex::new(Vec::new()),
            quit_sig: Signal::new(),
            wedged_started: Some(started),
            wedged_release: Some(release),
        }
    }
}

impl StdinWriter for FakeStdin {
    fn write_all(&self, p: &[u8]) -> Result<(), RecorderError> {
        if let (Some(st), Some(rel)) = (&self.wedged_started, &self.wedged_release) {
            st.trigger();
            rel.wait();
            return Err(RecorderError::other("closed pipe"));
        }
        self.data.lock().unwrap().extend_from_slice(p);
        if p == b"q" {
            self.quit_sig.trigger();
        }
        Ok(())
    }

    fn close(&self) -> Result<(), RecorderError> {
        Ok(())
    }
}

struct FakeCommand {
    stdin: Arc<FakeStdin>,
    output: String,
    started: AtomicBool,
    killed: AtomicBool,
    wait_done: Signal,
    quit_requested: Signal,
    wait_err: Option<RecorderError>,
    kill_started: Option<Signal>,
    kill_release: Option<Signal>,
}

impl FakeCommand {
    fn new(output: String) -> Arc<Self> {
        let quit_requested = Signal::new();
        Arc::new(Self {
            stdin: Arc::new(FakeStdin::new(quit_requested.clone())),
            output,
            started: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            wait_done: Signal::new(),
            quit_requested,
            wait_err: None,
            kill_started: None,
            kill_release: None,
        })
    }

    fn auto_exit(output: String) -> Arc<Self> {
        let cmd = Self::new(output);
        let cmd_c = Arc::clone(&cmd);
        thread::spawn(move || {
            loop {
                if cmd_c.wait_done.is_signaled() {
                    break;
                }
                if cmd_c.quit_requested.is_signaled() {
                    let _ = cmd_c.kill();
                    break;
                }
                let _ = cmd_c.quit_requested.wait_timeout(Duration::from_millis(2));
            }
        });
        cmd
    }

    fn release(&self) {
        self.wait_done.trigger();
    }
}

impl Command for FakeCommand {
    fn bind_recording_root(
        &self,
        _root: &RecordingRoot,
        _sdp_path: &Path,
        _output_path: &Path,
        _sdp_name: &str,
        _output_name: &str,
    ) -> Result<(), RecorderError> {
        Ok(())
    }

    fn close_before_start(&self) -> Result<(), RecorderError> {
        Ok(())
    }

    fn stdin_pipe(&self) -> Result<Arc<dyn StdinWriter>, RecorderError> {
        Ok(Arc::clone(&self.stdin) as Arc<dyn StdinWriter>)
    }

    fn start(&self) -> Result<(), RecorderError> {
        if !self.output.is_empty() {
            fs::write(&self.output, b"recording")
                .map_err(|e| RecorderError::other(e.to_string()))?;
            #[cfg(unix)]
            let _ = fs::set_permissions(&self.output, fs::Permissions::from_mode(0o600));
        }
        self.started.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn wait(&self) -> WaitOutcome {
        self.wait_done.wait();
        match &self.wait_err {
            Some(e) => WaitOutcome::err(e.clone(), false),
            None => WaitOutcome::ok(),
        }
    }

    fn kill(&self) -> Result<(), RecorderError> {
        self.killed.store(true, Ordering::SeqCst);
        if let (Some(st), Some(rel)) = (&self.kill_started, &self.kill_release) {
            st.trigger();
            rel.wait();
        }
        self.wait_done.trigger();
        Ok(())
    }
}

#[derive(Default)]
struct FakeTapRouter {
    added: Mutex<Vec<String>>,
    removed: Mutex<Vec<String>>,
    channel: Mutex<i64>,
}

impl TapRouter for FakeTapRouter {
    fn add_tap(
        &self,
        channel_id: i64,
        tap_id: &str,
        _audio: Option<Arc<dyn TrackWriter>>,
        _video: Option<Arc<dyn TrackWriter>>,
    ) {
        self.added.lock().unwrap().push(tap_id.to_owned());
        *self.channel.lock().unwrap() = channel_id;
    }

    fn remove_tap(&self, tap_id: &str) {
        self.removed.lock().unwrap().push(tap_id.to_owned());
    }
}

fn wait_until(timeout: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(2));
    }
    cond()
}

fn release_and_stop(rec: &Arc<Recorder>, cmd: &Arc<FakeCommand>, channel_id: i64) {
    let rec_c = Arc::clone(rec);
    let h = thread::spawn(move || rec_c.stop(channel_id));
    assert!(cmd.quit_requested.wait_timeout(Duration::from_secs(2)));
    cmd.release();
    h.join().unwrap().unwrap();
}

// --- Core Recorder & Security Tests ---

#[test]
fn start_stop_lifecycle_and_double_start_rejected() {
    let dir = TempDir::new("lifecycle");
    let rec = Arc::new(Recorder::new(test_config(dir.path()), None));
    let last_cmd: Arc<Mutex<Option<Arc<FakeCommand>>>> = Arc::new(Mutex::new(None));
    let last_cmd_c = Arc::clone(&last_cmd);
    rec.set_exec(Some(Arc::new(move |_, _, args| {
        let out = args.last().cloned().unwrap_or_default();
        let c = FakeCommand::new(out);
        *last_cmd_c.lock().unwrap() = Some(Arc::clone(&c));
        Some(c)
    })));
    let router = Arc::new(FakeTapRouter::default());

    let session = rec
        .start(
            &CancelToken::new(),
            7,
            Arc::clone(&router) as Arc<dyn TapRouter>,
        )
        .unwrap();
    assert_eq!(rec.session_count(), 1);
    assert_eq!(*router.channel.lock().unwrap(), 7);
    assert_eq!(router.added.lock().unwrap().len(), 1);

    // Double start rejected
    let err = rec
        .start(
            &CancelToken::new(),
            7,
            Arc::clone(&router) as Arc<dyn TapRouter>,
        )
        .err()
        .unwrap();
    assert!(err.is(ErrorKind::AlreadyRecording));

    let cmd = last_cmd.lock().unwrap().clone().unwrap();
    release_and_stop(&rec, &cmd, 7);
    assert!(!cmd.killed.load(Ordering::SeqCst));
    assert!(wait_until(Duration::from_secs(2), || {
        router.removed.lock().unwrap().len() == 1
    }));
    assert_eq!(rec.session_count(), 0);
    assert!(session.file_path.exists());
}

#[test]
fn disabled_not_recording_and_closed_errors() {
    let dir = TempDir::new("disabled");
    let rec = Recorder::new(
        Config {
            enabled: false,
            dir: dir.path().to_string_lossy().into_owned(),
            windows_acl_ready: true,
            ..Config::default()
        },
        None,
    );
    let router = Arc::new(FakeTapRouter::default()) as Arc<dyn TapRouter>;
    assert!(
        rec.start(&CancelToken::new(), 1, Arc::clone(&router))
            .err()
            .unwrap()
            .is(ErrorKind::Disabled)
    );
    assert!(rec.stop(99).unwrap_err().is(ErrorKind::NotRecording));

    let valid = Recorder::new(test_config(dir.path()), None);
    assert!(
        valid
            .start(&CancelToken::new(), 0, Arc::clone(&router))
            .err()
            .unwrap()
            .is(ErrorKind::InvalidConfig)
    );
    valid.close().unwrap();
    assert!(
        valid
            .start(&CancelToken::new(), 1, router)
            .err()
            .unwrap()
            .is(ErrorKind::Closed)
    );
}

#[test]
fn concurrent_start_reserves_channel_and_capacity_atomically() {
    let dir = TempDir::new("atomic");
    let mut cfg = test_config(dir.path());
    cfg.max_concurrent = 3;
    let rec = Arc::new(Recorder::new(cfg, None));
    let cmds: Arc<Mutex<Vec<Arc<FakeCommand>>>> = Arc::new(Mutex::new(Vec::new()));
    let cmds_c = Arc::clone(&cmds);
    rec.set_exec(Some(Arc::new(move |_, _, args| {
        let out = args.last().cloned().unwrap_or_default();
        let c = FakeCommand::new(out);
        cmds_c.lock().unwrap().push(Arc::clone(&c));
        Some(c)
    })));
    let router = Arc::new(FakeTapRouter::default()) as Arc<dyn TapRouter>;

    let go = Signal::new();
    let mut handles = Vec::new();
    for i in 0..10 {
        let rec_c = Arc::clone(&rec);
        let router_c = Arc::clone(&router);
        let go_c = go.clone();
        handles.push(thread::spawn(move || {
            go_c.wait();
            rec_c.start(&CancelToken::new(), 100 + i, router_c)
        }));
    }
    go.trigger();

    let mut started = 0;
    let mut rejected = 0;
    for h in handles {
        match h.join().unwrap() {
            Ok(_) => started += 1,
            Err(e) if e.is(ErrorKind::Capacity) => rejected += 1,
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!((started, rejected, rec.session_count()), (3, 7, 3));
    for c in cmds.lock().unwrap().iter() {
        c.release();
    }
    assert!(wait_until(Duration::from_secs(3), || rec.session_count() == 0));
}

#[test]
fn unexpected_exit_vs_duration_cap_exit_and_missing_output() {
    let dir = TempDir::new("exit");
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let obs_c = Arc::clone(&observed);
    let rec = Arc::new(Recorder::new(
        test_config(dir.path()),
        Some(Observers {
            on_error: Some(Arc::new(move |op| {
                obs_c.lock().unwrap().push(op.to_owned())
            })),
        }),
    ));
    let cmd_slot: Arc<Mutex<Option<Arc<FakeCommand>>>> = Arc::new(Mutex::new(None));
    let cmd_slot_c = Arc::clone(&cmd_slot);
    rec.set_exec(Some(Arc::new(move |_, _, args| {
        let c = FakeCommand::new(args.last().cloned().unwrap_or_default());
        *cmd_slot_c.lock().unwrap() = Some(Arc::clone(&c));
        Some(c)
    })));
    let router = Arc::new(FakeTapRouter::default());
    let session = rec
        .start(
            &CancelToken::new(),
            9,
            Arc::clone(&router) as Arc<dyn TapRouter>,
        )
        .unwrap();
    let sdp = session.sdp_path().unwrap();
    cmd_slot.lock().unwrap().clone().unwrap().release();
    assert!(session.done().wait_timeout(Duration::from_secs(3)));
    assert!(wait_until(Duration::from_secs(2), || rec.session_count() == 0));
    // The error is reported just after the session is gone.
    assert!(wait_until(Duration::from_secs(2), || {
        !observed.lock().unwrap().is_empty()
    }));
    assert_eq!(
        *observed.lock().unwrap(),
        vec!["unexpected_exit".to_owned()]
    );
    assert!(!sdp.exists());

    // Duration cap clean exit does NOT report unexpected_exit
    observed.lock().unwrap().clear();
    let mut cap_cfg = test_config(dir.path());
    cap_cfg.max_seconds = 60;
    let obs_c2 = Arc::clone(&observed);
    let rec_cap = Arc::new(Recorder::new(
        cap_cfg,
        Some(Observers {
            on_error: Some(Arc::new(move |op| {
                obs_c2.lock().unwrap().push(op.to_owned())
            })),
        }),
    ));
    let cmd_slot2: Arc<Mutex<Option<Arc<FakeCommand>>>> = Arc::new(Mutex::new(None));
    let cmd_slot2_c = Arc::clone(&cmd_slot2);
    rec_cap.set_exec(Some(Arc::new(move |_, _, args| {
        let c = FakeCommand::new(args.last().cloned().unwrap_or_default());
        *cmd_slot2_c.lock().unwrap() = Some(Arc::clone(&c));
        Some(c)
    })));
    let s2 = rec_cap
        .start(
            &CancelToken::new(),
            10,
            Arc::clone(&router) as Arc<dyn TapRouter>,
        )
        .unwrap();
    cmd_slot2.lock().unwrap().clone().unwrap().release();
    assert!(s2.done().wait_timeout(Duration::from_secs(3)));
    assert!(observed.lock().unwrap().is_empty());

    // Missing output reported on stop
    let rec_miss = Arc::new(Recorder::new(test_config(dir.path()), None));
    let miss_cmd = FakeCommand::new(String::new());
    let miss_c = Arc::clone(&miss_cmd);
    rec_miss.set_exec(Some(Arc::new(move |_, _, _| {
        Some(Arc::clone(&miss_c) as Arc<dyn Command>)
    })));
    rec_miss
        .start(&CancelToken::new(), 15, router as Arc<dyn TapRouter>)
        .unwrap();
    let rec_m = Arc::clone(&rec_miss);
    let h = thread::spawn(move || rec_m.stop(15));
    assert!(miss_cmd.quit_requested.wait_timeout(Duration::from_secs(2)));
    miss_cmd.release();
    let err = h.join().unwrap().unwrap_err();
    assert!(err.to_string().contains("recording output is missing"));
}

#[test]
fn returned_session_mutation_cannot_redirect_cleanup() {
    let dir = TempDir::new("mut");
    let rec = Arc::new(Recorder::new(test_config(dir.path()), None));
    let cmd_slot: Arc<Mutex<Option<Arc<FakeCommand>>>> = Arc::new(Mutex::new(None));
    let cmd_slot_c = Arc::clone(&cmd_slot);
    rec.set_exec(Some(Arc::new(move |_, _, args| {
        let c = FakeCommand::new(args.last().cloned().unwrap_or_default());
        *cmd_slot_c.lock().unwrap() = Some(Arc::clone(&c));
        Some(c)
    })));
    let mut session = rec
        .start(&CancelToken::new(), 16, Arc::new(FakeTapRouter::default()))
        .unwrap();
    let original_sdp = session.sdp_path().unwrap();
    let victim_dir = TempDir::new("victim");
    let victim = victim_dir.path().join("victim.txt");
    fs::write(&victim, b"leave me").unwrap();

    session.channel_id = 999;
    session.file_path = victim.clone();
    session.started_at = Time::default();

    let cmd = cmd_slot.lock().unwrap().clone().unwrap();
    release_and_stop(&rec, &cmd, 16);
    assert_eq!(rec.session_count(), 0);
    assert!(!original_sdp.exists());
    assert_eq!(fs::read(&victim).unwrap(), b"leave me");
}

#[test]
fn recording_paths_unique_and_stop_kills_stuck_process() {
    let dir = TempDir::new("stuck");
    let rec = Arc::new(Recorder::new(test_config(dir.path()), None));
    rec.set_stop_grace_period(Duration::from_millis(25));
    rec.set_kill_wait(Duration::from_secs(1));
    let fixed = Time::from_unix(1_786_104_000, 0);
    rec.set_clock(Arc::new(move || fixed));
    let cmd_slot: Arc<Mutex<Option<Arc<FakeCommand>>>> = Arc::new(Mutex::new(None));
    let cmd_slot_c = Arc::clone(&cmd_slot);
    rec.set_exec(Some(Arc::new(move |_, _, args| {
        let c = FakeCommand::new(args.last().cloned().unwrap_or_default());
        *cmd_slot_c.lock().unwrap() = Some(Arc::clone(&c));
        Some(c)
    })));
    let router = Arc::new(FakeTapRouter::default()) as Arc<dyn TapRouter>;

    let s1 = rec
        .start(&CancelToken::new(), 3, Arc::clone(&router))
        .unwrap();
    let c1 = cmd_slot.lock().unwrap().clone().unwrap();
    // Never release c1 -> Stop must kill it after 25ms grace
    let err = rec.stop(3).unwrap_err();
    assert!(err.is(ErrorKind::StopTimeout));
    assert!(c1.killed.load(Ordering::SeqCst));

    rec.set_stop_grace_period(Duration::from_secs(2));
    let s2 = rec.start(&CancelToken::new(), 3, router).unwrap();
    assert_ne!(s1.file_path, s2.file_path);
    let c2 = cmd_slot.lock().unwrap().clone().unwrap();
    release_and_stop(&rec, &c2, 3);
}

#[test]
fn shutdown_is_bounded_with_wedged_collaborators() {
    struct WedgedRouter {
        remove_started: Signal,
        remove_release: Signal,
    }
    impl TapRouter for WedgedRouter {
        fn add_tap(
            &self,
            _: i64,
            _: &str,
            _: Option<Arc<dyn TrackWriter>>,
            _: Option<Arc<dyn TrackWriter>>,
        ) {
        }
        fn remove_tap(&self, _: &str) {
            self.remove_started.trigger();
            self.remove_release.wait();
        }
    }

    let dir = TempDir::new("wedged");
    let rec = Arc::new(Recorder::new(test_config(dir.path()), None));
    rec.set_stop_grace_period(Duration::from_millis(20));
    rec.set_kill_wait(Duration::from_millis(20));

    let stdin_started = Signal::new();
    let stdin_release = Signal::new();
    let kill_started = Signal::new();
    let kill_release = Signal::new();
    let remove_started = Signal::new();
    let remove_release = Signal::new();

    let ss = stdin_started.clone();
    let sr = stdin_release.clone();
    let ks = kill_started.clone();
    let kr = kill_release.clone();
    rec.set_exec(Some(Arc::new(move |_, _, args| {
        let out = args.last().cloned().unwrap_or_default();
        Some(Arc::new(FakeCommand {
            stdin: Arc::new(FakeStdin::wedged(ss.clone(), sr.clone())),
            output: out,
            started: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            wait_done: Signal::new(),
            quit_requested: Signal::new(),
            wait_err: None,
            kill_started: Some(ks.clone()),
            kill_release: Some(kr.clone()),
        }))
    })));
    let router = Arc::new(WedgedRouter {
        remove_started: remove_started.clone(),
        remove_release: remove_release.clone(),
    });
    rec.start(&CancelToken::new(), 41, router as Arc<dyn TapRouter>)
        .unwrap();

    let t0 = Instant::now();
    let err = rec.stop(41).unwrap_err();
    assert!(err.is(ErrorKind::StopTimeout));
    assert!(t0.elapsed() < Duration::from_millis(500));
    assert_eq!(rec.session_count(), 1);
    assert!(stdin_started.wait_timeout(Duration::from_secs(1)));
    assert!(kill_started.wait_timeout(Duration::from_secs(1)));
    assert!(remove_started.wait_timeout(Duration::from_secs(1)));

    // Replacement stays blocked until collaborators finish
    assert!(
        rec.start(&CancelToken::new(), 41, Arc::new(FakeTapRouter::default()))
            .err()
            .unwrap()
            .is(ErrorKind::AlreadyRecording)
    );
    stdin_release.trigger();
    kill_release.trigger();
    remove_release.trigger();
    assert!(wait_until(Duration::from_secs(2), || rec.session_count() == 0));
}

#[test]
fn recording_root_rejects_symlink_root_cwd_and_permissive_dir() {
    // Reject filesystem root & CWD
    let cwd = std::env::current_dir().unwrap();
    for bad in [Path::new("/"), Path::new("."), cwd.as_path()] {
        let err = open_recording_root(bad).err().unwrap();
        assert!(err.is(ErrorKind::InvalidConfig), "path {bad:?}: {err}");
    }

    // Reject symlink
    #[cfg(unix)]
    {
        let target = TempDir::new("sym-target");
        let parent = TempDir::new("sym-parent");
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let err = open_recording_root(&link).err().unwrap();
        assert!(err.is(ErrorKind::InvalidConfig));

        // Reject permissive existing dir without changing its permissions
        let perm_dir = parent.path().join("existing-750");
        fs::create_dir(&perm_dir).unwrap();
        fs::set_permissions(&perm_dir, fs::Permissions::from_mode(0o750)).unwrap();
        let err = open_recording_root(&perm_dir).err().unwrap();
        assert!(err.is(ErrorKind::InvalidConfig));
        let mode = fs::metadata(&perm_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);

        // Creates missing directory with 0700
        let created = parent.path().join("fresh-rec");
        let root = open_recording_root(&created).unwrap();
        root.close().unwrap();
        let created_mode = fs::metadata(&created).unwrap().permissions().mode() & 0o777;
        assert_eq!(created_mode, 0o700);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_child_traverses_inherited_recording_root_after_rename() {
    let parent = TempDir::new("fd-traverse");
    let dir = parent.path().join("recordings");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    let root = open_recording_root(&dir).unwrap();
    let sdp_name = "input.sdp";
    let out_name = "output.webm";
    let sdp_path = dir.join(sdp_name);
    let out_path = dir.join(out_name);
    fs::write(&sdp_path, b"bound sdp").unwrap();

    // Use /bin/sh to wait for stdin line, verify SDP, and write output via bound /proc/self/fd paths.
    let cancel = CancelToken::new();
    let script = "read line; cat \"$1\" > \"$2\"";
    let args = vec![
        "-c".to_owned(),
        script.to_owned(),
        "sh".to_owned(),
        sdp_path.to_string_lossy().into_owned(),
        out_path.to_string_lossy().into_owned(),
    ];
    let cmd = OsCommand::new(&cancel, "/bin/sh", &args);
    cmd.bind_recording_root(&root, &sdp_path, &out_path, sdp_name, out_name)
        .unwrap();
    let bound_args = cmd.args();
    assert_eq!(bound_args[3], format!("/proc/self/fd/3/{sdp_name}"));
    assert_eq!(bound_args[4], format!("/proc/self/fd/3/{out_name}"));

    // H1: Unrelated child spawned while bound_root is open in parent must NOT
    // inherit the recording root FD (parent keeps FD_CLOEXEC set).
    let probe = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "for f in /proc/self/fd/*; do readlink \"$f\" 2>/dev/null || true; done",
        ])
        .output()
        .unwrap();
    let probe_out = String::from_utf8_lossy(&probe.stdout);
    assert!(
        !probe_out.contains(&dir.to_string_lossy().into_owned()),
        "unrelated child leaked parent recording root fd: {probe_out}"
    );

    let stdin = cmd.stdin_pipe().unwrap();
    cmd.start().unwrap();

    // Rename the recording root and put a decoy directory at the old path!
    let moved = parent.path().join("recordings-retained");
    fs::rename(&dir, &moved).unwrap();
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    stdin.write_all(b"go\n").unwrap();
    stdin.close().unwrap();
    let outcome = cmd.wait();
    assert!(outcome.error.is_none(), "child failed: {:?}", outcome.error);

    assert_eq!(fs::read(moved.join(out_name)).unwrap(), b"bound sdp");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    root.close().unwrap();
}

#[test]
fn tap_and_buffered_tap_udp_delivery_and_limits() {
    for bad_port in [-1, 0, 65536] {
        assert!(Tap::new(bad_port).is_err());
    }
    let listener = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = i32::from(listener.local_addr().unwrap().port());
    let tap = Tap::new(port).unwrap();
    assert!(
        tap.write_rtp_packet(None)
            .unwrap_err()
            .is(ErrorKind::InvalidPacket)
    );

    let pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            payload_type: 111,
            sequence_number: 42,
            ssrc: 9001,
            ..RtpHeader::default()
        },
        payload: vec![0xde, 0xad, 0xbe, 0xef],
        padding_size: 0,
    };
    tap.write_rtp(&pkt).unwrap();
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut buf = [0u8; 1500];
    let (n, _) = listener.recv_from(&mut buf).unwrap();
    let got = RtpPacket::unmarshal(&buf[..n]).unwrap();
    assert_eq!(got.header.ssrc, 9001);
    assert_eq!(got.header.sequence_number, 42);
    assert_eq!(got.payload, pkt.payload);
    tap.close().unwrap();
    tap.close().unwrap(); // idempotent

    let b = BufferedTap::new(port, 1).unwrap();
    b.write_rtp(&pkt).unwrap();
    assert_eq!(b.dropped(), 1);
    b.close().unwrap();

    let b2 = BufferedTap::new(port, 4096).unwrap();
    assert!(
        b2.write_rtp_packet(None)
            .unwrap_err()
            .is(ErrorKind::InvalidPacket)
    );
    b2.tap().close().unwrap();
    b2.write_rtp(&pkt).unwrap();
    assert!(wait_until(Duration::from_secs(2), || b2.write_errors() == 1));
    assert_eq!(b2.queued_bytes(), 0);
    b2.close().unwrap();
}

// --- ChannelRecorder Tests ---

fn commit_packet(
    capture: &Arc<noxa_recorder::channel::ChannelCapture>,
    pkt: &RtpPacket,
    delivery: MediaDelivery,
) {
    send_until_commit(capture, pkt, delivery, 2);
}

/// Repeats the packet until its permission was checked `commits` times (first
/// before the source is opened, then for the write). A single packet is not
/// enough: the recorder syncs its manifest to disk for each new source and
/// drops packets that waited longer than a second meanwhile.
fn send_until_commit(
    capture: &Arc<noxa_recorder::channel::ChannelCapture>,
    pkt: &RtpPacket,
    delivery: MediaDelivery,
    commits: usize,
) {
    let committed = Signal::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let checks = Arc::new(AtomicUsize::new(0));
        let checks_c = Arc::clone(&checks);
        let comm_c = committed.clone();
        let commit = Arc::new(
            move |write: &mut dyn FnMut() -> Result<(), MediaWriteError>| -> Result<(), MediaWriteError> {
                let n = checks_c.fetch_add(1, Ordering::SeqCst) + 1;
                let res = write();
                if n == commits && res.is_ok() {
                    comm_c.trigger();
                }
                res
            },
        );
        capture.write_media(pkt, delivery.clone(), commit).unwrap();
        if committed.wait_timeout(Duration::from_millis(20)) {
            return;
        }
    }
    panic!("packet never committed to recording input");
}

#[test]
fn channel_recorder_slots_epochs_capacity_and_unsupported_codec() {
    let dir = TempDir::new("channel");
    let mut cfg = test_config(dir.path());
    cfg.max_concurrent = 4;
    let cr = Arc::new(ChannelRecorder::new(cfg, None));
    cr.processes().set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    let session = cr
        .start(&CancelToken::new(), 1, Arc::new(FakeTapRouter::default()))
        .unwrap();
    let capture = cr.capture(1).unwrap();

    // WriteRTP without scope fails
    let keyframe = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 42,
            sequence_number: 1,
            ..RtpHeader::default()
        },
        payload: vec![0x10, 0, 0, 0, 0x9d, 1, 0x2a, 0, 0, 0, 0],
        padding_size: 0,
    };
    assert!(capture.write_rtp(&keyframe).is_err());

    // Unsupported H.264 video skipped cleanly without ending session
    capture
        .write_media(
            &keyframe,
            MediaDelivery {
                sender_id: "h264pub".to_owned(),
                slot: SLOT_CAM.to_owned(),
                codec: MIME_TYPE_H264.to_owned(),
                ..MediaDelivery::default()
            },
            allow_media_commit(),
        )
        .unwrap();

    // All 4 slots get independent processes
    for (slot, codec) in [
        (SLOT_MIC, MIME_TYPE_OPUS),
        (SLOT_SCREEN_AUDIO, MIME_TYPE_OPUS),
        (SLOT_CAM, MIME_TYPE_VP8),
        (SLOT_SCREEN, MIME_TYPE_VP8),
    ] {
        commit_packet(
            &capture,
            &keyframe,
            MediaDelivery {
                sender_id: "alice".to_owned(),
                slot: slot.to_owned(),
                source_epoch: 1,
                codec: codec.to_owned(),
                ..MediaDelivery::default()
            },
        );
    }
    assert!(wait_until(Duration::from_secs(2), || {
        cr.processes().session_count() == 4
    }));

    // 5th source (bob) hits max_concurrent=4 -> skipped with manifest note
    capture
        .write_media(
            &keyframe,
            MediaDelivery {
                sender_id: "bob".to_owned(),
                slot: SLOT_MIC.to_owned(),
                source_epoch: 1,
                codec: MIME_TYPE_OPUS.to_owned(),
                ..MediaDelivery::default()
            },
            allow_media_commit(),
        )
        .unwrap();
    // Epoch rotation on alice mic
    commit_packet(
        &capture,
        &keyframe,
        MediaDelivery {
            sender_id: "alice".to_owned(),
            slot: SLOT_MIC.to_owned(),
            source_epoch: 2,
            codec: MIME_TYPE_OPUS.to_owned(),
            ..MediaDelivery::default()
        },
    );

    cr.stop(1).unwrap();
    assert_eq!(cr.processes().session_count(), 0);
    let raw = fs::read(&session.file_path).unwrap();
    let manifest: CaptureManifest = serde_json::from_slice(&raw).unwrap();
    assert_eq!(manifest.version, 1);
    assert!(manifest.ended_at.is_some());
    assert_eq!(manifest.tracks.len(), 5);
    assert!(
        manifest
            .notes
            .iter()
            .any(|n| n.contains("unsupported video codec"))
    );
    assert!(
        manifest
            .notes
            .iter()
            .any(|n| n.contains("concurrent recording limit reached"))
    );
    let files: HashSet<_> = manifest.tracks.iter().map(|t| t.file.as_str()).collect();
    assert_eq!(files.len(), 5);
    for f in files {
        assert!(dir.path().join(f).exists());
    }
}

#[test]
fn channel_recorder_denies_before_process_allocation() {
    let dir = TempDir::new("deny");
    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    let launched = Arc::new(AtomicBool::new(false));
    let launched_c = Arc::clone(&launched);
    cr.processes().set_exec(Some(Arc::new(move |_, _, _| {
        launched_c.store(true, Ordering::SeqCst);
        None
    })));
    cr.start(&CancelToken::new(), 1, Arc::new(FakeTapRouter::default()))
        .unwrap();
    let capture = cr.capture(1).unwrap();
    let checked = Signal::new();
    let checked_c = checked.clone();
    capture
        .write_media(
            &RtpPacket {
                header: RtpHeader {
                    version: 2,
                    ssrc: 1,
                    ..RtpHeader::default()
                },
                payload: vec![1],
                padding_size: 0,
            },
            MediaDelivery {
                sender_id: "alice".to_owned(),
                slot: SLOT_MIC.to_owned(),
                ..MediaDelivery::default()
            },
            Arc::new(move |_| {
                checked_c.trigger();
                Ok(())
            }),
        )
        .unwrap();
    assert!(checked.wait_timeout(Duration::from_secs(2)));
    assert!(!launched.load(Ordering::SeqCst));
    cr.stop(1).unwrap();
}

// --- Retention Tests ---

#[cfg(unix)]
fn set_mtime(path: &Path, t: Time) {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    let ns = t.unix_nano();
    let ts = Timespec {
        tv_sec: ns.div_euclid(SECOND),
        tv_nsec: ns.rem_euclid(SECOND),
    };
    utimensat(
        CWD,
        path,
        &Timestamps {
            last_access: ts,
            last_modification: ts,
        },
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .unwrap();
}

#[cfg(unix)]
fn write_retained_capture(
    dir: &Path,
    channel: i64,
    ended: Time,
    tracks: usize,
) -> (String, Vec<String>) {
    let name = format!("channel-{channel}-{channel:032x}.json");
    let mut manifest = CaptureManifest {
        version: 1,
        channel_id: channel,
        started_at: format_rfc3339_nano_utc(ended.add(-3600 * SECOND)),
        ended_at: Some(format_rfc3339_nano_utc(ended)),
        alignment: "test".to_owned(),
        tracks: Vec::new(),
        notes: Vec::new(),
        error: String::new(),
    };
    let mut files = Vec::new();
    for i in 0..tracks {
        let leaf = format!("channel-{channel}-20260101-120000.000000000-{i:024x}.webm");
        manifest.tracks.push(CaptureTrack {
            publisher: "alice".to_owned(),
            slot: SLOT_MIC.to_owned(),
            ssrc: 1,
            source_epoch: 1,
            codec: "opus".to_owned(),
            file: leaf.clone(),
            start_ms: 0,
            end_ms: 1000,
        });
        fs::write(dir.join(&leaf), b"media").unwrap();
        files.push(leaf);
    }
    fs::write(dir.join(&name), serde_json::to_vec(&manifest).unwrap()).unwrap();
    files.push(name.clone());
    for leaf in &files {
        set_mtime(&dir.join(leaf), ended);
    }
    (name, files)
}

#[cfg(unix)]
#[test]
fn retention_boundaries_abandoned_unsafe_manifest_symlink_and_batch_resume() {
    let dir = TempDir::new("retention");
    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    let now = now_time();
    let day = 24 * 3600 * SECOND;

    let (_, old) = write_retained_capture(dir.path(), 1, now.add(-31 * day), 2);
    let (_, boundary) = write_retained_capture(dir.path(), 2, now.add(-30 * day), 1);
    let (_, recent) = write_retained_capture(dir.path(), 3, now.add(-3600 * SECOND), 1);
    let (abandoned, crashed) = write_retained_capture(dir.path(), 4, now.add(-31 * day), 1);
    // Clear ended_at on channel 4 to simulate crash-abandoned manifest
    let mut m: CaptureManifest =
        serde_json::from_slice(&fs::read(dir.path().join(&abandoned)).unwrap()).unwrap();
    m.ended_at = None;
    fs::write(dir.path().join(&abandoned), serde_json::to_vec(&m).unwrap()).unwrap();
    set_mtime(&dir.path().join(&abandoned), now.add(-31 * day));
    fs::write(dir.path().join("unrelated.txt"), b"keep").unwrap();

    cr.prune_expired_recordings(&CancelToken::new(), now)
        .unwrap();
    for f in &old {
        assert!(!dir.path().join(f).exists(), "{f} should be pruned");
    }
    for f in &crashed {
        assert!(!dir.path().join(f).exists(), "{f} should be pruned");
    }
    for f in &boundary {
        assert!(
            dir.path().join(f).exists(),
            "{f} at exact 30d boundary should stay"
        );
    }
    for f in &recent {
        assert!(dir.path().join(f).exists(), "{f} recent should stay");
    }
    assert!(dir.path().join("unrelated.txt").exists());

    // Unsafe track path rejected and set retained
    let dir2 = TempDir::new("ret-unsafe");
    let cr2 = Arc::new(ChannelRecorder::new(test_config(dir2.path()), None));
    let (uname, ufiles) = write_retained_capture(dir2.path(), 1, now.add(-31 * day), 1);
    let mut um: CaptureManifest =
        serde_json::from_slice(&fs::read(dir2.path().join(&uname)).unwrap()).unwrap();
    um.tracks[0].file = "../outside.webm".to_owned();
    fs::write(dir2.path().join(&uname), serde_json::to_vec(&um).unwrap()).unwrap();
    set_mtime(&dir2.path().join(&uname), now.add(-31 * day));
    assert!(
        cr2.prune_expired_recordings(&CancelToken::new(), now)
            .is_err()
    );
    for f in &ufiles {
        assert!(dir2.path().join(f).exists());
    }

    // Symlink leaf rejected without touching outside target
    let dir3 = TempDir::new("ret-sym");
    let outside = TempDir::new("ret-out");
    let cr3 = Arc::new(ChannelRecorder::new(test_config(dir3.path()), None));
    let (_, sfiles) = write_retained_capture(dir3.path(), 1, now.add(-31 * day), 1);
    let target = outside.path().join("protected");
    fs::write(&target, b"secret").unwrap();
    set_mtime(&target, now.add(-31 * day));
    fs::remove_file(dir3.path().join(&sfiles[0])).unwrap();
    std::os::unix::fs::symlink(&target, dir3.path().join(&sfiles[0])).unwrap();
    let _ = cr3.prune_expired_recordings(&CancelToken::new(), now);
    assert!(target.exists());
    assert!(dir3.path().join(&sfiles[1]).exists());

    // Batch budget (128 deletions) bounds one call and resumes on the next
    let dir4 = TempDir::new("ret-batch");
    let cr4 = Arc::new(ChannelRecorder::new(test_config(dir4.path()), None));
    let (bname, bfiles) =
        write_retained_capture(dir4.path(), 1, now.add(-31 * day), MAX_PRUNE_FILES + 2);
    // One call also looks at 128 directory entries only, in any order, so it
    // may take a second call to find the manifest.
    let prune_to_next_deletion = || {
        let count = || {
            bfiles
                .iter()
                .filter(|f| dir4.path().join(f).exists())
                .count()
        };
        let before = count();
        for _ in 0..3 {
            cr4.prune_expired_recordings(&CancelToken::new(), now)
                .unwrap();
            if count() < before {
                break;
            }
        }
        count()
    };
    assert_eq!(prune_to_next_deletion(), 3);
    assert!(dir4.path().join(&bname).exists());
    assert_eq!(prune_to_next_deletion(), 0);

    // Root replacement detected between batches
    let dir5 = TempDir::new("ret-replace");
    let cr5 = Arc::new(ChannelRecorder::new(test_config(dir5.path()), None));
    for i in 0..200 {
        fs::write(dir5.path().join(format!("unrelated-{i:03}")), b"keep").unwrap();
    }
    cr5.prune_expired_recordings(&CancelToken::new(), now)
        .unwrap();
    assert!(cr5.has_prune_scan());
    let moved = dir5.path().with_file_name(format!(
        "{}-moved",
        dir5.path().file_name().unwrap().to_string_lossy()
    ));
    fs::rename(dir5.path(), &moved).unwrap();
    fs::create_dir(dir5.path()).unwrap();
    fs::set_permissions(dir5.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        cr5.prune_expired_recordings(&CancelToken::new(), now)
            .is_err()
    );
    cr5.close_prune_scan();
    let _ = fs::remove_dir_all(&moved);
}

#[test]
fn sdp_and_default_exec_sanity() {
    let sdp = build_sdp(40000, 40002);
    assert!(sdp.contains("m=audio 40000 RTP/AVP 111"));
    assert!(sdp.contains("m=video 40002 RTP/AVP 96"));
    let audio_only = build_stream_sdp(10000, 10002, "audio");
    assert!(audio_only.contains("m=audio") && !audio_only.contains("m=video"));
    let video_only = build_stream_sdp(10000, 10002, "video");
    assert!(video_only.contains("m=video") && !video_only.contains("m=audio"));
    let exec = default_exec();
    assert!(exec(&CancelToken::new(), "ffmpeg", &[]).is_some());
}

#[test]
fn close_bounds_inflight_start_and_caches_outcome() {
    struct BlockingAddRouter {
        started: Signal,
        release: Signal,
        removed: Signal,
    }
    impl TapRouter for BlockingAddRouter {
        fn add_tap(
            &self,
            _: i64,
            _: &str,
            _: Option<Arc<dyn TrackWriter>>,
            _: Option<Arc<dyn TrackWriter>>,
        ) {
            self.started.trigger();
            self.release.wait();
        }
        fn remove_tap(&self, _: &str) {
            self.removed.trigger();
        }
    }

    let dir = TempDir::new("close-inflight");
    let rec = Arc::new(Recorder::new(test_config(dir.path()), None));
    rec.set_kill_wait(Duration::from_millis(20));
    rec.set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::new(args.last().cloned().unwrap_or_default()))
    })));
    let router = Arc::new(BlockingAddRouter {
        started: Signal::new(),
        release: Signal::new(),
        removed: Signal::new(),
    });
    let rec_s = Arc::clone(&rec);
    let router_s = Arc::clone(&router);
    let start_h =
        thread::spawn(move || rec_s.start(&CancelToken::new(), 47, router_s as Arc<dyn TapRouter>));
    assert!(router.started.wait_timeout(Duration::from_secs(2)));

    let first_err = rec.close().unwrap_err();
    assert!(first_err.is(ErrorKind::StartDrainTimeout));
    let second_err = rec.close().unwrap_err();
    assert_eq!(first_err.to_string(), second_err.to_string());

    let start_err = start_h.join().unwrap().err().unwrap();
    assert!(start_err.is(ErrorKind::Closed));
    assert!(start_err.is(ErrorKind::StartupCleanupTimeout));

    router.release.trigger();
    assert!(rec.wait_starts_drained(Duration::from_secs(2)));
    assert!(router.removed.wait_timeout(Duration::from_secs(2)));
}

#[test]
fn channel_recorder_keeps_idle_audio_and_retires_idle_video() {
    let dir = TempDir::new("idle-timeouts");
    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    // The video limit must be longer than syncing the manifest to a slow disk.
    cr.set_idle_timeouts(Duration::from_secs(1), Duration::from_secs(60));
    cr.processes().set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    let session = cr
        .start(&CancelToken::new(), 1, Arc::new(FakeTapRouter::default()))
        .unwrap();
    let capture = cr.capture(1).unwrap();
    let keyframe = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 42,
            sequence_number: 1,
            ..RtpHeader::default()
        },
        payload: vec![0x10, 0, 0, 0, 0x9d, 1, 0x2a, 0, 0, 0, 0],
        padding_size: 0,
    };
    commit_packet(
        &capture,
        &keyframe,
        MediaDelivery {
            sender_id: "alice".to_owned(),
            slot: SLOT_MIC.to_owned(),
            codec: MIME_TYPE_OPUS.to_owned(),
            ..MediaDelivery::default()
        },
    );
    commit_packet(
        &capture,
        &keyframe,
        MediaDelivery {
            sender_id: "alice".to_owned(),
            slot: SLOT_CAM.to_owned(),
            codec: MIME_TYPE_VP8.to_owned(),
            ..MediaDelivery::default()
        },
    );
    assert!(wait_until(Duration::from_secs(2), || {
        cr.processes().session_count() == 2
    }));
    // Idle video finishes after a second while audio remains active
    assert!(wait_until(Duration::from_secs(20), || {
        cr.processes().session_count() == 1
    }));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(cr.processes().session_count(), 1);
    assert!(!session.done().is_signaled());
    cr.stop(1).unwrap();
    assert_eq!(cr.processes().session_count(), 0);
}

#[test]
fn channel_recorder_rechecks_auth_on_second_commit_before_udp() {
    let dir = TempDir::new("recheck-udp");
    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    cr.processes().set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    cr.start(&CancelToken::new(), 1, Arc::new(FakeTapRouter::default()))
        .unwrap();
    let capture = cr.capture(1).unwrap();
    let pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 7,
            sequence_number: 1,
            ..RtpHeader::default()
        },
        payload: vec![1, 2, 3],
        padding_size: 0,
    };
    // First start a live child for alice/mic
    commit_packet(
        &capture,
        &pkt,
        MediaDelivery {
            sender_id: "alice".to_owned(),
            slot: SLOT_MIC.to_owned(),
            codec: MIME_TYPE_OPUS.to_owned(),
            ..MediaDelivery::default()
        },
    );
    // Now send a packet whose first commit passes (pre-allocation) and second commit denies!
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let done_sig = Signal::new();
    let done_c = done_sig.clone();
    capture
        .write_media(
            &pkt,
            MediaDelivery {
                sender_id: "alice".to_owned(),
                slot: SLOT_MIC.to_owned(),
                codec: MIME_TYPE_OPUS.to_owned(),
                ..MediaDelivery::default()
            },
            Arc::new(move |write| {
                let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    write()
                } else {
                    done_c.trigger();
                    Ok(())
                }
            }),
        )
        .unwrap();
    assert!(done_sig.wait_timeout(Duration::from_secs(2)));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cr.stop(1).unwrap();
}

#[test]
fn channel_capture_capacity_errors_do_not_leak_phantom_tracks() {
    // H3: Repeated ErrCapacity must not push phantom entries into manifest.tracks.
    let dir = TempDir::new("cap-phantom");
    let mut cfg = test_config(dir.path());
    cfg.max_concurrent = 1;
    let cr = Arc::new(ChannelRecorder::new(cfg, None));
    cr.processes().set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    let session = cr
        .start(&CancelToken::new(), 1, Arc::new(FakeTapRouter::default()))
        .unwrap();
    let capture = cr.capture(1).unwrap();
    let pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 10,
            sequence_number: 1,
            ..RtpHeader::default()
        },
        payload: vec![1, 2, 3],
        padding_size: 0,
    };
    // Occupy the single concurrent slot with alice/mic.
    commit_packet(
        &capture,
        &pkt,
        MediaDelivery {
            sender_id: "alice".to_owned(),
            slot: SLOT_MIC.to_owned(),
            source_epoch: 1,
            codec: MIME_TYPE_OPUS.to_owned(),
            ..MediaDelivery::default()
        },
    );
    assert_eq!(cr.processes().session_count(), 1);

    // Send MAX_CAPTURE_TRACKS + 20 distinct publishers that all hit ErrCapacity.
    for i in 0..(MAX_CAPTURE_TRACKS + 20) {
        send_until_commit(
            &capture,
            &pkt,
            MediaDelivery {
                sender_id: format!("overflow-{i}"),
                slot: SLOT_MIC.to_owned(),
                source_epoch: 1,
                codec: MIME_TYPE_OPUS.to_owned(),
                ..MediaDelivery::default()
            },
            1,
        );
    }

    // Rotate alice/mic to epoch 2 (finishing epoch 1 and starting a new track).
    // If phantom tracks had leaked into manifest.tracks, this would fail with
    // "recording segment limit reached".
    commit_packet(
        &capture,
        &pkt,
        MediaDelivery {
            sender_id: "alice".to_owned(),
            slot: SLOT_MIC.to_owned(),
            source_epoch: 2,
            codec: MIME_TYPE_OPUS.to_owned(),
            ..MediaDelivery::default()
        },
    );

    cr.stop(1).unwrap();
    let raw = fs::read(&session.file_path).unwrap();
    let manifest: CaptureManifest = serde_json::from_slice(&raw).unwrap();
    assert!(
        manifest.error.is_empty(),
        "unexpected error: {}",
        manifest.error
    );
    assert_eq!(manifest.tracks.len(), 2);
}

#[test]
fn cancel_token_callbacks_do_not_leak_on_recorder_and_channel_start() {
    // H4: Shared CancelToken callback count returns to 0 after start succeeds or fails.
    let dir = TempDir::new("cancel-leak");
    let cancel = CancelToken::new();
    let rec = Arc::new(Recorder::new(test_config(dir.path()), None));
    rec.set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    let router = Arc::new(FakeTapRouter::default()) as Arc<dyn TapRouter>;

    for ch in 1..=5 {
        rec.start(&cancel, ch, Arc::clone(&router)).unwrap();
        assert_eq!(cancel.callback_count(), 0);
        rec.stop(ch).unwrap();
    }

    // Pre-launch failure (exec returns None) must also disarm parent callback.
    rec.set_exec(Some(Arc::new(|_, _, _| None)));
    assert!(rec.start(&cancel, 99, Arc::clone(&router)).is_err());
    assert_eq!(cancel.callback_count(), 0);

    // ChannelRecorder success and early failure must both disarm startup callback.
    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    cr.start(&cancel, 1, Arc::clone(&router)).unwrap();
    assert_eq!(cancel.callback_count(), 0);
    cr.stop(1).unwrap();

    // Early worker failure (CWD rejected as recording root) must disarm callback.
    let bad_cr = Arc::new(ChannelRecorder::new(
        test_config(&std::env::current_dir().unwrap()),
        None,
    ));
    assert!(bad_cr.start(&cancel, 2, router).is_err());
    assert!(wait_until(Duration::from_secs(2), || {
        cancel.callback_count() == 0
    }));
}

#[test]
fn recorder_and_channel_panic_safety_releases_slots_and_cleans_up() {
    // H5: Panicking exec callback inside Recorder::start must release the slot,
    // clean up pre-launch SDP files, and disarm cancel callbacks.
    let dir = TempDir::new("panic-safety");
    let mut cfg = test_config(dir.path());
    cfg.max_concurrent = 1;
    let rec = Arc::new(Recorder::new(cfg, None));
    rec.set_exec(Some(Arc::new(|_, _, _| {
        panic!("simulated exec panic");
    })));
    let cancel = CancelToken::new();
    let router = Arc::new(FakeTapRouter::default()) as Arc<dyn TapRouter>;

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = rec.start(&cancel, 1, Arc::clone(&router));
    }));
    assert!(panicked.is_err());
    assert!(!rec.has_start_reservation(1));
    assert!(rec.wait_starts_drained(Duration::from_secs(1)));
    assert_eq!(rec.session_count(), 0);
    assert_eq!(cancel.callback_count(), 0);
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no orphan sdp file may remain after panic"
    );

    // Slot was freed: a subsequent start on channel 1 succeeds!
    rec.set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    rec.start(&cancel, 1, Arc::clone(&router)).unwrap();
    rec.stop(1).unwrap();

    // H5: Panicking router.add_tap in ChannelRecorder worker triggers RAII cleanup
    // so start() returns an error promptly instead of hanging and frees the channel.
    struct PanickingRouter;
    impl TapRouter for PanickingRouter {
        fn add_tap(
            &self,
            _: i64,
            _: &str,
            _: Option<Arc<dyn TrackWriter>>,
            _: Option<Arc<dyn TrackWriter>>,
        ) {
            panic!("simulated router panic");
        }
        fn remove_tap(&self, _: &str) {}
    }

    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    let t0 = Instant::now();
    let err = cr
        .start(&cancel, 7, Arc::new(PanickingRouter))
        .err()
        .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(err.to_string().contains("panicked"));
    assert!(wait_until(Duration::from_secs(2), || cr.session_count() == 0));
    assert_eq!(cancel.callback_count(), 0);

    // Channel 7 is unwedged and can be started again cleanly.
    cr.start(&cancel, 7, router).unwrap();
    cr.stop(7).unwrap();
}

#[test]
fn buffered_tap_concurrent_close_and_abort_block_until_worker_exits() {
    // M3: Concurrent close() and abort() both block until worker has exited.
    let listener = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = i32::from(listener.local_addr().unwrap().port());
    let tap = Arc::new(BufferedTap::new(port, 64 * 1024).unwrap());
    let pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            payload_type: 96,
            sequence_number: 1,
            ssrc: 77,
            ..RtpHeader::default()
        },
        payload: vec![0xaa; 500],
        padding_size: 0,
    };
    for _ in 0..32 {
        tap.write_rtp(&pkt).unwrap();
    }
    let t1 = Arc::clone(&tap);
    let t2 = Arc::clone(&tap);
    let h1 = thread::spawn(move || t1.close());
    let h2 = thread::spawn(move || t2.abort());
    h1.join().unwrap().unwrap();
    h2.join().unwrap().unwrap();
    assert!(tap.tap().is_closed());
    assert_eq!(tap.queued_bytes(), 0);
}

#[test]
fn recording_root_format_validation_and_toctou_checks() {
    // L5 + H2: create_recording_paths validates format; verify_recording_root detects swaps;
    // secure_recording_output rejects symlinks.
    let dir = TempDir::new("fmt-toctou");
    let root = open_recording_root(dir.path()).unwrap();
    let now = now_time();

    for bad_fmt in ["mkv", "../evil", "", "webm/../../x"] {
        let err = create_recording_paths(&root, dir.path(), 1, now, bad_fmt, "v=0\n").unwrap_err();
        assert!(
            err.is(ErrorKind::InvalidConfig),
            "format {bad_fmt:?}: {err}"
        );
    }
    let created = create_recording_paths(&root, dir.path(), 1, now, "webm", "v=0\n").unwrap();
    assert!(created.sdp_path.exists());
    assert!(verify_recording_root(dir.path(), &root).is_ok());

    #[cfg(unix)]
    {
        let target = dir.path().join("real.txt");
        fs::write(&target, b"ok").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("sym.webm")).unwrap();
        assert!(secure_recording_output(&root, "sym.webm").is_err());
        assert!(secure_recording_output(&root, "real.txt").is_ok());
    }
    root.close().unwrap();
}

#[test]
fn rfc3339_strict_parsing_and_far_timestamps() {
    // L1 + L2: Year 2500 round-trips without unix_nano overflow; strict T/Z and ASCII digits.
    let far = Time::from_unix(16_725_225_600, 123_456_789);
    let formatted = format_rfc3339_nano_utc(far);
    assert_eq!(formatted, "2500-01-01T00:00:00.123456789Z");
    assert_eq!(parse_rfc3339(&formatted), Some(far));

    // Reject lowercase t/z and signed numeric fields.
    for bad in [
        "2026-08-07t12:00:00Z",
        "2026-08-07T12:00:00z",
        "+202-08-07T12:00:00Z",
        "2026-+8-07T12:00:00Z",
        "2026-08-07T12:00:00++1:00",
        "2026-08-07T12:00:00+01:+0",
    ] {
        assert_eq!(parse_rfc3339(bad), None, "should reject {bad:?}");
    }
}

/// The router hands a recorder permission scopes only when it registers it as
/// a scoped writer; the plain path records nothing.
#[test]
fn audio_routed_by_the_real_router_reaches_a_recording_process() {
    struct RealRouter(Arc<noxa_webrtc::Router>);
    impl TapRouter for RealRouter {
        fn add_tap(
            &self,
            channel_id: i64,
            tap_id: &str,
            audio: Option<Arc<dyn TrackWriter>>,
            video: Option<Arc<dyn TrackWriter>>,
        ) {
            self.0.add_output(tap_id, audio.unwrap());
            self.0.add_video_output(tap_id, video.unwrap());
            self.0.join_channel(channel_id, tap_id);
        }

        fn remove_tap(&self, tap_id: &str) {
            self.0.detach_peer(tap_id);
        }
    }

    let dir = TempDir::new("routed");
    let cr = Arc::new(ChannelRecorder::new(test_config(dir.path()), None));
    cr.processes().set_exec(Some(Arc::new(|_, _, args| {
        Some(FakeCommand::auto_exit(
            args.last().cloned().unwrap_or_default(),
        ))
    })));
    let router = noxa_webrtc::Router::new();
    router.join_channel(1, "alice");
    cr.start(
        &CancelToken::new(),
        1,
        Arc::new(RealRouter(Arc::clone(&router))),
    )
    .unwrap();
    for sequence_number in 0..5 {
        router.forward_rtp(
            "alice",
            SLOT_MIC,
            &RtpPacket {
                header: RtpHeader {
                    version: 2,
                    ssrc: 7,
                    sequence_number,
                    ..RtpHeader::default()
                },
                payload: vec![0xf8, 0xff, 0xfe],
                padding_size: 0,
            },
        );
    }
    assert!(wait_until(Duration::from_secs(2), || {
        cr.processes().session_count() == 1
    }));
    cr.stop(1).unwrap();
}
