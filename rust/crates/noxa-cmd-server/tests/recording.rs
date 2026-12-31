#![forbid(unsafe_code)]

//! Recordings through the real router, media guard and recorder, and what a
//! ban or a lost permission does to them. Needs `NOXA_TEST_DATABASE_URL`; the
//! file check also needs ffmpeg and ffprobe.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::{Ban, User};
use noxa_authorization::{
    Capability, ChannelPolicy, Error as AuthzError, Role, RoleEvaluator, RoleMember, RolePolicy,
};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_cmd_server::adapters::{ChannelRecorderBackend, ServerContentHooks};
use noxa_config::Config;
use noxa_filetransfer::{Config as FtConfig, Server as FileTransferServer};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, Authenticate, MSG_AUTHENTICATE,
    MSG_RECORDING_CONTROL, RecordingControl, decode, encode,
};
use noxa_recorder::{ChannelRecorder, Config as RecorderConfig};
use noxa_server::{
    AuthBackend, BackendError, Client, ContentServerHooks, Deps, InMemoryRoleAuthority,
    MediaE2eeConfig, MediaExtension, MediaRecorderBackend, RecordingBackend, RoleAuthorityBackend,
    RolesAdminExtension, TcpServer, WebRtcMediaVoiceBackend, read_frame_limit_async,
    write_frame_async,
};
use noxa_state::{Channel as StateChannel, Client as StateClient, Manager as StateManager};
use noxa_store::Store;
use noxa_webrtc::{
    Engine, MediaDelivery, MediaWriteError, NetworkConfig, Router, RtpPacket, SLOT_CAM, SLOT_MIC,
    Voice,
};
use tokio::io::{DuplexStream, duplex};

const RECORDER_USER: i64 = 2;

struct GuestAuth;

#[async_trait]
impl AuthBackend for GuestAuth {
    async fn authenticate_identifier(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<User>, BackendError> {
        Err(BackendError::UserNotFound)
    }
    async fn authenticate_identity_challenge(
        &self,
        _: &str,
        _: &str,
        _: &[u8],
        _: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Ok((String::new(), false))
    }
    async fn lookup_user(&self, _: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }
    async fn lookup_user_by_public_key(&self, _: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }
    async fn lookup_active_ban(&self, _: &str, _: &str) -> Result<Option<Ban>, BackendError> {
        Ok(None)
    }
    async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
        Ok(())
    }
    async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
        Ok(String::new())
    }
}

/// Wraps the real recorder; `fail` makes every stop fail. With `together` set,
/// a stop fails unless that many stops run at the same time.
struct FailingStop {
    inner: Arc<ChannelRecorderBackend>,
    fail: AtomicBool,
    together: AtomicU64,
    running: AtomicU64,
}

type PolicyReadHook = Box<dyn FnMut() + Send>;

/// The role policy, with a hook that runs whenever somebody reads it.
struct WatchedAuthority {
    inner: Arc<InMemoryRoleAuthority>,
    on_read: Arc<Mutex<Option<PolicyReadHook>>>,
}

#[async_trait]
impl RoleAuthorityBackend for WatchedAuthority {
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        if let Some(hook) = self.on_read.lock().unwrap().as_mut() {
            hook();
        }
        self.inner.evaluator()
    }
    async fn refresh_if_changed(&self, user_id: i64, idle: bool) -> Result<(), AuthzError> {
        self.inner.refresh_if_changed(user_id, idle).await
    }
}

impl RecordingBackend for FailingStop {
    fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(BackendError::Internal("ffmpeg does not exit".into()));
        }
        let together = self.together.load(Ordering::SeqCst);
        if together > 0 {
            self.running.fetch_add(1, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while self.running.load(Ordering::SeqCst) < together {
                if std::time::Instant::now() > deadline {
                    return Err(BackendError::Internal("stopped alone".into()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            return Ok(());
        }
        RecordingBackend::stop(self.inner.as_ref(), channel_id)
    }
}

fn policy(may_record: bool) -> RolePolicy {
    let recorder = if may_record {
        vec![Capability::RECORD_CHANNEL]
    } else {
        Vec::new()
    };
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![
            Role {
                id: 1,
                name: "@everyone".into(),
                permissions: vec![
                    Capability::VIEW_CHANNEL,
                    Capability::CONNECT,
                    Capability::SPEAK,
                    Capability::SHARE_CAMERA,
                ],
                ..Default::default()
            },
            Role {
                id: 2,
                name: "Recorder".into(),
                position: 10,
                permissions: recorder,
                ..Default::default()
            },
        ],
        members: vec![RoleMember {
            user_id: RECORDER_USER,
            role_ids: vec![2],
        }],
        channels: vec![ChannelPolicy {
            channel_id: 1,
            ..Default::default()
        }],
        ..Default::default()
    }
}

struct Setup {
    dir: PathBuf,
    router: Arc<Router>,
    recorder: Arc<ChannelRecorder>,
    stop: Arc<FailingStop>,
    media: Arc<MediaExtension>,
    roles: Arc<RolesAdminExtension>,
    content: Arc<ServerContentHooks>,
    server: Arc<TcpServer>,
    speaker: String,
    recording_client: Arc<Client>,
    on_policy_read: Arc<Mutex<Option<PolicyReadHook>>>,
    _conns: Vec<DuplexStream>,
}

impl Setup {
    /// The recording wiring of `run.rs`: recorder, taps, guard and ban hooks.
    async fn new(tag: &str) -> Option<Self> {
        let Ok(url) = std::env::var("NOXA_TEST_DATABASE_URL") else {
            eprintln!("skipped: NOXA_TEST_DATABASE_URL is not set");
            return None;
        };
        let dir = std::env::temp_dir().join(format!("noxa-recording-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();

        let state = Arc::new(StateManager::new());
        state.add_channel(StateChannel {
            channel_id: 1,
            name: "Lobby".into(),
            ..Default::default()
        });
        let broadcaster = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
        let engine = Engine::new_with_network(&[], false, NetworkConfig::default()).unwrap();
        let router = Router::new();
        let voice = Voice::new(engine, Arc::clone(&router));
        let recorder = Arc::new(ChannelRecorder::new(
            RecorderConfig {
                enabled: true,
                dir: dir.to_string_lossy().into_owned(),
                windows_acl_ready: true,
                ..Default::default()
            },
            None,
        ));
        let backend = ChannelRecorderBackend::new(Arc::clone(&recorder), Arc::clone(&voice));
        let stop = Arc::new(FailingStop {
            inner: Arc::clone(&backend),
            fail: AtomicBool::new(false),
            together: AtomicU64::new(0),
            running: AtomicU64::new(0),
        });

        let mut media = MediaExtension::builder();
        media.voice = Some(Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&voice))));
        media.recorder = Some(backend as Arc<dyn MediaRecorderBackend>);
        media.channel_lifecycle = Some(Arc::new(StateLifecycle(Arc::clone(&state))));
        media.e2ee = MediaE2eeConfig::default();
        let media = media.build();
        let authority = Arc::new(InMemoryRoleAuthority::new(policy(true)));
        let roles = Arc::new(
            RolesAdminExtension::new()
                .with_authority(Arc::clone(&authority) as _)
                .with_recording_ownership(Arc::clone(media.recordings().ownership())),
        );
        let store = Store::new(&url, 1, 1, Duration::from_secs(60))
            .await
            .unwrap();
        let content = ServerContentHooks::new(
            Arc::clone(&media),
            None,
            None,
            FileTransferServer::new(
                FtConfig {
                    root_dir: dir.join("files"),
                    ..Default::default()
                },
                Arc::new(store),
            ),
            tokio::runtime::Handle::current(),
        );
        let on_policy_read = Arc::new(Mutex::new(None));
        let mut cfg = Config::default();
        cfg.allow_anonymous = true;
        let server = TcpServer::new(
            cfg,
            Deps {
                auth: Some(Arc::new(GuestAuth)),
                state: Some(Arc::clone(&state)),
                broadcast: Some(broadcaster),
                authority: Some(Arc::new(WatchedAuthority {
                    inner: authority,
                    on_read: Arc::clone(&on_policy_read),
                })),
                recorder: Some(Arc::clone(&stop) as Arc<dyn RecordingBackend>),
                extension_dispatcher: Some(Arc::clone(&media) as _),
                ..Default::default()
            },
        );
        server.mark_running_for_external();
        content.bind_server(&server);
        {
            let srv = Arc::downgrade(&server);
            let roles = Arc::downgrade(&roles);
            router.set_media_guard(Some(Arc::new(
                move |delivery: &MediaDelivery,
                      write: &mut dyn FnMut() -> Result<(), MediaWriteError>| {
                    let (Some(srv), Some(roles)) = (srv.upgrade(), roles.upgrade()) else {
                        return Err(Box::new(AuthzError::Unavailable(None)) as MediaWriteError);
                    };
                    let mut result = Ok(());
                    roles
                        .guard_role_media(&srv, delivery, || {
                            result = write();
                            Ok(())
                        })
                        .map_err(|e| Box::new(e) as MediaWriteError)?;
                    result
                },
            )));
        }

        // The speaker is a logged-in guest; the recording user only controls.
        let (mut conn, srv_conn) = duplex(1 << 20);
        let srv = Arc::clone(&server);
        tokio::spawn(async move {
            let _ = srv
                .serve_external_conn(
                    srv_conn,
                    noxa_server::ExternalConnInfo::tcp("127.0.0.1:41000"),
                )
                .await;
        });
        let auth = encode(
            MSG_AUTHENTICATE,
            &Authenticate {
                client_version: "0.7.1".into(),
                authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
                nickname: "Speaker".into(),
                anonymous: true,
                ..Default::default()
            },
        )
        .unwrap();
        write_frame_async(&mut conn, &auth).await.unwrap();
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_limit_async(&mut conn, 1 << 20),
        )
        .await
        .unwrap()
        .unwrap();
        let reply: AuthResponse = decode(Some(&reply)).unwrap();
        assert!(reply.ok, "login failed: {}", reply.reason);
        state.move_client(&reply.client_id, 1).unwrap();
        router.join_channel(1, &reply.client_id);

        let (srv_end, rec_conn) = duplex(1 << 20);
        let recording_client = Client::new(
            "rec".into(),
            "127.0.0.1:40000".into(),
            false,
            String::new(),
            "tcp",
            Some(Box::new(srv_end)),
        );
        recording_client.set_identity("u-rec", "Rec", RECORDER_USER, false);
        state.add_client(StateClient {
            client_id: "rec".into(),
            user_id: RECORDER_USER,
            unique_id: "u-rec".into(),
            ..Default::default()
        });

        Some(Self {
            dir,
            router,
            recorder,
            stop,
            media,
            roles,
            content,
            server,
            speaker: reply.client_id,
            recording_client,
            on_policy_read,
            _conns: vec![conn, rec_conn],
        })
    }

    async fn start_recording(&self) {
        self.request_recording().await;
        assert_eq!(self.recorder.session_count(), 1, "recording did not start");
        assert_eq!(self.media.recordings().owner(1), Some(RECORDER_USER));
    }

    async fn request_recording(&self) {
        let frame = encode(
            MSG_RECORDING_CONTROL,
            &RecordingControl {
                channel_id: 1,
                action: "start".into(),
            },
        )
        .unwrap();
        self.server
            .dispatch(&self.recording_client, &frame)
            .await
            .unwrap();
    }

    async fn assert_stopped(&self) {
        assert_eq!(self.recorder.session_count(), 0, "recording still runs");
        assert_eq!(self.media.recordings().owner(1), None);
        for _ in 0..100 {
            if !self.media.recordings().has_active_notice(1) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("channel still shows the recording notice");
    }
}

struct StateLifecycle(Arc<StateManager>);

#[async_trait]
impl noxa_server::ChannelLifecycleBackend for StateLifecycle {
    async fn channel_exists(&self, channel_id: i64) -> bool {
        self.0.get_channel(channel_id).is_some()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = self.recorder.close();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ban_and_lost_permission_stop_the_recording_and_report_a_failed_stop() {
    let Some(s) = Setup::new("ban").await else {
        return;
    };

    s.start_recording().await;
    s.stop.fail.store(true, Ordering::SeqCst);
    assert!(
        s.content
            .revoke_banned_recordings("u-rec", RECORDER_USER)
            .await,
        "a failed stop must be reported as pending"
    );
    assert_eq!(s.recorder.session_count(), 1);
    assert!(s.media.recordings().is_revoked(1), "media must be cut off");

    s.stop.fail.store(false, Ordering::SeqCst);
    assert!(
        !s.content
            .revoke_banned_recordings("u-rec", RECORDER_USER)
            .await
    );
    s.assert_stopped().await;

    s.start_recording().await;
    let without = RoleEvaluator::new(policy(false)).unwrap();
    s.stop.fail.store(true, Ordering::SeqCst);
    assert!(
        s.roles
            .reconcile_role_media(&s.server, &without)
            .await
            .is_err(),
        "a failed stop must be reported"
    );
    s.stop.fail.store(false, Ordering::SeqCst);
    s.roles
        .reconcile_role_media(&s.server, &without)
        .await
        .unwrap();
    s.assert_stopped().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ban_while_a_recording_starts_finds_its_owner() {
    let Some(s) = Setup::new("start").await else {
        return;
    };
    // The ban comes with the first look at the policy that finds an owner. Media
    // threads read it too, so a running capture alone says nothing.
    let found = Arc::new(Mutex::new(None));
    let (result, recorder) = (Arc::clone(&found), Arc::clone(&s.recorder));
    let (client, media) = (Arc::clone(&s.recording_client), Arc::clone(&s.media));
    *s.on_policy_read.lock().unwrap() = Some(Box::new(move || {
        let mut result = result.lock().unwrap();
        if result.is_none() && media.recordings().owner(1).is_some() {
            assert_eq!(recorder.session_count(), 1);
            client.revoke_session();
            *result = Some(
                media
                    .recordings()
                    .ownership()
                    .revoke_for_owner(RECORDER_USER),
            );
        }
    }));
    s.request_recording().await;
    assert_eq!(
        *found.lock().unwrap(),
        Some(vec![1]),
        "the ban saw no owner"
    );
    s.assert_stopped().await;
    assert!(!s.media.recordings().is_revoked(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_stop_spares_the_next_recording_of_the_channel() {
    let Some(s) = Setup::new("late").await else {
        return;
    };
    s.start_recording().await;
    let recordings = s.media.recordings();
    let busy = recordings.lock_handle().lock().await;
    let content = Arc::clone(&s.content);
    let ban = tokio::spawn(async move {
        content
            .revoke_banned_recordings("u-rec", RECORDER_USER)
            .await
    });
    while !recordings.is_revoked(1) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The recording of the banned user ends and somebody else starts one.
    recordings.set_owner(1, RECORDER_USER + 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(busy);
    assert!(!ban.await.unwrap());
    assert_eq!(s.recorder.session_count(), 1, "stopped the new recording");
    assert_eq!(recordings.owner(1), Some(RECORDER_USER + 1));
    assert!(!recordings.is_revoked(1), "the new recording stays silent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_recordings_of_a_banned_user_stop_side_by_side() {
    let Some(s) = Setup::new("many").await else {
        return;
    };
    for channel_id in 1..=4 {
        s.media.recordings().set_owner(channel_id, RECORDER_USER);
    }
    s.stop.together.store(4, Ordering::SeqCst);
    assert!(
        !s.content
            .revoke_banned_recordings("u-rec", RECORDER_USER)
            .await,
        "the stops waited for each other"
    );
}

/// Live opus or VP8 as RTP from ffmpeg, forwarded into the router.
struct Source {
    child: Child,
    stop: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Source {
    fn new(args: &str, forward: impl Fn(&RtpPacket) + Send + 'static) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let port = socket.local_addr().unwrap().port();
        let child = Command::new("ffmpeg")
            .args(["-v", "error", "-re", "-f", "lavfi", "-i"])
            .args(args.split(' '))
            .args([
                "-f",
                "rtp",
                &format!("rtp://127.0.0.1:{port}?pkt_size=1200"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("start ffmpeg");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let sent = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&sent);
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stopped.load(Ordering::SeqCst) {
                if let Ok(n) = socket.recv(&mut buf)
                    && let Ok(pkt) = RtpPacket::unmarshal(&buf[..n])
                {
                    forward(&pkt);
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        Self {
            child,
            stop,
            sent,
            thread: Some(thread),
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn recorded_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "webm"))
        .collect()
}

/// Decodes the whole file and returns (audio frames, video frames).
fn decoded_frames(file: &Path) -> (u64, u64) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries"])
        .args(["stream=codec_type,nb_read_frames", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .expect("run ffprobe");
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{} does not decode: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut frames = (0, 0);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        match line.split_once(',') {
            Some(("audio", n)) => frames.0 += n.trim().parse::<u64>().unwrap_or(0),
            Some(("video", n)) => frames.1 += n.trim().parse::<u64>().unwrap_or(0),
            _ => {}
        }
    }
    frames
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recorded_audio_and_video_decode_and_end_at_the_ban() {
    let has = |tool: &str| Command::new(tool).arg("-version").output().is_ok();
    if !has("ffmpeg") || !has("ffprobe") {
        eprintln!("skipped: ffmpeg or ffprobe is not installed");
        return;
    }
    let Some(s) = Setup::new("decode").await else {
        return;
    };
    let forward = |slot: &'static str| {
        let router = Arc::clone(&s.router);
        let speaker = s.speaker.clone();
        move |pkt: &RtpPacket| {
            if slot == SLOT_MIC {
                router.forward_rtp(&speaker, slot, pkt);
            } else {
                router.forward_video(&speaker, slot, "", pkt);
            }
        }
    };
    let _audio = Source::new(
        "sine=frequency=440:sample_rate=48000 -c:a libopus -ac 2 -payload_type 111",
        forward(SLOT_MIC),
    );
    let video = Source::new(
        "testsrc=size=320x240:rate=25 -c:v libvpx -deadline realtime -cpu-used 8 -g 25 -payload_type 96",
        forward(SLOT_CAM),
    );

    s.start_recording().await;
    // Counts sent video instead of waiting a fixed time: ffmpeg needs up to 5 s of
    // media to recognise a stream, and a busy machine encodes slowly.
    let sent = video.sent.load(Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    while video.sent.load(Ordering::SeqCst) < sent + 250 {
        assert!(
            std::time::Instant::now() < deadline,
            "the test source sends no video"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !s.content
            .revoke_banned_recordings("u-rec", RECORDER_USER)
            .await
    );
    s.assert_stopped().await;

    let files = recorded_files(&s.dir);
    let sizes = |files: &[PathBuf]| -> Vec<u64> {
        files
            .iter()
            .map(|f| std::fs::metadata(f).unwrap().len())
            .collect()
    };
    let at_ban = sizes(&files);
    let (audio, video) = files
        .iter()
        .map(|f| decoded_frames(f))
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    println!(
        "{} files, {audio} audio and {video} video frames",
        files.len()
    );
    assert!(audio >= 100, "only {audio} audio frames recorded");
    assert!(video >= 40, "only {video} video frames recorded");

    // The sources keep sending; nothing more may be recorded.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(recorded_files(&s.dir).len(), files.len());
    assert_eq!(sizes(&files), at_ban);
}
