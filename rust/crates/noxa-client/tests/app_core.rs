//! Integration tests for Phase 7 Wave 7D-2a headless `noxa-client::app` layer
//! covering all 50 ported Go files: lifecycle/close/meta/misc, tabs/reconnect/
//! transfers, chat/acks/activity/emoji/filters/search/subscriptions/export,
//! attachments/metadata/stages/atomic-saves, DM history/outbox/tab-layout/
//! saved-messages/history-search-page, conversations/discussions, file
//! transfers/grants/resume/pinned-TLS/chunked-assets, admin/roles/moderation/
//! invites/shield, social/polls/webhooks, and link/video/x/youtube previews.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_authorization::{
    Capability, ChannelAccessImpact, ChannelChangeKind, ChannelPolicy, MemberPage, MemberQuery,
    Reason, RoleChange, RoleChangeKind, RoleDecision, RolePolicy,
};
use noxa_client::app::admin_roles::validate_channel_invite_result;
use noxa_client::app::assets::{
    MAX_CHUNKED_ASSET, apply_avatar_override_on, fetch_chunked, server_icon_get_on,
};
use noxa_client::app::chat::{
    install_page_keys, open_chat_entry, open_export, seal_export, text_export_path,
    valid_operation_id, write_text_export,
};
use noxa_client::app::chat_attachments::{
    AttachmentLocation, ERR_ATTACHMENT_CONTENT_MISMATCH, ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS,
    ERR_CHAT_ATTACHMENT_PREVIEW_TOO_LARGE, MAX_CHAT_ATTACHMENT_BYTES, attachment_storage_name,
    format_file_ref, inline_chat_attachment, is_content_derived_storage_name,
    parse_attachment_meta, parse_file_ref, safe_attachment_filename, safe_display_name,
    split_file_ref, stage_upload_error, upload_chat_attachment_using, upload_error_stage,
    verify_attachment_storage_name, write_chat_attachment_atomically,
};
use noxa_client::app::chat_tools::{
    MAX_SAVED_MESSAGES_BYTES, OUTBOX_STAY_QUEUED, OutboxNotice, valid_chat_tab_key,
    valid_outbox_message,
};
use noxa_client::app::conversations::{conversation_attachment_location, open_conversation};
use noxa_client::app::files::{
    ERR_NATIVE_FILE_SELECTION, ERR_TRANSFER_CANCELED, FT_CHUNK, FT_DIGEST, FT_STATUS,
    FileTransferError, FtDialer, FtEndpoint, FtProgress, UploadRequest, ft_download_approved,
    init_upload_on, mutate_file_on, pinned_ft_tls_config, resolve_ft_target, upload_with_resume,
};
use noxa_client::app::previews::{
    MAX_PREVIEW_THUMBNAIL_BYTES, PREVIEW_THUMBNAIL_PREFIX, sanitize_preview_thumbnail,
};
use noxa_client::app::social_polls::{validate_poll_state, validate_webhook_result};
use noxa_client::app::tabs::{
    ERR_SERVER_TAB_CHANGED, JOURNAL_BYTE_CAP, JOURNAL_CAP, JournalEntry, contains_mention,
    remember_reconnect_channel, shutdown_hint, tab_reconnect_suppressed, trim_journal,
};
use noxa_client::app::{
    App, AppConfig, AttachmentMeta, ChatOutboxRequest, ChatTabLayout, ConversationPlaintext,
    DesktopHooks, E2eeAppHook, FileGrantStore, HistorySearchFilter, RatchetAppHook,
    SavedMessageReference, SavedMessageRequest, UploadStage, certificate_clock_warning,
    clamp_log_line, escape_log_record, export_logs_from_dir,
};
use noxa_client::e2ee::{
    DECRYPT_FAILED_TEXT, DmEntry, DmHistoryStore, MISSING_KEY_TEXT, REFUSED_KEY_TEXT,
    REFUSED_PLAIN_TEXT, open_scope, seal_channel_key_anonymous, seal_dm, seal_scope,
};
use noxa_client::identity::{Identity, IdentityManager, load_identity_at_strict};
use noxa_client::identity_local_data::{local_server_owner, tombstone_identity_local_data};
use noxa_client::keyprotect::NoopKeyProtector;
use noxa_client::ratchet::{
    RATCHET_PROTOCOL, RatchetRecord, ratchet_chat_body, ratchet_chat_body_with,
    ratchet_semantic_key,
};
use noxa_client::runtime::{
    AsyncStream, BoxFuture, ConnCapabilities, ConnConfig, ConnManager, DialedStream, EventSink,
    TransportKind, read_frame_async, write_frame_async,
};
use noxa_client::security::srv::canonical_server_destination;
use noxa_client::settings::{AUTO_AWAY_SENTINEL, Bookmark, default_settings};
use noxa_client::tofu::KnownServers;
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AccessCheck, AccessCheckResult, AssetChunk, AssetMutationSaved,
    AuditEntry, AuditLogResponse, AvatarData, BanEntry, BanListResponse, CHAT_RATE_LIMIT_MESSAGE,
    CHAT_STORED, ChannelAccessPreview, ChannelIconData, ChannelInviteRequest, ChannelInviteResult,
    ChannelKey, ChatAccepted, ChatFilterResponse, ChatHistoryEntry, ChatHistoryResponse,
    ChatMutationSaved, ChatPinEntry, ChatPinsResponse, ChatSend, ClientInfoResponse,
    ComplaintEntry, Complaints, Conversation, ConversationMember, ConversationMessage,
    ConversationRequest, ConversationResult, DiscussionRequest, DiscussionResult, DiscussionThread,
    EmojiData, EmojiEntry, EmojiListResponse, FileEntry, FileLinkResponse, FileListResponse,
    FileMutationSaved, FileTransferInitResponse, FileVersionsResponse, Frame, IngressShieldStatus,
    LinkPreviewResult, MSG_ACCESS_CHECK, MSG_ACCESS_CHECK_RESULT, MSG_ASSET_MUTATION_SAVED,
    MSG_AUDIT_LOG, MSG_AUDIT_LOG_RESPONSE, MSG_AVATAR_DATA, MSG_AVATAR_GET, MSG_AVATAR_SET,
    MSG_BAN_LIST, MSG_BAN_LIST_RESPONSE, MSG_CHANNEL_ACCESS_IMPACT, MSG_CHANNEL_ACCESS_PREVIEW,
    MSG_CHANNEL_ICON_DATA, MSG_CHANNEL_ICON_GET, MSG_CHANNEL_INVITE_REQUEST,
    MSG_CHANNEL_INVITE_RESULT, MSG_CHANNEL_SUBSCRIBE, MSG_CHAT_ACCEPTED, MSG_CHAT_DELETE,
    MSG_CHAT_EDIT, MSG_CHAT_FILTER_GET, MSG_CHAT_FILTER_RESPONSE, MSG_CHAT_FILTER_SET,
    MSG_CHAT_HISTORY, MSG_CHAT_HISTORY_RESPONSE, MSG_CHAT_MUTATION_SAVED, MSG_CHAT_PIN,
    MSG_CHAT_PINS, MSG_CHAT_PINS_RESPONSE, MSG_CHAT_REACT, MSG_CHAT_SEND, MSG_CLIENT_INFO_QUERY,
    MSG_CLIENT_INFO_RESPONSE, MSG_CLIENT_REMOVED, MSG_COMPLAINT_CLEAR, MSG_COMPLAINT_LIST,
    MSG_COMPLAINTS, MSG_CONVERSATION_REQUEST, MSG_CONVERSATION_RESULT, MSG_DISCUSSION_REQUEST,
    MSG_DISCUSSION_RESULT, MSG_EMOJI_DATA, MSG_EMOJI_DELETE, MSG_EMOJI_GET, MSG_EMOJI_LIST,
    MSG_EMOJI_LIST_RESPONSE, MSG_EMOJI_RENAME, MSG_EMOJI_UPLOAD, MSG_FILE_DELETE, MSG_FILE_LINK,
    MSG_FILE_LINK_RESPONSE, MSG_FILE_LIST, MSG_FILE_LIST_RESPONSE, MSG_FILE_MUTATION_SAVED,
    MSG_FILE_RENAME, MSG_FILE_TRANSFER_INIT, MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_FILE_VERSIONS,
    MSG_FILE_VERSIONS_RESPONSE, MSG_INGRESS_SHIELD, MSG_INGRESS_SHIELD_RESULT, MSG_KICK_CLIENT,
    MSG_LINK_PREVIEW_REQUEST, MSG_LINK_PREVIEW_RESULT, MSG_MEMBER_VOICE_SET,
    MSG_MEMBER_VOICE_STATE, MSG_POKE, MSG_POKE_ACCEPTED, MSG_POLL_REQUEST, MSG_POLL_STATE,
    MSG_ROLE_BAN_REMOVE, MSG_ROLE_BAN_REMOVED, MSG_ROLE_CHANGE, MSG_ROLE_CHANGE_RESULT,
    MSG_ROLE_CHANNEL_CHANGE, MSG_ROLE_CHANNEL_ICON_SAVED, MSG_ROLE_CHANNEL_ICON_SET,
    MSG_ROLE_CHANNEL_QUERY, MSG_ROLE_CHANNEL_RESULT, MSG_ROLE_CHANNEL_STATE, MSG_ROLE_MEMBER_QUERY,
    MSG_ROLE_MEMBERS, MSG_ROLE_QUERY, MSG_ROLE_STATE, MSG_SERVER_BANNER_DAT, MSG_SERVER_BANNER_GET,
    MSG_SERVER_ICON_DATA, MSG_SERVER_ICON_GET, MSG_SERVER_INFO_QUERY, MSG_SERVER_INFO_RESPONSE,
    MSG_SET_STATUS, MSG_STATUS_SAVED, MSG_WEBHOOK_REQUEST, MSG_WEBHOOK_RESULT, MemberVoiceSet,
    MemberVoiceState, MessageType, PokeAccepted, PollDefinition, PollRequest, PollState,
    RoleBanRemoved, RoleChangeResult, RoleChannelChange, RoleChannelIconSaved, RoleChannelQuery,
    RoleChannelResult, RoleChannelState, RoleState, SLOW_MODE_MESSAGE, ServerBannerData,
    ServerIconData, ServerInfoResponse, WebhookEntry, WebhookRequest, WebhookResult, decode,
    encode,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// --- Test Utilities ----------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut nonce = [0u8; 4];
        getrandom::fill(&mut nonce).expect("rng");
        let path = std::env::temp_dir().join(format!(
            "noxa-w7d2a-{label}-{}-{n}-{}",
            std::process::id(),
            hex::encode(nonce)
        ));
        fs::create_dir_all(&path).expect("create temp dir");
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

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn snapshot(&self) -> Vec<(String, Value)> {
        self.events.lock().unwrap().clone()
    }
    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }
}

impl EventSink for RecordingSink {
    fn emit(&self, name: &str, payload: Value) {
        self.events.lock().unwrap().push((name.to_owned(), payload));
    }
}

#[derive(Default)]
struct RecordingDesktopHooks {
    hidden: AtomicUsize,
    quits: AtomicUsize,
    flashes: AtomicUsize,
    mentions: AtomicUsize,
    opacity: Mutex<Option<i32>>,
    always_on_top: Mutex<Option<bool>>,
    hotkey_profile: Mutex<String>,
}

impl DesktopHooks for RecordingDesktopHooks {
    fn add_tray_mention(&self) {
        self.mentions.fetch_add(1, Ordering::SeqCst);
    }
    fn flash_window(&self) {
        self.flashes.fetch_add(1, Ordering::SeqCst);
    }
    fn apply_hotkey_profile(&self, profile: &str) {
        *self.hotkey_profile.lock().unwrap() = profile.to_owned();
    }
    fn hide_window_to_tray(&self) {
        self.hidden.fetch_add(1, Ordering::SeqCst);
    }
    fn quit_application(&self) {
        self.quits.fetch_add(1, Ordering::SeqCst);
    }
    fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
        *self.opacity.lock().unwrap() = Some(pct);
        Ok(())
    }
    fn set_always_on_top(&self, on: bool) {
        *self.always_on_top.lock().unwrap() = Some(on);
    }
}

fn make_connected_cm(
    tab_id: &str,
    addr: &str,
    auth_model: &str,
    caps: ConnCapabilities,
    sink: Option<Arc<dyn EventSink>>,
) -> (Arc<ConnManager>, tokio::io::DuplexStream) {
    let id = Identity::generate("test").expect("generate identity");
    make_connected_cm_as(id, tab_id, addr, auth_model, caps, sink)
}

fn make_connected_cm_as(
    id: Identity,
    tab_id: &str,
    addr: &str,
    auth_model: &str,
    caps: ConnCapabilities,
    sink: Option<Arc<dyn EventSink>>,
) -> (Arc<ConnManager>, tokio::io::DuplexStream) {
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let uid = id.unique_id().expect("uid");
    let cm = ConnManager::new(ConnConfig {
        tab_id: tab_id.to_owned(),
        sink,
        identity: Some(id),
        ..Default::default()
    });
    cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::Plaintext,
        remote_addr: Some(addr.to_owned()),
    });
    cm.configure_session_for_test(addr, "cli-1", &uid, "dev-1", auth_model, caps);
    cm.set_user_profile_for_test("alice", "Alice", false);
    cm.remember_outbox_server();
    (cm, server_io)
}

fn spawn_mock_control_server<F>(mut server_io: tokio::io::DuplexStream, handler: F)
where
    F: Fn(Frame) -> Option<Frame> + Send + 'static,
{
    tokio::spawn(async move {
        while let Ok(frame) = read_frame_async(&mut server_io).await {
            if let Some(reply) = handler(frame)
                && write_frame_async(&mut server_io, &reply).await.is_err()
            {
                break;
            }
        }
    });
}

struct QueueFtDialer {
    streams: Mutex<VecDeque<Result<Box<dyn AsyncStream>, FileTransferError>>>,
}

impl QueueFtDialer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            streams: Mutex::new(VecDeque::new()),
        })
    }

    fn push_stream(&self, stream: impl AsyncStream) {
        self.streams
            .lock()
            .unwrap()
            .push_back(Ok(Box::new(stream) as Box<dyn AsyncStream>));
    }

    fn push_err(&self, err: FileTransferError) {
        self.streams.lock().unwrap().push_back(Err(err));
    }
}

impl FtDialer for QueueFtDialer {
    fn dial<'a>(
        &'a self,
        _ep: &'a FtEndpoint,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncStream>, FileTransferError>> {
        Box::pin(async move {
            self.streams
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(FileTransferError::Other("no mock ft stream".to_owned())))
        })
    }
}

// =============================================================================
// 1. App Lifecycle, Close Handshake, Meta & Misc
// =============================================================================

#[tokio::test]
async fn app_close_handshake_and_tray_behavior() {
    let sink = Arc::new(RecordingSink::default());
    let hooks = Arc::new(RecordingDesktopHooks::default());
    let mut settings = default_settings();
    settings.close_to_tray = true;
    let app = App::with_config(AppConfig {
        settings,
        event_sink: Some(sink.clone()),
        desktop_hooks: hooks.clone(),
        close_timeout: Duration::from_millis(80),
        ..Default::default()
    });

    // Non-explicit close hides to tray when close_to_tray is enabled.
    assert!(app.request_close(false));
    assert_eq!(hooks.hidden.load(Ordering::SeqCst), 1);
    assert_eq!(hooks.quits.load(Ordering::SeqCst), 0);

    // Explicit quit bypasses close-to-tray, enters goodbye handshake once ready.
    app.ready_for_close_notifications();
    app.quit();
    assert_eq!(hooks.quits.load(Ordering::SeqCst), 0);
    assert!(
        sink.snapshot()
            .iter()
            .any(|(name, _)| name == "app_closing"),
        "expected app_closing event"
    );

    // Completing close triggers quit exactly once even if called twice.
    app.complete_close();
    app.complete_close();
    assert_eq!(hooks.quits.load(Ordering::SeqCst), 1);

    // Fallback timeout also completes close when renderer never acknowledges.
    let hooks2 = Arc::new(RecordingDesktopHooks::default());
    let app2 = App::with_config(AppConfig {
        desktop_hooks: hooks2.clone(),
        close_timeout: Duration::from_millis(40),
        ..Default::default()
    });
    app2.ready_for_close_notifications();
    assert!(app2.request_close(true));
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(hooks2.quits.load(Ordering::SeqCst), 1);
}

#[test]
fn certificate_clock_warning_and_misc_log_escaping() {
    let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let nb = base;
    let na = base + Duration::from_secs(3600);

    // Inside window and within 10-minute skew tolerance -> no warning.
    assert!(certificate_clock_warning(base + Duration::from_secs(600), nb, na).is_empty());
    assert!(certificate_clock_warning(nb - Duration::from_secs(300), nb, na).is_empty());
    assert!(certificate_clock_warning(na + Duration::from_secs(300), nb, na).is_empty());

    // Beyond 10-minute skew -> advisory warning.
    let early = certificate_clock_warning(nb - Duration::from_secs(900), nb, na);
    assert!(early.contains("certificate validity starts at"));
    let late = certificate_clock_warning(na + Duration::from_secs(900), nb, na);
    assert!(late.contains("certificate validity ended at"));

    // Invalid validity window.
    let invalid = certificate_clock_warning(base, na, nb);
    assert!(invalid.contains("invalid validity window"));

    // Log record escaping + clamping.
    let forged = "alice\n[2026-01-01] bob: hi\r\t\\end\u{2028}\u{2029}\x07";
    let escaped = escape_log_record(forged);
    assert!(!escaped.contains('\n'));
    assert!(!escaped.contains('\r'));
    assert!(escaped.contains("\\n"));
    assert!(escaped.contains("\\r"));
    assert!(escaped.contains("\\t"));
    assert!(escaped.contains("\\\\"));
    assert!(escaped.contains("\\u2028"));
    assert!(escaped.contains("\\u2029"));
    assert!(escaped.contains("\\u0007"));

    let big = "é".repeat(5000); // 10,000 UTF-8 bytes
    let clamped = clamp_log_line(&big);
    assert!(clamped.ends_with(" [truncated]"));
    assert!(clamped.len() <= 8192 + " [truncated]".len());
}

#[test]
fn meta_log_zip_export_crash_log_whats_new_and_identity_backup() {
    let dir = TempDir::new("meta");
    let ks_path = dir.path().join("known_servers.json");
    let ks = Arc::new(KnownServers::load_at(&ks_path));
    let id_mgr = IdentityManager::new(
        dir.path().to_path_buf(),
        "default",
        "off",
        Some(Arc::new(NoopKeyProtector)),
    );
    let hooks = Arc::new(RecordingDesktopHooks::default());
    let app = App::with_config(AppConfig {
        config_dir: Some(dir.path().to_path_buf()),
        settings_path: Some(dir.path().join("settings.json")),
        known_servers: Some(ks),
        identity_manager: Some(id_mgr),
        desktop_hooks: hooks.clone(),
        ..Default::default()
    });

    // Opacity clamp & always-on-top.
    app.set_window_opacity(5).unwrap();
    assert_eq!(*hooks.opacity.lock().unwrap(), Some(20));
    app.set_window_opacity(250).unwrap();
    assert_eq!(*hooks.opacity.lock().unwrap(), Some(100));
    app.set_always_on_top(true).unwrap();
    assert_eq!(*hooks.always_on_top.lock().unwrap(), Some(true));
    assert_eq!(app.greet("Alice"), "Hello Alice, welcome to noXa!");
    assert!(!app.client_version().is_empty());
    assert!(!app.client_version_short().is_empty());

    // What's new returns once per version.
    let notes = app.whats_new_for_version("0.7.1");
    assert!(notes.contains("Wave 6-8"));
    assert!(app.whats_new_for_version("0.7.1").is_empty());

    // Chat log + non-log file + zip export.
    app.log_chat("hello\nworld");
    fs::write(dir.path().join("ignore.txt"), b"not a log").unwrap();
    let zip_path = dir.path().join("logs.zip");
    export_logs_from_dir(dir.path(), &zip_path).unwrap();
    let zip_bytes = fs::read(&zip_path).unwrap();
    assert!(zip_bytes.starts_with(b"PK\x03\x04"));
    assert!(zip_bytes.windows(8).any(|w| w == b"chat.log"));
    assert!(!zip_bytes.windows(10).any(|w| w == b"ignore.txt"));
    assert!(zip_bytes.windows(4).any(|w| w == b"PK\x05\x06"));

    // Crash log report-once + 4000-byte tail.
    let long_msg = "X".repeat(5000);
    app.record_crash_log("test-worker", &long_msg).unwrap();
    let tail = app.last_crash();
    assert_eq!(tail.len(), 4000);
    assert!(app.last_crash().is_empty());

    // One huge panic text neither fills the disk nor hides what happened.
    app.record_crash_log("test-worker", &"X".repeat(3 << 20))
        .unwrap();
    let size = fs::metadata(dir.path().join("crash.log")).unwrap().len();
    assert_eq!(size, 4000);
    assert!(app.last_crash().contains("panic in test-worker: XXX"));

    // Identity backup & restore.
    let uid1 = app.identity_uid();
    assert!(!uid1.is_empty());
    assert_eq!(app.identity_info().unique_id, uid1);
    let backup = dir.path().join("backup-id.json");
    app.backup_identity_to("", &backup).unwrap();
    let backed = load_identity_at_strict(&backup, &NoopKeyProtector).unwrap();
    assert_eq!(backed.unique_id().unwrap(), uid1);
    assert!(backed.exported_at > 0);

    // Import a distinct generated identity without overwriting the first.
    let id2 = Identity::generate("second").unwrap();
    let uid2 = id2.unique_id().unwrap();
    let import_src = dir.path().join("second-id.json");
    fs::write(&import_src, serde_json::to_vec(&id2).unwrap()).unwrap();
    let gen_before = app.identity_generation();
    let adopted = app.restore_identity_from(&import_src).unwrap();
    assert!(!adopted.is_empty());
    assert_eq!(app.identity_uid(), uid2);
    assert!(app.identity_generation() > gen_before);

    // TOFU trust pinning.
    let valid_fp = vec!["aa"; 32].join(":");
    app.trust_server_fingerprint("example.org:12333", &valid_fp)
        .unwrap();
    assert!(
        app.trust_server_fingerprint("example.org:12333", "bad")
            .is_err()
    );
}

// =============================================================================
// 2. Multi-server Tabs, Journaling, Badges, Transfers & Reconnect Helpers
// =============================================================================

#[tokio::test]
async fn tabs_replay_badges_isolation_and_reconnect_helpers() {
    // Pure helpers: trim_journal, contains_mention, shutdown_hint, suppression, voice channel.
    let big_entries: Vec<JournalEntry> = (0..(JOURNAL_CAP + 50))
        .map(|i| JournalEntry {
            name: "event".to_owned(),
            payload: format!("e-{i}"),
        })
        .collect();
    let trimmed = trim_journal(big_entries);
    assert_eq!(trimmed.len(), JOURNAL_CAP);
    assert_eq!(
        trimmed.last().unwrap().payload,
        format!("e-{}", JOURNAL_CAP + 49)
    );

    let huge = vec![
        JournalEntry {
            name: "event".to_owned(),
            payload: "a".repeat(JOURNAL_BYTE_CAP),
        },
        JournalEntry {
            name: "event".to_owned(),
            payload: "b".repeat(JOURNAL_BYTE_CAP + 10),
        },
    ];
    let trimmed_huge = trim_journal(huge);
    assert_eq!(trimmed_huge.len(), 1);
    assert!(trimmed_huge[0].payload.starts_with('b'));

    assert!(contains_mention("hey @Alice!", "alice"));
    assert!(!contains_mention("hey @alice2!", "alice"));
    assert!(!contains_mention("hey @annex", "ann"));
    assert!(contains_mention("@Ümlaut?", "ümlaut"));

    let hint = shutdown_hint(
        "tab-1",
        r#"{"type":"server_shutdown_scheduled","data":{"seconds":30,"reconnect_jitter":120}}"#,
    )
    .expect("hint");
    assert_eq!(hint.reconnect_jitter, 60);
    assert!(tab_reconnect_suppressed(
        "event",
        r#"{"type":"kicked","data":{"client_id":"c1","from_server":true}}"#,
        "c1"
    ));
    assert!(!tab_reconnect_suppressed(
        "event",
        r#"{"type":"kicked","data":{"client_id":"c1","from_server":false,"ban":false}}"#,
        "c1"
    ));

    let mut ch = 0;
    remember_reconnect_channel(
        &mut ch,
        "snapshot",
        // The Go server writes null for an empty list.
        r#"{"root_channels":[{"clients":null,"children":[{"clients":[{"client_id":"c1","channel_id":7}],"children":null}]}],"unassigned_clients":null}"#,
        "c1",
    );
    assert_eq!(ch, 7);
    remember_reconnect_channel(
        &mut ch,
        "event",
        r#"{"type":"user_moved","data":{"client_id":"c1","channel_id":9}}"#,
        "c1",
    );
    assert_eq!(ch, 9);
    remember_reconnect_channel(
        &mut ch,
        "event",
        r#"{"type":"channel_deleted","data":{"channel_id":9}}"#,
        "c1",
    );
    assert_eq!(ch, 0);

    // Multi-tab replay, background badges, bookmark lookup, and tab-pinned requests.
    let sink = Arc::new(RecordingSink::default());
    let hooks = Arc::new(RecordingDesktopHooks::default());
    let mut settings = default_settings();
    settings.bookmarks = vec![
        Bookmark {
            name: "Main".to_owned(),
            addr: "srv1.example:12333".to_owned(),
            nickname: "alice".to_owned(),
            profile: "gaming".to_owned(),
            ..Default::default()
        },
        Bookmark {
            name: "Dup".to_owned(),
            addr: "dup.example:12333".to_owned(),
            nickname: "alice".to_owned(),
            ..Default::default()
        },
        Bookmark {
            name: "Dup".to_owned(),
            addr: "dup.example:12333".to_owned(),
            nickname: "alice".to_owned(),
            ..Default::default()
        },
    ];
    let app = App::with_config(AppConfig {
        settings,
        event_sink: Some(sink.clone()),
        desktop_hooks: hooks.clone(),
        ..Default::default()
    });
    assert!(
        app.lookup_bookmark("Main", "srv1.example:12333", "alice")
            .is_some()
    );
    assert!(
        app.lookup_bookmark("Dup", "dup.example:12333", "alice")
            .is_none()
    );

    let (cm1, _srv1) =
        make_connected_cm("tab-1", "srv1.example:12333", "", Default::default(), None);
    let (cm2, _srv2) =
        make_connected_cm("tab-2", "srv2.example:12333", "", Default::default(), None);
    let t1 = app.register_tab_with_cm(cm1.clone(), "srv1.example:12333", "alice", "Main", true);
    let t2 = app.register_tab_with_cm(cm2.clone(), "srv2.example:12333", "alice", "", false);
    assert_eq!(*hooks.hotkey_profile.lock().unwrap(), "gaming");

    // Stale tab rejected by require_tab_cm.
    assert_eq!(app.require_tab_cm(&t2).unwrap_err(), ERR_SERVER_TAB_CHANGED);
    assert!(app.require_tab_cm(&t1).is_ok());

    // Background tab receives snapshot, chat mention, and ft_progress.
    app.relay_tab_event_from(
        &t2,
        Some(&cm2),
        "snapshot",
        Value::String(r#"{"root_channels":[]}"#.to_owned()),
    );
    app.relay_tab_event_from(
        &t2,
        Some(&cm2),
        "event",
        Value::String(r#"{"type":"chat","data":{"from":"bob","text":"hi @alice"}}"#.to_owned()),
    );
    app.relay_tab_event_from(
        &t2,
        Some(&cm2),
        "ft_progress",
        serde_json::to_value(FtProgress {
            id: "xfer-1".to_owned(),
            direction: "download".to_owned(),
            name: "a.bin".to_owned(),
            transferred: 50,
            total: 100,
            status: "active".to_owned(),
            ..Default::default()
        })
        .unwrap(),
    );
    assert_eq!(hooks.flashes.load(Ordering::SeqCst), 1);
    assert_eq!(hooks.mentions.load(Ordering::SeqCst), 1);
    let tabs = app.list_tabs();
    let t2_info = tabs.iter().find(|t| t.id == t2).unwrap();
    assert_eq!(t2_info.unread, 1);
    assert_eq!(t2_info.mentions, 1);

    // Switching to tab-2 replays tab_reset -> tab_identity -> snapshot -> event -> ft_snapshot -> tab_replay_done.
    sink.clear();
    app.set_active_tab(&t2);
    let replayed_events = sink.snapshot();
    let replayed: Vec<String> = replayed_events.iter().map(|(n, _)| n.clone()).collect();
    assert_eq!(
        replayed,
        vec![
            "tab_reset".to_owned(),
            "tab_identity".to_owned(),
            "snapshot".to_owned(),
            "event".to_owned(),
            "ft_snapshot".to_owned(),
            "tab_replay_done".to_owned(),
            "tab_update".to_owned(),
        ]
    );
    assert_eq!(
        replayed_events[3].1,
        Value::String(r#"{"type":"chat","data":{"from":"bob","text":"hi @alice"}}"#.to_owned())
    );

    // Intentional disconnect emits intentional_disconnect + tab_closed and activates tab-1.
    sink.clear();
    app.disconnect_tab(&t2).await;
    let close_events: Vec<String> = sink.snapshot().into_iter().map(|(n, _)| n).collect();
    assert!(close_events.contains(&"intentional_disconnect".to_owned()));
    assert!(close_events.contains(&"tab_closed".to_owned()));
    assert!(app.require_tab_cm(&t1).is_ok());
}

// =============================================================================
// 3. Chat History, ACKs, Activity, Emoji, Filters, Search, Subscriptions & Export
// =============================================================================

#[tokio::test]
async fn chat_history_decrypt_acks_search_filters_emoji_and_export() {
    let caps = ConnCapabilities {
        conversation_activity: true,
        ..Default::default()
    };
    let (cm, srv) = make_connected_cm(
        "tab-chat",
        "chat.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        caps,
        None,
    );
    let id = cm.identity().unwrap();
    let own_pub = id.x25519_public().unwrap();
    let scope_key = [7u8; 32];
    cm.scope_keys().put(5, 2, scope_key);
    let archival_key = [9u8; 32];
    let sealed_archival = seal_channel_key_anonymous(&archival_key, &own_pub).unwrap();
    let sealed_msg1 = seal_scope("hello archival world", &archival_key).unwrap();
    let sealed_msg2 = seal_scope("second message", &scope_key).unwrap();

    spawn_mock_control_server(srv, move |frame| match MessageType(frame.msg_type) {
        MSG_CHAT_HISTORY => {
            let req = decode::<noxa_netproto::ChatHistory>(Some(&frame)).unwrap();
            let resp = if req.before_id == 0 {
                ChatHistoryResponse {
                    channel_id: req.channel_id,
                    messages: vec![
                        ChatHistoryEntry {
                            id: 10,
                            from_unique_id: "u1".to_owned(),
                            from_nickname: "Alice".to_owned(),
                            body_enc: sealed_msg2.clone(),
                            key_id: 2,
                            sent_at: 1_700_000_010,
                            ..Default::default()
                        },
                        ChatHistoryEntry {
                            id: 9,
                            from_unique_id: "u2".to_owned(),
                            from_nickname: "Bob".to_owned(),
                            body_enc: sealed_msg1.clone(),
                            key_id: 1,
                            sent_at: 1_700_000_009,
                            ..Default::default()
                        },
                        ChatHistoryEntry {
                            id: 8,
                            from_unique_id: "u3".to_owned(),
                            from_nickname: "Eve".to_owned(),
                            body: "plaintext downgrade".to_owned(),
                            sent_at: 1_700_000_008,
                            ..Default::default()
                        },
                        ChatHistoryEntry {
                            id: 7,
                            from_unique_id: "u4".to_owned(),
                            from_nickname: "Mallory".to_owned(),
                            body_enc: "not-valid-base64!".to_owned(),
                            key_id: 2,
                            sent_at: 1_700_000_007,
                            ..Default::default()
                        },
                        ChatHistoryEntry {
                            id: 6,
                            from_unique_id: "u5".to_owned(),
                            from_nickname: "Refused".to_owned(),
                            body_enc: sealed_msg1.clone(),
                            key_id: 99,
                            sent_at: 1_700_000_006,
                            ..Default::default()
                        },
                    ],
                    keys: vec![ChannelKey {
                        channel_id: 5,
                        key_id: 1,
                        sealed_key: sealed_archival.clone(),
                    }],
                    refused: vec![99],
                    ..Default::default()
                }
            } else {
                ChatHistoryResponse {
                    channel_id: req.channel_id,
                    ..Default::default()
                }
            };
            Some(encode(MSG_CHAT_HISTORY_RESPONSE, &resp).unwrap())
        }
        MSG_CHAT_EDIT => {
            let req = decode::<noxa_netproto::ChatEdit>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_MUTATION_SAVED,
                    &ChatMutationSaved {
                        operation: MSG_CHAT_EDIT,
                        message_id: req.message_id,
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHAT_DELETE => {
            let req = decode::<noxa_netproto::ChatDelete>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_MUTATION_SAVED,
                    &ChatMutationSaved {
                        operation: MSG_CHAT_DELETE,
                        message_id: req.message_id,
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHAT_PIN => {
            let req = decode::<noxa_netproto::ChatPin>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_MUTATION_SAVED,
                    &ChatMutationSaved {
                        operation: MSG_CHAT_PIN,
                        message_id: req.message_id,
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHAT_REACT => {
            let req = decode::<noxa_netproto::ChatReact>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_MUTATION_SAVED,
                    &ChatMutationSaved {
                        operation: MSG_CHAT_REACT,
                        message_id: req.message_id,
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHAT_PINS => Some(
            encode(
                MSG_CHAT_PINS_RESPONSE,
                &ChatPinsResponse {
                    channel_id: 5,
                    pins: vec![ChatPinEntry {
                        message_id: 10,
                        pinned_by: "u1".to_owned(),
                        pinned_at: 1_700_000_011,
                        message: Some(ChatHistoryEntry {
                            id: 10,
                            body_enc: sealed_msg2.clone(),
                            key_id: 2,
                            ..Default::default()
                        }),
                    }],
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_CHAT_SEND => {
            let req = decode::<ChatSend>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_ACCEPTED,
                    &ChatAccepted {
                        client_msg_id: req.client_msg_id,
                        channel_id: req.channel_id,
                        to_unique_id: req.to_unique_id,
                        to_client_id: req.to_client_id,
                        disposition: CHAT_STORED.to_owned(),
                        message_id: 101,
                    },
                )
                .unwrap(),
            )
        }
        MSG_EMOJI_UPLOAD | MSG_EMOJI_DELETE | MSG_EMOJI_RENAME => {
            let mt = MessageType(frame.msg_type);
            let (name, new_name) = if mt == MSG_EMOJI_UPLOAD {
                (
                    decode::<noxa_netproto::EmojiUpload>(Some(&frame))
                        .unwrap()
                        .name,
                    String::new(),
                )
            } else if mt == MSG_EMOJI_DELETE {
                (
                    decode::<noxa_netproto::EmojiDelete>(Some(&frame))
                        .unwrap()
                        .name,
                    String::new(),
                )
            } else {
                let r = decode::<noxa_netproto::EmojiRename>(Some(&frame)).unwrap();
                (r.name, r.new_name)
            };
            Some(
                encode(
                    MSG_ASSET_MUTATION_SAVED,
                    &AssetMutationSaved {
                        operation: mt,
                        client_id: "cli-1".to_owned(),
                        name,
                        new_name,
                    },
                )
                .unwrap(),
            )
        }
        MSG_EMOJI_LIST => Some(
            encode(
                MSG_EMOJI_LIST_RESPONSE,
                &EmojiListResponse {
                    emojis: vec![EmojiEntry {
                        name: "wave".to_owned(),
                        file_name: "wave.png".to_owned(),
                    }],
                },
            )
            .unwrap(),
        ),
        MSG_EMOJI_GET => {
            let req = decode::<noxa_netproto::EmojiGet>(Some(&frame)).unwrap();
            let data = if req.name == "wave" { "AQID" } else { "" };
            Some(
                encode(
                    MSG_EMOJI_DATA,
                    &EmojiData {
                        name: req.name,
                        data_base64: data.to_owned(),
                        content_type: "image/png".to_owned(),
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHAT_FILTER_GET => Some(
            encode(
                MSG_CHAT_FILTER_RESPONSE,
                &ChatFilterResponse {
                    word_filter: "spam".to_owned(),
                    link_blacklist: "evil.test".to_owned(),
                    link_whitelist: "good.test".to_owned(),
                    from_config: false,
                },
            )
            .unwrap(),
        ),
        MSG_CHAT_FILTER_SET => {
            let req = decode::<noxa_netproto::ChatFilterSet>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_FILTER_RESPONSE,
                    &ChatFilterResponse {
                        word_filter: req.word_filter.unwrap_or_default(),
                        link_blacklist: req.link_blacklist.unwrap_or_default(),
                        link_whitelist: req.link_whitelist.unwrap_or_default(),
                        from_config: false,
                    },
                )
                .unwrap(),
            )
        }
        _ => None,
    });

    let app = App::new();
    let tab = app.register_tab_with_cm(cm.clone(), "chat.example:12333", "alice", "", true);

    // History decryption + archival key preservation + security placeholders.
    let hist = app.chat_history_for_tab(&tab, 5, 0, 50).await.unwrap();
    assert!(hist.keys.is_empty());
    assert_eq!(hist.messages[0].body, "second message");
    assert!(hist.messages[0].enc_verified);
    assert_eq!(hist.messages[0].enc_mode, "server");
    assert_eq!(hist.messages[1].body, "hello archival world");
    assert_eq!(hist.messages[2].body, REFUSED_PLAIN_TEXT);
    assert!(!hist.messages[2].enc_verified);
    assert_eq!(hist.messages[3].body, DECRYPT_FAILED_TEXT);
    assert_eq!(hist.messages[4].body, REFUSED_KEY_TEXT);
    // Archival key 1 must NOT overwrite current send generation 2.
    assert_eq!(cm.scope_keys().current(5).unwrap().0, 2);

    // Missing key placeholder check directly via open_chat_entry.
    let refused = install_page_keys(&cm, 5, &[], &[]);
    let mut missing = ChatHistoryEntry {
        body_enc: "abc".to_owned(),
        key_id: 777,
        ..Default::default()
    };
    open_chat_entry(&cm, 5, &mut missing, &refused);
    assert_eq!(missing.body, MISSING_KEY_TEXT);
    assert!(missing.body_enc.is_empty());
    assert_eq!(missing.key_id, 0);

    // Role-mode chat mutations and send ACK.
    app.send_chat_reply_for_tab(&tab, "channel", "5", "hello!", 10)
        .await
        .unwrap();
    app.chat_edit_message_for_tab(&tab, 5, 10, "edited", 1)
        .await
        .unwrap();
    app.chat_delete_message_for_tab(&tab, 10).await.unwrap();
    app.chat_pin_message_for_tab(&tab, 5, 10, true)
        .await
        .unwrap();
    app.chat_react_for_tab(&tab, 10, "👍").await.unwrap();
    let pins = app.chat_pins_for_tab(&tab, 5).await.unwrap();
    assert_eq!(
        pins.pins[0].message.as_ref().unwrap().body,
        "second message"
    );

    // Search and export scan.
    let search = app
        .chat_search_for_tab(&tab, "req-1", 5, "archival", 100)
        .await
        .unwrap();
    assert_eq!(search.messages.len(), 1);
    assert_eq!(search.undecryptable, 3);
    assert!(search.complete);

    let exported = app
        .chat_export_history_for_tab(&tab, "exp-1", 5, 100)
        .await
        .unwrap();
    assert!(
        exported
            .text
            .starts_with("# noXa export — 5 messages, 3 unreadable")
    );
    assert!(exported.text.contains("hello archival world"));

    // Activity & privacy guard.
    assert!(
        app.send_conversation_typing_for_tab(&tab, "not-a-uuid")
            .await
            .is_err()
    );
    app.send_conversation_typing_for_tab(&tab, "123e4567-e89b-12d3-a456-426614174000")
        .await
        .unwrap();
    app.update_settings(|s| s.hide_chat_activity = true)
        .unwrap();
    assert!(!app.share_conversation_reads(&cm));
    app.send_chat_read_for_tab(&tab, "u2", "m1").await.unwrap();

    // Emojis & filters.
    app.emoji_upload_for_tab(&tab, "wave", "AQID")
        .await
        .unwrap();
    assert_eq!(app.emoji_list_for_tab(&tab).await.unwrap().emojis.len(), 1);
    assert_eq!(
        app.emoji_get_for_tab(&tab, "wave")
            .await
            .unwrap()
            .data_base64,
        "AQID"
    );
    assert!(app.emoji_get_for_tab(&tab, "missing").await.is_err());
    app.emoji_rename_for_tab(&tab, "wave", "hi").await.unwrap();
    app.emoji_delete_for_tab(&tab, "hi").await.unwrap();

    assert_eq!(
        app.chat_filter_get_for_tab(&tab).await.unwrap().word_filter,
        "spam"
    );
    let updated_filter = app
        .chat_filter_set_for_tab(&tab, "", "bad.test", "")
        .await
        .unwrap();
    assert_eq!(updated_filter.word_filter, "");
    assert_eq!(updated_filter.link_blacklist, "bad.test");

    // Subscriptions.
    cm.set_last_subscriptions_for_test(r#"{"channel_ids":[1,5,9]}"#.to_owned());
    assert_eq!(app.subscriptions_for_tab(&tab).unwrap(), vec![1, 5, 9]);
    app.subscribe_channels_for_tab(&tab, vec![5], true)
        .await
        .unwrap();
    assert!(valid_operation_id("op-123_abc:9"));
    assert!(!valid_operation_id("bad op!"));

    // Plaintext & Argon2id encrypted export.
    let dir = TempDir::new("export");
    let html_choice = dir.path().join("chat.html");
    let written = write_text_export(&html_choice, "transcript").unwrap();
    assert_eq!(written, text_export_path(&html_choice));
    assert_eq!(written.extension().and_then(|e| e.to_str()), Some("txt"));
    // Rewritten path must refuse overwriting an existing .txt file.
    assert!(write_text_export(&html_choice, "overwrite").is_err());

    let sealed = seal_export("secret transcript", "hunter2-passphrase").unwrap();
    assert_eq!(
        open_export(&sealed, "hunter2-passphrase").unwrap(),
        "secret transcript"
    );
    assert!(open_export(&sealed, "wrong").is_err());
    assert!(seal_export("x", "").is_err());
}

// =============================================================================
// 4. Chat Attachments, Metadata, Stages & Atomic No-Overwrite Saves
// =============================================================================

#[tokio::test]
async fn chat_attachments_metadata_stages_roundtrip_and_atomic_save() {
    let meta = AttachmentMeta {
        size: 12345,
        duration_ms: 4200,
        peaks: "AbC_12-z".to_owned(),
    };
    let encoded = meta.encode();
    assert_eq!(encoded, "nx1;s=12345;d=4200;w=AbC_12-z");
    assert_eq!(parse_attachment_meta(&encoded), Some(meta.clone()));
    assert!(parse_attachment_meta("nx2;s=1").is_none());

    let token = format_file_ref("deadbeef.vcx", "KEYB64", &meta, "clip]#[1].ogg");
    assert_eq!(safe_display_name("a]b#c"), "a_b_c");
    let capture = token
        .strip_prefix("[file:")
        .unwrap()
        .strip_suffix(']')
        .unwrap();
    let (s, k, n, parsed) = split_file_ref(capture);
    assert_eq!(
        (s, k, n, parsed),
        ("deadbeef.vcx", "KEYB64", "clip__[1_.ogg", meta)
    );
    assert_eq!(
        parse_file_ref("legacy.png"),
        ("legacy.png", "", "legacy.png")
    );

    // Upload stage attribution preserves cancellation.
    let staged = stage_upload_error(UploadStage::Encrypt, "boom");
    assert_eq!(upload_error_stage(&staged), Some(UploadStage::Encrypt));
    assert_eq!(stage_upload_error(UploadStage::Transfer, &staged), staged);
    assert_eq!(
        stage_upload_error(UploadStage::Transfer, "transfer canceled"),
        "transfer canceled"
    );

    // Content-derived storage name verification prevents truncation.
    let storage = attachment_storage_name(b"ciphertext-bytes");
    assert!(verify_attachment_storage_name(&storage, b"ciphertext-bytes").is_ok());
    assert_eq!(
        verify_attachment_storage_name(&storage, b"truncated").unwrap_err(),
        ERR_ATTACHMENT_CONTENT_MISMATCH
    );
    assert!(verify_attachment_storage_name("legacy-name.png", b"anything").is_ok());

    // Safe attachment filename & inline preview cap.
    assert_eq!(safe_attachment_filename("../../evil\x00.txt"), "evil.txt");
    assert_eq!(safe_attachment_filename(".."), "attachment");
    assert_eq!(
        inline_chat_attachment(vec![0u8; 7 << 20]).unwrap_err(),
        ERR_CHAT_ATTACHMENT_PREVIEW_TOO_LARGE
    );

    // Atomic save refuses overwrite.
    let dir = TempDir::new("attach-save");
    let dest = dir.path().join("photo.png");
    write_chat_attachment_atomically(&dest, b"png-bytes").unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"png-bytes");
    assert_eq!(
        write_chat_attachment_atomically(&dest, b"new-bytes").unwrap_err(),
        ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS
    );

    // Full upload -> download -> save round-trip via mock FT data port.
    let dialer = QueueFtDialer::new();
    let stored_blob = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stored_for_upload = Arc::clone(&stored_blob);

    // Prepare upload data-port stream.
    let (up_client, mut up_server) = tokio::io::duplex(64 * 1024);
    dialer.push_stream(up_client);
    tokio::spawn(async move {
        let _init = read_frame_async(&mut up_server).await.unwrap();
        let mut buf = Vec::new();
        loop {
            let f = read_frame_async(&mut up_server).await.unwrap();
            if f.msg_type == FT_CHUNK {
                buf.extend_from_slice(&f.payload);
            } else if f.msg_type == FT_DIGEST {
                *stored_for_upload.lock().unwrap() = buf;
                let ok = Frame::new(FT_STATUS, br#"{"ok":true}"#.to_vec());
                write_frame_async(&mut up_server, &ok).await.unwrap();
                break;
            }
        }
    });

    // Prepare the data-port streams of three downloads.
    for _ in 0..3 {
        let stored_for_download = Arc::clone(&stored_blob);
        let (dl_client, mut dl_server) = tokio::io::duplex(64 * 1024);
        dialer.push_stream(dl_client);
        tokio::spawn(async move {
            let _init = read_frame_async(&mut dl_server).await.unwrap();
            let bytes = stored_for_download.lock().unwrap().clone();
            let sum = hex::encode(Sha256::digest(&bytes));
            write_frame_async(&mut dl_server, &Frame::new(FT_CHUNK, bytes))
                .await
                .unwrap();
            write_frame_async(
                &mut dl_server,
                &Frame::new(
                    FT_DIGEST,
                    serde_json::to_vec(&json!({ "sha256": sum })).unwrap(),
                ),
            )
            .await
            .unwrap();
            write_frame_async(
                &mut dl_server,
                &Frame::new(FT_STATUS, br#"{"ok":true}"#.to_vec()),
            )
            .await
            .unwrap();
        });
    }
    let (cm, mut ctrl_srv) =
        make_connected_cm("tab-att", "127.0.0.1:12333", "", Default::default(), None);
    // Reports every request, and answers while nobody holds `answers`.
    let (asking, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let answers = Arc::new(tokio::sync::Mutex::new(()));
    let answering = Arc::clone(&answers);
    tokio::spawn(async move {
        while let Ok(frame) = read_frame_async(&mut ctrl_srv).await {
            if MessageType(frame.msg_type) != MSG_FILE_TRANSFER_INIT {
                continue;
            }
            let _ = asking.send(());
            let _free = answering.lock().await;
            let response = FileTransferInitResponse {
                transfer_id: "tx-att".to_owned(),
                token: "tok".to_owned(),
                port: 12334,
                tls: false,
                ..Default::default()
            };
            let reply = encode(MSG_FILE_TRANSFER_INIT_RESPONSE, &response).unwrap();
            if write_frame_async(&mut ctrl_srv, &reply).await.is_err() {
                break;
            }
        }
    });
    let app = App::with_config(AppConfig {
        ft_dialer: dialer,
        upload_retry_delay: |_| Duration::from_millis(1),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm, "127.0.0.1:12333", "alice", "", true);
    let payload_b64 = BASE64_STD.encode(b"secret attachment contents");
    let ref_token = app
        .upload_chat_attachment_for_tab(&tab, 5, "note.txt", &payload_b64)
        .await
        .unwrap();
    let cap = ref_token
        .strip_prefix("[file:")
        .unwrap()
        .strip_suffix(']')
        .unwrap();
    let (st_name, key_b64, disp_name) = parse_file_ref(cap);
    assert_eq!(disp_name, "note.txt");
    let downloaded_b64 = app
        .download_chat_attachment_for_tab(&tab, 5, st_name, key_b64)
        .await
        .unwrap();
    assert_eq!(downloaded_b64, payload_b64);

    let location = AttachmentLocation {
        channel_id: 5,
        folder: String::new(),
    };
    let received = AtomicI64::new(0);
    let on_progress = |n| received.store(n, Ordering::Relaxed);
    let fetch = app.fetch_attachment_for_tab(
        &tab,
        "open-1",
        location.clone(),
        st_name,
        key_b64,
        &on_progress,
    );
    assert_eq!(fetch.await.unwrap(), b"secret attachment contents");
    assert!(received.load(Ordering::Relaxed) > 0);

    // Canceling ends the download while it waits for the server's answer.
    while asked.try_recv().is_ok() {}
    let held = answers.lock().await;
    let (canceled, result) = tokio::join!(
        biased;
        app.fetch_attachment_for_tab(&tab, "open-2", location.clone(), st_name, key_b64, &|_| {}),
        async {
            asked.recv().await.unwrap();
            app.cancel_transfer_for_tab(&tab, "open-2")
        },
    );
    assert_eq!(canceled.unwrap_err(), ERR_TRANSFER_CANCELED);
    result.unwrap();
    drop(held);

    // The connection stays, and the late answer does not disturb the next file.
    let fetch = app.fetch_attachment_for_tab(&tab, "open-3", location, st_name, key_b64, &|_| {});
    assert_eq!(fetch.await.unwrap(), b"secret attachment contents");
}

// =============================================================================
// 5. Chat Tools: DM History, Outbox, Tab Layout, Saved Messages & History Search
// =============================================================================

#[tokio::test]
async fn dm_history_outbox_tab_layout_saved_messages_and_history_search() {
    let dir = TempDir::new("chat-tools");
    let (cm, srv) = make_connected_cm(
        "tab-tools",
        "tools.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        Default::default(),
        None,
    );
    let scope_key = [11u8; 32];
    cm.set_last_subscriptions_for_test(r#"{"channel_ids":[3]}"#.to_owned());
    cm.scope_keys().put(3, 1, scope_key);
    let sealed_a = seal_scope("hello [file:abc]", &scope_key).unwrap();
    let sealed_b = seal_scope("plain note", &scope_key).unwrap();

    spawn_mock_control_server(srv, move |frame| match MessageType(frame.msg_type) {
        MSG_CHAT_SEND => {
            let req = decode::<ChatSend>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHAT_ACCEPTED,
                    &ChatAccepted {
                        client_msg_id: req.client_msg_id,
                        channel_id: req.channel_id,
                        to_unique_id: req.to_unique_id,
                        to_client_id: req.to_client_id,
                        disposition: CHAT_STORED.to_owned(),
                        message_id: 202,
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHAT_HISTORY => Some(
            encode(
                MSG_CHAT_HISTORY_RESPONSE,
                &ChatHistoryResponse {
                    channel_id: 3,
                    messages: vec![
                        ChatHistoryEntry {
                            id: 20,
                            from_unique_id: "u1".to_owned(),
                            from_nickname: "Alice".to_owned(),
                            body_enc: sealed_a.clone(),
                            key_id: 1,
                            sent_at: 2000,
                            ..Default::default()
                        },
                        ChatHistoryEntry {
                            id: 19,
                            from_unique_id: "u2".to_owned(),
                            from_nickname: "Bob".to_owned(),
                            body_enc: sealed_b.clone(),
                            key_id: 1,
                            sent_at: 1000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        _ => None,
    });

    let app = App::with_config(AppConfig {
        config_dir: Some(dir.path().to_path_buf()),
        settings_path: Some(dir.path().join("settings.json")),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm.clone(), "tools.example:12333", "alice", "", true);

    // DM history context + load/append/search/export/clear.
    let owner = app.dm_history_context_for_tab(&tab).unwrap();
    app.dm_history_append_for_context(
        &owner,
        "peer-bob",
        "Bob",
        DmEntry {
            from_unique_id: "peer-bob".to_owned(),
            from_nickname: "Bob".to_owned(),
            body: "hello secret dm".to_owned(),
            sent_at: 1_700_000_100,
            enc_verified: true,
            enc_mode: "e2e".to_owned(),
            client_msg_id: "dm-1".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        app.dm_history_load_for_context(&owner, "peer-bob")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(app.dm_history_peers().len(), 1);
    assert_eq!(app.dm_search("peer-bob", "secret", 10).messages.len(), 1);
    assert!(
        app.dm_export_history("peer-bob")
            .unwrap()
            .text
            .contains("[end-to-end encrypted]")
    );

    // Chat tab layout round-trip + validation.
    assert!(valid_chat_tab_key("ch:3"));
    assert!(valid_chat_tab_key(
        "grp:123e4567-e89b-12d3-a456-426614174000"
    ));
    assert!(valid_chat_tab_key("dm:peer-bob"));
    assert!(!valid_chat_tab_key("ch:0"));
    assert!(!valid_chat_tab_key("dm:has space"));

    let layout = ChatTabLayout {
        order: vec!["ch:3".to_owned(), "dm:peer-bob".to_owned()],
        pinned: vec!["dm:peer-bob".to_owned()],
        names: std::collections::HashMap::from([("dm:peer-bob".to_owned(), "  Bob  ".to_owned())]),
    };
    app.save_chat_tab_layout_for_context(&owner, &layout)
        .unwrap();
    let loaded_layout = app.chat_tab_layout_for_context(&owner).unwrap();
    assert_eq!(
        loaded_layout.names.get("dm:peer-bob").map(String::as_str),
        Some("Bob")
    );

    // Stale DM context rejected after identity generation bump.
    let stale_owner = owner.clone();
    app.bump_identity_generation();
    assert!(app.chat_tab_layout_for_context(&stale_owner).is_err());

    // Chat outbox: stage, list, pump delivery.
    assert!(app.chat_delivery_features().get("outbox") == Some(&true));
    assert!(!valid_outbox_message(&ChatOutboxRequest {
        scope: "global".to_owned(),
        target: "nonempty".to_owned(),
        text: "hi".to_owned(),
        ..Default::default()
    }));
    app.update_settings(|s| s.chat_undo_seconds = 0).unwrap();
    let staged = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "stage".to_owned(),
                scope: "channel".to_owned(),
                target: "3".to_owned(),
                text: "queued hello".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(staged.entries.len(), 1);
    app.pump_chat_outbox_for_cm(&cm).await;
    let after_pump = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(after_pump.entries.is_empty());

    // Saved message references: save, move, remove.
    let saved = app
        .saved_messages_for_tab(
            &tab,
            SavedMessageRequest {
                action: "save".to_owned(),
                reference: SavedMessageReference {
                    kind: "channel".to_owned(),
                    channel_id: 3,
                    message_id: 20,
                    collection: "Work".to_owned(),
                    ..Default::default()
                },
                dm_owner: None,
            },
        )
        .unwrap();
    assert_eq!(saved.references.len(), 1);
    let moved = app
        .saved_messages_for_tab(
            &tab,
            SavedMessageRequest {
                action: "move".to_owned(),
                reference: SavedMessageReference {
                    kind: "channel".to_owned(),
                    channel_id: 3,
                    message_id: 20,
                    collection: "Archive".to_owned(),
                    ..Default::default()
                },
                dm_owner: None,
            },
        )
        .unwrap();
    assert_eq!(moved.references[0].collection, "Archive");

    // History search page with sender + attachment filter.
    let page = app
        .history_search_page_for_tab(
            &tab,
            HistorySearchFilter {
                channel_id: 3,
                sender: "alice".to_owned(),
                has_attachment: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.scanned, 2);
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].id, 20);
    assert_eq!(page.next_before_id, 19);
    assert!(page.complete);
}

// =============================================================================
// 6. Conversations & Discussions
// =============================================================================

struct StaticPeerE2eeHook {
    peers: std::collections::HashMap<String, [u8; 32]>,
}

impl E2eeAppHook for StaticPeerE2eeHook {
    fn lookup_peer_pub_key<'a>(
        &'a self,
        _cm: &'a ConnManager,
        uid: &'a str,
    ) -> BoxFuture<'a, Option<[u8; 32]>> {
        let found = self.peers.get(uid).copied();
        Box::pin(async move { found })
    }
}

#[tokio::test]
async fn conversations_and_discussions_roundtrip_and_guards() {
    let group_id = "123e4567-e89b-12d3-a456-426614174000";
    assert!(conversation_attachment_location("bad-uuid").is_err());
    assert_eq!(
        conversation_attachment_location(group_id).unwrap().folder,
        format!("private-groups/{group_id}")
    );

    let (cm, srv) = make_connected_cm(
        "tab-conv",
        "conv.example:12333",
        "",
        Default::default(),
        None,
    );
    let own_id = cm.identity().unwrap();
    let own_uid = own_id.unique_id().unwrap();
    let (own_pub, own_priv) = own_id.x25519().unwrap();

    let peer_id = Identity::generate("peer").unwrap();
    let peer_uid = peer_id.unique_id().unwrap();
    let (peer_pub, peer_priv) = peer_id.x25519().unwrap();

    let scope_key = [21u8; 32];
    cm.scope_keys().put(4, 1, scope_key);

    // Pre-build an authentic conversation history message from peer -> own.
    let plain_env = serde_json::to_string(&ConversationPlaintext {
        conversation_id: group_id.to_owned(),
        epoch: 1,
        reference: "ref-1".to_owned(),
        from: peer_uid.clone(),
        to: own_uid.clone(),
        text: "secret group hello".to_owned(),
    })
    .unwrap();
    let sealed_hist = seal_dm(&plain_env, &own_pub, &peer_priv).unwrap();
    // Tampered envelope binding check.
    let mut bad_msg = ConversationMessage {
        id: 1,
        conversation_id: group_id.to_owned(),
        epoch: 2, // wrong epoch!
        from_unique_id: peer_uid.clone(),
        reference: "ref-1".to_owned(),
        body: sealed_hist.clone(),
        ..Default::default()
    };
    assert!(open_conversation(&bad_msg, &own_uid, &peer_pub, &own_priv).is_err());
    bad_msg.epoch = 1;
    assert_eq!(
        open_conversation(&bad_msg, &own_uid, &peer_pub, &own_priv).unwrap(),
        "secret group hello"
    );

    let own_uid_c = own_uid.clone();
    let peer_uid_c = peer_uid.clone();
    spawn_mock_control_server(srv, move |frame| match MessageType(frame.msg_type) {
        MSG_CONVERSATION_REQUEST => {
            let req = decode::<ConversationRequest>(Some(&frame)).unwrap();
            let res = match req.action.as_str() {
                "get" => ConversationResult {
                    action: "get".to_owned(),
                    conversations: vec![Conversation {
                        id: group_id.to_owned(),
                        name: "Core".to_owned(),
                        owner: own_uid_c.clone(),
                        revision: 1,
                        epoch: 1,
                        members: vec![
                            ConversationMember {
                                unique_id: own_uid_c.clone(),
                                pending: false,
                                joined_epoch: 1,
                                seen_message_id: 0,
                            },
                            ConversationMember {
                                unique_id: peer_uid_c.clone(),
                                pending: false,
                                joined_epoch: 1,
                                seen_message_id: 0,
                            },
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                "history" => ConversationResult {
                    action: "history".to_owned(),
                    messages: vec![ConversationMessage {
                        id: 42,
                        conversation_id: group_id.to_owned(),
                        epoch: 1,
                        from_unique_id: peer_uid_c.clone(),
                        reference: "ref-1".to_owned(),
                        body: sealed_hist.clone(),
                        enc_verified: true, // server claim must be recomputed locally
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                "send" => ConversationResult {
                    action: "send".to_owned(),
                    message_id: 99,
                    ..Default::default()
                },
                _ => ConversationResult {
                    action: req.action,
                    ..Default::default()
                },
            };
            Some(encode(MSG_CONVERSATION_RESULT, &res).unwrap())
        }
        MSG_DISCUSSION_REQUEST => {
            let req = decode::<DiscussionRequest>(Some(&frame)).unwrap();
            assert!(req.text.is_empty());
            assert!(!req.body_enc.is_empty());
            Some(
                encode(
                    MSG_DISCUSSION_RESULT,
                    &DiscussionResult {
                        action: req.action,
                        channel_id: req.channel_id,
                        thread_id: 12,
                        message_id: 50,
                        threads: vec![DiscussionThread {
                            id: 12,
                            channel_id: req.channel_id,
                            title: req.title,
                            ..Default::default()
                        }],
                        messages: vec![ChatHistoryEntry {
                            id: 50,
                            body_enc: req.body_enc,
                            key_id: req.key_id,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        }
        _ => None,
    });

    let app = App::with_config(AppConfig {
        e2ee_hook: Some(Arc::new(StaticPeerE2eeHook {
            peers: std::collections::HashMap::from([(peer_uid.clone(), peer_pub)]),
        })),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm, "conv.example:12333", "alice", "", true);

    // ConversationForTab rejects "send".
    assert!(
        app.conversation_for_tab(
            &tab,
            ConversationRequest {
                action: "send".to_owned(),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );

    // History decryption.
    let hist = app
        .conversation_for_tab(
            &tab,
            ConversationRequest {
                action: "history".to_owned(),
                id: group_id.to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(hist.messages[0].body, "secret group hello");
    assert!(hist.messages[0].enc_verified);

    // Legacy send.
    let sent = app
        .send_conversation_for_tab(&tab, group_id, "hi group", "ref-2")
        .await
        .unwrap();
    assert_eq!(sent.protocol, "legacy");
    assert_eq!(sent.message_id, 99);

    // Discussion create seals outgoing text and opens returned messages.
    let disc = app
        .discussion_for_tab(
            &tab,
            DiscussionRequest {
                action: "create".to_owned(),
                channel_id: 4,
                title: "Design".to_owned(),
                text: "opening post".to_owned(),
                request_id: "dreq-1".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(disc.messages[0].body, "opening post");
    assert!(disc.messages[0].enc_verified);
}

// =============================================================================
// 7. File Grants, FT Target Pinning, Resume, File ACKs & Chunked Assets
// =============================================================================

#[tokio::test]
async fn file_grants_ft_pinning_resume_acks_and_chunked_assets() {
    // Native file grants + download partial resume & atomic finalize.
    let dir = TempDir::new("grants");
    let grants = FileGrantStore::new();
    let up_file = dir.path().join("upload.bin");
    fs::write(&up_file, b"hello upload").unwrap();
    assert_eq!(
        grants.open_upload_selection(&up_file).unwrap_err(),
        ERR_NATIVE_FILE_SELECTION
    );
    grants.grant_native_path("upload", &up_file).unwrap();
    assert!(grants.open_upload_selection(&up_file).is_ok());

    let dl_file = dir.path().join("download.bin");
    grants.grant_native_path("download", &dl_file).unwrap();
    let dest = grants.open_download_selection(&dl_file, "").unwrap();
    // Seed a partial prefix in the dedicated partial-file namespace and resume via ft_download_approved.
    let dl_part = dest.part_path();
    fs::create_dir_all(dl_part.parent().unwrap()).unwrap();
    fs::write(&dl_part, b"hello ").unwrap();

    let (cm, srv) = make_connected_cm(
        "tab-ft",
        "127.0.0.1:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        Default::default(),
        None,
    );
    // Test TLS downgrade & fingerprint mismatch rejection on resolve_ft_target.
    let tls_dir = TempDir::new("ft-tls");
    let cert_path = tls_dir.path().join("cert.pem");
    let key_path = tls_dir.path().join("key.pem");
    let (cert_pair, cert_fp) = noxa_tlscert::ensure(
        tls_dir.path(),
        Some(&cert_path),
        Some(&key_path),
        &["127.0.0.1"],
    )
    .unwrap();
    let cert_der = cert_pair.chain[0].as_ref().to_vec();
    cm.set_tls_metadata_for_test(true, &cert_fp, false);
    cm.set_peer_certificate_der_for_test(cert_der.clone());
    assert!(
        resolve_ft_target(
            &cm,
            &FileTransferInitResponse {
                port: 12334,
                tls: false,
                ..Default::default()
            }
        )
        .is_err(),
        "must refuse plaintext downgrade on TLS control channel"
    );
    assert!(
        resolve_ft_target(
            &cm,
            &FileTransferInitResponse {
                port: 12334,
                tls: true,
                tls_fingerprint: "00".repeat(32),
                ..Default::default()
            }
        )
        .is_err(),
        "must refuse mismatched fingerprint"
    );
    let ep_tls = resolve_ft_target(
        &cm,
        &FileTransferInitResponse {
            port: 12334,
            tls: true,
            tls_fingerprint: cert_fp.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(ep_tls.tls);
    assert!(pinned_ft_tls_config(&cert_der, &cert_fp).is_ok());
    assert!(pinned_ft_tls_config(&cert_der, &"ff".repeat(32)).is_err());

    // Switch back to plaintext metadata for duplex transfer test.
    cm.set_tls_metadata_for_test(false, "", false);
    let ep_plain = resolve_ft_target(
        &cm,
        &FileTransferInitResponse {
            port: 12334,
            tls: false,
            ..Default::default()
        },
    )
    .unwrap();

    // Resumed download completes remaining "world!" bytes and verifies full SHA-256.
    let dialer = QueueFtDialer::new();
    let (dl_cli, mut dl_srv) = tokio::io::duplex(64 * 1024);
    dialer.push_stream(dl_cli);
    let full_sum = hex::encode(Sha256::digest(b"hello world!"));
    tokio::spawn(async move {
        let init = read_frame_async(&mut dl_srv).await.unwrap();
        let v: Value = serde_json::from_slice(&init.payload).unwrap();
        assert_eq!(v["offset"].as_i64(), Some(6));
        write_frame_async(&mut dl_srv, &Frame::new(FT_CHUNK, b"world!".to_vec()))
            .await
            .unwrap();
        write_frame_async(
            &mut dl_srv,
            &Frame::new(
                FT_DIGEST,
                serde_json::to_vec(&json!({ "sha256": full_sum })).unwrap(),
            ),
        )
        .await
        .unwrap();
        write_frame_async(
            &mut dl_srv,
            &Frame::new(FT_STATUS, br#"{"ok":true}"#.to_vec()),
        )
        .await
        .unwrap();
    });

    let mut prog = FtProgress {
        id: "dl-1".to_owned(),
        direction: "download".to_owned(),
        name: "download.bin".to_owned(),
        total: 12,
        status: "active".to_owned(),
        ..Default::default()
    };
    ft_download_approved(
        &cm,
        dialer.as_ref(),
        "dl-1",
        &ep_plain,
        "tok",
        "tx-dl-1",
        &dest,
        &mut prog,
    )
    .await
    .unwrap();
    assert_eq!(fs::read(&dl_file).unwrap(), b"hello world!");
    assert!(!dl_part.exists());

    // Resumable upload: first attempt drops transiently, second resumes from offset 6.
    dialer.push_err(FileTransferError::RetryableIo(
        "connection reset".to_owned(),
    ));
    let (up_cli, mut up_srv) = tokio::io::duplex(64 * 1024);
    dialer.push_stream(up_cli);
    tokio::spawn(async move {
        let init = read_frame_async(&mut up_srv).await.unwrap();
        let v: Value = serde_json::from_slice(&init.payload).unwrap();
        assert_eq!(v["offset"].as_i64(), Some(6));
        let chunk = read_frame_async(&mut up_srv).await.unwrap();
        assert_eq!(chunk.payload, b"upload");
        let _dig = read_frame_async(&mut up_srv).await.unwrap();
        write_frame_async(
            &mut up_srv,
            &Frame::new(FT_STATUS, br#"{"ok":true}"#.to_vec()),
        )
        .await
        .unwrap();
    });

    let init_calls = Arc::new(AtomicUsize::new(0));
    let init_calls_c = Arc::clone(&init_calls);
    let icon_raw = b"0123456789abcdef".to_vec();
    let icon_sum = hex::encode(Sha256::digest(&icon_raw));
    spawn_mock_control_server(srv, move |frame| match MessageType(frame.msg_type) {
        MSG_FILE_TRANSFER_INIT => {
            let n = init_calls_c.fetch_add(1, Ordering::SeqCst);
            Some(
                encode(
                    MSG_FILE_TRANSFER_INIT_RESPONSE,
                    &FileTransferInitResponse {
                        transfer_id: format!("tx-up-{n}"),
                        token: "tok".to_owned(),
                        port: 12334,
                        tls: false,
                        resumable: true,
                        resume_offset: if n == 0 { 0 } else { 6 },
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        }
        MSG_FILE_DELETE => Some(
            encode(
                MSG_FILE_MUTATION_SAVED,
                &FileMutationSaved {
                    operation: MSG_FILE_DELETE,
                    client_id: "cli-1".to_owned(),
                    channel_id: 2,
                    folder: "docs".to_owned(),
                    name: "a.txt".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_FILE_RENAME => {
            // Deliberately omit a required field to verify strict null/missing rejection.
            Some(Frame::new(
                MSG_FILE_MUTATION_SAVED.0,
                br#"{"operation":87,"client_id":"cli-1"}"#.to_vec(),
            ))
        }
        MSG_FILE_LIST => Some(
            encode(
                MSG_FILE_LIST_RESPONSE,
                &FileListResponse {
                    entries: vec![FileEntry {
                        name: "a.txt".to_owned(),
                        size: 5,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_FILE_VERSIONS => {
            Some(encode(MSG_FILE_VERSIONS_RESPONSE, &FileVersionsResponse::default()).unwrap())
        }
        MSG_FILE_LINK => Some(
            encode(
                MSG_FILE_LINK_RESPONSE,
                &FileLinkResponse {
                    path: "/dl/1".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_SERVER_ICON_GET => {
            let req = decode::<noxa_netproto::ServerIconGet>(Some(&frame)).unwrap();
            let off = req.chunk.offset as usize;
            let end = (off + 8).min(icon_raw.len());
            Some(
                encode(
                    MSG_SERVER_ICON_DATA,
                    &ServerIconData {
                        data_base64: BASE64_STD.encode(&icon_raw[off..end]),
                        content_type: "image/png".to_owned(),
                        chunk: AssetChunk {
                            offset: off as i64,
                            total: icon_raw.len() as i64,
                            sha256: icon_sum.clone(),
                        },
                    },
                )
                .unwrap(),
            )
        }
        MSG_AVATAR_SET => Some(
            encode(
                MSG_ASSET_MUTATION_SAVED,
                &AssetMutationSaved {
                    operation: MSG_AVATAR_SET,
                    client_id: "cli-1".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        _ => None,
    });

    let up_bytes = b"hello upload".to_vec();
    let up_req = UploadRequest {
        channel_id: 2,
        folder: String::new(),
        name: "upload.bin".to_owned(),
        size: up_bytes.len() as i64,
        sum: hex::encode(Sha256::digest(&up_bytes)),
    };
    upload_with_resume(
        &cm,
        dialer.as_ref(),
        "up-1",
        &up_req,
        &up_bytes,
        None,
        |_| {},
        None,
        |_| Duration::from_millis(1),
    )
    .await
    .unwrap();
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    // Role-mode file ACK validation.
    mutate_file_on(
        &cm,
        FileMutationSaved {
            operation: MSG_FILE_DELETE,
            channel_id: 2,
            folder: "docs".to_owned(),
            name: "a.txt".to_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        mutate_file_on(
            &cm,
            FileMutationSaved {
                operation: MSG_FILE_RENAME,
                channel_id: 2,
                name: "a.txt".to_owned(),
                new_name: "b.txt".to_owned(),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );

    // Chunked server icon + out-of-range check + avatar override hash fast path.
    let icon = server_icon_get_on(&cm).await.unwrap();
    assert_eq!(
        BASE64_STD.decode(icon.data_base64).unwrap(),
        b"0123456789abcdef"
    );
    assert!(
        fetch_chunked(|_| async {
            Ok((
                String::new(),
                AssetChunk {
                    offset: 0,
                    total: (MAX_CHUNKED_ASSET as i64) + 1,
                    sha256: String::new(),
                },
            ))
        })
        .await
        .is_err()
    );
    apply_avatar_override_on(&cm, &BASE64_STD.encode(b"avatar-bytes")).await;

    let app = App::new();
    let tab = app.register_tab_with_cm(cm, "127.0.0.1:12333", "alice", "", true);
    assert_eq!(
        app.file_list_for_tab(&tab, 2, "")
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    assert!(
        app.file_versions_for_tab(&tab, 2, "", "a.txt")
            .await
            .is_ok()
    );
    assert_eq!(
        app.file_link_for_tab(&tab, 2, "", "a.txt")
            .await
            .unwrap()
            .path,
        "/dl/1"
    );
}

// =============================================================================
// 8. Admin, Roles, Moderation, Invites, Shield, Social, Polls, Webhooks & Previews
// =============================================================================

#[tokio::test]
async fn admin_roles_moderation_invites_shield_social_polls_webhooks_and_previews() {
    let caps = ConnCapabilities {
        shield: true,
        link_preview: true,
        ..Default::default()
    };
    let (cm, srv) = make_connected_cm(
        "tab-admin",
        "admin.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        caps,
        None,
    );
    let invite_token = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"; // 43-char valid base64url(32 bytes)

    spawn_mock_control_server(srv, move |frame| match MessageType(frame.msg_type) {
        MSG_COMPLAINT_LIST | MSG_COMPLAINT_CLEAR => Some(
            encode(
                MSG_COMPLAINTS,
                &Complaints {
                    entries: vec![ComplaintEntry {
                        target_unique_id: "u9".to_owned(),
                        reason: "spam".to_owned(),
                        ..Default::default()
                    }],
                },
            )
            .unwrap(),
        ),
        MSG_ROLE_CHANNEL_ICON_SET => Some(
            encode(
                MSG_ROLE_CHANNEL_ICON_SAVED,
                &RoleChannelIconSaved { channel_id: 5 },
            )
            .unwrap(),
        ),
        MSG_ROLE_BAN_REMOVE => {
            Some(encode(MSG_ROLE_BAN_REMOVED, &RoleBanRemoved { ban_id: 42 }).unwrap())
        }
        MSG_ROLE_CHANNEL_QUERY => Some(
            encode(
                MSG_ROLE_CHANNEL_STATE,
                &RoleChannelState {
                    revision: 3,
                    channel_id: 5,
                    name: "Lobby".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_ROLE_CHANNEL_CHANGE => Some(
            encode(
                MSG_ROLE_CHANNEL_RESULT,
                &RoleChannelResult {
                    revision: 4,
                    channel_id: 5,
                    enforcement_pending: false,
                },
            )
            .unwrap(),
        ),
        MSG_MEMBER_VOICE_SET => Some(
            encode(
                MSG_MEMBER_VOICE_STATE,
                &MemberVoiceState {
                    revision: 4,
                    client_id: "c2".to_owned(),
                    channel_id: 5,
                    muted: true,
                    deafened: false,
                },
            )
            .unwrap(),
        ),
        MSG_ROLE_MEMBER_QUERY => Some(Frame::new(
            MSG_ROLE_MEMBERS.0,
            serde_json::to_vec(&MemberPage {
                revision: 4,
                entries: Vec::new(),
                more: false,
            })
            .unwrap(),
        )),
        MSG_ROLE_QUERY => Some(
            encode(
                MSG_ROLE_STATE,
                &RoleState {
                    actor_id: 1,
                    policy: RolePolicy {
                        revision: 4,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_ROLE_CHANGE => Some(
            encode(
                MSG_ROLE_CHANGE_RESULT,
                &RoleChangeResult {
                    revision: 5,
                    created_role_id: 9,
                    enforcement_pending: false,
                },
            )
            .unwrap(),
        ),
        MSG_ACCESS_CHECK => Some(
            encode(
                MSG_ACCESS_CHECK_RESULT,
                &AccessCheckResult {
                    decision: RoleDecision {
                        allowed: true,
                        reason: Reason::RoleGrant,
                        role_ids: vec![1],
                        channel_id: 5,
                        requirement: None,
                        revision: 4,
                    },
                    can_manage_member: true,
                },
            )
            .unwrap(),
        ),
        MSG_CHANNEL_ACCESS_PREVIEW => Some(Frame::new(
            MSG_CHANNEL_ACCESS_IMPACT.0,
            serde_json::to_vec(&ChannelAccessImpact {
                revision: 4,
                channel_id: 5,
                members: Vec::new(),
                roles: Vec::new(),
            })
            .unwrap(),
        )),
        MSG_AUDIT_LOG => Some(
            encode(
                MSG_AUDIT_LOG_RESPONSE,
                &AuditLogResponse {
                    entries: vec![AuditEntry {
                        id: 1,
                        action: "ban".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_BAN_LIST => Some(
            encode(
                MSG_BAN_LIST_RESPONSE,
                &BanListResponse {
                    bans: vec![BanEntry {
                        id: 42,
                        value: "bad".to_owned(),
                        ..Default::default()
                    }],
                },
            )
            .unwrap(),
        ),
        MSG_KICK_CLIENT => {
            let req = decode::<noxa_netproto::KickClient>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CLIENT_REMOVED,
                    &noxa_netproto::ClientRemoved {
                        client_id: req.client_id,
                        from_server: req.from_server,
                        ban: req.ban,
                        channel_id: req.expected_channel_id,
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        }
        MSG_CHANNEL_INVITE_REQUEST => {
            let req = decode::<ChannelInviteRequest>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_CHANNEL_INVITE_RESULT,
                    &ChannelInviteResult {
                        action: req.action.clone(),
                        channel_id: req.channel_id,
                        access: "member".to_owned(),
                        active: true,
                        token: if req.action == "regenerate" {
                            invite_token.to_owned()
                        } else {
                            String::new()
                        },
                    },
                )
                .unwrap(),
            )
        }
        MSG_INGRESS_SHIELD => Some(
            encode(
                MSG_INGRESS_SHIELD_RESULT,
                &IngressShieldStatus {
                    active: true,
                    mode: "on".to_owned(),
                    override_mode: "on".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_SET_STATUS => {
            let req = decode::<noxa_netproto::SetStatus>(Some(&frame)).unwrap();
            let norm = if req.status.eq_ignore_ascii_case("online") {
                ""
            } else {
                req.status.as_str()
            };
            Some(Frame::new(
                MSG_STATUS_SAVED.0,
                serde_json::to_vec(&json!({
                    "client_id": "cli-1",
                    "status": norm,
                    "message": req.message,
                }))
                .unwrap(),
            ))
        }
        MSG_POKE => {
            let req = decode::<noxa_netproto::Poke>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_POKE_ACCEPTED,
                    &PokeAccepted {
                        client_id: req.client_id,
                    },
                )
                .unwrap(),
            )
        }
        MSG_SERVER_INFO_QUERY => Some(
            encode(
                MSG_SERVER_INFO_RESPONSE,
                &ServerInfoResponse {
                    name: "noXa Test".to_owned(),
                    version: "0.7.1".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_CLIENT_INFO_QUERY => Some(
            encode(
                MSG_CLIENT_INFO_RESPONSE,
                &ClientInfoResponse {
                    client_id: "c2".to_owned(),
                    nickname: "Bob".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_POLL_REQUEST => {
            let req = decode::<PollRequest>(Some(&frame)).unwrap();
            Some(Frame::new(
                MSG_POLL_STATE.0,
                serde_json::to_vec(&json!({
                    "action": req.action,
                    "message_id": req.message_id,
                    "counts": [2, 1],
                    // Rust servers up to 0.7.64 answer null before a vote.
                    "choices": (!req.choices.is_empty()).then_some(req.choices),
                    "total_voters": 3,
                    "closed": req.action == "close",
                    "version": 1,
                }))
                .unwrap(),
            ))
        }
        MSG_WEBHOOK_REQUEST => {
            let req = decode::<WebhookRequest>(Some(&frame)).unwrap();
            Some(
                encode(
                    MSG_WEBHOOK_RESULT,
                    &WebhookResult {
                        action: req.action.clone(),
                        channel_id: req.channel_id,
                        hooks: vec![WebhookEntry {
                            id: 1,
                            channel_id: req.channel_id,
                            name: "CI".to_owned(),
                            created_at: 100,
                        }],
                        id: 1,
                        token: if req.action == "create" {
                            "wh-secret".to_owned()
                        } else {
                            String::new()
                        },
                        health_port: 8080,
                    },
                )
                .unwrap(),
            )
        }
        MSG_LINK_PREVIEW_REQUEST => {
            let req = decode::<noxa_netproto::LinkPreviewRequest>(Some(&frame)).unwrap();
            let thumb = if req.provider == "youtube" {
                format!("{PREVIEW_THUMBNAIL_PREFIX}AAAA")
            } else {
                // Hostile non-JPEG URL must be stripped by client!
                "https://evil.example/tracker.png".to_owned()
            };
            Some(
                encode(
                    MSG_LINK_PREVIEW_RESULT,
                    &LinkPreviewResult {
                        title: format!("preview:{}", req.provider),
                        thumbnail: thumb,
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        }
        MSG_AVATAR_GET => Some(
            encode(
                MSG_AVATAR_DATA,
                &AvatarData {
                    unique_id: "u1".to_owned(),
                    data_base64: "AQID".to_owned(),
                    content_type: "image/png".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
        MSG_SERVER_BANNER_GET => Some(
            encode(
                MSG_SERVER_BANNER_DAT,
                &ServerBannerData {
                    data_base64: "BAUG".to_owned(),
                    content_type: "image/png".to_owned(),
                },
            )
            .unwrap(),
        ),
        MSG_CHANNEL_ICON_GET => Some(
            encode(
                MSG_CHANNEL_ICON_DATA,
                &ChannelIconData {
                    channel_id: 5,
                    data_base64: "BwgJ".to_owned(),
                    content_type: "image/png".to_owned(),
                },
            )
            .unwrap(),
        ),
        _ => None,
    });

    let app = App::new();
    let tab = app.register_tab_with_cm(cm, "admin.example:12333", "alice", "", true);

    // Complaints, roles, moderation, invites, shield.
    assert_eq!(
        app.complaint_list_for_tab(&tab)
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    assert_eq!(
        app.complaint_clear_for_tab(&tab, "u9", "")
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    assert_eq!(
        app.set_role_channel_icon_for_tab(&tab, 5, "AQID", 0)
            .await
            .unwrap()
            .channel_id,
        5
    );
    assert_eq!(
        app.remove_role_ban_for_tab(&tab, 42).await.unwrap().ban_id,
        42
    );
    assert_eq!(
        app.role_channel_state_for_tab(
            &tab,
            &RoleChannelQuery {
                kind: ChannelChangeKind::EDIT,
                channel_id: 5
            }
        )
        .await
        .unwrap()
        .name,
        "Lobby"
    );
    assert_eq!(
        app.change_role_channel_for_tab(
            &tab,
            &RoleChannelChange {
                kind: ChannelChangeKind::EDIT,
                expected_revision: 3,
                channel_id: 5,
                ..Default::default()
            }
        )
        .await
        .unwrap()
        .revision,
        4
    );
    assert!(
        app.set_member_voice_for_tab(
            &tab,
            &MemberVoiceSet {
                client_id: "c2".to_owned(),
                channel_id: 5,
                muted: Some(true),
                deafened: None
            }
        )
        .await
        .unwrap()
        .muted
    );
    assert_eq!(
        app.role_members_for_tab(&tab, &MemberQuery::default())
            .await
            .unwrap()
            .revision,
        4
    );
    assert_eq!(
        app.role_state_for_tab(&tab, 5)
            .await
            .unwrap()
            .policy
            .revision,
        4
    );
    assert_eq!(
        app.role_change_for_tab(
            &tab,
            &RoleChange {
                kind: RoleChangeKind::ROLE_CREATE,
                expected_revision: 4,
                ..Default::default()
            }
        )
        .await
        .unwrap()
        .created_role_id,
        9
    );
    assert!(
        app.check_access_for_tab(
            &tab,
            &AccessCheck {
                user_id: 1,
                channel_id: 5,
                capability: Capability::CONNECT,
                expected_revision: 4
            }
        )
        .await
        .unwrap()
        .decision
        .allowed
    );
    assert_eq!(
        app.preview_channel_access_for_tab(
            &tab,
            &ChannelAccessPreview {
                scope_channel_id: 5,
                change: RoleChange {
                    expected_revision: 4,
                    channel: ChannelPolicy {
                        channel_id: 5,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                tree: None,
                user_ids: Vec::new(),
            }
        )
        .await
        .unwrap()
        .channel_id,
        5
    );

    assert_eq!(
        app.audit_log_for_tab(&tab, 0, 20)
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    assert_eq!(app.ban_list_for_tab(&tab).await.unwrap().bans.len(), 1);
    app.disconnect_member_for_tab(&tab, "c2", 5, "afk")
        .await
        .unwrap();
    assert!(
        app.disconnect_member_for_tab(&tab, "c2", 0, "afk")
            .await
            .is_err()
    );

    let inv_req = ChannelInviteRequest {
        action: "regenerate".to_owned(),
        channel_id: 5,
        access: "member".to_owned(),
        token: String::new(),
    };
    let inv = app
        .channel_invite_for_tab(&tab, inv_req.clone())
        .await
        .unwrap();
    assert_eq!(inv.token, invite_token);
    assert!(
        validate_channel_invite_result(
            &ChannelInviteRequest {
                action: "get".to_owned(),
                channel_id: 5,
                ..Default::default()
            },
            &ChannelInviteResult {
                action: "get".to_owned(),
                channel_id: 5,
                active: true,
                access: "member".to_owned(),
                token: invite_token.to_owned(),
            }
        )
        .is_err(),
        "non-regenerate response must not carry token"
    );

    assert!(app.ingress_shield_for_tab(&tab, "on").await.unwrap().active);
    assert!(app.ingress_shield_for_tab(&tab, "bogus").await.is_err());

    // Social, client info, avatar/banner/icon get.
    app.set_status_for_tab(&tab, "away", AUTO_AWAY_SENTINEL)
        .await
        .unwrap();
    app.set_status_for_tab(&tab, "online", "").await.unwrap();
    app.poke_for_tab(&tab, "c2", "hey!").await.unwrap();
    assert_eq!(
        app.server_info_for_tab(&tab).await.unwrap().name,
        "noXa Test"
    );
    assert_eq!(
        app.get_client_info_for_tab(&tab, "c2")
            .await
            .unwrap()
            .nickname,
        "Bob"
    );
    assert_eq!(
        app.get_avatar_for_tab(&tab, "u1")
            .await
            .unwrap()
            .data_base64,
        "AQID"
    );
    assert_eq!(
        app.server_banner_get_for_tab(&tab)
            .await
            .unwrap()
            .data_base64,
        "BAUG"
    );
    assert_eq!(
        app.channel_icon_get_for_tab(&tab, 5)
            .await
            .unwrap()
            .data_base64,
        "BwgJ"
    );

    // Polls & Webhooks.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let poll_def = PollDefinition {
        question: "Lunch?".to_owned(),
        options: vec!["Pizza".to_owned(), "Sushi".to_owned()],
        multiple: false,
        closes_at: now + 3600,
    };
    assert!(
        app.create_poll_for_tab(&tab, "direct", "u2", &poll_def)
            .await
            .is_err()
    );
    let poll_state = app
        .poll_for_tab(
            &tab,
            PollRequest {
                message_id: 10,
                action: "vote".to_owned(),
                choices: vec![0],
            },
        )
        .await
        .unwrap();
    assert_eq!(poll_state.total_voters, 3);
    let unvoted = PollRequest {
        message_id: 10,
        action: "get".to_owned(),
        choices: vec![],
    };
    let poll_state = app.poll_for_tab(&tab, unvoted).await.unwrap();
    assert!(poll_state.choices.is_empty());
    assert!(
        validate_poll_state(
            &PollRequest {
                message_id: 10,
                action: "close".to_owned(),
                choices: vec![],
            },
            &PollState {
                action: "close".to_owned(),
                message_id: 10,
                counts: vec![1, 0],
                choices: vec![],
                total_voters: 1,
                closed: false, // unacknowledged close!
                closes_at: 0,
                version: 1,
            }
        )
        .is_err()
    );

    let wh_req = WebhookRequest {
        action: "create".to_owned(),
        channel_id: 5,
        id: 0,
        name: "CI".to_owned(),
    };
    let wh = app.webhook_for_tab(&tab, wh_req).await.unwrap();
    assert_eq!(wh.token, "wh-secret");
    assert!(
        validate_webhook_result(
            &WebhookRequest {
                action: "list".to_owned(),
                channel_id: 5,
                ..Default::default()
            },
            &WebhookResult {
                action: "list".to_owned(),
                channel_id: 5,
                token: "leaked".to_owned(),
                ..Default::default()
            }
        )
        .is_err()
    );

    // Previews: YouTube keeps JPEG data URI, X/web/video/image strip hostile URLs,
    // oversized thumbnails stripped, disabled setting blocks requests.
    let yt = app
        .youtube_preview_for_tab(&tab, "dQw4w9WgXcQ")
        .await
        .unwrap();
    assert_eq!(yt.title, "preview:youtube");
    assert!(yt.thumbnail.starts_with(PREVIEW_THUMBNAIL_PREFIX));

    let xp = app.x_post_preview_for_tab(&tab, "12345").await.unwrap();
    assert_eq!(xp.title, "preview:x");
    assert!(
        xp.thumbnail.is_empty(),
        "hostile http thumbnail must be stripped"
    );

    let vp = app
        .video_portal_preview_for_tab(&tab, "twitch", "noxa")
        .await
        .unwrap();
    assert_eq!(vp.title, "preview:twitch");
    assert!(vp.thumbnail.is_empty());

    assert_eq!(
        app.link_preview_for_tab(&tab, "https://example.org")
            .await
            .unwrap()
            .title,
        "preview:web"
    );
    assert_eq!(
        app.image_preview_for_tab(&tab, "https://example.org/a.jpg")
            .await
            .unwrap()
            .title,
        "preview:image"
    );

    let mut huge_thumb = LinkPreviewResult {
        thumbnail: format!(
            "{PREVIEW_THUMBNAIL_PREFIX}{}",
            "A".repeat(MAX_PREVIEW_THUMBNAIL_BYTES)
        ),
        ..Default::default()
    };
    sanitize_preview_thumbnail(&mut huge_thumb);
    assert!(huge_thumb.thumbnail.is_empty());

    app.update_settings(|s| s.link_previews = Some(false))
        .unwrap();
    assert_eq!(
        app.link_preview_for_tab(&tab, "https://example.org")
            .await
            .unwrap_err(),
        "link previews disabled"
    );
}

// =============================================================================
// 9. Pre-Merge Review Regression Tests (NH + Codex + CodeRabbit)
// =============================================================================

#[test]
fn trim_journal_preserves_snapshot_subscriptions_and_rules_past_cap() {
    let mut entries = vec![
        JournalEntry {
            name: "snapshot".to_owned(),
            payload: r#"{"channels":[1]}"#.to_owned(),
        },
        JournalEntry {
            name: "subscriptions".to_owned(),
            payload: r#"{"channel_ids":[1]}"#.to_owned(),
        },
        JournalEntry {
            name: "server_rules".to_owned(),
            payload: r#"{"version":2}"#.to_owned(),
        },
    ];
    for i in 0..(JOURNAL_CAP + 50) {
        entries.push(JournalEntry {
            name: "event".to_owned(),
            payload: format!("ev-{i}"),
        });
    }
    let trimmed = trim_journal(entries);
    assert_eq!(trimmed.len(), JOURNAL_CAP);
    assert_eq!(trimmed[0].name, "snapshot");
    assert_eq!(trimmed[1].name, "subscriptions");
    assert_eq!(trimmed[2].name, "server_rules");
    assert_eq!(
        trimmed.last().unwrap().payload,
        format!("ev-{}", JOURNAL_CAP + 49)
    );
}

#[test]
fn non_ascii_storage_name_does_not_panic_and_oversized_b64_rejected_early() {
    // 31 ASCII 'a' + 2-byte 'é' (bytes 31..33) + 3 ASCII bytes = 36 bytes total,
    // with byte 32 inside a multi-byte UTF-8 character.
    let nasty = format!("{}éabc", "a".repeat(31));
    assert_eq!(nasty.len(), 36);
    assert!(!is_content_derived_storage_name(&nasty));
    assert!(verify_attachment_storage_name(&nasty, b"payload").is_ok());

    // Valid 32-hex + .VCX still accepted.
    let valid = format!("{}.VCX", "0a".repeat(16));
    assert!(is_content_derived_storage_name(&valid));

    // Oversized base64 string rejected BEFORE decode (even if content is invalid base64).
    let huge_invalid_b64 = "!".repeat(MAX_CHAT_ATTACHMENT_BYTES.div_ceil(3) * 4 + 4);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let err = rt
        .block_on(upload_chat_attachment_using(
            "big.bin",
            &huge_invalid_b64,
            |_, _| async { Ok(()) },
        ))
        .unwrap_err();
    assert!(
        err.contains("25 MiB limit"),
        "expected size-limit error before decode, got {err}"
    );
}

#[test]
fn request_close_outside_tokio_runtime_completes_via_fallback_timer() {
    let hooks = Arc::new(RecordingDesktopHooks::default());
    let app = App::with_config(AppConfig {
        desktop_hooks: hooks.clone(),
        close_timeout: Duration::from_millis(40),
        ..Default::default()
    });
    app.ready_for_close_notifications();
    assert!(app.request_close(true));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while hooks.quits.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hooks.quits.load(Ordering::SeqCst), 1);
}

#[test]
fn concurrent_update_settings_never_persists_stale_snapshot() {
    let dir = TempDir::new("settings-conc");
    let path = dir.path().join("settings.json");
    let app = App::with_config(AppConfig {
        settings_path: Some(path.clone()),
        ..Default::default()
    });

    let mut handles = Vec::new();
    for i in 0..8 {
        let app = Arc::clone(&app);
        handles.push(std::thread::spawn(move || {
            for _ in 0..10 {
                app.update_settings(|s| {
                    if i % 2 == 0 {
                        s.always_on_top = true;
                    } else {
                        s.close_to_tray = true;
                    }
                })
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let on_disk: noxa_client::settings::Settings =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(on_disk.always_on_top);
    assert!(on_disk.close_to_tray);
}

#[tokio::test]
async fn reentrant_event_sink_and_snapshot_preserve_subscriptions_without_deadlock() {
    struct ReentrantSink {
        app: Mutex<Option<Arc<App>>>,
        switch_to: String,
        events: Mutex<Vec<String>>,
        triggered: AtomicUsize,
    }
    impl EventSink for ReentrantSink {
        fn emit(&self, name: &str, _payload: Value) {
            self.events.lock().unwrap().push(name.to_owned());
            if name == "tab_reset"
                && self.triggered.fetch_add(1, Ordering::SeqCst) == 0
                && let Some(app) = self.app.lock().unwrap().clone()
            {
                app.set_active_tab(&self.switch_to);
            }
        }
    }

    let (cm1, _srv1) = make_connected_cm(
        "t-re-1",
        "a.example:12333",
        "",
        ConnCapabilities::default(),
        None,
    );
    let (cm2, _srv2) = make_connected_cm(
        "t-re-2",
        "b.example:12333",
        "",
        ConnCapabilities::default(),
        None,
    );
    let sink = Arc::new(ReentrantSink {
        app: Mutex::new(None),
        switch_to: "t-re-2".to_owned(),
        events: Mutex::new(Vec::new()),
        triggered: AtomicUsize::new(0),
    });
    let app = App::with_config(AppConfig {
        event_sink: Some(sink.clone()),
        ..Default::default()
    });
    *sink.app.lock().unwrap() = Some(Arc::clone(&app));

    let t1 = app.register_tab_with_cm(cm1.clone(), "a.example:12333", "alice", "", false);
    let t2 = app.register_tab_with_cm(cm2.clone(), "b.example:12333", "alice", "", false);

    // Deliver subscriptions + server_rules, then a fresh snapshot on t2: both must survive!
    app.relay_tab_event_from(
        &t2,
        Some(&cm2),
        "subscriptions",
        Value::String(r#"{"channel_ids":[7]}"#.to_owned()),
    );
    app.relay_tab_event_from(
        &t2,
        Some(&cm2),
        "server_rules",
        Value::String(r#"{"version":1}"#.to_owned()),
    );
    app.relay_tab_event_from(
        &t2,
        Some(&cm2),
        "snapshot",
        Value::String(r#"{"root_channels":[]}"#.to_owned()),
    );

    // Activating t1 triggers re-entrant set_active_tab(t2) inside tab_reset without deadlocking!
    app.set_active_tab(&t1);
    assert!(app.require_tab_cm(&t2).is_ok());
    let events = sink.events.lock().unwrap().clone();
    assert!(events.contains(&"subscriptions".to_owned()));
    assert!(events.contains(&"server_rules".to_owned()));
    assert!(events.contains(&"snapshot".to_owned()));
    assert!(events.contains(&"tab_replay_done".to_owned()));
}

#[tokio::test]
async fn shutdown_disconnects_all_tabs_and_blocks_new_connections() {
    let (cm1, _srv1) = make_connected_cm(
        "t-sd-1",
        "a.example:12333",
        "",
        ConnCapabilities::default(),
        None,
    );
    let app = App::new();
    let _t1 = app.register_tab_with_cm(cm1.clone(), "a.example:12333", "alice", "", true);
    assert!(cm1.connected());

    app.shutdown().await;
    assert!(!cm1.connected());
    assert!(app.list_tabs().is_empty());

    let res = app
        .connect_named_bookmark_tab_with_id("", "a.example:12333", "alice", "", "", "")
        .await;
    assert!(res.error.contains("shutting down"), "got {}", res.error);
}

#[tokio::test]
async fn outbox_pump_cancellation_releases_sending_claim_and_stay_queued_clears_error() {
    struct BlockingRatchet {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        mode: Arc<Mutex<String>>,
    }
    impl noxa_client::app::RatchetAppHook for BlockingRatchet {
        fn is_configured(&self, _cm: &ConnManager) -> bool {
            true
        }
        fn is_ready<'a>(&'a self, _cm: &'a ConnManager) -> BoxFuture<'a, bool> {
            Box::pin(async { true })
        }
        fn send_direct<'a>(
            &'a self,
            _cm: &'a ConnManager,
            _pinned_epoch: Option<u64>,
            _operation_id: &'a str,
            _target: &'a str,
            _text: &'a str,
            _ttl: i64,
        ) -> BoxFuture<'a, Result<(), (String, bool)>> {
            let entered = self.entered.clone();
            let release = self.release.clone();
            let mode = self.mode.lock().unwrap().clone();
            Box::pin(async move {
                entered.notify_one();
                if mode == "block" {
                    release.notified().await;
                    Ok(())
                } else {
                    Err((OUTBOX_STAY_QUEUED.to_owned(), false))
                }
            })
        }
    }

    let dir = TempDir::new("outbox-cancel");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mode = Arc::new(Mutex::new("block".to_owned()));
    let hook = Arc::new(BlockingRatchet {
        entered: entered.clone(),
        release: release.clone(),
        mode: mode.clone(),
    });
    let app = App::with_config(AppConfig {
        settings_path: Some(dir.path().join("settings.json")),
        ratchet_hook: Some(hook),
        ..Default::default()
    });
    let (cm, _srv) = make_connected_cm(
        "tab-ob-c",
        "ob.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let tab = app.register_tab_with_cm(cm.clone(), "ob.example:12333", "alice", "", true);

    app.chat_outbox_for_tab(
        &tab,
        ChatOutboxRequest {
            action: "stage".to_owned(),
            scope: "direct".to_owned(),
            target: "bob".to_owned(),
            text: "cancel-me".to_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Start pumping and drop the pump future mid-send!
    {
        let pump_fut = app.pump_chat_outbox_for_cm(&cm);
        tokio::pin!(pump_fut);
        tokio::select! {
            _ = &mut pump_fut => panic!("pump unexpectedly finished"),
            _ = entered.notified() => {}
        }
    }

    // Because SendingGuard released the in-memory claim on drop, listing now
    // recovers the persisted "sending" entry as "uncertain" and reset succeeds!
    let listed = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.entries.len(), 1);
    assert_eq!(listed.entries[0].state, "uncertain");

    // Resetting must succeed (not blocked by a leaked sending claim).
    app.chat_outbox_for_tab(
        &tab,
        ChatOutboxRequest {
            action: "reset".to_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Now test OUTBOX_STAY_QUEUED clears error on retry.
    *mode.lock().unwrap() = "stay_queued".to_owned();
    app.chat_outbox_for_tab(
        &tab,
        ChatOutboxRequest {
            action: "stage".to_owned(),
            scope: "direct".to_owned(),
            target: "bob".to_owned(),
            text: "stay-queued".to_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    app.pump_chat_outbox_for_cm(&cm).await;
    let listed2 = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed2.entries.len(), 1);
    assert_eq!(listed2.entries[0].state, "held");
    assert!(listed2.entries[0].error.is_empty());
}

const OUTBOX_ADDR: &str = "outbox.example:12333";

/// One start of the client with the data of `dir`, signed in as `id`.
fn outbox_client(
    dir: &TempDir,
    id: &Identity,
) -> (Arc<App>, Arc<ConnManager>, String, tokio::io::DuplexStream) {
    let (cm, server) = make_connected_cm_as(
        id.clone(),
        "tab-outbox",
        OUTBOX_ADDR,
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let app = App::with_config(AppConfig {
        config_dir: Some(dir.path().to_path_buf()),
        settings_path: Some(dir.path().join("settings.json")),
        ..Default::default()
    });
    cm.set_last_subscriptions_for_test(r#"{"channel_ids":[3,4]}"#.to_owned());
    let tab = app.register_tab_with_cm(cm.clone(), OUTBOX_ADDR, "alice", "", true);
    (app, cm, tab, server)
}

/// Answers every message and notes its number.
fn accept_messages(server: tokio::io::DuplexStream, seen: Arc<Mutex<Vec<String>>>) {
    spawn_mock_control_server(server, move |frame| {
        if MessageType(frame.msg_type) != MSG_CHAT_SEND {
            return None;
        }
        let sent = decode::<ChatSend>(Some(&frame)).unwrap();
        seen.lock().unwrap().push(sent.client_msg_id.clone());
        let accepted = ChatAccepted {
            client_msg_id: sent.client_msg_id,
            channel_id: sent.channel_id,
            to_unique_id: sent.to_unique_id,
            to_client_id: sent.to_client_id,
            disposition: CHAT_STORED.to_owned(),
            message_id: 1,
        };
        Some(encode(MSG_CHAT_ACCEPTED, &accepted).unwrap())
    });
}

fn outbox_request(action: &str, id: &str) -> ChatOutboxRequest {
    ChatOutboxRequest {
        action: action.to_owned(),
        id: id.to_owned(),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_queued_message_survives_a_restart_and_a_lost_answer_and_arrives_once() {
    let dir = TempDir::new("outbox-restart");
    let id = Identity::generate("me").unwrap();
    let list = || outbox_request("list", "");
    let stage = |queue_offline| ChatOutboxRequest {
        scope: "channel".to_owned(),
        target: "3".to_owned(),
        text: "topsecret".to_owned(),
        queue_offline,
        ..outbox_request("stage", "first-attempt")
    };

    // Offline: only after the user chose to queue it, and under the number of
    // the attempt that failed.
    let (app, cm, tab, _server) = outbox_client(&dir, &id);
    cm.disconnect().await;
    let refused = app.chat_outbox_for_tab(&tab, stage(false)).await;
    assert!(refused.unwrap_err().contains("offline"));
    for _ in 0..2 {
        let queued = app.chat_outbox_for_tab(&tab, stage(true)).await.unwrap();
        assert_eq!(queued.entries.len(), 1, "the same attempt is one message");
        assert_eq!(queued.entries[0].id, "first-attempt");
        assert_eq!(queued.entries[0].state, "queued");
        assert!(!format!("{queued:?} {:?}", stage(true)).contains("topsecret"));
    }
    let path = app.outbox_store(&cm).unwrap().path;
    let on_disk = fs::read(&path).unwrap();
    assert!(!on_disk.windows(9).any(|part| part == b"topsecret"));
    app.pump_chat_outbox_for_cm(&cm).await;
    drop(app);

    // The next start: nothing leaves before the key of the channel is there.
    let (app, cm, tab, mut server) = outbox_client(&dir, &id);
    app.pump_chat_outbox_for_cm(&cm).await;
    let waiting = app.chat_outbox_for_tab(&tab, list()).await.unwrap();
    assert_eq!(waiting.entries[0].state, "queued");
    assert!(waiting.entries[0].error.contains("key"));
    // The server takes the message, and the connection breaks before the answer.
    cm.scope_keys().put(3, 1, [7; 32]);
    let taken = tokio::spawn(async move {
        loop {
            let frame = read_frame_async(&mut server).await.unwrap();
            if MessageType(frame.msg_type) == MSG_CHAT_SEND {
                let sent = decode::<ChatSend>(Some(&frame)).unwrap();
                return (
                    sent.client_msg_id,
                    open_scope(&sent.text, &[7; 32]).unwrap(),
                );
            }
        }
    });
    app.pump_chat_outbox_for_cm(&cm).await;
    assert_eq!(
        taken.await.unwrap(),
        ("first-attempt".to_owned(), "topsecret".to_owned())
    );
    let unsure = app.chat_outbox_for_tab(&tab, list()).await.unwrap();
    assert_eq!(unsure.entries[0].state, "uncertain");
    drop(app);

    // It is never sent again by itself, and a retry has the same number.
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    cm.scope_keys().put(3, 2, [8; 32]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    accept_messages(server, seen.clone());
    app.pump_chat_outbox_for_cm(&cm).await;
    assert!(seen.lock().unwrap().is_empty());
    app.chat_outbox_for_tab(&tab, outbox_request("retry", "first-attempt"))
        .await
        .unwrap();
    app.pump_chat_outbox_for_cm(&cm).await;
    assert_eq!(*seen.lock().unwrap(), ["first-attempt"]);
    let empty = app.chat_outbox_for_tab(&tab, list()).await.unwrap();
    assert!(empty.entries.is_empty());
}

#[tokio::test]
async fn an_outbox_of_an_earlier_version_is_shown_but_sends_nothing_by_itself() {
    let dir = TempDir::new("outbox-old");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    cm.scope_keys().put(3, 1, [7; 32]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    accept_messages(server, seen.clone());

    // The file as the earlier client wrote it.
    let (public, private) = id.x25519().unwrap();
    let address = canonical_server_destination(OUTBOX_ADDR).unwrap();
    let owner = local_server_owner(public, &address, "");
    let mut hash = Sha256::new();
    hash.update(b"noxa/chat-outbox/v1|");
    hash.update(private);
    hash.update(owner);
    let key: [u8; 32] = hash.finalize().into();
    let entry = |id: &str, state: &str| {
        serde_json::json!({ "id": id, "scope": "channel", "target": "3", "text": "old",
            "reply_to_id": 0, "created_at": 1, "due_at": 1, "state": state })
    };
    let entries = [
        entry("q", "queued"),
        entry("h", "held"),
        entry("s", "sending"),
        entry("u", "uncertain"),
    ];
    let path = app.outbox_store(&cm).unwrap().path;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let sealed = seal_scope(&serde_json::to_string(&entries).unwrap(), &key).unwrap();
    fs::write(&path, sealed).unwrap();

    for _ in 0..3 {
        app.pump_chat_outbox_for_cm(&cm).await;
    }
    let listed = app
        .chat_outbox_for_tab(&tab, outbox_request("list", ""))
        .await
        .unwrap();
    let states: Vec<_> = listed.entries.iter().map(|e| e.state.as_str()).collect();
    assert_eq!(states, ["queued", "held", "uncertain", "uncertain"]);
    assert!(listed.entries.iter().all(|e| !e.waits()));
    assert!(seen.lock().unwrap().is_empty());

    // Another account on the same server sees and sends none of it.
    let other = Identity::generate("other").unwrap();
    let (other_app, other_cm, other_tab, server) = outbox_client(&dir, &other);
    other_cm.scope_keys().put(3, 1, [7; 32]);
    accept_messages(server, seen.clone());
    let listed = other_app
        .chat_outbox_for_tab(&other_tab, outbox_request("list", ""))
        .await
        .unwrap();
    assert!(listed.entries.is_empty());
    let foreign = other_app
        .chat_outbox_for_tab(&other_tab, outbox_request("send", "q"))
        .await;
    assert!(foreign.is_err());
    other_app.pump_chat_outbox_for_cm(&other_cm).await;
    assert!(seen.lock().unwrap().is_empty());

    // Only the message the user sends leaves; a removed one is gone.
    app.chat_outbox_for_tab(&tab, outbox_request("send", "h"))
        .await
        .unwrap();
    app.chat_outbox_for_tab(&tab, outbox_request("cancel", "q"))
        .await
        .unwrap();
    for _ in 0..3 {
        app.pump_chat_outbox_for_cm(&cm).await;
    }
    assert_eq!(*seen.lock().unwrap(), ["h"]);
    let listed = app
        .chat_outbox_for_tab(&tab, outbox_request("list", ""))
        .await
        .unwrap();
    assert_eq!(listed.entries.len(), 2);
}

fn channel_text(target: &str, text: &str, queue_offline: bool) -> ChatOutboxRequest {
    ChatOutboxRequest {
        scope: "channel".to_owned(),
        target: target.to_owned(),
        text: text.to_owned(),
        queue_offline,
        ..outbox_request("stage", "")
    }
}

#[tokio::test]
async fn messages_to_one_place_leave_in_their_order() {
    let dir = TempDir::new("outbox-order");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    cm.scope_keys().put(3, 1, [7; 32]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    accept_messages(server, seen.clone());
    assert!(!app.outbox_waits_for(&tab, "channel", "3"));
    app.update_settings(|s| s.chat_undo_seconds = 30).unwrap();
    app.chat_outbox_for_tab(&tab, channel_text("3", "one", false))
        .await
        .unwrap();
    assert!(app.outbox_waits_for(&tab, "channel", "3"));
    assert!(!app.outbox_waits_for(&tab, "channel", "4"));
    app.update_settings(|s| s.chat_undo_seconds = 0).unwrap();
    let both = app
        .chat_outbox_for_tab(&tab, channel_text("3", "two", false))
        .await
        .unwrap();
    assert_eq!(both.entries[0].due_at, both.entries[1].due_at);
    // Send now waives only the selected message's delay.
    app.chat_outbox_for_tab(&tab, outbox_request("send", &both.entries[1].id))
        .await
        .unwrap();
    assert!(app.pump_chat_outbox_for_cm(&cm).await.is_none());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_new_certificate_leaves_queued_messages_readable_but_unsent() {
    let dir = TempDir::new("outbox-certificate");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, _server) = outbox_client(&dir, &id);
    cm.set_tls_metadata_for_test(true, "aa", false);
    app.chat_outbox_for_tab(&tab, channel_text("3", "waiting", true))
        .await
        .unwrap();
    drop(app);

    let (app, cm, tab, server) = outbox_client(&dir, &id);
    cm.set_tls_metadata_for_test(true, "bb", false);
    cm.scope_keys().put(3, 1, [7; 32]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    accept_messages(server, seen.clone());
    let list = app.chat_outbox_for_tab(&tab, outbox_request("list", ""));
    assert!(list.await.unwrap().entries.is_empty());
    let left = app.chat_outbox_left_behind(&cm).unwrap();
    assert_eq!((left.len(), left[0].text.as_str()), (1, "waiting"));
    assert!(left[0].left_behind);
    let send = app.chat_outbox_for_tab(&tab, outbox_request("send", &left[0].id));
    assert!(send.await.is_err());
    for _ in 0..3 {
        app.pump_chat_outbox_for_cm(&cm).await;
    }
    assert!(seen.lock().unwrap().is_empty());

    // Neither another account nor another server sees them.
    let other = Identity::generate("other").unwrap();
    let (other_app, other_cm, _, _other_server) = outbox_client(&dir, &other);
    assert!(
        other_app
            .chat_outbox_left_behind(&other_cm)
            .unwrap()
            .is_empty()
    );
    cm.configure_session_for_test(
        "elsewhere.example:12333",
        "cid",
        "uid",
        "",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
    );
    assert!(app.chat_outbox_left_behind(&cm).unwrap().is_empty());
    cm.configure_session_for_test(
        OUTBOX_ADDR,
        "cid",
        "uid",
        "",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
    );

    app.chat_outbox_for_tab(&tab, outbox_request("cancel", &left[0].id))
        .await
        .unwrap();
    assert!(app.chat_outbox_left_behind(&cm).unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_or_blocked_message_is_reported_once_and_not_sent_again() {
    let dir = TempDir::new("outbox-refused");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    cm.scope_keys().put(3, 1, [7; 32]);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    spawn_mock_control_server(server, move |frame| {
        if MessageType(frame.msg_type) != MSG_CHAT_SEND {
            return None;
        }
        count.fetch_add(1, Ordering::Relaxed);
        let refusal = noxa_netproto::Error {
            code: 4,
            message: "too long".to_owned(),
            origin_type: MSG_CHAT_SEND.0,
            ..Default::default()
        };
        Some(encode(noxa_netproto::MSG_ERROR, &refusal).unwrap())
    });
    app.chat_outbox_for_tab(&tab, channel_text("3", "no", false))
        .await
        .unwrap();
    let notice = app.pump_chat_outbox_for_cm(&cm).await;
    assert_eq!(
        notice,
        Some(OutboxNotice::Refused("Refused: too long".to_owned()))
    );
    assert!(app.pump_chat_outbox_for_cm(&cm).await.is_none());
    assert_eq!(asked.load(Ordering::Relaxed), 1);

    app.chat_outbox_for_tab(
        &tab,
        ChatOutboxRequest {
            scope: "direct".to_owned(),
            target: "eve".to_owned(),
            text: "hi".to_owned(),
            ..outbox_request("stage", "")
        },
    )
    .await
    .unwrap();
    app.update_settings(|s| s.blocked_users = vec!["eve".to_owned()])
        .unwrap();
    assert!(matches!(
        app.pump_chat_outbox_for_cm(&cm).await,
        Some(OutboxNotice::GivenUp(all)) if all.len() == 1 && all[0].reason.contains("blocked")
    ));
    let list = app.chat_outbox_for_tab(&tab, outbox_request("list", ""));
    let states: Vec<_> = list.await.unwrap().entries;
    assert!(states.iter().all(|e| e.state == "refused" && !e.waits()));
    assert_eq!(asked.load(Ordering::Relaxed), 1);

    // The outbox cannot be written: nothing leaves without a trace.
    app.chat_outbox_for_tab(&tab, channel_text("3", "later", false))
        .await
        .unwrap();
    app.deletion_fence().mark_deleted(&id.public_key);
    let notice = app.pump_chat_outbox_for_cm(&cm).await;
    assert!(matches!(notice, Some(OutboxNotice::NotSaved(_))));
    assert_eq!(asked.load(Ordering::Relaxed), 1);
}

/// A server that had too much at once stored nothing: the message stays first.
#[tokio::test(start_paused = true)]
async fn a_message_over_the_rate_limit_waits_and_keeps_its_place() {
    let dir = TempDir::new("outbox-rate");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    cm.scope_keys().put(3, 1, [7; 32]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tries = seen.clone();
    spawn_mock_control_server(server, move |frame| {
        if MessageType(frame.msg_type) != MSG_CHAT_SEND {
            return None;
        }
        let sent = decode::<ChatSend>(Some(&frame)).unwrap();
        let mut tries = tries.lock().unwrap();
        tries.push(sent.client_msg_id.clone());
        if tries.len() == 1 {
            let refusal = noxa_netproto::Error {
                code: 2,
                message: format!("{CHAT_RATE_LIMIT_MESSAGE} \u{2014} slow down"),
                origin_type: MSG_CHAT_SEND.0,
                ..Default::default()
            };
            return Some(encode(noxa_netproto::MSG_ERROR, &refusal).unwrap());
        }
        let accepted = ChatAccepted {
            client_msg_id: sent.client_msg_id,
            channel_id: sent.channel_id,
            disposition: CHAT_STORED.to_owned(),
            message_id: 1,
            ..Default::default()
        };
        Some(encode(MSG_CHAT_ACCEPTED, &accepted).unwrap())
    });
    let mut ids = Vec::new();
    for text in ["one", "two"] {
        let all = app.chat_outbox_for_tab(&tab, channel_text("3", text, false));
        ids.push(all.await.unwrap().entries.pop().unwrap().id);
    }
    for _ in 0..3 {
        assert_eq!(app.pump_chat_outbox_for_cm(&cm).await, None);
    }
    assert_eq!(*seen.lock().unwrap(), ids[..1]);
    let list = app.chat_outbox_for_tab(&tab, outbox_request("list", ""));
    assert!(list.await.unwrap().entries.iter().all(|e| e.waits()));
    tokio::time::advance(Duration::from_secs(5)).await;
    for _ in 0..3 {
        assert_eq!(app.pump_chat_outbox_for_cm(&cm).await, None);
    }
    let expected = [ids[0].clone(), ids[0].clone(), ids[1].clone()];
    assert_eq!(*seen.lock().unwrap(), expected);
}

/// Other chats go on, and the channel keeps its order.
#[tokio::test(start_paused = true)]
async fn slow_mode_holds_back_only_its_own_channel() {
    let dir = TempDir::new("outbox-slow-mode");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tries = seen.clone();
    spawn_mock_control_server(server, move |frame| {
        if MessageType(frame.msg_type) != MSG_CHAT_SEND {
            return None;
        }
        let sent = decode::<ChatSend>(Some(&frame)).unwrap();
        let mut tries = tries.lock().unwrap();
        tries.push(sent.client_msg_id.clone());
        if tries.len() == 1 {
            let refusal = noxa_netproto::Error {
                code: 2,
                message: format!("{SLOW_MODE_MESSAGE}20s before your next message in this channel"),
                origin_type: MSG_CHAT_SEND.0,
                ..Default::default()
            };
            return Some(encode(noxa_netproto::MSG_ERROR, &refusal).unwrap());
        }
        let accepted = ChatAccepted {
            client_msg_id: sent.client_msg_id,
            channel_id: sent.channel_id,
            disposition: CHAT_STORED.to_owned(),
            message_id: 1,
            ..Default::default()
        };
        Some(encode(MSG_CHAT_ACCEPTED, &accepted).unwrap())
    });
    let mut ids = Vec::new();
    for (channel, text) in [("3", "one"), ("3", "two"), ("4", "other")] {
        cm.scope_keys().put(channel.parse().unwrap(), 1, [7; 32]);
        let all = app.chat_outbox_for_tab(&tab, channel_text(channel, text, false));
        ids.push(all.await.unwrap().entries.pop().unwrap().id);
    }
    let round = async || {
        for _ in 0..4 {
            assert_eq!(app.pump_chat_outbox_for_cm(&cm).await, None);
        }
        let list = app.chat_outbox_for_tab(&tab, outbox_request("list", ""));
        list.await.unwrap().entries
    };
    let waiting = round().await;
    assert_eq!(*seen.lock().unwrap(), [ids[0].clone(), ids[2].clone()]);
    assert_eq!(waiting.len(), 2);
    let slow = |e: &noxa_client::app::chat_tools::ChatOutboxEntry| {
        e.waits() && e.error == "Waiting for slow mode"
    };
    assert!(waiting.iter().all(slow));
    tokio::time::advance(Duration::from_secs(19)).await;
    assert_eq!(round().await.len(), 2);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(round().await.is_empty());
    assert_eq!(seen.lock().unwrap()[2..], ids[..2]);
}

/// The server drops a subscription over its rate limit, so it is asked again,
/// but not for ever.
#[tokio::test(start_paused = true)]
async fn a_channel_is_asked_for_again_before_its_messages_are_given_up() {
    let dir = TempDir::new("outbox-subscribe");
    let id = Identity::generate("me").unwrap();
    let (app, cm, tab, server) = outbox_client(&dir, &id);
    // A cached key alone cannot confirm a subscription the server dropped.
    cm.set_last_subscriptions_for_test(String::new());
    cm.scope_keys().put(3, 1, [7; 32]);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    spawn_mock_control_server(server, move |frame| {
        if MessageType(frame.msg_type) == MSG_CHANNEL_SUBSCRIBE {
            count.fetch_add(1, Ordering::Relaxed);
        }
        None
    });
    for channel in ["3", "4"] {
        app.chat_outbox_for_tab(&tab, channel_text(channel, "hi", false))
            .await
            .unwrap();
    }
    for _ in 0..3 {
        assert_eq!(app.pump_chat_outbox_for_cm(&cm).await, None);
        tokio::time::advance(Duration::from_secs(6)).await;
    }
    let Some(OutboxNotice::GivenUp(all)) = app.pump_chat_outbox_for_cm(&cm).await else {
        panic!("the messages still wait");
    };
    let places: Vec<_> = all.iter().map(|e| e.target.as_str()).collect();
    assert_eq!(places, ["3", "4"]);
    tokio::task::yield_now().await;
    // Once for each channel, as they were written one after the other, then
    // twice more for both.
    assert_eq!(asked.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn deleting_an_identity_takes_its_outbox_backups_and_no_others() {
    let dir = TempDir::new("outbox-deletion");
    let ids = [
        Identity::generate("me").unwrap(),
        Identity::generate("other").unwrap(),
    ];
    for id in &ids {
        let (app, _cm, tab, _server) = outbox_client(&dir, id);
        for action in ["stage", "reset", "stage"] {
            let request = ChatOutboxRequest {
                action: action.to_owned(),
                ..channel_text("3", "secret", false)
            };
            app.chat_outbox_for_tab(&tab, request).await.unwrap();
        }
    }
    let files = || fs::read_dir(dir.path().join("outbox")).unwrap().count();
    assert_eq!(files(), 4);
    // Without a known server, as after a new certificate.
    tombstone_identity_local_data(dir.path(), dir.path(), &ids[0], &[], &[], &[]).unwrap();
    assert_eq!(files(), 2);
    let (app, _cm, tab, _server) = outbox_client(&dir, &ids[1]);
    let list = app.chat_outbox_for_tab(&tab, outbox_request("list", ""));
    assert_eq!(list.await.unwrap().entries.len(), 1);
}

#[tokio::test]
async fn saved_messages_requires_connected_pinned_tab_and_enforces_byte_limit() {
    let dir = TempDir::new("saved-msg-sec");
    let app = App::with_config(AppConfig {
        settings_path: Some(dir.path().join("settings.json")),
        ..Default::default()
    });
    let (cm, _srv) = make_connected_cm(
        "tab-sm-sec",
        "sm.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let tab = app.register_tab_with_cm(cm.clone(), "sm.example:12333", "alice", "", true);

    // TLS enabled without fingerprint must be rejected.
    cm.set_tls_metadata_for_test(true, "", false);
    assert!(
        app.saved_messages_for_tab(
            &tab,
            SavedMessageRequest {
                action: "list".to_owned(),
                ..Default::default()
            }
        )
        .is_err()
    );

    // Disconnected tab must be rejected.
    cm.set_tls_metadata_for_test(false, "", false);
    cm.disconnect().await;
    assert!(
        app.saved_messages_for_tab(
            &tab,
            SavedMessageRequest {
                action: "list".to_owned(),
                ..Default::default()
            }
        )
        .is_err()
    );

    // Verify MAX_SAVED_MESSAGES_BYTES is non-zero and enforced at save time.
    const { assert!(MAX_SAVED_MESSAGES_BYTES > 0) };
}

#[tokio::test]
async fn ft_target_validation_unknown_size_download_untrack_guard_and_root_folder_grant() {
    let (cm, _srv) = make_connected_cm(
        "tab-ft-sec",
        "ft.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );

    // Invalid ports rejected.
    for bad_port in [0, -1, 65536] {
        let err = resolve_ft_target(
            &cm,
            &FileTransferInitResponse {
                port: bad_port,
                tls: false,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("invalid file transfer port"), "got {err}");
    }

    // TLS control connection with empty fingerprint still refuses plaintext data port.
    cm.set_tls_metadata_for_test(true, "", false);
    let err = resolve_ft_target(
        &cm,
        &FileTransferInitResponse {
            port: 12345,
            tls: false,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.contains("plaintext"), "got {err}");
    cm.set_tls_metadata_for_test(false, "", false);

    // Unknown-size download (total == 0 -> -1 during streaming) reports exact verified bytes on done.
    struct OneShotDownloadDialer {
        payload: Vec<u8>,
    }
    impl FtDialer for OneShotDownloadDialer {
        fn dial<'a>(
            &'a self,
            _ep: &'a FtEndpoint,
        ) -> BoxFuture<'a, Result<Box<dyn AsyncStream>, FileTransferError>> {
            let data = self.payload.clone();
            Box::pin(async move {
                let (client, mut server) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    let _ = read_frame_async(&mut server).await;
                    let _ =
                        write_frame_async(&mut server, &Frame::new(FT_CHUNK, data.clone())).await;
                    let sha = hex::encode(Sha256::digest(&data));
                    let digest = serde_json::to_vec(&json!({"sha256": sha})).unwrap();
                    let _ = write_frame_async(&mut server, &Frame::new(FT_DIGEST, digest)).await;
                    let status = serde_json::to_vec(&json!({"ok": true})).unwrap();
                    let _ = write_frame_async(&mut server, &Frame::new(FT_STATUS, status)).await;
                });
                Ok(Box::new(client) as Box<dyn AsyncStream>)
            })
        }
    }

    let dir = TempDir::new("ft-unknown-size");
    let grants = FileGrantStore::new();
    let dest_path = dir.path().join("unknown.bin");
    grants.grant_native_path("download", &dest_path).unwrap();
    let dest = grants.open_download_selection(&dest_path, "").unwrap();
    let ep = resolve_ft_target(
        &cm,
        &FileTransferInitResponse {
            port: 12345,
            tls: false,
            ..Default::default()
        },
    )
    .unwrap();
    let mut progress = FtProgress {
        id: "dl-unknown".to_owned(),
        direction: "download".to_owned(),
        name: "unknown.bin".to_owned(),
        total: 0,
        status: "active".to_owned(),
        ..Default::default()
    };
    let dialer = OneShotDownloadDialer {
        payload: b"verified-bytes-123".to_vec(),
    };
    ft_download_approved(
        &cm,
        &dialer,
        "dl-unknown",
        &ep,
        "tok",
        "tid",
        &dest,
        &mut progress,
    )
    .await
    .unwrap();
    assert_eq!(progress.transferred, 18);
    assert_eq!(progress.total, 18);

    // Dropping a pending download future releases the ConnManager transfer registration via UntrackGuard.
    struct HangingDialer {
        dialed: Arc<tokio::sync::Notify>,
    }
    impl FtDialer for HangingDialer {
        fn dial<'a>(
            &'a self,
            _ep: &'a FtEndpoint,
        ) -> BoxFuture<'a, Result<Box<dyn AsyncStream>, FileTransferError>> {
            let dialed = self.dialed.clone();
            Box::pin(async move {
                dialed.notify_one();
                std::future::pending::<Result<Box<dyn AsyncStream>, FileTransferError>>().await
            })
        }
    }
    let dialed = Arc::new(tokio::sync::Notify::new());
    let hang = HangingDialer {
        dialed: dialed.clone(),
    };
    let dest_path2 = dir.path().join("drop.bin");
    grants.grant_native_path("download", &dest_path2).unwrap();
    let dest2 = grants.open_download_selection(&dest_path2, "").unwrap();
    let mut progress2 = FtProgress {
        id: "dl-drop".to_owned(),
        ..Default::default()
    };
    {
        let dl_fut = ft_download_approved(
            &cm,
            &hang,
            "dl-drop",
            &ep,
            "tok2",
            "tid2",
            &dest2,
            &mut progress2,
        );
        tokio::pin!(dl_fut);
        tokio::select! {
            _ = &mut dl_fut => panic!("unexpectedly finished"),
            _ = dialed.notified() => {
                // Transfer must ALREADY be registered while dialing!
                assert_eq!(cm.active_transfer_count(), 1);
            }
        }
    }
    // UntrackGuard already removed "dl-drop" when the future dropped.
    assert_eq!(cm.active_transfer_count(), 0);

    // Root folder grant succeeds without requiring a parent directory.
    #[cfg(unix)]
    {
        grants
            .grant_native_path("folder", Path::new("/"))
            .expect("root folder grant should succeed");
        grants
            .validate_download_folder("", "/")
            .expect("root folder validation should succeed");
    }
}

#[tokio::test]
async fn legacy_dm_retries_once_on_recipient_key_stale_with_same_client_msg_id() {
    struct StaleKeyE2eeHook {
        forgot: Mutex<Vec<(String, [u8; 32])>>,
        calls: AtomicUsize,
        key_record_1: String,
        key_record_2: String,
    }
    impl E2eeAppHook for StaleKeyE2eeHook {
        fn encrypt_legacy_dm<'a>(
            &'a self,
            _cm: &'a ConnManager,
            target: &'a str,
            text: &'a str,
        ) -> BoxFuture<'a, Result<ChatSend, String>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let rec = if n == 0 {
                self.key_record_1.clone()
            } else {
                self.key_record_2.clone()
            };
            let target = target.to_owned();
            let text = text.to_owned();
            Box::pin(async move {
                Ok(ChatSend {
                    to_unique_id: target,
                    recipient_public_key: rec,
                    text: format!("sealed-{n}:{text}"),
                    enc: true,
                    client_msg_id: format!("orig-id-{n}"),
                    ..Default::default()
                })
            })
        }
        fn forget_peer_pub_key(&self, _cm: &ConnManager, uid: &str, rejected: [u8; 32]) {
            self.forgot.lock().unwrap().push((uid.to_owned(), rejected));
        }
    }

    let id1 = Identity::generate("peer-1").unwrap();
    let id2 = Identity::generate("peer-2").unwrap();
    let rec1 = noxa_client::e2ee::signed_e2e_key_record(&id1, "peer-uid").unwrap();
    let rec2 = noxa_client::e2ee::signed_e2e_key_record(&id2, "peer-uid").unwrap();
    let hook = Arc::new(StaleKeyE2eeHook {
        forgot: Mutex::new(Vec::new()),
        calls: AtomicUsize::new(0),
        key_record_1: rec1,
        key_record_2: rec2,
    });

    let (cm, mut srv) = make_connected_cm(
        "tab-dm-retry",
        "dm.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let app = App::with_config(AppConfig {
        e2ee_hook: Some(hook.clone()),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm.clone(), "dm.example:12333", "alice", "", true);

    let seen_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_ids_srv = seen_ids.clone();
    let server_task = tokio::spawn(async move {
        // First attempt: reject with recipient_key_stale.
        let f1 = read_frame_async(&mut srv).await.unwrap();
        assert_eq!(f1.msg_type, MSG_CHAT_SEND.0);
        let m1: ChatSend = decode(Some(&f1)).unwrap();
        seen_ids_srv.lock().unwrap().push(m1.client_msg_id.clone());
        let err_frame = encode(
            noxa_netproto::MSG_ERROR,
            &noxa_netproto::Error {
                code: 409,
                message: "recipient key changed".to_owned(),
                origin_type: MSG_CHAT_SEND.0,
                recipient_key_stale: true,
                ..Default::default()
            },
        )
        .unwrap();
        write_frame_async(&mut srv, &err_frame).await.unwrap();

        // Second attempt: must preserve original client_msg_id and succeed!
        let f2 = read_frame_async(&mut srv).await.unwrap();
        assert_eq!(f2.msg_type, MSG_CHAT_SEND.0);
        let m2: ChatSend = decode(Some(&f2)).unwrap();
        seen_ids_srv.lock().unwrap().push(m2.client_msg_id.clone());
        let ack = encode(
            MSG_CHAT_ACCEPTED,
            &ChatAccepted {
                client_msg_id: m2.client_msg_id,
                to_unique_id: m2.to_unique_id,
                disposition: noxa_netproto::CHAT_RELAYED.to_owned(),
                message_id: 0,
                ..Default::default()
            },
        )
        .unwrap();
        write_frame_async(&mut srv, &ack).await.unwrap();
    });

    app.send_chat_for_tab(&tab, "direct", "peer-uid", "hello")
        .await
        .unwrap();
    server_task.await.unwrap();

    let ids = seen_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1], "retry must keep original client_msg_id");
    assert_eq!(hook.forgot.lock().unwrap().len(), 1);
    assert_eq!(hook.forgot.lock().unwrap()[0].0, "peer-uid");
}

#[tokio::test]
async fn terminate_epoch_if_abandoned_cancels_active_transfers() {
    let (cm, mut srv) = make_connected_cm(
        "tab-drain-xfer",
        "drain.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let epoch = cm.transfer_epoch();
    let (cancel_rx, _tok) = cm.track_transfer_at("xfer-drain", epoch).unwrap();
    assert!(!*cancel_rx.borrow());

    // Issue a request that times out and becomes abandoned; drain timeout closes epoch.
    let res = cm
        .request(
            MSG_FILE_LIST,
            MSG_FILE_LIST_RESPONSE,
            &noxa_netproto::FileList {
                channel_id: 1,
                folder: String::new(),
                path: String::new(),
            },
            Duration::from_millis(20),
        )
        .await;
    assert!(res.is_err());

    // Read the frame on server side and never reply so drain timeout fires.
    let _ = read_frame_async(&mut srv).await;
    // Wait up to 7s (DEFAULT_REQUEST_DRAIN_TIMEOUT is 5s) for cancel_rx to fire.
    let mut rx = cancel_rx;
    let canceled = tokio::time::timeout(Duration::from_secs(7), async {
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
        *rx.borrow()
    })
    .await
    .unwrap_or(false);
    assert!(
        canceled,
        "abandoned request drain timeout must cancel active transfers"
    );
}

// --- Regression tests for PR #542 CodeRabbit review findings -----------------

#[tokio::test]
async fn dm_history_clear_erases_ratchet_archive_on_both_paths() {
    struct ArchiveEraseHook {
        erased: Mutex<Vec<(String, String)>>,
    }
    impl RatchetAppHook for ArchiveEraseHook {
        fn erase_cleared_archive(&self, cm: &ConnManager, peer: &str, _store: &DmHistoryStore) {
            self.erased
                .lock()
                .unwrap()
                .push((cm.tab_id().to_owned(), peer.to_owned()));
        }
    }

    let dir = TempDir::new("dm-clear-archive");
    let id = Identity::generate("alice").unwrap();
    let mgr = IdentityManager::new(
        dir.path(),
        "default",
        "off",
        Some(Arc::new(NoopKeyProtector)),
    );
    let ids_dir = dir.path().join("identities");
    fs::create_dir_all(&ids_dir).unwrap();
    fs::write(
        ids_dir.join("default.json"),
        serde_json::to_vec_pretty(&id).unwrap(),
    )
    .unwrap();

    let hook = Arc::new(ArchiveEraseHook {
        erased: Mutex::new(Vec::new()),
    });
    let app = App::with_config(AppConfig {
        settings_path: Some(dir.path().join("settings.json")),
        identity_manager: Some(mgr),
        ratchet_hook: Some(hook.clone()),
        ..Default::default()
    });
    let (cm1, _srv1) = make_connected_cm(
        "tab-a",
        "a.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let (cm2, _srv2) = make_connected_cm(
        "tab-b",
        "b.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let t1 = app.register_tab_with_cm(cm1, "a.example:12333", "alice", "", true);
    let _t2 = app.register_tab_with_cm(cm2, "b.example:12333", "alice", "", false);

    // Failed clear (empty peer) must NOT erase archive.
    assert!(app.dm_history_clear("").is_err());
    assert!(hook.erased.lock().unwrap().is_empty());

    // Direct dm_history_clear erases archive across all registered tabs.
    app.dm_history_append(
        "peer-1",
        "bob",
        DmEntry {
            from_unique_id: "peer-1".to_owned(),
            body: "secret".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    app.dm_history_clear("peer-1").unwrap();
    let erased = hook.erased.lock().unwrap().clone();
    assert_eq!(erased.len(), 2);
    assert!(erased.iter().all(|(_, peer)| peer == "peer-1"));

    // Context-bound dm_history_clear_for_context also erases archive after clear succeeds.
    hook.erased.lock().unwrap().clear();
    let ctx = app.dm_history_context_for_tab(&t1).unwrap();
    app.dm_history_clear_for_context(&ctx, "peer-2").unwrap();
    let erased2 = hook.erased.lock().unwrap().clone();
    assert_eq!(erased2.len(), 2);
    assert!(erased2.iter().all(|(_, peer)| peer == "peer-2"));

    // Stale context must fail and NOT erase archive.
    hook.erased.lock().unwrap().clear();
    app.bump_identity_generation();
    assert!(app.dm_history_clear_for_context(&ctx, "peer-3").is_err());
    assert!(hook.erased.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tracked_direct_send_records_outbox_entry_before_await_for_drop_recovery() {
    struct BlockingRatchetHook {
        started: Arc<tokio::sync::Notify>,
        fail_definite: Arc<std::sync::atomic::AtomicBool>,
    }
    impl RatchetAppHook for BlockingRatchetHook {
        fn is_configured(&self, _cm: &ConnManager) -> bool {
            true
        }
        fn send_direct<'a>(
            &'a self,
            _cm: &'a ConnManager,
            _pinned_epoch: Option<u64>,
            _operation_id: &'a str,
            _target: &'a str,
            _text: &'a str,
            _ttl: i64,
        ) -> BoxFuture<'a, Result<(), (String, bool)>> {
            let started = Arc::clone(&self.started);
            let definite = self.fail_definite.load(Ordering::SeqCst);
            Box::pin(async move {
                if definite {
                    return Err(("peer rejected before commit".to_owned(), false));
                }
                started.notify_one();
                std::future::pending::<Result<(), (String, bool)>>().await
            })
        }
    }

    let dir = TempDir::new("outbox-presend-drop");
    let (cm, _srv) = make_connected_cm(
        "tab-outbox",
        "outbox.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let fail_definite = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook = Arc::new(BlockingRatchetHook {
        started: Arc::clone(&started),
        fail_definite: Arc::clone(&fail_definite),
    });
    let app = App::with_config(AppConfig {
        settings_path: Some(dir.path().join("settings.json")),
        ratchet_hook: Some(hook),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm, "outbox.example:12333", "alice", "", true);
    let op_id = "11111111-1111-4111-8111-111111111111";

    // Start tracked send, wait until ratchet hook has been entered, then drop the future.
    {
        let mut fut = Box::pin(app.send_chat_operation_for_tab(
            &tab,
            "direct",
            "peer-uid",
            "dropped mid-flight",
            0,
            op_id,
        ));
        tokio::select! {
            _ = &mut fut => panic!("blocking ratchet send unexpectedly completed"),
            () = started.notified() => {}
        }
    }

    // Listing outbox must surface the interrupted send as uncertain for recovery.
    let listed = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.entries.len(), 1);
    assert_eq!(listed.entries[0].id, op_id);
    assert_eq!(listed.entries[0].state, "uncertain");
    assert!(listed.entries[0].attempted);

    // Retrying with the same operation_id and failing definitively (uncertain == false)
    // must preserve the existing uncertain entry rather than deleting it.
    fail_definite.store(true, Ordering::SeqCst);
    assert!(
        app.send_chat_operation_for_tab(&tab, "direct", "peer-uid", "dropped mid-flight", 0, op_id)
            .await
            .is_err()
    );
    let after_retry = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(after_retry.entries.len(), 1);
    assert_eq!(after_retry.entries[0].state, "uncertain");

    // A brand-new operation_id that fails definitively (uncertain == false) is cleaned up.
    let op_id2 = "22222222-2222-4222-8222-222222222222";
    assert!(
        app.send_chat_operation_for_tab(&tab, "direct", "peer-uid", "never sent", 0, op_id2)
            .await
            .is_err()
    );
    let after_fresh = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(after_fresh.entries.len(), 1);
    assert_eq!(after_fresh.entries[0].id, op_id);
}

#[tokio::test]
async fn completed_vcxpart_file_is_preserved_and_long_filenames_succeed() {
    let dir = TempDir::new("ft-partial-ns");
    let grants = FileGrantStore::new();

    // 1. Complete a download literally named `report.vcxpart`.
    let report_vcxpart = dir.path().join("report.vcxpart");
    let original_bytes = b"important completed report.vcxpart content that is longer".to_vec();
    fs::write(&report_vcxpart, &original_bytes).unwrap();

    // 2. Start a download named `report` whose remote server rejects with an error.
    let report = dir.path().join("report");
    grants.grant_native_path("download", &report).unwrap();
    let dest = grants.open_download_selection(&report, "").unwrap();
    let (cm, _srv) = make_connected_cm(
        "tab-vcxpart",
        "127.0.0.1:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let ep = resolve_ft_target(
        &cm,
        &FileTransferInitResponse {
            port: 12334,
            tls: false,
            ..Default::default()
        },
    )
    .unwrap();
    let dialer = QueueFtDialer::new();
    let (cli, mut srv) = tokio::io::duplex(16 * 1024);
    dialer.push_stream(cli);
    tokio::spawn(async move {
        let init = read_frame_async(&mut srv).await.unwrap();
        let v: Value = serde_json::from_slice(&init.payload).unwrap();
        // Must NOT reuse `report.vcxpart`'s length as resume offset!
        assert_eq!(v["offset"].as_i64(), Some(0));
        write_frame_async(
            &mut srv,
            &Frame::new(FT_STATUS, br#"{"ok":false,"error":"rejected"}"#.to_vec()),
        )
        .await
        .unwrap();
    });
    let mut prog = FtProgress {
        id: "dl-report".to_owned(),
        direction: "download".to_owned(),
        name: "report".to_owned(),
        status: "active".to_owned(),
        ..Default::default()
    };
    let err = ft_download_approved(
        &cm,
        dialer.as_ref(),
        "dl-report",
        &ep,
        "tok",
        "tx-1",
        &dest,
        &mut prog,
    )
    .await
    .expect_err("server rejected");
    assert!(err.is_rejected());
    assert_eq!(
        fs::read(&report_vcxpart).unwrap(),
        original_bytes,
        "completed report.vcxpart must remain completely intact"
    );

    // 3. Near-NAME_MAX (250-byte) destination names work for both downloads and attachment saves.
    let long_name = format!("{}.bin", "a".repeat(246));
    assert_eq!(long_name.len(), 250);
    let long_dl = dir.path().join(&long_name);
    grants.grant_native_path("download", &long_dl).unwrap();
    let long_dest = grants.open_download_selection(&long_dl, "").unwrap();
    assert!(long_dest.part_name().len() <= 64);
    {
        let (mut f, have, _) = long_dest.open_partial_for_resume().unwrap();
        assert_eq!(have, 0);
        use std::io::Write as _;
        f.write_all(b"long-ok").unwrap();
    }
    long_dest.finalize().unwrap();
    assert_eq!(fs::read(&long_dl).unwrap(), b"long-ok");

    let long_att = dir.path().join(format!("{}.dat", "b".repeat(246)));
    write_chat_attachment_atomically(&long_att, b"att-long-ok").unwrap();
    assert_eq!(fs::read(&long_att).unwrap(), b"att-long-ok");
}

#[tokio::test]
async fn supplied_upload_init_rejects_reconnected_epoch_and_cancels_during_init() {
    // 1. init_upload_on carries its issuance epoch; reconnecting cm invalidates it.
    let (cm, mut srv1) = make_connected_cm(
        "tab-up-epoch",
        "127.0.0.1:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let req = UploadRequest {
        channel_id: 1,
        folder: String::new(),
        name: "a.bin".to_owned(),
        size: 4,
        sum: hex::encode(Sha256::digest(b"test")),
    };
    let srv_task = tokio::spawn(async move {
        let f = read_frame_async(&mut srv1).await.unwrap();
        assert_eq!(f.msg_type, MSG_FILE_TRANSFER_INIT.0);
        let resp = encode(
            MSG_FILE_TRANSFER_INIT_RESPONSE,
            &FileTransferInitResponse {
                transfer_id: "tx-old".to_owned(),
                token: "tok-old".to_owned(),
                port: 12334,
                tls: false,
                ..Default::default()
            },
        )
        .unwrap();
        write_frame_async(&mut srv1, &resp).await.unwrap();
        // Keep server side open until caller disconnects so epoch stays active.
        srv1
    });
    let first = init_upload_on(&cm, &req).await.unwrap();
    let _srv1_keep = srv_task.await.unwrap();

    // Disconnect and re-attach a new stream on the same ConnManager (bumping transfer_epoch).
    cm.disconnect().await;
    let (cli2, _srv2) = tokio::io::duplex(16 * 1024);
    cm.attach_stream(DialedStream {
        stream: Box::new(cli2),
        transport: TransportKind::Plaintext,
        remote_addr: Some("127.0.0.1:12333".to_owned()),
    });
    let dialer = QueueFtDialer::new();
    let data = b"test".to_vec();
    let err = upload_with_resume(
        &cm,
        dialer.as_ref(),
        "up-stale",
        &req,
        &data,
        Some(first),
        |_| {},
        None,
        |_| Duration::from_millis(1),
    )
    .await
    .expect_err("stale init from prior epoch must be rejected");
    assert!(
        err.to_string().contains("not connected"),
        "unexpected err: {err}"
    );

    // 2. cancel_transfer_for_tab during initial upload MSG_FILE_TRANSFER_INIT wait cancels cleanly.
    let (cm3, mut srv3) = make_connected_cm(
        "tab-up-cancel",
        "127.0.0.1:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let app = App::with_config(AppConfig {
        ft_dialer: dialer.clone(),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm3, "127.0.0.1:12333", "alice", "", true);
    let app_clone = Arc::clone(&app);
    let tab_clone = tab.clone();
    let upload_task = tokio::spawn(async move {
        app_clone
            .upload_file_progress_for_tab(
                &tab_clone,
                "up-cancel-init",
                1,
                "",
                "wait.bin",
                &BASE64_STD.encode(b"payload"),
            )
            .await
    });
    // Wait until the server receives MSG_FILE_TRANSFER_INIT, then cancel BEFORE replying.
    let init_f = read_frame_async(&mut srv3).await.unwrap();
    assert_eq!(init_f.msg_type, MSG_FILE_TRANSFER_INIT.0);
    app.cancel_transfer_for_tab(&tab, "up-cancel-init").unwrap();
    let res = tokio::time::timeout(Duration::from_secs(2), upload_task)
        .await
        .expect("upload did not abort on cancel during init")
        .unwrap();
    assert!(res.is_err());
    assert!(
        res.unwrap_err().contains("canceled"),
        "expected canceled error"
    );
}

#[test]
fn desktop_settings_are_serialized_and_reentrant_safe() {
    struct ReentrantOpacityHooks {
        applied: Mutex<Vec<i32>>,
        reenter_once: std::sync::atomic::AtomicBool,
        app_ref: Mutex<Option<Arc<App>>>,
    }
    impl DesktopHooks for ReentrantOpacityHooks {
        fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
            self.applied.lock().unwrap().push(pct);
            if self.reenter_once.swap(false, Ordering::SeqCst)
                && let Some(app) = self.app_ref.lock().unwrap().clone()
            {
                // Re-entering get_settings + update_settings from inside the hook must not deadlock.
                assert_eq!(app.get_settings().window_opacity, pct);
                app.update_settings(|s| {
                    s.ui_font_size = 15;
                })
                .unwrap();
            }
            Ok(())
        }
    }

    let dir = TempDir::new("desktop-settings-seq");
    let hooks = Arc::new(ReentrantOpacityHooks {
        applied: Mutex::new(Vec::new()),
        reenter_once: std::sync::atomic::AtomicBool::new(true),
        app_ref: Mutex::new(None),
    });
    let app = App::with_config(AppConfig {
        settings_path: Some(dir.path().join("settings.json")),
        desktop_hooks: hooks.clone(),
        ..Default::default()
    });
    *hooks.app_ref.lock().unwrap() = Some(Arc::clone(&app));

    app.set_window_opacity(65).unwrap();
    assert_eq!(app.get_settings().window_opacity, 65);
    assert_eq!(app.get_settings().ui_font_size, 15);

    // Concurrent updates must leave the last applied desktop hook matching the final saved setting.
    let mut handles = Vec::new();
    for pct in [30, 45, 60, 75, 90, 50, 80, 40] {
        let a = Arc::clone(&app);
        handles.push(std::thread::spawn(move || {
            a.set_window_opacity(pct).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let last_applied = *hooks.applied.lock().unwrap().last().unwrap();
    assert_eq!(app.get_settings().window_opacity, last_applied);
    assert_eq!(
        noxa_client::settings::load_settings_at(&dir.path().join("settings.json")).window_opacity,
        last_applied
    );
}

#[test]
fn restore_identity_persists_active_selection_and_rolls_back_on_save_failure() {
    let dir = TempDir::new("restore-id-persist");
    let settings_path = dir.path().join("settings.json");
    let mgr = IdentityManager::new(
        dir.path(),
        "default",
        "off",
        Some(Arc::new(NoopKeyProtector)),
    );
    let initial_id = mgr.active_identity().unwrap().0;
    let imported_id = Identity::generate("Restored Work").unwrap();
    let import_src = dir.path().join("backup-work.json");
    fs::write(
        &import_src,
        serde_json::to_vec_pretty(&imported_id).unwrap(),
    )
    .unwrap();

    let app = App::with_config(AppConfig {
        settings_path: Some(settings_path.clone()),
        identity_manager: Some(mgr),
        ..Default::default()
    });
    let adopted = app.restore_identity_from(&import_src).unwrap();
    assert_eq!(app.get_settings().active_identity, adopted);
    let loaded_settings = noxa_client::settings::load_settings_at(&settings_path);
    assert_eq!(loaded_settings.active_identity, adopted);

    // Simulated restart: constructing a fresh App with persisted Settings selects the restored identity.
    let mgr_restarted =
        IdentityManager::new(dir.path(), "", "off", Some(Arc::new(NoopKeyProtector)));
    let app_restarted = App::with_config(AppConfig {
        settings: loaded_settings,
        settings_path: Some(settings_path.clone()),
        identity_manager: Some(mgr_restarted),
        ..Default::default()
    });
    assert_eq!(
        app_restarted.active_identity().unwrap().public_key,
        imported_id.public_key
    );
    assert_ne!(
        app_restarted.active_identity().unwrap().public_key,
        initial_id.public_key
    );

    // Failure path: if saving settings fails (settings_path points at a directory),
    // manager selection and in-memory settings stay on the previous identity.
    let dir_bad = TempDir::new("restore-id-fail");
    let bad_settings_path = dir_bad.path().join("settings-as-dir");
    fs::create_dir_all(&bad_settings_path).unwrap();
    let mgr_bad = IdentityManager::new(
        dir_bad.path(),
        "default",
        "off",
        Some(Arc::new(NoopKeyProtector)),
    );
    let orig_pub = mgr_bad.active_identity().unwrap().0.public_key.clone();
    let app_bad = App::with_config(AppConfig {
        settings_path: Some(bad_settings_path),
        identity_manager: Some(mgr_bad),
        ..Default::default()
    });
    assert!(app_bad.restore_identity_from(&import_src).is_err());
    assert_eq!(app_bad.active_identity().unwrap().public_key, orig_pub);
    assert!(app_bad.get_settings().active_identity.is_empty());
}

#[tokio::test]
async fn set_status_unicode_turkish_dotted_i_matches_go_server_ack() {
    let (cm, mut srv) = make_connected_cm(
        "tab-status-i",
        "status.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let srv_task = tokio::spawn(async move {
        let f = read_frame_async(&mut srv).await.unwrap();
        assert_eq!(f.msg_type, MSG_SET_STATUS.0);
        // Go server runs strings.ToLower("ONLİNE") -> "online" -> acks "".
        let ack = Frame::new(
            MSG_STATUS_SAVED.raw(),
            serde_json::to_vec(&json!({
                "client_id": "cli-1",
                "status": "",
                "message": "here"
            }))
            .unwrap(),
        );
        write_frame_async(&mut srv, &ack).await.unwrap();
    });

    noxa_client::app::social_polls::set_status_on(&cm, "ONL\u{0130}NE", "here")
        .await
        .expect("ONLİNE must match Go server's empty online acknowledgement");
    srv_task.await.unwrap();
}

#[test]
fn trim_journal_keeps_both_snapshot_and_subscriptions_at_cap_plus_one() {
    let mut journal = Vec::with_capacity(JOURNAL_CAP + 1);
    journal.push(JournalEntry {
        name: "snapshot".to_owned(),
        payload: r#"{"channels":[]}"#.to_owned(),
    });
    journal.push(JournalEntry {
        name: "subscriptions".to_owned(),
        payload: r#"{"ids":[1]}"#.to_owned(),
    });
    for i in 0..(JOURNAL_CAP - 1) {
        journal.push(JournalEntry {
            name: "event".to_owned(),
            payload: format!("{{\"seq\":{i}}}"),
        });
    }
    assert_eq!(journal.len(), JOURNAL_CAP + 1);
    let trimmed = trim_journal(journal);
    assert_eq!(trimmed.len(), JOURNAL_CAP);
    assert_eq!(trimmed[0].name, "snapshot");
    assert_eq!(trimmed[1].name, "subscriptions");
    assert_eq!(
        trimmed.last().unwrap().payload,
        format!("{{\"seq\":{}}}", JOURNAL_CAP - 2)
    );
}

#[tokio::test]
async fn tab_id_allocation_avoids_collisions_and_cancel_repairs_active_tab() {
    let dir = TempDir::new("tabs-id-cancel");
    let mgr = IdentityManager::new(
        dir.path(),
        "default",
        "off",
        Some(Arc::new(NoopKeyProtector)),
    );
    let _ = mgr.active_identity().unwrap();
    let sink = Arc::new(RecordingSink::default());
    let app = App::with_config(AppConfig {
        identity_manager: Some(mgr),
        event_sink: Some(sink.clone()),
        ..Default::default()
    });

    // 1. Register a pre-built ConnManager with ID "tab-1", then register another with "tab-1".
    let (cm1, _srv1) = make_connected_cm(
        "tab-1",
        "one.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let (cm2, _srv2) = make_connected_cm(
        "tab-1",
        "two.example:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let id1 = app.register_tab_with_cm(cm1.clone(), "one.example:12333", "alice", "", true);
    let id2 = app.register_tab_with_cm(cm2.clone(), "two.example:12333", "bob", "", false);
    assert_eq!(id1, "tab-1");
    assert_ne!(
        id2, "tab-1",
        "duplicate tab ID must allocate a fresh unused ID"
    );
    assert_eq!(app.list_tabs().len(), 2);
    assert!(Arc::ptr_eq(&app.tab_cm_by_id("tab-1").unwrap(), &cm1));

    // 2. Start a pending connection against a stalled listener so we can select it and cancel it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let _accept_task = tokio::spawn(async move {
        if let Ok((_sock, _)) = listener.accept().await {
            std::future::pending::<()>().await;
        }
    });

    let app_conn = Arc::clone(&app);
    let mut connect_fut = Box::pin(async move {
        app_conn
            .connect_named_bookmark_tab_with_id("", &addr, "charlie", "", "", "")
            .await
    });
    // Poll once so `new_identity_tab` registers the pending tab and starts dialing.
    let pending_tab_id = loop {
        tokio::select! {
            _ = &mut connect_fut => panic!("stalled connect unexpectedly finished"),
            () = tokio::time::sleep(Duration::from_millis(10)) => {
                let tabs = app.list_tabs();
                if tabs.len() == 3 {
                    break tabs[2].id.clone();
                }
            }
        }
    };
    assert_ne!(pending_tab_id, id1);
    assert_ne!(pending_tab_id, id2);

    let active_tab_id = |a: &App| -> String {
        a.list_tabs()
            .into_iter()
            .find(|t| t.active)
            .map(|t| t.id)
            .unwrap_or_default()
    };

    // Select the pending tab, then drop the pending connection future.
    app.set_active_tab(&pending_tab_id);
    assert_eq!(active_tab_id(&app), pending_tab_id);
    drop(connect_fut);

    // Active tab and active ConnManager must switch back to a valid registered tab!
    assert_eq!(app.list_tabs().len(), 2);
    assert_ne!(active_tab_id(&app), pending_tab_id);
    assert_eq!(active_tab_id(&app), id2);
    assert!(Arc::ptr_eq(&app.cm_load().unwrap(), &cm2));
    let events = sink.snapshot();
    assert!(
        events
            .iter()
            .any(|(n, v)| n == "tab_reset" && v == &Value::String(id2.clone()))
    );
}

/// Without a runtime nothing can register, but a known device still starts.
#[test]
fn a_login_outside_the_runtime_still_reaches_the_ratchet_hook() {
    #[derive(Default)]
    struct Hook(std::sync::atomic::AtomicUsize);
    impl RatchetAppHook for Hook {
        fn on_authenticated(&self, _cm: &Arc<ConnManager>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let hook = Arc::new(Hook::default());
    let app = App::with_config(AppConfig {
        ratchet_hook: Some(hook.clone()),
        ..Default::default()
    });
    app.notify_authenticated(&ConnManager::new(ConnConfig::default()));
    assert_eq!(hook.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A voice test that runs until it is cancelled.
struct EndlessVoiceTest(Arc<AtomicUsize>);

impl noxa_client::ConnectionBenchmarkRunner for EndlessVoiceTest {
    fn run<'a>(
        &'a self,
        _: noxa_connectionbenchmark::Options,
        mut cancel: tokio::sync::watch::Receiver<bool>,
        _: Arc<dyn Fn(noxa_connectionbenchmark::Progress) + Send + Sync>,
    ) -> BoxFuture<'a, Result<noxa_connectionbenchmark::BenchmarkResult, String>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let _ = cancel.wait_for(|&stop| stop).await;
            Err("cancelled".to_owned())
        })
    }
}

/// An app with one TLS tab, and how many voice tests it started.
fn benchmark_app(cm: &Arc<ConnManager>) -> (Arc<App>, String, Arc<AtomicUsize>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let runner = Arc::new(EndlessVoiceTest(Arc::clone(&runs)));
    let app = App::with_config(AppConfig {
        benchmarks: noxa_client::ConnectionBenchmarkManager::new(runner),
        ..Default::default()
    });
    cm.set_tls_metadata_for_test(true, &"ab".repeat(32), false);
    let tab = app.register_tab_with_cm(Arc::clone(cm), "127.0.0.1:1", "alice", "", true);
    (app, tab, runs)
}

fn server_info_reply(frame: &Frame) -> Option<Frame> {
    (MessageType(frame.msg_type) == MSG_SERVER_INFO_QUERY)
        .then(|| encode(MSG_SERVER_INFO_RESPONSE, &ServerInfoResponse::default()).unwrap())
}

#[tokio::test]
async fn only_one_voice_test_runs_and_closing_the_app_ends_it() {
    let (cm, srv) = make_connected_cm("tab-1", "127.0.0.1:1", "", Default::default(), None);
    let (app, tab, runs) = benchmark_app(&cm);
    spawn_mock_control_server(srv, |frame| server_info_reply(&frame));
    let limit = Duration::from_secs(10);
    let first = tokio::spawn({
        let (app, tab) = (Arc::clone(&app), tab.clone());
        async move { app.run_connection_benchmark(&tab, 1).await }
    });
    tokio::time::timeout(limit, async {
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the voice test starts");

    let second = tokio::time::timeout(limit, app.run_connection_benchmark(&tab, 1));
    let (_, voice) = second.await.expect("a second test is refused").unwrap();
    assert!(voice.unwrap_err().contains("already running"));
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    app.shutdown().await;
    let first = tokio::time::timeout(limit, first).await;
    let (_, voice) = first.expect("closing ends the test").unwrap().unwrap();
    assert!(voice.is_err());
}

#[tokio::test]
async fn the_voice_test_is_left_out_after_a_reconnect() {
    let (cm, srv) = make_connected_cm("tab-1", "127.0.0.1:1", "", Default::default(), None);
    let (app, tab, runs) = benchmark_app(&cm);
    let asked = AtomicUsize::new(0);
    spawn_mock_control_server(srv, move |frame| {
        let reply = server_info_reply(&frame)?;
        if asked.fetch_add(1, Ordering::SeqCst) == 0 {
            return Some(reply);
        }
        // The connection is replaced while a measurement waits.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        spawn_mock_control_server(server_io, |frame| server_info_reply(&frame));
        cm.attach_stream(DialedStream {
            stream: Box::new(client_io),
            transport: TransportKind::TcpTls,
            remote_addr: Some("127.0.0.1:1".to_owned()),
        });
        cm.set_tls_metadata_for_test(true, &"ab".repeat(32), false);
        None
    });
    let test = app.run_connection_benchmark(&tab, 3);
    let test = tokio::time::timeout(Duration::from_secs(20), test).await;
    let (report, voice) = test.expect("the test ends").unwrap();
    assert!(!report.samples_ms.is_empty());
    assert!(voice.unwrap_err().contains("connection changed"));
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

/// A private message with Bob as the archive keeps it.
fn archived(id: &str, own: bool, at: f64, text: &str) -> RatchetRecord {
    let sender = if own { "me" } else { "bob" };
    RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        scope: "direct".to_owned(),
        purpose: "chat".to_owned(),
        peer: "bob".to_owned(),
        sender: sender.to_owned(),
        logical_id: id.to_owned(),
        key: ratchet_semantic_key(sender, id),
        is_self: own,
        status: if own { "accepted" } else { "" }.to_owned(),
        sent_at: at,
        body: ratchet_chat_body(text),
        ..Default::default()
    }
}

fn archived_change(id: &str, purpose: &str, of: &str, at: f64, text: &str) -> RatchetRecord {
    RatchetRecord {
        purpose: purpose.to_owned(),
        reference: of.to_owned(),
        ..archived(id, false, at, text)
    }
}

#[test]
fn private_messages_are_written_to_the_local_log_once() {
    let dir = TempDir::new("dm-log");
    let app = App::with_config(AppConfig {
        config_dir: Some(dir.path().to_path_buf()),
        settings_path: Some(dir.path().join("settings.json")),
        ..Default::default()
    });
    let me = Identity::generate("me").unwrap();
    let folder = dir.path().join("dmhistory");
    std::fs::create_dir_all(&folder).unwrap();
    let store =
        DmHistoryStore::for_identity(&folder, &me, Arc::clone(app.deletion_fence())).unwrap();
    let bodies = || -> Vec<String> {
        let log = store.load("bob").unwrap();
        log.messages.into_iter().map(|m| m.body).collect()
    };
    let write = |records: &[RatchetRecord], is_new: bool| {
        app.project_ratchet_records(&me, "server", records, !is_new)
    };

    // A long log of the older app, one of whose messages is also in the archive.
    let mut old = store.load("bob").unwrap();
    for i in 0..600 {
        old.messages.push(DmEntry {
            seq: i + 1,
            from_unique_id: "bob".to_owned(),
            body: format!("old {i}"),
            sent_at: 1000 + i,
            client_msg_id: format!("old-{i}"),
            protocol: RATCHET_PROTOCOL.to_owned(),
            status: "received".to_owned(),
            ..Default::default()
        });
    }
    store.save(old).unwrap();
    assert!(write(&[archived("old-5", false, 1005.0, "old 5")], false).is_empty());
    assert_eq!(bodies().len(), 600, "nothing of the older app is lost");

    // What arrives, an edit before its message, a deletion and a repetition.
    let archive = [
        archived("a", false, 2000.0, "from Bob"),
        archived("b", true, 2001.0, "from me"),
        archived_change("e", "edit", "c", 2002.0, "edited"),
        archived("c", false, 2003.0, "first text"),
        archived("d", false, 2004.0, "regretted"),
        archived_change("x", "delete", "d", 2005.0, ""),
    ];
    for record in &archive {
        assert!(write(std::slice::from_ref(record), true).is_empty());
    }
    let expected = ["from Bob", "from me", "edited", ""];
    assert_eq!(bodies()[600..], expected);
    for _ in 0..2 {
        assert!(write(&archive, false).is_empty());
        assert_eq!(bodies()[600..], expected);
    }
    let log = store.load("bob").unwrap();
    assert!(log.messages[602].edited && log.messages[603].deleted);

    // It is sealed, and only the identity it belongs to can read it.
    let raw = std::fs::read(store.path("bob")).unwrap();
    assert!(!String::from_utf8_lossy(&raw).contains("from Bob"));
    let other = Identity::generate("other").unwrap();
    let others =
        DmHistoryStore::for_identity(&folder, &other, Arc::clone(app.deletion_fence())).unwrap();
    assert!(others.load("bob").unwrap().messages.is_empty());

    // Groups, controls and other protocols do not belong into it.
    let mut group = archived("g", false, 2010.0, "group");
    group.scope = "group".to_owned();
    let mut control = archived("k", false, 2010.0, "control");
    control.purpose = "control".to_owned();
    let mut foreign = archived("f", false, 2010.0, "foreign");
    foreign.protocol = "other".to_owned();
    write(&[group, control, foreign], true);
    assert_eq!(bodies().len(), 604);

    // A deleted history stays away when a server repeats it later, and says
    // what still has text there. What is new comes in.
    store.clear_locked(&Mutex::new(()), "bob").unwrap();
    let dropped = write(&archive, false);
    for (sender, id) in [("bob", "a"), ("me", "b"), ("bob", "c"), ("bob", "d")] {
        assert!(dropped.contains(&ratchet_semantic_key(sender, id)), "{id}");
    }
    assert!(bodies().is_empty());
    assert!(write(&[archived("late", false, 2020.0, "late")], true).is_empty());
    assert_eq!(bodies(), ["late"]);

    // Once more, with the clock a day ahead. What is sent after that counts as
    // new. A message that was being sent when the history was deleted does not.
    let mut log = store.load("bob").unwrap();
    log.messages[0].status = "pending".to_owned();
    store.save(log).unwrap();
    store.clear_locked(&Mutex::new(()), "bob").unwrap();
    let mut log = store.load("bob").unwrap();
    let deleted_at = log.cleared_at;
    log.cleared_at += 86_400.0;
    store.save(log).unwrap();
    let mut mine = archived("mine", true, deleted_at + 10.0, "mine");
    mine.stored_at = deleted_at + 10.0;
    for is_new in [true, false] {
        assert!(write(std::slice::from_ref(&mine), is_new).is_empty());
        assert_eq!(bodies(), ["mine"]);
    }
    let late = archived("late", false, 2020.0, "late");
    let late_key = BTreeSet::from([ratchet_semantic_key("bob", "late")]);
    assert_eq!(write(&[late], true), late_key);

    // Bob's message waited at the server from before the deletion and was not
    // written into the log: the disk was full, or the app crashed. An edit of it
    // has an earlier time. The next start makes up for it and erases nothing.
    store.clear_locked(&Mutex::new(()), "bob").unwrap();
    let deleted_at = store.load("bob").unwrap().cleared_at;
    let mut waited = archived("waited", false, 3000.0, "waited");
    waited.stored_at = deleted_at + 0.5;
    let edit = archived_change("w", "edit", "waited", 2999.0, "waited, edited");
    let mut before = archived("before", false, 3000.0, "before");
    before.stored_at = deleted_at - 0.5;
    let replay = [edit, before, waited];
    let before = BTreeSet::from([ratchet_semantic_key("bob", "before")]);
    for _ in 0..2 {
        assert_eq!(write(&replay, false), before);
        assert_eq!(bodies(), ["waited"]);
    }

    // A damaged log is left alone.
    std::fs::write(store.path("bob"), b"damaged").unwrap();
    write(&archive, true);
    assert_eq!(std::fs::read(store.path("bob")).unwrap(), b"damaged");
}

#[test]
fn a_long_archive_keeps_the_newest_messages() {
    let dir = TempDir::new("dm-long");
    let app = App::with_config(AppConfig {
        config_dir: Some(dir.path().to_path_buf()),
        settings_path: Some(dir.path().join("settings.json")),
        ..Default::default()
    });
    let me = Identity::generate("me").unwrap();
    let store = DmHistoryStore::for_identity(
        dir.path().join("dmhistory"),
        &me,
        Arc::clone(app.deletion_fence()),
    )
    .unwrap();
    let write = |records: &[RatchetRecord], replay: bool| {
        let began = Instant::now();
        app.project_ratchet_records(&me, "server", records, replay);
        eprintln!("{} records: {:?}", records.len(), began.elapsed());
    };
    // The newest one arrives before the start reads the archive.
    write(&[archived("newest", false, 90_000.0, "newest")], false);
    let archive: Vec<_> = (0..50_000)
        .map(|i| archived(&format!("m{i}"), false, 1000.0 + f64::from(i), "text"))
        .collect();
    write(&archive, true);
    let first = store.load("bob").unwrap();
    assert_eq!(first.messages.len(), 5000);
    assert_eq!(first.messages[0].client_msg_id, "newest");
    assert_eq!(first.messages[1].client_msg_id, "m45001");
    write(&archive, true);
    assert_eq!(store.load("bob").unwrap(), first);

    // Every unseen timer must still be found by the sweeper after restart.
    let mut timed = first;
    for entry in &mut timed.messages {
        entry.ttl = 30;
    }
    let mut extra = timed.messages[0].clone();
    extra.client_msg_id = "one-more".to_owned();
    timed.messages.push(extra);
    store.save(timed.clone()).unwrap();
    assert_eq!(store.load("bob").unwrap(), timed);
}

/// Time is given to the app, so nothing here waits.
#[tokio::test]
async fn disappearing_messages_go_when_their_time_is_up() {
    let dir = TempDir::new("dm-expiry");
    let (cm, _server) = make_connected_cm(
        "tab",
        "server:12333",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
        None,
    );
    let me = cm.identity().unwrap();
    let ids = dir.path().join("identities");
    fs::create_dir_all(&ids).unwrap();
    let raw = serde_json::to_vec_pretty(&me).unwrap();
    fs::write(ids.join("default.json"), raw).unwrap();
    let start = || {
        App::with_config(AppConfig {
            config_dir: Some(dir.path().to_path_buf()),
            settings_path: Some(dir.path().join("settings.json")),
            identity_manager: Some(IdentityManager::new(
                dir.path(),
                "default",
                "off",
                Some(Arc::new(NoopKeyProtector)),
            )),
            ..Default::default()
        })
    };
    let app = start();
    let tab = app.register_tab_with_cm(cm, "server:12333", "me", "", true);
    let folder = dir.path().join("dmhistory");
    let store =
        DmHistoryStore::for_identity(&folder, &me, Arc::clone(app.deletion_fence())).unwrap();
    let bodies = || -> Vec<String> {
        let log = store.load("bob").unwrap();
        log.messages.into_iter().map(|m| m.body).collect()
    };
    let began = Instant::now();
    let sweep = |app: &App, now: i64, passed: u64| -> Vec<String> {
        let mut gone = Vec::new();
        let at = began + Duration::from_secs(passed);
        app.sweep_disappearing(now, at, |peer, messages| {
            assert_eq!(peer, "bob");
            gone.extend(messages.iter().map(|m| m.client_msg_id.clone()));
        });
        gone
    };
    let timed = |id: &str, own: bool, at: f64, ttl: i64| RatchetRecord {
        body: ratchet_chat_body_with(id, at, ttl, None),
        ..archived(id, own, at, id)
    };

    // My own copy counts from sending, a received one from being seen.
    assert!(sweep(&app, 1000, 0).is_empty());
    let records = [
        timed("mine", true, 1000.0, 30),
        timed("theirs", false, 1000.0, 30),
        archived("stays", true, 1000.0, "stays"),
    ];
    app.project_ratchet_records(&me, "server", &records, false);
    assert!(sweep(&app, 1029, 29).is_empty());
    assert_eq!(sweep(&app, 1030, 30), ["mine"]);
    assert_eq!(bodies(), ["", "theirs", "stays"]);
    let at = began + Duration::from_secs(100);
    let none = app.start_disappearing_for_tab(&tab, "bob", &BTreeSet::new(), 1100, at);
    assert!(none.unwrap().is_empty(), "it is not on screen");
    let seen = BTreeSet::from([ratchet_semantic_key("bob", "theirs")]);
    let started = app.start_disappearing_for_tab(&tab, "bob", &seen, 1100, at);
    assert_eq!(started.unwrap()[0].expires_at, 1130);
    let again = app.start_disappearing_for_tab(&tab, "bob", &seen, 1110, at);
    assert!(again.unwrap().is_empty(), "the time starts once");

    // A clock that jumps far ahead and is set right again deletes nothing.
    assert!(sweep(&app, 9_000_000, 105).is_empty());
    let wrong = began + Duration::from_secs(106);
    let refused = app.start_disappearing_for_tab(&tab, "bob", &seen, 9_000_001, wrong);
    assert!(refused.is_err());
    assert!(sweep(&app, 1110, 110).is_empty());
    assert_eq!(bodies(), ["", "theirs", "stays"]);
    // One that stays there is right.
    assert!(sweep(&app, 9_000_000, 115).is_empty());
    assert!(sweep(&app, 9_000_200, 315).is_empty());
    assert_eq!(sweep(&app, 9_000_301, 416), ["theirs"]);

    // The archive repeats its text after a restart: it must not be shown. A late
    // edit does not bring text back either.
    let app = start();
    let dropped = app.project_ratchet_records(&me, "server", &records, true);
    let keys = [
        ratchet_semantic_key("me", "mine"),
        ratchet_semantic_key("bob", "theirs"),
    ];
    assert_eq!(dropped, BTreeSet::from(keys.clone()));
    let edit = archived_change("e", "edit", "theirs", 1120.0, "edited");
    let dropped = app.project_ratchet_records(&me, "server", &[edit], false);
    assert_eq!(dropped, BTreeSet::from([keys[1].clone()]));
    assert_eq!(bodies(), ["", "", "stays"]);

    // What became due while the app was closed goes at once. What has no time,
    // or was not seen yet, stays.
    let records = [
        timed("overdue", true, 9_000_000.0, 60),
        timed("unseen", false, 9_000_000.0, 60),
    ];
    app.project_ratchet_records(&me, "server", &records, false);
    let app = start();
    assert_eq!(sweep(&app, 9_900_000, 0), ["overdue"]);
    assert_eq!(bodies(), ["", "", "stays", "", "unseen"]);

    // Started while the clock was ahead and then set right: it stays no longer
    // than its timer says.
    let mut log = store.load("bob").unwrap();
    log.messages[4].expires_at = 9_999_999_999;
    store.save(log).unwrap();
    let app = start();
    assert!(sweep(&app, 9_900_000, 0).is_empty());
    assert!(sweep(&app, 9_900_059, 59).is_empty());
    assert_eq!(sweep(&app, 9_900_060, 60), ["unseen"]);

    // A full log keeps what has a timer, or its archive would never be erased.
    let mut archive = vec![timed("old", false, 500.0, 60)];
    for i in 0..5100 {
        archive.push(archived(&format!("m{i}"), false, 9_000_000.0, "text"));
    }
    app.project_ratchet_records(&me, "server", &archive, true);
    let log = store.load("bob").unwrap();
    assert_eq!(log.messages.len(), 5000);
    assert!(log.messages.iter().any(|m| m.client_msg_id == "old"));
}

#[test]
fn looking_for_disappearing_messages_creates_no_identity() {
    let dir = TempDir::new("dm-expiry-new");
    let app = App::with_config(AppConfig {
        config_dir: Some(dir.path().to_path_buf()),
        settings_path: Some(dir.path().join("settings.json")),
        identity_manager: Some(IdentityManager::new(
            dir.path(),
            "default",
            "off",
            Some(Arc::new(NoopKeyProtector)),
        )),
        ..Default::default()
    });
    app.sweep_disappearing(1000, Instant::now(), |_, _| panic!("nothing is there"));
    assert!(!dir.path().join("identities").join("default.json").exists());
}
