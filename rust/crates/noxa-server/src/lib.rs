//! Control-channel server (`noxa-server`, Phase 6 Waves 6A + 6B + 6C-1 + 6C-2 +
//! 6D + 6E-1 — complete port of `internal/server/`):
//! - Hub, dependencies, cancellable concurrency primitives & verified secrets cache
//! - Control TCP + TLS 1.3 (`aws-lc-rs`, zero `ring`) & external stream transport
//! - UDP ping/pong probe listener & per-IP token-bucket rate limiter
//! - Anti-raid ingress shield & proof-of-work pre-auth gate
//! - Pre-authentication admission caps (RAII permits) & per-session request budgets
//! - Authentication handshakes, sessions, resumption & update handover
//! - Presence status, pokes, reconnect/update grace & channel subscriptions
//! - Runtime server configuration, overview snapshots, ban listing, display/spoken
//!   names & scheduled shutdown / terminal events
//! - Linked devices, link ceremony, signed revocations, idle expiry & DM device
//!   binding/fanout/endorsement/history transfer (Wave 6B)
//! - WebAuthn passkeys, E2EE key directory, `ChatKeyManager` scope key rotation &
//!   X3DH prekeys (Wave 6B)
//! - Olm authenticated directory, admission ledger, rate budgets & doorbells (Wave 6B)
//! - Web Push delivery/retry/filters/read-sync & avatar/icon/banner/complaint/
//!   client-info/screenshare extras (Wave 6B)
//! - Channels, chat, chat keys/migration/chatx, conversations, discussions,
//!   polls, webhooks, rules & moderation (Wave 6C-1)
//! - File transfers, confined assets/avatars/icons/banners, animation & chunk
//!   cache, and link previews (Wave 6C-2)
//! - Voice, video, media E2EE/seats/limits, streams, diagnostics, managed relay
//!   & private calls (Wave 6D)
//! - Roles, admin, reconciliation & integration bridge (Wave 6E-1)
//! - Modular frame dispatcher with [`ExtensionDispatcher`] hooks.

pub mod auth_handlers;
pub mod budget;
pub mod client_minimum;
pub mod config_overview;
pub mod deps;
pub mod devices;
pub mod dispatch;
pub mod dm_devices;
pub mod e2e_handlers;
pub mod hub;
pub mod olm;
pub mod passkeys;
pub mod presence;
pub mod push_extras;
pub mod session_resume;
pub mod shield;
pub mod subscriptions;
pub mod sync_utils;
pub mod transport;
pub mod udp;

// Phase 6 Wave 6C-1 — Channels, Chat, Chat Keys/Migrate/ChatX, Conversations,
// Discussions, Polls, Webhooks, Rules & Moderation.
pub mod channel_handlers;
pub mod chat_handlers;
pub mod chat_keys;
pub mod chatx_handlers;
pub mod content_ext;
pub mod content_store;
pub mod conversations;
pub mod polls_webhooks;
pub mod rules_moderation;

// Phase 6 Wave 6D: Voice, Video, Media E2EE, Limits, Streams, Relay, Private Calls
pub mod media_e2ee;
pub mod media_ext;
pub mod media_limits;
pub mod private_calls;
pub mod relay_handlers;
pub mod stream_diagnostics;
pub mod video_streams;
pub mod voice_handlers;

// Phase 6 Wave 6E-1 — Role Management, Role Channel API, Reconciliation &
// Integration Bridge (`RolesAdminExtension` + `RoleIntegrationBridge`).
pub mod role_admin_ext;
pub mod role_channel_api;
pub mod role_integrations;
pub mod role_management;
pub mod role_reconcile;

pub use auth_handlers::{
    AUTH_CHALLENGE_TTL, AuthIdentity, INTEGRATION_ONLY_REASON, dedupe_nickname_against,
    new_guest_unique_id,
};
pub use budget::{
    DEFAULT_GUEST_SESSIONS_PER_ADDRESS, MAX_PREAUTH_AUTH_REQUESTS, MAX_PREAUTH_CONNECTIONS,
    MAX_PREAUTH_PER_IP, PREAUTH_FRAME_LIMIT, PreauthAdmission, PreauthPermit, SessionRequestBudget,
};
pub use client_minimum::{bound_login_rejection, bound_login_rejection_for};
pub use config_overview::{
    EVENT_NICKNAME_CHANGED, EVENT_SHUTDOWN_SCHEDULED, SPEECH_SYNTHESIS_BURST,
    SPEECH_SYNTHESIS_WINDOW, TERMINAL_EVENT_TIMEOUT, ban_value_for, load_persisted_server_config,
    shutdown_seconds,
};
pub use deps::{
    AuditStore, AuthBackend, AuthServiceBackend, AuthorityHandle, BackendError, BanAdminStore,
    ChannelBackend, ChannelManagerBackend, ChatKeySealer, ComplaintStore,
    ConversationMembersBackend, Deps, DeviceMessageStore, DeviceProofHook, DeviceStore,
    EventBusHook, ExtensionDispatcher, FileTransferBackend, IceServersFn, ObserveSnapshotFn,
    OlmAdmissionStore, OlmDirectoryStore, PasskeyStore, PgStoreBackend, PreKeyStore, PushSender,
    PushStore, RecorderServiceBackend, RecordingBackend, RoleAuthorityBackend, RolePolicyLease,
    RulesBackend, ScopeKeyStore, ServerSettingsStore, SpeechNamesBackend,
    SpeechNamesServiceBackend, SpoolBackend, StaticRoleAuthority, TrafficHistoryBackend,
    TrafficRecorderBackend, VerifyServerPasswordFn, VoiceBackend, WebPushSender,
    WebRtcVoiceBackend,
};
pub use devices::{
    DEVICE_EXPIRY_INTERVAL, DEVICE_IDLE_REVOKE, DEVICE_IDLE_WARN, DEVICE_LINK_MAX_PROOF_FAILURES,
    DEVICE_LINK_TTL, DeviceLinks, DeviceSessionIndex, EVENTBUS_DEVICE_CHANGED_TYPE,
    LINK_CODE_ALPHABET, LINK_CODE_LENGTH, device_info, format_link_code, normalize_link_code,
    valid_device_x25519, verify_revocation_signature,
};
pub use dispatch::allowed_while_rules_pending;
pub use dm_devices::{HISTORY_PAGE, HISTORY_TTL};
pub use e2e_handlers::{KEY_LOOKUP_WINDOW, KEY_LOOKUPS_PER_WINDOW, MAX_PUBLISHED_ONE_TIME_PREKEYS};
pub use hub::{
    COMMITTED_REPLY_TIMEOUT, Client, ClientStats, DispatchError, ERR_CODE_CONFLICT,
    ERR_CODE_MALFORMED, ERR_CODE_NOT_AUTHENTICATED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, ERR_CODE_UNKNOWN, EVENT_ANNOUNCEMENT, EVENT_CHANNEL_CREATED,
    EVENT_CHANNEL_DELETED, EVENT_CHANNEL_UPDATED, EVENT_CHAT, EVENT_KICKED, EVENT_USER_JOINED,
    EVENT_USER_LEFT, EVENT_USER_MOVED, GLOBAL_CHAT_SCOPE, METADATA_WRITE_CEILING,
    ROLE_CHANNEL_DELIVERY, ROLE_RESYNC_DELIVERY, ROLE_RESYNC_PAYLOAD, ROLE_WRITE_CEILING, Server,
    TcpServer, UserEvent, event_envelope, ewma_rtt, goodbye_is_update, new_client_id,
    snapshot_recovers, structural_payload, system_time_to_go,
};
pub use olm::{
    EVENT_OLM_PENDING, MEDIA_E2EE_MAX_VOICE, MediaSeatTracker, OLM_ACCOUNT_ADMISSION_FRAMES,
    OLM_ACCOUNT_CONTROL_BEGINS, OLM_ADMISSION_FRAMES, OLM_BUDGET_WINDOW, OLM_CONTROL_BEGINS,
    OLM_CONTROLS_PER_TARGET, OLM_DOORBELL_INTERVAL, OLM_DRAIN_FRAMES, OlmBudgets, OlmDoorbells,
};
pub use passkeys::{
    PASSKEY_CEREMONY_TTL, PasskeyCeremony, StoredAuthenticator, StoredCredential,
    StoredCredentialFlags, passkey_infos, verify_passkey_certificate_issuer,
};
pub use presence::{
    EVENT_POKE, EVENT_STATUS_CHANGED, MAX_POKE_ENTRIES, MAX_STATUS_MESSAGE, POKE_COOLDOWN,
    PRESENCE_DEPARTURE_WINDOW, PRESENCE_RECONNECT_WINDOW, PRESENCE_STALE_AFTER,
    PRESENCE_TRACKER_MAX, PRESENCE_UPDATE_WINDOW, PokeTracker, PresenceTracker,
    classify_departure_reason, is_valid_status, updating_ghost,
};
pub use push_extras::{
    DEFAULT_PUSH_DESKTOP_DELAY, EVENT_AVATAR_CHANGED, EVENT_CHANNEL_ICON_CHANGED,
    EVENT_SCREENSHARE_CHANGED, EVENT_SERVER_BANNER_CHANGED, MAX_COMPLAINT_REASON_BYTES,
    MAX_MENTION_PUSHES, PUSH_CALL_TTL, PUSH_CONCURRENCY, PUSH_DESKTOP_ACTIVE_WINDOW,
    PUSH_KIND_CALL, PUSH_KIND_CLEAR, PUSH_KIND_CONVERSATION, PUSH_KIND_DM, PUSH_KIND_MENTION,
    PUSH_KIND_POKE, PUSH_MAX_FAILURES, PUSH_MESSAGE_TTL, PUSH_PER_USER, PUSH_RECORD_TIMEOUT,
    PUSH_SEND_DEADLINE, PUSH_SHOWN_MEMORY, PushNotice, PushState, ValidatedImage, decode_image,
    in_quiet_hours, push_filtered, push_topic, read_tag, silent_push_revokes,
};
pub use session_resume::{
    DEFAULT_HANDOVER_COMMIT_WINDOW, DEFAULT_HANDOVER_STANDBY_WINDOW, EVENT_STREAM_WATCH_RESUME,
    HandoverStandby, RESUME_GRACE_WINDOW, RESUME_TAKEOVER_WAIT, RESUME_TOKEN_MAX, ResumeEntry,
    ResumeParked, ResumeStore, ResumeWatch, resume_binding,
};
pub use shield::{
    IngressShield, IngressShieldState, POW_CHALLENGE_TTL, PowState, SHIELD_OVERRIDE_NONE,
    SHIELD_OVERRIDE_OFF, SHIELD_OVERRIDE_ON, ShieldTransition, default_shield_settings,
    shield_override_label,
};
pub use subscriptions::{MAX_SUBSCRIBE_TARGETS, MAX_SUBSCRIPTIONS};
pub use sync_utils::{
    ContextMutex, ContextMutexGuard, SlidingRateLimiter, VERIFIED_SECRETS_MAX, VerifiedSecrets,
};
pub use transport::{
    ConnectionRejectedError, ExternalConnInfo, FAST_HEARTBEAT_CHECK, FAST_HEARTBEAT_STALL,
    FAST_SERVER_PING_INTERVAL, PING_WRITE_TIMEOUT, SERVER_PING_INTERVAL, build_tls13_server_config,
    dispatch_close_reason, read_frame_limit_async, write_frame_async,
};
pub use udp::{
    IpRateLimiter, MAX_IP_RATE_BUCKETS, UDP_BUCKET_IDLE_TTL, UDP_INBOUND_CAP, UDP_MTU,
    UDP_SWEEP_INTERVAL, UDP_WORKER_COUNT, UdpServer, UdpStats,
};

// Wave 6C-1 exports
pub use channel_handlers::{
    ChannelDeletedEvent, ChannelUpdatedEvent, MAX_CONCURRENT_DELETED_RECORDER_STOPS,
    channel_updated_event_for,
};
pub use chat_handlers::{
    ERR_DM_UPDATE_REQUIRED, ERR_GUEST_OFFLINE, ERR_PLAINTEXT_CHAT, ERR_SERVER_SEALED_DM,
    MAX_CHAT_BYTES, MAX_CLIENT_MSG_ID_BYTES, MAX_UNIQUE_ID_BYTES, SPOOL_AWAIT_MAX_STALE,
    SPOOL_AWAIT_TTL, SPOOL_DELIVERY_BUDGET, SPOOL_DELIVERY_PASSES, SPOOL_DELIVERY_TIMEOUT,
    SPOOL_PAGE_SIZE, bounded_chat_ids, canonical_dm_key, extract_role_mention_ids,
    valid_acknowledged_chat,
};
pub use chat_keys::{
    BACKFILL_MARKER, BACKFILL_PAGE_SIZE, ChatKeyError, ChatKeyFailureFn, ChatKeyManager,
    DEAD_TUPLE_WARNING, MAX_ARCHIVAL_GENERATIONS, MAX_KEYS_PER_RESPONSE, box_open_anonymous,
    box_seal_anonymous, encrypt_legacy_chat_history, generate_x25519_keypair, open_scope_body,
    seal_scope_body, secretbox_open, secretbox_seal,
};
pub use chatx_handlers::{
    CHAT_FILTERS_KEY, ChatFilterCache, ChatFilters, EVENT_CHAT_DELETED, EVENT_CHAT_EDITED,
    EVENT_CHAT_PINNED, EVENT_CHAT_REACTION, EVENT_CHAT_UNPINNED, EVENT_DM_DELIVERED, EVENT_DM_READ,
    EVENT_EMOJI_ADDED, EVENT_EMOJI_REMOVED, EVENT_EMOJI_RENAMED, EVENT_TYPING,
    OwnedSlowReservation, SlowReservation, SlowTracker, SpamTracker, TypingEvent, TypingTracker,
    body_digest, canonical_link_host, chat_history_entry, host_in_list, link_hosts,
    mentions_nickname, normalize_list, sealed_setting, split_list, strip_attachment_refs,
    valid_emoji_name,
};
pub use content_ext::{ChatContentExtension, CompositeExtensionDispatcher};
pub use content_store::{
    BanWriteStore, ChannelInviteStore, ChatStore, ContentServerHooks, ContentStoreError,
    ConversationStore, DiscussionStore, EmojiAssetInfo, EmojiAssetStore, FsEmojiAssetStore,
    InMemoryEmojiAssetStore, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS,
    PgContentStore, PollStore, SpoolStore, WebhookAuthorizeFn, WebhookDeliveryError, WebhookStore,
    decode_asset_image, decode_asset_image_bounded,
};
pub use conversations::{
    CONVERSATION_ACTIVITY_REVOCATION_WINDOW, CONVERSATION_FILE_ACCESS_TTL, CONVERSATION_FILE_ROOT,
    ConversationActivityRevocations, ConversationFileAccess, ERR_CONVERSATION_FILE_DENIED,
    EVENT_CONVERSATION_CHANGED, EVENT_CONVERSATION_READ, EVENT_CONVERSATION_TYPING,
    EVENT_DISCUSSION_CHANGED, apply_conversation_calls, canonical_conversation_id,
    conversation_folder_id, conversation_folder_reserved, filter_conversation_folders,
    hide_foreign_sealed_files, valid_conversation_attachment_name,
};
pub use polls_webhooks::{
    EVENT_POLL_CHANGED, INCOMING_WEBHOOK_TIMEOUT, IncomingWebhookProcessor, IncomingWebhookRequest,
    IncomingWebhookResponse, MAX_CONCURRENT_WEBHOOKS, MAX_WEBHOOK_BODY_BYTES, port_from_address,
    validate_webhook_resolved_ip, validate_webhook_url,
};
pub use rules_moderation::{
    EVENT_MEMBER_VOICE_CHANGED, KickEvent, ban_expiration, ban_expiration_millis, guest_ban_ip,
};

// Phase 6 Wave 6D re-exports
pub use media_e2ee::{
    EVENT_MEDIA_DEVICE_CHANGED, MediaDeviceEvent, MediaE2eeConfig, MediaSeatId, MediaSeats,
    RecordingNotice, RecordingNoticeManager, SeatUndo, acknowledge_media_control,
    broadcast_channel_updated, media_e2ee_error,
};
pub use media_ext::{MediaExtension, MediaExtensionBuilder};
pub use media_limits::{
    MEDIA_LIMITS_NOTIFICATION, MediaLimitsCommitter, MediaLimitsError, MediaLimitsManager,
    PersistMediaLimitsFn, WebRtcMediaLimitsCommitter,
};
pub use private_calls::{
    CallPushNotice, ERR_CALL_KEY_UNAVAILABLE, EVENT_PRIVATE_CALL, EVENT_PRIVATE_CALL_SIGNAL,
    GroupCallBuilderFn, MAX_CALL_SIGNAL_BYTES, MAX_LIVE_PRIVATE_CALLS, MIN_CALL_SIGNAL_RAW_BYTES,
    PRIVATE_CALL_RETIRE_DELAY, PRIVATE_CALL_RING_TIMEOUT, PgPrivateCallStore, PrivateCallStore,
    PrivateCallsManager, PushNotifyHook, is_valid_uuid, new_uuid_v4, project_call,
};
pub use relay_handlers::{
    RELAY_ACTIVITY_WINDOW, RELAY_MAINTAIN_INTERVAL, RELAY_REVOKE_COOLDOWN, RelayState,
    handle_relay, maintain_relay_authorization, reconcile_relay, relay_allowed,
};
pub use stream_diagnostics::{
    DiagnosticHttpResponse, MAX_STREAM_OPERATOR_QUERY_BYTES, MAX_STREAM_OPERATOR_RESPONSE_BYTES,
    MAX_STREAM_STATUS_LOG_BYTES, MAX_STREAM_TIMING_QUERY_BYTES, StreamRouteResult,
    StreamTimingResult, attach_video_sender_report, enrich_stream_operator_snapshot,
    handle_stream_operator_diagnostics_http, handle_stream_route_diagnostics_http,
    handle_stream_timing_diagnostics_http, is_direct_loopback, log_stream_status,
    stream_diagnostics, stream_operator_filter, stream_route_query, stream_timing_query,
};
pub use video_streams::{
    EVENT_STREAM_UPLOAD_CHANGED, EVENT_STREAM_WATCH_STARTED, MAX_STREAM_CONTROL_SMALL_PAYLOAD,
    StreamWatchStartedEvent, handle_video_stream_control, notify_stream_upload_changed,
    publish_video_with_mode, visible_stream_viewers, watch_video_with_codecs,
};
pub use voice_handlers::{
    ChannelLifecycleBackend, ChannelLifecycleStartFn, EVENT_AUDIO_STATE_CHANGED, EVENT_POSITION,
    EVENT_PRIORITY_SPEAKER_CHANGED, EVENT_SPEAKING_CHANGED, EVENT_VOICE_QUEUE_CHANGED,
    EVENT_WHISPER, MAX_VOICE_DIAGNOSTICS_CLIENTS, MAX_VOICE_HISTORY_POINTS, MediaRecorderBackend,
    MediaVoiceBackend, POSITION_UPDATE_MIN_INTERVAL, PositionEvent, PrioritySpeakerEvent,
    SpeakingEvent, StartedRecording, TalkDecision, VOICE_CONNECT_GRACE, VOICE_HISTORY_WINDOW_MS,
    VOICE_REPORT_STALE_MS, VOICE_TELEMETRY_MIN_INTERVAL, VoiceBackendError, VoiceConnecting,
    VoiceState, WebRtcMediaVoiceBackend, WhisperEvent, correlate_voice_path,
    handle_audio_state_set, handle_ice_candidate, handle_position_update, handle_priority_speaker,
    handle_recording_control, handle_screen_share, handle_video_quality,
    handle_voice_diagnostics_http, handle_voice_queue, handle_voice_telemetry,
    handle_webrtc_answer, handle_webrtc_offer, handle_whisper_set, refresh_role_publishers,
    resolve_talk, same_voice_queue, with_role_channel_lease, write_voice_signal,
};

// Phase 6 Wave 6C-2 — Files, Assets, Avatars, Animation/Cache & Link Previews.
pub mod asset_handlers;
pub mod avatar_cache;
pub mod file_handlers;
pub mod files_assets_ext;
pub mod link_preview_handlers;

pub use asset_handlers::{
    ASSET_DIR_MODE, ASSET_FILE_MODE, ASSET_IMAGE_DECODE_SEMAPHORE, ASSET_IMAGE_FORMATS, AssetError,
    AssetImage, AssetImageFormat, AssetOperationGuard, AssetStorage, DecodeSlots,
    MAX_ASSET_IMAGE_BYTES, MAX_ASSET_IMAGE_DIMENSION, MAX_ASSET_IMAGE_PIXELS,
    MAX_ASSET_VALIDATION_ENTRIES, MAX_CONCURRENT_IMAGE_DECODES, NamespaceLockGuard,
    acknowledge_asset, asset_format_for_decoder, asset_format_for_extension, asset_image_path,
    asset_modes_enforce_access, asset_reply, asset_storage_security_warnings, avatar_asset_base,
    decode_image as decode_static_asset_image, discover_channel_icon_ids, inspect_asset_image,
    inspect_asset_image_with_slots, skip_gif_sub_blocks, validate_asset_component,
    validate_asset_dir, validate_asset_image, validate_static_image_container,
    with_asset_image_decode_slot,
};
pub use avatar_cache::{
    AVATAR_CHUNK_CACHE_SIZE, AVATAR_CHUNK_CACHE_TTL, AVATAR_PREVIOUS_DIR, AVATAR_PREVIOUS_TTL,
    AvatarChunkCache, AvatarChunkEntry, AvatarWebPFrame, MAX_AVATAR_ANIMATION_PIXELS,
    MAX_AVATAR_FRAMES, avatar_dimensions, avatar_sum, decode_avatar_image, inspect_avatar_image,
    preflight_avatar_gif, preflight_avatar_webp, spawn_avatar_pruner, validate_image_for_directory,
    webp_chunk,
};
pub use file_handlers::{
    FileTransferServerAdapter, FileTransferService, FileTransferServiceError, RoleFileAccessGuard,
    TransferKeepPredicate, acknowledge_file, file_capability, file_entries, parse_file_listen_port,
    role_file_context, role_transfer_client,
};
pub use files_assets_ext::FilesAssetsExtension;
pub use link_preview_handlers::{
    MAX_INFLIGHT_PREVIEW_USERS, PreviewInFlightGuard, PreviewInFlightTracker,
};

// Wave 6E-1 exports
pub use role_admin_ext::RolesAdminExtension;
pub use role_channel_api::{
    ChannelManagerRoleWriter, FileTransferTicket, RoleBanOutcome, RoleChannelWriter,
    RoleFileTransferOps, build_role_channel_state, role_channel_settings,
};
pub use role_integrations::{
    AuthServiceIntegrationAuth, ChatContentFiltersAdapter, IntegrationAuthenticator,
    IntegrationFiltersBackend, IntegrationScopeStore, MAX_INTEGRATION_EVENT_BYTES,
    MAX_INTEGRATION_SNAPSHOT_ITEMS, MediaLimitsBackend, RoleIntegrationBridge, RulesInspectBackend,
    device_info_from_store, integration_snapshot, project_integration_event,
};
pub use role_management::{
    AvatarReadHook, BanInsertStore, BanPageStore, BulkChatDeleteStore, CustomMetadataStore,
    ExclusivePolicyGuard, FullAuthorityHandle, InMemoryReconcileFn, InMemoryRoleAuthority,
    IntegrationDeviceStore, PgRoleStore, PolicyCommitFn, PolicyEffectFn, PolicyLease,
    PolicyValidateFn, ROLE_MUTATION_TIMEOUT, ROLE_POLICY_LEASE_TIMEOUT, RoleComplaintStore,
    RoleFuture, RoleGuestStore, RoleMemberStore, RolePolicyAuthority, SharedPolicyGuard,
    VoiceDiagnosticsHook, build_access_check, build_role_client_info, build_role_state,
    can_remove_issued_ban, check_message_role_access, project_audit_entry, role_change_result,
    role_guest, role_inspection_allowed, send_role_mgmt_error,
};
pub use role_reconcile::{
    ChannelManagerReconciler, OwnChannelMoveTracker, RECONCILE_FANOUT_WORKERS, ReconcileMediaHooks,
    RecordingOwnershipTracker, RoleChannelReconciler, RoleOfferLeaseGuard, compute_snapshot_digest,
};
