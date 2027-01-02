//! Full server startup, dependency composition, runtime supervision, and
//! ordered graceful shutdown (port of `run` and `monitorRoleProcessLease` in
//! `cmd/server/main.go`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use noxa_auth::{AuthService, LoginFailureLimiter, LoginFailureLimiterConfig, hash_password};
use noxa_authorization::{
    Authority, Background, Context as AuthContext, Error as AuthzError, RoleEvaluator,
};
use noxa_broadcast::{Broadcaster, Observers as BroadcastObservers};
use noxa_channels::{ChannelManager, DEFAULT_CLEANUP_DELAY};
use noxa_config::{Config, parse_query_allowed_cidrs};
use noxa_eventbus::{Bus, handler_with_role_backend};
use noxa_filetransfer::{
    Config as FtConfig, OrphanPolicy, OrphanSweepResult, Server as FileTransferServer,
};
use noxa_grpcserver::{Server as GrpcServer, ServerOptions as GrpcServerOptions};
use noxa_health::{Server as HealthServer, require_secure_credentials, schema_version_handler};
use noxa_metrics::{DbPoolStats, Metrics, Sink as MetricsSink};
use noxa_query::{
    Server as QueryServer, ServerConfigOptions as QueryServerOptions, SshServer,
    load_or_create_host_key,
};
use noxa_recorder::{CancelToken, ChannelRecorder, Observers as RecorderObservers};
use noxa_retention::{
    Stop as RetentionStop, SystemClock, Task as RetentionTask, Worker as RetentionWorker,
};
use noxa_server::{
    AuthServiceBackend, ChannelManagerBackend, ChatContentExtension, ChatKeyManager,
    CompositeExtensionDispatcher, Deps, FileTransferServerAdapter, FilesAssetsExtension,
    FsEmojiAssetStore, FullAuthorityHandle, GLOBAL_CHAT_SCOPE, IncomingWebhookProcessor,
    MediaE2eeConfig, MediaExtension, PgContentStore, PgPrivateCallStore, PgRoleStore,
    PgStoreBackend, PrivateCallStore, PushNotifyHook, RecordingBackend, RoleFileAccessGuard,
    RolePolicyAuthority, RolesAdminExtension, SpeechNamesServiceBackend, TcpServer,
    TrafficRecorderBackend, UdpServer, WebPushSender, WebRtcMediaLimitsCommitter,
    WebRtcMediaVoiceBackend, WebRtcVoiceBackend, asset_storage_security_warnings,
    encrypt_legacy_chat_history, load_persisted_server_config, log_stream_status,
    maintain_relay_authorization, system_time_to_go,
};
use noxa_state::Manager as StateManager;
use noxa_store::{PIICipher, RoleProcessLease, Store, acquire_role_process_lease};
use noxa_tlscert::Certificate as TlsCertificate;
use noxa_traffic::listen::bind_tcp;
use noxa_traffic::{Counter as TrafficCounter, Recorder as TrafficRecorder};
use noxa_turn::{Manager as TurnManager, TurnServerHandle};
use noxa_web::Server as WebServer;
use noxa_webrtc::{
    ChannelAudio, Engine as WebRtcEngine, MediaDelivery, MediaPolicy, MediaWriteError,
    NetworkConfig, PeerError, Router as WebRtcRouter, VideoBounds, Voice as WebRtcVoice,
};
use time::OffsetDateTime;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use zeroize::Zeroizing;

use crate::adapters::{
    ActiveRolePolicyBackend, BusEventHook, ChannelManagerLifecycleBackend, ChannelRecorderBackend,
    FullAuthorityChannelsAdapter, MetricsAuthFailureRecorder, PgConversationMembersAdapter,
    RulesServiceAdapter, ServerAvatarReadHook, ServerContentHooks, ServerDeviceProofHook,
    ServerMediaLimitsBackend, ServerPushNotifyHook, ServerReconcileMediaHooks,
    ServerRoleFileTransferOps, ServerVoiceDiagnosticsHook, WebControlAdapter,
    WebFileTransferAdapter, block_on_runtime, download_links_raw_handler, eventbus_raw_handler,
    incoming_webhook_http_handler, metrics_http_handler, register_diagnostic_endpoints,
    system_time_to_offset,
};
use crate::cli::{init_logging, reset_chat_keys};
use crate::echo::ensure_echo_channel;
use crate::lifecycle::{
    ServiceExit, audit_partition_warner, ice_servers_provider, join_shutdown_error,
    mark_channel_icons, recorder_config, register_event_bus_metrics, register_pprof_endpoints,
    run_shutdown_grace, start_service, unexpected_service_exit,
};
use crate::managed_turn::managed_turn_config;
use crate::query_roles::QueryBackend;
use crate::readiness::{
    CachedProbe, READINESS_RETRY_DELAY, ReadinessComponent, ReadinessError, STORAGE_PROBE_TTL,
    new_readiness_checker, retry_once,
};

/// Periodically verifies the dedicated PostgreSQL role-process advisory lease
/// (1s tick, 3s check timeout). Returns `Ok(())` on cancellation or `Err` if
/// the lease is lost.
pub async fn monitor_role_process_lease(
    lease: Arc<RoleProcessLease>,
    mut cancel: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = wait_flag(&mut cancel) => return Ok(()),
            _ = ticker.tick() => {
                let res = tokio::time::timeout(Duration::from_secs(3), lease.check()).await;
                if *cancel.borrow() {
                    return Ok(());
                }
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err.to_string()),
                    Err(_) => return Err("role process lease check timed out".to_owned()),
                }
            }
        }
    }
}

/// Runs the full noXa server with CLI flags read from `std::env::args()`.
pub async fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    run_with_options(crate::cli::has_flag(&args, "--reset-chat-keys")).await
}

/// Normalizes Go-style wildcard listen addresses (`":12333"`) into explicit
/// dual-stack wildcard addresses (`"[::]:12333"`), which
/// `noxa_traffic::listen` serves on IPv4 and IPv6.
#[must_use]
pub fn normalize_listen_addr(addr: &str) -> String {
    let trimmed = addr.trim();
    if let Some(port) = trimmed.strip_prefix(':')
        && !port.is_empty()
        && !port.contains(':')
    {
        return format!("[::]:{port}");
    }
    trimmed.to_owned()
}

/// Media sockets (TURN and WebRTC) serve IPv4 only.
fn normalize_ipv4_listen_addr(addr: &str) -> String {
    let trimmed = addr.trim();
    if trimmed.starts_with(':') {
        normalize_listen_addr(trimmed).replacen("[::]", "0.0.0.0", 1)
    } else {
        trimmed.to_owned()
    }
}

fn normalize_config_listen_addrs(cfg: &mut Config) {
    cfg.tcp_addr = normalize_listen_addr(&cfg.tcp_addr);
    cfg.udp_addr = normalize_listen_addr(&cfg.udp_addr);
    cfg.file_addr = normalize_listen_addr(&cfg.file_addr);
    cfg.health_addr = normalize_listen_addr(&cfg.health_addr);
    cfg.query_addr = normalize_listen_addr(&cfg.query_addr);
    cfg.query_ssh_addr = normalize_listen_addr(&cfg.query_ssh_addr);
    cfg.grpc_addr = normalize_listen_addr(&cfg.grpc_addr);
    if !cfg.quic_addr.is_empty() {
        cfg.quic_addr = normalize_listen_addr(&cfg.quic_addr);
    }
    cfg.web.addr = normalize_listen_addr(&cfg.web.addr);
    cfg.turn.listen_addr = normalize_ipv4_listen_addr(&cfg.turn.listen_addr);
    if !cfg.webrtc.udp_addr.is_empty() {
        cfg.webrtc.udp_addr = normalize_ipv4_listen_addr(&cfg.webrtc.udp_addr);
    }
}

/// Runs the full noXa server lifecycle.
pub async fn run_with_options(reset_keys: bool) -> Result<(), String> {
    let mut cfg = noxa_config::load().map_err(|e| format!("loading config: {e}"))?;
    normalize_config_listen_addrs(&mut cfg);
    init_logging(cfg.dev_mode, &cfg.log_level)?;

    tracing::info!(
        version = %noxa_version::string(),
        server_name = %cfg.server_name,
        dev_mode = cfg.dev_mode,
        log_level = %cfg.log_level,
        tcp_addr = %cfg.tcp_addr,
        udp_addr = %cfg.udp_addr,
        grpc_addr = %cfg.grpc_addr,
        database_url = %cfg.redacted_database_url(),
        max_clients = cfg.max_clients,
        "noxa server starting"
    );
    tracing::info!(config = %cfg.summary(), "config summary");
    for warning in cfg.warnings() {
        tracing::warn!(warning = %warning, "unsafe configuration");
    }

    let lease = Arc::new(
        acquire_role_process_lease(&cfg.database_url)
            .await
            .map_err(|e| format!("acquiring role process lease: {e}"))?,
    );

    let max_open = usize::try_from(cfg.db_max_open_conns.max(1)).unwrap_or(25);
    let max_idle = usize::try_from(cfg.db_max_idle_conns.max(0)).unwrap_or(5);
    let max_life = cfg
        .db_conn_max_lifetime
        .to_std_duration()
        .unwrap_or_else(|| Duration::from_secs(300));
    let db_store = Arc::new(
        Store::new(&cfg.database_url, max_open, max_idle, max_life)
            .await
            .map_err(|e| format!("opening store: {e}"))?,
    );

    let run_res = run_with_store(
        &mut cfg,
        Arc::clone(&db_store),
        Arc::clone(&lease),
        reset_keys,
    )
    .await;

    db_store.close();
    let lease_err = lease.close().await.err().map(|e| e.to_string());
    match (run_res, lease_err) {
        (Ok(()), None) => Ok(()),
        (Err(e), None) => Err(e),
        (Ok(()), Some(le)) => Err(le),
        (Err(e), Some(le)) => Err(format!("{e}\n{le}")),
    }
}

/// Tracks every background worker and subsystem started during boot so both
/// early startup failures and graceful shutdown tear down all resources cleanly
/// before `db_store.close()` and `lease.close()`.
struct RuntimeResources {
    cancel_tx: watch::Sender<bool>,
    retention_stop: Arc<RetentionStop>,
    traffic_history: Option<Arc<TrafficRecorder<Store>>>,
    channel_mgr: Option<Arc<ChannelManager>>,
    broadcaster: Option<Broadcaster>,
    events: Option<Bus>,
    engine: Option<Arc<WebRtcEngine>>,
    rec: Option<Arc<ChannelRecorder>>,
    retention_worker: Option<RetentionWorker>,
    file_sweep_worker: Option<RetentionWorker>,
    turn_handle: Option<TurnServerHandle>,
    bg_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RuntimeResources {
    fn new(cancel_tx: watch::Sender<bool>, retention_stop: Arc<RetentionStop>) -> Self {
        Self {
            cancel_tx,
            retention_stop,
            traffic_history: None,
            channel_mgr: None,
            broadcaster: None,
            events: None,
            engine: None,
            rec: None,
            retention_worker: None,
            file_sweep_worker: None,
            turn_handle: None,
            bg_tasks: Vec::new(),
        }
    }

    async fn teardown(mut self, bg_wait: Duration) {
        let _ = self.cancel_tx.send(true);
        self.retention_stop.set();

        if let Some(turn) = self.turn_handle.take() {
            turn.close();
        }

        let mut tasks = std::mem::take(&mut self.bg_tasks);
        if !tasks.is_empty() {
            let deadline = tokio::time::Instant::now() + bg_wait;
            for task in &mut tasks {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() || tokio::time::timeout(left, &mut *task).await.is_err() {
                    task.abort();
                }
            }
        }

        if let Some(worker) = self.retention_worker.take() {
            worker.stop().await;
        }
        if let Some(worker) = self.file_sweep_worker.take() {
            worker.stop().await;
        }
        if let Some(rec) = self.rec.take()
            && let Ok(Err(err)) = tokio::task::spawn_blocking(move || rec.close()).await
        {
            tracing::warn!(error = %err, "recorder shutdown error");
        }
        if let Some(engine) = self.engine.take() {
            engine.close();
        }
        if let Some(events) = self.events.take() {
            events.close();
        }
        if let Some(broadcaster) = self.broadcaster.take() {
            broadcaster.close();
        }
        if let Some(channel_mgr) = self.channel_mgr.take() {
            channel_mgr.close();
        }
        if let Some(traffic_history) = self.traffic_history.take() {
            match tokio::time::timeout(Duration::from_secs(5), traffic_history.close()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "traffic checkpoint failed during shutdown");
                }
                Err(err) => {
                    tracing::warn!(error = %err, "traffic checkpoint timed out during shutdown");
                }
            }
        }
    }
}

async fn run_with_store(
    cfg: &mut Config,
    db_store: Arc<Store>,
    lease: Arc<RoleProcessLease>,
    reset_keys: bool,
) -> Result<(), String> {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let retention_stop = Arc::new(RetentionStop::default());
    let mut resources = RuntimeResources::new(cancel_tx, Arc::clone(&retention_stop));
    let res = run_with_store_inner(
        cfg,
        db_store,
        lease,
        reset_keys,
        cancel_rx,
        retention_stop,
        &mut resources,
    )
    .await;
    resources.teardown(Duration::from_secs(5)).await;
    res
}

async fn run_with_store_inner(
    cfg: &mut Config,
    db_store: Arc<Store>,
    lease: Arc<RoleProcessLease>,
    reset_keys: bool,
    cancel_rx: watch::Receiver<bool>,
    retention_stop: Arc<RetentionStop>,
    resources: &mut RuntimeResources,
) -> Result<(), String> {
    // 1. Database schema & runtime privilege gate (5-minute timeout).
    tokio::time::timeout(Duration::from_secs(5 * 60), async {
        db_store.check_schema().await?;
        if !cfg.dev_mode {
            db_store.check_runtime_privileges().await?;
        }
        Ok::<(), noxa_store::Error>(())
    })
    .await
    .map_err(|_| "checking database readiness: context deadline exceeded".to_owned())?
    .map_err(|e| format!("checking database readiness: {e}"))?;

    let pii_cipher = PIICipher::load_or_create(&cfg.pii_key_file)
        .map_err(|e| format!("loading PII encryption key: {e}"))?;
    db_store.set_pii_cipher(Some(Arc::new(pii_cipher)));
    tracing::info!("fresh-version schema ready");

    // 2. Traffic counter & rolling history recorder.
    let traffic_counter = Arc::new(TrafficCounter::new());
    let traffic_history = Arc::new(
        tokio::time::timeout(
            Duration::from_secs(5),
            TrafficRecorder::new(Arc::clone(&traffic_counter), Arc::clone(&db_store)),
        )
        .await
        .map_err(|_| "initializing traffic history: context deadline exceeded".to_owned())?
        .map_err(|e| format!("initializing traffic history: {e}"))?,
    );
    traffic_history.start();
    resources.traffic_history = Some(Arc::clone(&traffic_history));

    // 3. Chat master key material (--reset-chat-keys runs first if requested).
    if reset_keys {
        reset_chat_keys(&db_store).await?;
    }
    let scope_key_count = db_store
        .count_scope_keys()
        .await
        .map_err(|e| format!("counting chat scope keys: {e}"))?;
    let env_key = Zeroizing::new(std::env::var("NOXA_CHAT_MASTER_KEY").unwrap_or_default());
    let chat_kek = Arc::new(
        noxa_chatcrypto::load_kek_ring(
            Path::new(&cfg.chat_master_key_file),
            &env_key,
            scope_key_count == 0,
        )
        .map_err(|e| format!("loading chat master key: {e}"))?,
    );
    tracing::warn!(
        file = %cfg.chat_master_key_file,
        fingerprint = %chat_kek.fingerprint(),
        scope_key_generations = scope_key_count,
        "chat master key loaded — BACK THIS UP WITH THE DATABASE: losing it destroys all channel and global chat history irreversibly"
    );

    // 4. Home and Echo channels before authority/state capture the tree.
    db_store
        .ensure_home_channels()
        .await
        .map_err(|e| format!("ensuring home channels: {e}"))?;
    let echo_channel_id = ensure_echo_channel(db_store.as_ref(), cfg)
        .await
        .map_err(|e| format!("ensuring echo channel: {e}"))?;

    // 5. Roles-v1 Authority with live reconciliation hook bound via Weak refs after construction.
    let runtime_handle = Handle::current();
    let reconcile_target: Arc<OnceLock<(Weak<TcpServer>, Weak<RolesAdminExtension>)>> =
        Arc::new(OnceLock::new());
    let reconcile_target_cb = Arc::clone(&reconcile_target);
    let reconcile_handle = runtime_handle.clone();
    let role_backend = ActiveRolePolicyBackend::new(Arc::clone(&db_store), runtime_handle.clone());
    let raw_authority = tokio::task::spawn_blocking(move || {
        Authority::new(
            &Background,
            role_backend,
            move |_ctx: &dyn AuthContext, before: &RoleEvaluator, after: &RoleEvaluator| {
                let Some((srv_weak, roles_weak)) = reconcile_target_cb.get() else {
                    return Err(AuthzError::Unavailable(None));
                };
                let (Some(srv), Some(roles_ext)) = (srv_weak.upgrade(), roles_weak.upgrade())
                else {
                    return Err(AuthzError::Unavailable(None));
                };
                let before =
                    RoleEvaluator::new(before.policy().clone()).map_err(AuthzError::from)?;
                let after = RoleEvaluator::new(after.policy().clone()).map_err(AuthzError::from)?;
                block_on_runtime(&reconcile_handle, async move {
                    roles_ext.reconcile_role_policy(&srv, &before, &after).await
                })
            },
        )
    })
    .await
    .map_err(|e| format!("loading active roles-v1 authorization: {e}"))?
    .map_err(|e| {
        format!("loading active roles-v1 authorization (run role-setup activation first): {e}")
    })?;
    let raw_authority = Arc::new(raw_authority);
    let role_authority = Arc::new(FullAuthorityHandle::new(Arc::clone(&raw_authority)));

    // 6. Auth service, in-memory state manager, channel manager.
    let auth_svc = Arc::new(AuthService::new(Arc::clone(&db_store)));
    tracing::info!("auth service ready");

    let state_manager = Arc::new(StateManager::new());
    let init_stats = state_manager.stats();
    tracing::info!(
        clients = init_stats.client_count,
        channels = init_stats.channel_count,
        speaking = init_stats.speaking_count,
        "state manager initialized"
    );

    let channel_mgr = Arc::new(ChannelManager::new(
        Some(Arc::clone(&db_store)),
        Arc::clone(&state_manager),
    ));
    resources.channel_mgr = Some(Arc::clone(&channel_mgr));
    let cleanup_delay = if cfg.channel_temp_lifetime_seconds > 0 {
        Duration::from_secs(u64::try_from(cfg.channel_temp_lifetime_seconds).unwrap_or(60))
    } else {
        DEFAULT_CLEANUP_DELAY
    };
    if cfg.channel_temp_lifetime_seconds > 0 {
        channel_mgr.set_cleanup_delay(cleanup_delay);
    }
    tracing::info!(cleanup_delay = ?cleanup_delay, "channel manager ready");

    let loaded_channels = channel_mgr
        .load_into_state()
        .await
        .map_err(|e| format!("loading channels into state: {e}"))?;
    tracing::info!(count = loaded_channels, "persisted channels loaded");

    // 7. Bounded Prometheus/OpenMetrics registry.
    let metrics = Arc::new(Metrics::with_build_info(
        noxa_version::string(),
        noxa_version::current().commit,
    ));
    {
        let store_stats = Arc::clone(&db_store);
        metrics.register_db_pool(move || {
            let s = store_stats.stats();
            DbPoolStats {
                max_open_connections: i64::try_from(s.max_open_connections).unwrap_or(i64::MAX),
                open_connections: i64::try_from(s.open_connections).unwrap_or(i64::MAX),
                in_use: i64::try_from(s.in_use).unwrap_or(i64::MAX),
                idle: i64::try_from(s.idle).unwrap_or(i64::MAX),
                wait_count: i64::try_from(s.wait_count).unwrap_or(i64::MAX),
                wait_duration: s.wait_duration,
                max_idle_closed: i64::try_from(s.max_idle_closed).unwrap_or(i64::MAX),
                max_idle_time_closed: i64::try_from(s.max_idle_time_closed).unwrap_or(i64::MAX),
                max_lifetime_closed: i64::try_from(s.max_lifetime_closed).unwrap_or(i64::MAX),
            }
        });
    }
    {
        let sm = Arc::clone(&state_manager);
        metrics.register_state_stats(move || {
            let st = sm.stats();
            (
                i64::try_from(st.client_count).unwrap_or(0),
                i64::try_from(st.channel_count).unwrap_or(0),
            )
        });
    }

    // 8. Broadcaster & lossy event bus.
    let metrics_backlog = Arc::clone(&metrics);
    let broadcaster = Broadcaster::new(
        Some(Arc::clone(&state_manager)),
        BroadcastObservers {
            observe_client_backlog: Some(Arc::new(move |depth| {
                metrics_backlog.observe_broadcast_client_backlog(i64::try_from(depth).unwrap_or(0));
            })),
        },
    );
    resources.broadcaster = Some(broadcaster.clone());
    tracing::info!("broadcaster ready");

    let events = Bus::new();
    resources.events = Some(events.clone());
    {
        let events_tap = events.clone();
        broadcaster.set_event_tap(Some(Arc::new(move |event_type: &str, data: &[u8]| {
            events_tap.publish(event_type, data);
        })));
    }
    tracing::info!("roles-v1 authorization ready");

    // 9. Load persisted server config before constructing media/server consumers.
    let pg_store_backend = Arc::new(PgStoreBackend::new(Arc::clone(&db_store)));
    load_persisted_server_config(cfg, pg_store_backend.as_ref())
        .await
        .map_err(|e| format!("loading persisted server configuration: {e}"))?;

    // 10. WebRTC SFU engine (E2EE media policy) & voice router.
    let video_bounds = VideoBounds {
        width: i32::try_from(cfg.video_max_width.max(0)).unwrap_or(0),
        height: i32::try_from(cfg.video_max_height.max(0)).unwrap_or(0),
    };
    let ice_refs: Vec<&str> = cfg.webrtc.ice_servers.iter().map(String::as_str).collect();
    let engine = WebRtcEngine::new_with_media_policy(
        &ice_refs,
        cfg.webrtc.enable_av1,
        NetworkConfig {
            traffic: Some(Arc::clone(&traffic_counter)),
            udp_addr: cfg.webrtc.udp_addr.clone(),
            external_ips: cfg.webrtc.external_ips.clone(),
            allowed_remote_cidrs: cfg.webrtc.allowed_remote_cidrs.clone(),
        },
        video_bounds,
        MediaPolicy { e2ee: true },
    )
    .map_err(|e| format!("initializing webrtc engine: {e}"))?;
    resources.engine = Some(Arc::clone(&engine));
    let voice_router = WebRtcRouter::new();
    voice_router
        .set_video_limits(cfg.video_max_bitrate, video_bounds)
        .map_err(|e| format!("configuring video limits: {e}"))?;
    let voice = WebRtcVoice::new(Arc::clone(&engine), Arc::clone(&voice_router));
    {
        let v = Arc::clone(&voice);
        metrics.register_webrtc_peer_count(move || i64::try_from(v.peer_count()).unwrap_or(0));
    }
    voice.set_echo_channel(echo_channel_id);
    {
        let sm = Arc::clone(&state_manager);
        voice.set_channel_audio_lookup(Some(Arc::new(move |channel_id: i64| {
            let Some(ch) = sm.get_channel(channel_id) else {
                return ChannelAudio::default();
            };
            ChannelAudio {
                bitrate: ch.opus_bitrate,
                fec: ch.opus_fec,
                dtx: ch.opus_dtx,
                stereo: ch.opus_stereo,
            }
        })));
    }
    {
        let m = Arc::clone(&metrics);
        voice_router.set_forward_observer(Some(Arc::new(move |media: &str, n: usize| {
            m.inc_rtp_forwarded(media, i64::try_from(n).unwrap_or(i64::MAX));
        })));
    }
    tracing::info!("voice pipeline ready");

    // 11. Channel media recorder.
    let m_rec = Arc::clone(&metrics);
    let rec = Arc::new(ChannelRecorder::new(
        recorder_config(&cfg.recording),
        Some(RecorderObservers {
            on_error: Some(Arc::new(move |op: &str| m_rec.inc_recording_error(op))),
        }),
    ));
    resources.rec = Some(Arc::clone(&rec));
    {
        let r = Arc::clone(&rec);
        metrics
            .register_recorder_session_count(move || i64::try_from(r.session_count()).unwrap_or(0));
    }

    // 12. Spoken names service (optional) + retention tasks.
    let speech_names = if cfg.speech_names {
        let dir = PathBuf::from(&cfg.file_root).join("speech-names");
        noxa_speechnames::open(&dir)
    } else {
        None
    };
    let mut retention_tasks = Vec::new();
    if let Some(sn) = speech_names.as_ref().cloned() {
        retention_tasks.push(RetentionTask::new("spoken names", move |_batch, now| {
            let sn = sn.clone();
            async move {
                sn.prune(now)
                    .await
                    .map_err(|e| -> noxa_retention::TaskError { Box::new(e) })
            }
        }));
    }
    {
        let store = Arc::clone(&db_store);
        retention_tasks.push(RetentionTask::new(
            "delivered DMs and audit",
            move |_batch, now| {
                let store = Arc::clone(&store);
                async move {
                    let dt = system_time_to_offset(now);
                    store
                        .prune_expired_data(dt)
                        .await
                        .map_err(|e| -> noxa_retention::TaskError { Box::new(e) })
                }
            },
        ));
    }
    {
        let rec_prune = Arc::clone(&rec);
        retention_tasks.push(RetentionTask::new("recordings", move |_batch, now| {
            let rec_prune = Arc::clone(&rec_prune);
            async move {
                tokio::task::spawn_blocking(move || {
                    let cancel = CancelToken::new();
                    rec_prune.prune_expired_recordings(&cancel, system_time_to_go(now))
                })
                .await
                .map_err(|e| -> noxa_retention::TaskError { Box::new(e) })?
                .map_err(|e| -> noxa_retention::TaskError { Box::new(e) })
            }
        }));
    }
    retention_tasks.push(RetentionTask::new(
        "audit partition coverage",
        audit_partition_warner(Arc::clone(&db_store)),
    ));
    let retention_worker = noxa_retention::start(
        &retention_stop,
        SystemClock::default(),
        |dataset, err| {
            tracing::warn!(dataset, error = %err, "{}", noxa_retention::WARNING);
        },
        retention_tasks,
    );
    resources.retention_worker = Some(retention_worker);

    // 13. UDP keepalive listener + metrics registration.
    let udp_server = UdpServer::new(cfg.clone());
    udp_server.set_traffic_counter(Some(Arc::clone(&traffic_counter)));
    udp_server.set_metrics(Some(Arc::clone(&metrics) as Arc<dyn MetricsSink>));
    {
        let u = Arc::clone(&udp_server);
        metrics.register_udp_inbound_queue_depth(move || {
            i64::try_from(u.inbound_queue_depth()).unwrap_or(0)
        });
    }

    // 14. Single TLS certificate mint shared across control, file-transfer, and health TLS.
    let mut tls_cert: Option<TlsCertificate> = None;
    let mut tls_fp = String::new();
    if cfg.tls_enabled {
        let cert_file = (!cfg.tls_cert_file.is_empty()).then(|| Path::new(&cfg.tls_cert_file));
        let key_file = (!cfg.tls_key_file.is_empty()).then(|| Path::new(&cfg.tls_key_file));
        let (cert, fp) = noxa_tlscert::ensure(
            Path::new(&cfg.tls_dir),
            cert_file,
            key_file,
            &["localhost", cfg.server_name.as_str()],
        )
        .map_err(|e| format!("preparing TLS material: {e}"))?;
        let not_after = cert
            .not_after()
            .map_err(|e| format!("reading TLS certificate expiry: {e}"))?;
        let expires_soon = cert
            .expires_by(OffsetDateTime::now_utc() + time::Duration::days(30))
            .map_err(|e| format!("evaluating TLS certificate expiry: {e}"))?;
        if expires_soon {
            tracing::warn!(
                not_after = %not_after,
                fingerprint = %fp,
                "TLS certificate expires within 30 days or is already expired; rotate it deliberately to preserve client TOFU pins"
            );
        }
        tls_fp = fp;
        tls_cert = Some(cert);
    }
    let file_tls = cfg.tls_enabled && cfg.file_tls_enabled;
    if cfg.file_tls_enabled && !cfg.tls_enabled {
        tracing::warn!(
            "file_tls_enabled is set but tls_enabled is false: there is no certificate to present, file transfers stay PLAINTEXT"
        );
    }

    // 15. File-transfer server & orphan sweep.
    let ft_cert = if file_tls {
        tls_cert.as_ref().map(|c| {
            Arc::new(TlsCertificate {
                chain: c.chain.clone(),
                key: c.key.clone_key(),
            })
        })
    } else {
        None
    };
    let ft_server = FileTransferServer::new(
        FtConfig {
            traffic: Some(Arc::clone(&traffic_counter)),
            addr: cfg.file_addr.clone(),
            root_dir: PathBuf::from(&cfg.file_root),
            max_kbps: i32::try_from(cfg.file_max_kbps.max(0)).unwrap_or(0),
            max_connections: usize::try_from(cfg.file_max_connections.max(0)).unwrap_or(128),
            quiet_hours_start: i32::try_from(cfg.file_quiet_hours_start).unwrap_or(0),
            quiet_hours_end: i32::try_from(cfg.file_quiet_hours_end).unwrap_or(0),
            channel_quota_mb: cfg.file_channel_quota_mb,
            user_quota_mb: cfg.file_user_quota_mb,
            max_size_mb: cfg.file_max_size_mb,
            tls_enabled: file_tls,
            cert: ft_cert,
            fingerprint: tls_fp.clone(),
        },
        Arc::clone(&db_store),
    );
    {
        let m = Arc::clone(&metrics);
        ft_server.set_on_transfer_complete(Some(Arc::new(move |dir: &str, res: &str| {
            m.inc_file_transfer(dir, res);
        })));
    }
    ft_server.set_orphan_policy(OrphanPolicy {
        disabled: !cfg.file_orphan_cleanup,
        dry_run: cfg.file_orphan_dry_run,
        grace: cfg
            .file_orphan_grace
            .to_std_duration()
            .unwrap_or_else(|| Duration::from_secs(24 * 3600)),
        delete_missing_rows: cfg.file_orphan_delete_missing_rows,
    });
    {
        let m = Arc::clone(&metrics);
        ft_server.set_on_orphan_sweep(Some(Arc::new(move |r: OrphanSweepResult| {
            m.add_file_reconcile(
                "stale_partial",
                i64::try_from(r.stale_partials).unwrap_or(i64::MAX),
            );
            m.add_file_reconcile(
                "orphan_blob",
                i64::try_from(r.orphan_blobs).unwrap_or(i64::MAX),
            );
            m.add_file_reconcile(
                "missing_blob",
                i64::try_from(r.missing_blobs).unwrap_or(i64::MAX),
            );
            m.add_file_reconcile(
                "row_removed",
                i64::try_from(r.rows_removed).unwrap_or(i64::MAX),
            );
            m.add_file_reconcile(
                "removal_failed",
                i64::try_from(r.removal_failure).unwrap_or(i64::MAX),
            );
        })));
    }
    let file_sweep_worker = {
        let ft = Arc::clone(&ft_server);
        let rx = cancel_rx.clone();
        noxa_retention::start(
            &retention_stop,
            SystemClock::default(),
            |dataset, err| {
                tracing::warn!(dataset, error = %err, "{}", noxa_retention::WARNING);
            },
            vec![RetentionTask::new(
                "file storage reconcile",
                move |batch, now| {
                    let ft = Arc::clone(&ft);
                    let mut shutdown = rx.clone();
                    async move {
                        // A long sweep pauses when its time is up and goes on
                        // in the next round.
                        let (pause_tx, pause_rx) = watch::channel(false);
                        let pause = async {
                            tokio::select! {
                                () = batch.wait() => {}
                                _ = shutdown.wait_for(|&stop| stop) => {}
                            }
                            let _ = pause_tx.send(true);
                        };
                        let sweep = ft.prune_orphaned_files(now, Some(&pause_rx));
                        tokio::pin!(sweep);
                        tokio::select! {
                            done = &mut sweep => done,
                            () = pause => sweep.await,
                        }
                        .map_err(|e| -> noxa_retention::TaskError { Box::new(e) })
                    }
                },
            )],
        )
    };
    resources.file_sweep_worker = Some(file_sweep_worker);
    let ft_root_check = Arc::clone(&ft_server);
    let storage_probe = CachedProbe::new(
        STORAGE_PROBE_TTL,
        None,
        Some(Arc::new(move || {
            ft_root_check.check_root().map_err(|e| e.to_string())
        })),
    );
    let (_never_tx, never_rx) = watch::channel(false);
    if let Err(err) = storage_probe.check(never_rx.clone()).await {
        tracing::warn!(
            root = %cfg.file_root,
            error = %err,
            "file storage root not writable, file transfers will fail"
        );
    }

    // 16. Health/readiness HTTP(S) server gated on `serving_ready`.
    let db_ping = Arc::clone(&db_store);
    let storage_for_ready = Arc::clone(&storage_probe);
    let m_ready = Arc::clone(&metrics);
    let readiness_checker = new_readiness_checker(
        vec![
            ReadinessComponent {
                name: "postgres".to_owned(),
                check: Some(Arc::new(move |cancel| {
                    let db = Arc::clone(&db_ping);
                    Box::pin(async move {
                        retry_once(cancel, READINESS_RETRY_DELAY, move |_c| {
                            let db = Arc::clone(&db);
                            async move {
                                db.ping()
                                    .await
                                    .map_err(|e| ReadinessError::failed(e.to_string()))
                            }
                        })
                        .await
                    })
                })),
            },
            ReadinessComponent {
                name: "storage".to_owned(),
                check: Some(Arc::new(move |cancel| {
                    let probe = Arc::clone(&storage_for_ready);
                    Box::pin(async move { probe.check(cancel).await })
                })),
            },
        ],
        Some(Arc::new(move |component, result, dur| {
            m_ready.observe_readiness(component, result, dur);
        })),
    );
    let serving_ready = Arc::new(AtomicBool::new(false));
    let serving_ready_probe = Arc::clone(&serving_ready);
    let health_server = Arc::new(HealthServer::new(
        cfg.health_addr.clone(),
        Some(Arc::new(move || {
            let ready_flag = Arc::clone(&serving_ready_probe);
            let checker = Arc::clone(&readiness_checker);
            Box::pin(async move {
                if !ready_flag.load(Ordering::Acquire) {
                    return Err("server startup is not complete".to_owned());
                }
                let (_tx, rx) = watch::channel(false);
                checker(rx).await.map_err(|e| e.to_string())
            })
        })),
    ));
    health_server.set_version(noxa_version::string());
    if cfg.health_tls_enabled
        && let Some(c) = tls_cert.as_ref()
    {
        health_server
            .set_tls_certificate(TlsCertificate {
                chain: c.chain.clone(),
                key: c.key.clone_key(),
            })
            .map_err(|e| format!("configuring health TLS: {e}"))?;
    }
    let health_proxies = cfg.health_proxy_networks();
    let metrics_handler = metrics_http_handler(Arc::clone(&metrics));
    if cfg.metrics_allow_remote {
        health_server.handle_get("/metrics", metrics_handler);
    } else {
        health_server.handle_local_get("/metrics", metrics_handler);
    }
    register_pprof_endpoints(&health_server, cfg.pprof_enabled);
    {
        let db_schema = Arc::clone(&db_store);
        health_server.handle(
            "/api/v1/schema/version",
            schema_version_handler(Some(Arc::new(move || {
                let db = Arc::clone(&db_schema);
                Box::pin(async move { db.schema_version().await.map_err(|e| e.to_string()) })
            }))),
        );
    }
    health_server.handle_raw(
        "/dl/",
        download_links_raw_handler(Arc::clone(ft_server.links()), health_proxies.clone()),
    );

    // 17. Server password, shared login KDF limiter (MaxConcurrentKDF = 3), icons, rules.
    let server_password_hash = if !cfg.server_password.is_empty() {
        let hash = hash_password(&cfg.server_password)
            .map_err(|e| format!("hashing server password: {e}"))?;
        tracing::info!("server password enabled");
        hash
    } else {
        String::new()
    };
    let login_limiter = LoginFailureLimiter::new(LoginFailureLimiterConfig {
        max_concurrent_kdf: 3,
        ..LoginFailureLimiterConfig::default()
    });
    auth_svc.set_login_limiter(Some(Arc::clone(&login_limiter)));

    for warning in asset_storage_security_warnings() {
        tracing::error!(warning = %warning, "ASSET STORAGE SECURITY LIMITATION");
    }
    if let Err(err) = mark_channel_icons(&cfg.file_root, &state_manager) {
        tracing::warn!(error = %err, "channel icon discovery failed");
    }

    let rules_adapter = Arc::new(RulesServiceAdapter::new(Arc::clone(&db_store)));
    let relay_manager = if cfg.turn.managed {
        Some(TurnManager::new(
            cfg.turn.realm.clone(),
            usize::try_from(cfg.turn.max_allocations.max(0)).unwrap_or(256),
            usize::try_from(cfg.turn.bytes_per_second.max(0)).unwrap_or(8_388_608),
        ))
    } else {
        None
    };
    let push_sender: Option<Arc<dyn noxa_server::PushSender>> =
        if cfg.web.enabled && cfg.web.push_enabled {
            let vapid = noxa_webpush::load_or_create_vapid(
                Path::new(&cfg.web.push_vapid_key_file),
                &cfg.web.push_contact(),
            )
            .map_err(|e| format!("loading the web push key: {e}"))?;
            let sender = Arc::new(noxa_webpush::Sender::new(Arc::new(vapid)));
            Some(Arc::new(WebPushSender::new(sender)))
        } else {
            None
        };

    // 18. Compose ALL 4 `noxa-server` extensions (Waves 6C-1, 6C-2, 6D, 6E-1)
    //     + Wave 6A/6B core hub into `TcpServer`.
    let m_crypto = Arc::clone(&metrics);
    let chat_key_mgr = Arc::new(ChatKeyManager::new(
        Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::ScopeKeyStore>),
        Some(Arc::clone(&chat_kek)),
        Some(Arc::new(move |op: &str| {
            m_crypto.inc_chat_crypto_failure(op)
        })),
    ));
    let pg_content_store = Arc::new(PgContentStore::new(Arc::clone(&db_store)));
    let pg_role_store = Arc::new(PgRoleStore::new(Arc::clone(&db_store)));
    let ft_adapter = Arc::new(FileTransferServerAdapter::new(Arc::clone(&ft_server)));

    let media_voice_backend = Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&voice)));
    let media_limits_committer = Arc::new(WebRtcMediaLimitsCommitter::new(Arc::clone(&voice)));
    let rec_backend = ChannelRecorderBackend::new(Arc::clone(&rec), Arc::clone(&voice));
    let private_call_store: Arc<dyn PrivateCallStore> =
        Arc::new(PgPrivateCallStore::new(Arc::clone(&db_store)));
    let call_push_hook = ServerPushNotifyHook::new();

    let mut media_builder = MediaExtension::builder();
    media_builder.voice = Some(media_voice_backend);
    media_builder.recorder =
        Some(Arc::clone(&rec_backend) as Arc<dyn noxa_server::MediaRecorderBackend>);
    media_builder.channel_lifecycle = Some(ChannelManagerLifecycleBackend::new(
        Arc::clone(&channel_mgr),
        Arc::clone(&state_manager),
        Arc::clone(&rec),
    ));
    media_builder.limits_committer =
        Some(Arc::clone(&media_limits_committer) as Arc<dyn noxa_server::MediaLimitsCommitter>);
    media_builder.private_call_store = Some(Arc::clone(&private_call_store));
    media_builder.push_hook = Some(Arc::clone(&call_push_hook) as Arc<dyn PushNotifyHook>);
    media_builder.e2ee = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let media_ext = media_builder.build();

    let content_hooks = ServerContentHooks::new(
        Arc::clone(&media_ext),
        Some(Arc::clone(&private_call_store)),
        Some(Arc::clone(&call_push_hook) as Arc<dyn PushNotifyHook>),
        Arc::clone(&ft_server),
        runtime_handle.clone(),
    );
    let content_ext = Arc::new(
        ChatContentExtension::new()
            .with_pg_store(Arc::clone(&pg_content_store))
            .with_chat_keys(Arc::clone(&chat_key_mgr))
            .with_emoji_store(Arc::new(FsEmojiAssetStore::new(&cfg.file_root)))
            .with_extra_hooks(
                Arc::clone(&content_hooks) as Arc<dyn noxa_server::ContentServerHooks>
            ),
    );
    let shared_conv_files = content_ext.conversation_file_access();
    let files_ext =
        Arc::new(
            FilesAssetsExtension::new()
                .with_file_transfer(
                    Arc::clone(&ft_adapter) as Arc<dyn noxa_server::FileTransferService>
                )
                .with_conversation_store(
                    Arc::clone(&pg_content_store) as Arc<dyn noxa_server::ConversationStore>
                )
                .with_conversation_file_access(shared_conv_files)
                .with_channel_manager(Arc::clone(&channel_mgr))
                .with_asset_root(&cfg.file_root),
        );
    let reconcile_media_hooks = ServerReconcileMediaHooks::new(
        Arc::clone(&media_ext),
        Arc::clone(&voice),
        Arc::clone(&rec),
        Some(Arc::clone(&private_call_store)),
        Some(Arc::clone(&call_push_hook) as Arc<dyn PushNotifyHook>),
        PathBuf::from(&cfg.file_root),
    );
    let media_limits_backend =
        ServerMediaLimitsBackend::new(Arc::clone(&media_ext), Arc::clone(&media_limits_committer));
    let voice_diag_hook = ServerVoiceDiagnosticsHook::new(Arc::clone(&media_ext));
    let roles_ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&role_authority) as Arc<dyn RolePolicyAuthority>)
            .with_pg_store(Arc::clone(&pg_role_store))
            .with_auth_service(Arc::clone(&auth_svc))
            .with_channel_manager(Arc::clone(&channel_mgr))
            .with_chat_keys(Arc::clone(&chat_key_mgr))
            .with_chat_content(Arc::clone(&content_ext))
            .with_media_limits_backend(
                Arc::clone(&media_limits_backend) as Arc<dyn noxa_server::MediaLimitsBackend>
            )
            .with_rules_inspect_backend(
                Arc::clone(&rules_adapter) as Arc<dyn noxa_server::RulesInspectBackend>
            )
            .with_recording_ownership(Arc::clone(media_ext.recordings().ownership()))
            .with_media_hooks(
                Arc::clone(&reconcile_media_hooks) as Arc<dyn noxa_server::ReconcileMediaHooks>
            )
            .with_file_ops(ServerRoleFileTransferOps::new(
                Arc::clone(&ft_adapter),
                Arc::clone(&files_ext),
                runtime_handle.clone(),
            ))
            .with_avatar_hook(ServerAvatarReadHook::new(Arc::clone(&files_ext)))
            .with_voice_diagnostics(
                Arc::clone(&voice_diag_hook) as Arc<dyn noxa_server::VoiceDiagnosticsHook>
            ),
    );

    let composite_dispatcher = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&roles_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&content_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&files_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&media_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
    ]));

    let device_proof_hook = ServerDeviceProofHook::new(true);
    let m_snap = Arc::clone(&metrics);
    let speech_backend: Option<Arc<dyn noxa_server::SpeechNamesBackend>> =
        speech_names.map(|s| Arc::new(SpeechNamesServiceBackend::new(s)) as _);

    let tcp_server = TcpServer::new(
        cfg.clone(),
        Deps {
            auth: Some(Arc::new(AuthServiceBackend::new(Arc::clone(&auth_svc)))),
            state: Some(Arc::clone(&state_manager)),
            channels: Some(Arc::new(ChannelManagerBackend::new(Arc::clone(
                &channel_mgr,
            )))),
            broadcast: Some(broadcaster.clone()),
            voice: Some(Arc::new(WebRtcVoiceBackend::new(Arc::clone(&voice)))),
            recorder: Some(Arc::clone(&rec_backend) as Arc<dyn RecordingBackend>),
            file_transfer: Some(
                Arc::clone(&ft_adapter) as Arc<dyn noxa_server::FileTransferBackend>
            ),
            audit: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::AuditStore>),
            ban_admin: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::BanAdminStore>),
            settings: Some(
                Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::ServerSettingsStore>
            ),
            chat_keys: Some(Arc::clone(&chat_key_mgr)),
            chat_key_sealer: Some(Arc::clone(&chat_key_mgr) as Arc<dyn noxa_server::ChatKeySealer>),
            rules: Some(Arc::clone(&rules_adapter) as Arc<dyn noxa_server::RulesBackend>),
            authority: Some(
                Arc::clone(&role_authority) as Arc<dyn noxa_server::RoleAuthorityBackend>
            ),
            metrics: Some(Arc::clone(&metrics) as Arc<dyn MetricsSink>),
            observe_snapshot: Some(Arc::new(move |d| m_snap.observe_broadcast_snapshot(d))),
            login_limiter: Some(Arc::clone(&login_limiter)),
            verify_server_password: None,
            server_password_hash,
            ice_servers: ice_servers_provider(cfg),
            speech_names: speech_backend,
            relay: relay_manager.clone(),
            traffic: Some(Arc::clone(&traffic_counter)),
            traffic_history: Some(Arc::new(TrafficRecorderBackend::new(Arc::clone(
                &traffic_history,
            )))),
            event_bus: Some(Arc::new(BusEventHook::new(events.clone()))),
            device_proof: Some(
                Arc::clone(&device_proof_hook) as Arc<dyn noxa_server::DeviceProofHook>
            ),
            devices: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::DeviceStore>),
            device_messages: Some(
                Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::DeviceMessageStore>
            ),
            passkeys: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::PasskeyStore>),
            prekeys: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::PreKeyStore>),
            olm_directory: Some(
                Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::OlmDirectoryStore>
            ),
            olm_admission: Some(
                Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::OlmAdmissionStore>
            ),
            push_store: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::PushStore>),
            push_sender,
            complaints: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::ComplaintStore>),
            spool: Some(Arc::clone(&pg_store_backend) as Arc<dyn noxa_server::SpoolBackend>),
            conversation_members: Some(Arc::new(PgConversationMembersAdapter::new(Arc::clone(
                &pg_content_store,
            )))),
            extension_dispatcher: Some(composite_dispatcher),
            olm_admission_enabled: true,
            media_e2ee: true,
            media_limits_management: true,
        },
    );
    tcp_server.set_server_short_version(Some(noxa_version::short()));

    // Bind post-construction weak/OnceLock references so every subsystem holds the live TcpServer.
    let _ = reconcile_target.set((Arc::downgrade(&tcp_server), Arc::downgrade(&roles_ext)));
    device_proof_hook.bind_server(&tcp_server);
    content_hooks.bind_server(&tcp_server);
    reconcile_media_hooks.bind_server(&tcp_server);
    media_limits_backend.bind_server(&tcp_server);
    voice_diag_hook.bind_server(&tcp_server);
    call_push_hook.bind_server(&tcp_server);
    media_ext.install_voice_handlers(&tcp_server);

    // Install SFU media_guard, fail-closed publisher_guard (populated by
    // role_authority.reload() below), and shared CONNECT offer_guard matching
    // Go internal/server/tcp.go:588-600.
    {
        let srv_weak = Arc::downgrade(&tcp_server);
        let roles_weak = Arc::downgrade(&roles_ext);
        voice_router.set_media_guard(Some(Arc::new(
            move |delivery: &MediaDelivery,
                  write: &mut dyn FnMut() -> Result<(), MediaWriteError>|
                  -> Result<(), MediaWriteError> {
                let (Some(srv), Some(roles)) = (srv_weak.upgrade(), roles_weak.upgrade()) else {
                    return Err(Box::new(AuthzError::Unavailable(None)));
                };
                let mut write_err: Option<MediaWriteError> = None;
                let guard_res = roles.guard_role_media(&srv, delivery, || {
                    if let Err(err) = write() {
                        write_err = Some(err);
                    }
                    Ok(())
                });
                if let Some(err) = write_err {
                    return Err(err);
                }
                guard_res.map_err(|e| Box::new(e) as MediaWriteError)
            },
        )));
    }
    voice_router.set_publisher_guard(Some(Arc::new(|_| false)));
    {
        let srv_weak = Arc::downgrade(&tcp_server);
        let roles_weak = Arc::downgrade(&roles_ext);
        let offer_handle = runtime_handle.clone();
        voice.set_offer_guard(Some(Arc::new(
            move |client_id: &str,
                  send: &mut dyn FnMut() -> Result<(), PeerError>|
                  -> Result<(), PeerError> {
                let (Some(srv), Some(roles)) = (srv_weak.upgrade(), roles_weak.upgrade()) else {
                    return Err(PeerError::Other(AuthzError::Unavailable(None).to_string()));
                };
                let cid = client_id.to_owned();
                let _lease = block_on_runtime(&offer_handle, async move {
                    roles.acquire_role_offer_lease(&srv, &cid).await
                })
                .map_err(|e| PeerError::Other(e.to_string()))?;
                send()
            },
        )));
    }

    // Install live RoleFileAccessGuard on FileTransferServerAdapter (switching out of fail-closed boot mode).
    ft_adapter.set_access_guard(Arc::new(RoleFileAccessGuard::new(
        Arc::clone(&tcp_server),
        Arc::clone(&files_ext),
    )));

    // Enable role mode on channel manager through FullAuthorityHandle & register diagnostic HTTP endpoints.
    let channels_auth_adapter = FullAuthorityChannelsAdapter::new(
        Arc::clone(&role_authority) as Arc<dyn RolePolicyAuthority>,
        runtime_handle.clone(),
    );
    channel_mgr
        .enable_role_mode(Some(Arc::clone(&channels_auth_adapter) as _))
        .await;
    register_diagnostic_endpoints(
        &health_server,
        Arc::clone(&tcp_server),
        Arc::clone(&media_ext),
    );

    // Reconcile orphaned channel file directories BEFORE opening any listener.
    let live_channel_ids: Vec<i64> = state_manager
        .list_channels()
        .into_iter()
        .map(|c| c.channel_id)
        .collect();
    let reconciled_channels = ft_server
        .reconcile_channel_data(&live_channel_ids)
        .await
        .map_err(|(_n, e)| format!("reconciling orphaned channel files: {e}"))?;
    if reconciled_channels > 0 {
        tracing::info!(
            count = reconciled_channels,
            "orphaned channel file directories removed"
        );
    }

    let quic_tls_cert = if cfg.tls_enabled && cfg.quic_enabled {
        tls_cert.as_ref().map(|c| TlsCertificate {
            chain: c.chain.clone(),
            key: c.key.clone_key(),
        })
    } else {
        None
    };
    if let Some(cert) = tls_cert {
        tcp_server.use_tls_material(cert, tls_fp);
    }
    tcp_server.report_e2ee_availability();

    // 19. Fatal chat encryption startup gates: global scope key + legacy backfill.
    chat_key_mgr
        .ensure_scope(GLOBAL_CHAT_SCOPE)
        .await
        .map_err(|e| format!("ensuring the global chat key: {e}"))?;
    encrypt_legacy_chat_history(
        pg_content_store.as_ref(),
        &chat_key_mgr,
        &cfg.chat_legacy_history,
    )
    .await
    .map_err(|e| format!("encrypting legacy chat history: {e}"))?;

    // Reconcile roles-v1 authorization BEFORE accepting connections.
    role_authority
        .reload()
        .await
        .map_err(|e| format!("reconciling roles-v1 authorization before serving: {e}"))?;

    // 20. Background maintenance tasks.
    if let Some(v) = media_ext.voice().cloned() {
        let srv = Arc::clone(&tcp_server);
        let rx = cancel_rx.clone();
        resources.bg_tasks.push(tokio::spawn(async move {
            log_stream_status(srv, v, Duration::from_secs(10), rx).await;
        }));
    }
    {
        let cm = Arc::clone(&channel_mgr);
        let auth = Arc::clone(&channels_auth_adapter);
        let rx = cancel_rx.clone();
        resources.bg_tasks.push(tokio::spawn(async move {
            cm.maintain_public_channels(auth, rx).await;
        }));
    }
    if let Some(ref relay) = relay_manager {
        let turn_cfg = managed_turn_config(cfg);
        let handle = noxa_turn::listen(
            turn_cfg.clone(),
            Arc::clone(relay),
            Some(Arc::clone(&traffic_counter)),
        )
        .await
        .map_err(|e| format!("starting managed TURN: {e}"))?;
        tracing::info!(
            listen_addr = %turn_cfg.listen_addr,
            tls_proxy_listen_addr = %turn_cfg.tls_proxy_listen_addr,
            public_ip = %turn_cfg.public_ip,
            realm = %turn_cfg.realm,
            uris = ?turn_cfg.uris,
            "managed TURN relay listening"
        );
        resources.turn_handle = Some(handle);
        let srv = Arc::clone(&tcp_server);
        let rx = cancel_rx.clone();
        resources.bg_tasks.push(tokio::spawn(async move {
            maintain_relay_authorization(srv, rx).await;
        }));
    }
    {
        let srv = Arc::clone(&tcp_server);
        resources.bg_tasks.push(tokio::spawn(async move {
            srv.maintain_device_expiry().await;
        }));
    }

    // 21. ServerQuery, /events, /hooks/, gRPC, optional SSH host-key check, optional web listener.
    let q_backend = Arc::new(QueryBackend::new(
        roles_ext.integration_bridge(Arc::clone(&tcp_server)),
    ));
    let query_allowed = parse_query_allowed_cidrs(&cfg.query_allowed_cidrs)
        .map_err(|e| format!("parsing query_allowed_cidrs: {e}"))?;
    let query_server = QueryServer::with_options(
        QueryServerOptions {
            addr: cfg.query_addr.clone(),
            allowed_prefixes: query_allowed,
            ..QueryServerOptions::default()
        },
        Some(Arc::clone(&q_backend) as Arc<dyn noxa_query::QueryBackend>),
    );
    query_server.set_login_limiter(Arc::clone(&login_limiter));
    query_server.set_metrics(Arc::clone(&metrics) as Arc<dyn MetricsSink>);

    let events_ws = Arc::new(handler_with_role_backend(
        Some(events.clone()),
        Some(Arc::clone(&q_backend) as Arc<dyn noxa_eventbus::RoleBackend>),
        Some(Arc::clone(&login_limiter)),
        Some(Arc::new(MetricsAuthFailureRecorder::new(Arc::clone(
            &metrics,
        )))),
    ));
    health_server.handle_raw(
        "/events",
        eventbus_raw_handler(events_ws, !cfg.dev_mode, health_proxies.clone()),
    );

    let webhook_processor = Arc::new(IncomingWebhookProcessor::new());
    let webhook_handler = incoming_webhook_http_handler(
        Arc::clone(&tcp_server),
        Arc::clone(&content_ext),
        webhook_processor,
    );
    let webhook_handler = if cfg.dev_mode {
        webhook_handler
    } else {
        require_secure_credentials(webhook_handler, health_proxies)
    };
    health_server.handle("/hooks/", webhook_handler);
    register_event_bus_metrics(&metrics, events.clone());

    let shutdown_timeout = cfg
        .shutdown_timeout
        .to_std_duration()
        .unwrap_or_else(|| Duration::from_secs(30));
    let grpc_server = GrpcServer::with_options(
        GrpcServerOptions {
            addr: cfg.grpc_addr.clone(),
            shutdown_timeout,
            ..GrpcServerOptions::default()
        },
        Some(Arc::clone(&q_backend) as Arc<dyn noxa_query::QueryBackend>),
        Some(Arc::new(events.clone())),
        Some(Arc::clone(&query_server) as Arc<dyn noxa_grpcserver::LoginLimiter>),
    );

    let query_ssh = if cfg.query_ssh_enabled {
        let host_key = load_or_create_host_key(Path::new(&cfg.query_ssh_host_key))
            .map_err(|e| format!("loading ServerQuery SSH host key: {e}"))?;
        let fingerprint = host_key.fingerprint_sha256();
        Some((
            Arc::new(SshServer::new(Arc::clone(&query_server), host_key)),
            fingerprint,
        ))
    } else {
        None
    };

    let web_server = if cfg.web.enabled {
        let ws = WebServer::new(
            cfg.web.clone(),
            cfg.server_name.clone(),
            Some(WebControlAdapter::new(
                Arc::clone(&tcp_server),
                cfg.allow_anonymous,
            )),
        )
        .map_err(|e| format!("creating web listener: {e}"))?;
        if cfg.dev_mode {
            ws.allow_loopback_origins();
        }
        ws.set_file_server(WebFileTransferAdapter::new(Arc::clone(&ft_server)));
        Some(Arc::new(ws))
    } else {
        None
    };

    // 22. Verify lease right before opening sockets, then launch all services
    //     and wait for every required listener to bind before flipping readiness.
    lease
        .check()
        .await
        .map_err(|e| format!("checking role process lease before listening: {e}"))?;

    let mut signals = ShutdownSignals::new();
    let (exits_tx, mut exits_rx) = mpsc::channel::<ServiceExit>(16);
    {
        let lease_mon = Arc::clone(&lease);
        let rx = cancel_rx.clone();
        let tx = exits_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = monitor_role_process_lease(lease_mon, rx).await {
                let _ = tx
                    .send(ServiceExit {
                        name: "role process lease".to_owned(),
                        err: Some(err),
                    })
                    .await;
            }
        });
    }

    let (health_ready_tx, health_ready_rx) = oneshot::channel::<SocketAddr>();
    {
        let hs = Arc::clone(&health_server);
        start_service(exits_tx.clone(), "health HTTP server", async move {
            hs.start_notifying(Some(health_ready_tx))
                .await
                .map_err(|e| e.to_string())
        });
    }
    {
        let ts = Arc::clone(&tcp_server);
        start_service(exits_tx.clone(), "TCP control server", async move {
            ts.start().await
        });
    }
    let quic_task = if let Some(qcert) = quic_tls_cert {
        if tcp_server.quic_port_shared() {
            tracing::warn!(
                addr = %tcp_server.quic_addr(),
                "QUIC control listener skipped: another UDP listener uses its port"
            );
            None
        } else {
            let qaddr = tcp_server.quic_addr();
            if qaddr.ends_with(":0") && cfg.quic_addr.is_empty() {
                tracing::debug!(
                    tcp_addr = %qaddr,
                    "QUIC control listener skipped: tcp_addr uses ephemeral port :0 and quic_addr is unset"
                );
                None
            } else {
                match TcpServer::bind_quic_endpoint(&qaddr, &qcert).await {
                    Ok(endpoint) => {
                        if let Ok(bound) = endpoint.local_addr() {
                            tracing::info!(addr = %bound, "QUIC control listener started");
                        }
                        let ts = Arc::clone(&tcp_server);
                        Some(tokio::spawn(async move {
                            let res = ts.serve_quic(endpoint).await;
                            if !ts.is_stopping() {
                                match &res {
                                    Ok(()) => tracing::warn!(
                                        "QUIC control listener exited unexpectedly while server is running"
                                    ),
                                    Err(err) => tracing::error!(
                                        error = %err,
                                        "QUIC control listener failed unexpectedly while server is running"
                                    ),
                                }
                            }
                            res
                        }))
                    }
                    Err(err) => {
                        // QUIC is optional alongside TCP TLS 1.3; a busy UDP port
                        // must not stop the server. Clients fall back to TCP.
                        tracing::warn!(
                            addr = %qaddr,
                            error = %err,
                            "QUIC control listener unavailable, serving TCP only"
                        );
                        None
                    }
                }
            }
        }
    } else {
        None
    };
    let (query_ready_tx, query_ready_rx) = oneshot::channel::<SocketAddr>();
    {
        let qs = Arc::clone(&query_server);
        let addr = cfg.query_addr.clone();
        start_service(exits_tx.clone(), "ServerQuery server", async move {
            let listener = bind_tcp(&addr)
                .await
                .map_err(|e| format!("query listen on {addr}: {e}"))?;
            let bound = listener
                .local_addr()
                .map_err(|e| format!("query local addr: {e}"))?;
            tracing::info!(addr = %bound, "ServerQuery listener started");
            let _ = query_ready_tx.send(bound);
            qs.serve_listener(listener).await.map_err(|e| e.to_string())
        });
    }
    let mut query_ssh_task = None;
    let query_ssh_ready_rx = if let Some((ssh, fingerprint)) = query_ssh {
        let (tx, rx) = oneshot::channel::<SocketAddr>();
        let addr = cfg.query_ssh_addr.clone();
        query_ssh_task = Some(start_service(
            exits_tx.clone(),
            "ServerQuery SSH server",
            async move {
                let listener = bind_tcp(&addr)
                    .await
                    .map_err(|e| format!("query ssh listen on {addr}: {e}"))?;
                let bound = listener
                    .local_addr()
                    .map_err(|e| format!("query ssh local addr: {e}"))?;
                tracing::info!(addr = %bound, host_key = %fingerprint, "ServerQuery SSH listener started");
                let _ = tx.send(bound);
                ssh.serve_listener(listener)
                    .await
                    .map_err(|e| e.to_string())
            },
        ));
        Some(rx)
    } else {
        None
    };
    let (grpc_ready_tx, grpc_ready_rx) = oneshot::channel::<SocketAddr>();
    {
        let gs = Arc::clone(&grpc_server);
        let addr = cfg.grpc_addr.clone();
        start_service(exits_tx.clone(), "gRPC server", async move {
            let listener = bind_tcp(&addr)
                .await
                .map_err(|e| format!("grpc listen on {addr}: {e}"))?;
            let bound = listener
                .local_addr()
                .map_err(|e| format!("grpc local addr: {e}"))?;
            let is_loopback = match bound.ip() {
                std::net::IpAddr::V4(v4) => v4.is_loopback(),
                std::net::IpAddr::V6(v6) => {
                    v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                }
            };
            if !is_loopback {
                return Err(format!(
                    "grpc plaintext listener must bind loopback, got {bound}"
                ));
            }
            tracing::info!(addr = %bound, "gRPC listener started");
            let _ = grpc_ready_tx.send(bound);
            gs.serve_listener(listener).await.map_err(|e| e.to_string())
        });
    }
    let (ft_ready_tx, ft_ready_rx) = oneshot::channel::<SocketAddr>();
    {
        let ft = Arc::clone(&ft_server);
        start_service(exits_tx.clone(), "file-transfer server", async move {
            ft.start(Some(ft_ready_tx)).await.map_err(|e| e.to_string())
        });
    }
    {
        let udp = Arc::clone(&udp_server);
        start_service(exits_tx.clone(), "UDP media server", async move {
            udp.start().await.map_err(|e| e.to_string())
        });
    }
    let web_ready_rx = if let Some(ref ws) = web_server {
        let (tx, rx) = oneshot::channel::<SocketAddr>();
        let ws = Arc::clone(ws);
        start_service(exits_tx.clone(), "web listener", async move {
            ws.start_notifying(Some(tx))
                .await
                .map_err(|e| e.to_string())
        });
        Some(rx)
    } else {
        None
    };

    let mut run_err: Option<String> = None;
    let wait_all_listeners = async {
        let tcp_wait = async {
            tcp_server.wait_started().await;
            if tcp_server.local_addr().is_none() {
                std::future::pending::<()>().await;
            }
        };
        let udp_wait = async {
            udp_server.wait_started().await;
            if udp_server.local_addr().is_none() {
                std::future::pending::<()>().await;
            }
        };
        let web_wait = async {
            if let Some(rx) = web_ready_rx {
                wait_oneshot_or_pend(rx).await;
            }
        };
        let query_ssh_wait = async {
            if let Some(rx) = query_ssh_ready_rx {
                wait_oneshot_or_pend(rx).await;
            }
        };
        tokio::join!(
            wait_oneshot_or_pend(health_ready_rx),
            tcp_wait,
            wait_oneshot_or_pend(query_ready_rx),
            wait_oneshot_or_pend(grpc_ready_rx),
            wait_oneshot_or_pend(ft_ready_rx),
            udp_wait,
            web_wait,
            query_ssh_wait,
        );
    };

    enum StartupOutcome {
        Ready,
        Signal,
        Exit(ServiceExit),
    }
    let startup_outcome = tokio::select! {
        biased;
        Some(exit) = exits_rx.recv() => StartupOutcome::Exit(exit),
        () = signals.recv() => StartupOutcome::Signal,
        () = wait_all_listeners => StartupOutcome::Ready,
    };

    match startup_outcome {
        StartupOutcome::Exit(exit) => {
            run_err = Some(unexpected_service_exit(exit));
        }
        StartupOutcome::Signal => {
            tracing::info!("shutdown signal received before all listeners started");
        }
        StartupOutcome::Ready => {
            serving_ready.store(true, Ordering::Release);
            tracing::info!("noxa server running, waiting for shutdown signal");

            let grace = cfg
                .shutdown_grace_period
                .to_std_duration()
                .unwrap_or(Duration::ZERO);
            tokio::select! {
                () = signals.recv() => {
                    if !grace.is_zero() {
                        serving_ready.store(false, Ordering::Release);
                        tracing::info!(grace = ?grace, "shutdown grace period started; signal again to stop now");
                        let (skip_tx, skip_rx) = mpsc::channel::<()>(1);
                        let skip_task = tokio::spawn(async move {
                            signals.recv().await;
                            let _ = skip_tx.send(()).await;
                        });
                        let ts = Arc::clone(&tcp_server);
                        tokio::select! {
                            biased;
                            Some(exit) = exits_rx.recv() => {
                                run_err = Some(unexpected_service_exit(exit));
                                tracing::warn!("fatal service exit during shutdown grace; stopping immediately");
                            }
                            skipped = run_shutdown_grace(
                                grace,
                                move |remaining| ts.announce_shutdown(remaining),
                                skip_rx,
                            ) => {
                                if skipped {
                                    tracing::info!("second shutdown signal: skipping the remaining grace period");
                                }
                            }
                        }
                        skip_task.abort();
                    }
                    tracing::info!("noxa server shutting down");
                }
                Some(exit) = exits_rx.recv() => {
                    run_err = Some(unexpected_service_exit(exit));
                }
            }
        }
    }

    // 23. Ordered graceful shutdown sharing ONE deadline budget across listeners.
    serving_ready.store(false, Ordering::Release);
    let _ = resources.cancel_tx.send(true);
    resources.retention_stop.set();

    let shutdown_deadline = tokio::time::Instant::now() + shutdown_timeout;
    let remaining = || shutdown_deadline.saturating_duration_since(tokio::time::Instant::now());

    let grpc_shutdown = {
        let gs = Arc::clone(&grpc_server);
        let timeout = remaining();
        tokio::spawn(async move { gs.shutdown(timeout).await })
    };

    if let Err(err) = health_server.shutdown(remaining()).await {
        run_err = join_shutdown_error(run_err, "health HTTP server", Some(&err.to_string()), false);
    }
    if let Some(ref ws) = web_server
        && let Err(err) = ws.shutdown(remaining()).await
    {
        run_err = join_shutdown_error(run_err, "web listener", Some(&err.to_string()), false);
    }
    if let Err(err) = tcp_server.shutdown(remaining()).await {
        run_err = join_shutdown_error(run_err, "TCP control server", Some(&err), false);
    }
    if let Some(mut qt) = quic_task {
        match tokio::time::timeout(remaining(), &mut qt).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => {
                run_err = join_shutdown_error(run_err, "QUIC control server", Some(&err), false);
            }
            Ok(Err(err)) => {
                run_err = join_shutdown_error(
                    run_err,
                    "QUIC control server",
                    Some(&err.to_string()),
                    false,
                );
            }
            Err(_) => {
                qt.abort();
                run_err = join_shutdown_error(
                    run_err,
                    "QUIC control server",
                    Some("context deadline exceeded"),
                    false,
                );
            }
        }
    }
    query_server.close().await;
    // The SSH listener stops with the base query server.
    if let Some(mut task) = query_ssh_task
        && tokio::time::timeout(remaining(), &mut task).await.is_err()
    {
        task.abort();
        run_err = join_shutdown_error(
            run_err,
            "ServerQuery SSH server",
            Some("context deadline exceeded"),
            false,
        );
    }
    match grpc_shutdown.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            run_err = join_shutdown_error(run_err, "gRPC server", Some(&err.to_string()), false);
        }
        Err(err) => {
            run_err = join_shutdown_error(run_err, "gRPC server", Some(&err.to_string()), false);
        }
    }
    ft_server.close().await;
    udp_server.shutdown();

    let stats = udp_server.stats();
    tracing::info!(
        packets_received = stats.packets_received,
        packets_dropped = stats.packets_dropped,
        packets_processed = stats.packets_processed,
        packets_rate_limited = stats.packets_rate_limited,
        "udp server stats"
    );

    match run_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

async fn wait_oneshot_or_pend<T>(rx: oneshot::Receiver<T>) {
    if rx.await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn wait_flag(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    if rx.wait_for(|&v| v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Persistent OS signal receiver registered once at startup and reused for
/// both the initial shutdown signal and the second-signal grace skip.
struct ShutdownSignals {
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
}

impl ShutdownSignals {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                sigint: signal(SignalKind::interrupt()).ok(),
                sigterm: signal(SignalKind::terminate()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = async {
                    if let Some(ref mut s) = self.sigint {
                        s.recv().await;
                    } else {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                } => {}
                _ = async {
                    if let Some(ref mut s) = self.sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
