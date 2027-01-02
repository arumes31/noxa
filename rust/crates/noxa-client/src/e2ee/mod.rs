//! Client E2EE, Media E2EE, Devices, Revocations, Olm Directory, and Direct
//! Messaging layer (Phase 7 Wave 7C-2 — port of `client/e2e.go`,
//! `client/media_e2ee.go`, `client/call_media_e2ee.go`, `client/devices.go`,
//! `client/device_revocations.go`, `client/signed_device_revocations.go`,
//! `client/olm_directory.go`, `client/dm_binding.go`, `client/dm_changes.go`,
//! `client/dm_context.go`, `client/dm_devices.go`, `client/dm_disappearing.go`,
//! `client/dm_history_copy.go`, and `client/dm_identity_trust.go`).

pub mod call_media_e2ee;
pub mod chat_e2ee;
pub mod device_revocations;
pub mod devices;
pub mod dm_binding;
pub mod dm_changes;
pub mod dm_context;
pub mod dm_devices;
pub mod dm_disappearing;
pub mod dm_history_copy;
pub mod dm_identity_trust;
pub mod known_devices;
pub mod media_e2ee;
pub mod nacl;
pub mod olm_directory;
pub mod signed_device_revocations;
pub mod unreadable;

pub use call_media_e2ee::{
    CALL_MEDIA_SCOPE_TYPE, CALL_MEDIA_STATE_TTL, CallMediaStateCache, ERR_CALL_MEDIA_SCOPE,
    ERR_CALL_MEDIA_TARGET, call_media_target_allowed, check_call_media_key_target,
    is_canonical_uuid,
};
pub use chat_e2ee::{
    ATTACHMENT_CHUNK_LENGTH_BYTES, ATTACHMENT_CHUNK_MAX_CIPHERTEXT_BYTES, ATTACHMENT_CHUNK_SIZE,
    ATTACHMENT_GCM_HEADER, CacheClock, DECRYPT_FAILED_TEXT, DM_HISTORY_KEY_LABEL,
    DM_MODE_DOWNGRADED, DmChangeRecorder, E2eeConnectionState, E2eeController, E2eeDiagnostics,
    E2eeTransport, E2eeTransportError, ERR_PEER_NO_E2E_KEY, FetchClaim, LEGACY_DM_REPLAY_CAP,
    LegacyDmReplay, MAX_ASYNC_DECRYPTS, MAX_KEY_REQUEST, MAX_PENDING_DM_CHANGE_DECRYPTS,
    MAX_SCOPE_DECRYPT_WAITERS, MISSING_KEY_TEXT, PUB_KEY_CACHE_CAPACITY, PUB_KEY_CACHE_TTL,
    PeerKeyLookup, PubKeyCache, RATCHET_CIPHER_DESCRIPTION, REFUSED_KEY_TEXT, REFUSED_PLAIN_TEXT,
    RequestFailure, SCOPE_KEY_RETRY, SCOPE_KEY_WAIT, ScopeDecryptWork, ScopeKeyStore,
    TrustResetHook, contact_safety_number, dm_history_key, finish_event_field, json_int64,
    json_uint32, open_dm, open_file, open_file_limited, open_scope, opened_chat_text,
    parse_dm_public_key, pinned_safety_number, present_chat, rewrap_chat, scope_of,
    seal_channel_key_anonymous, seal_dm, seal_file, seal_scope,
    sealed_attachment_size_for_plaintext, signed_e2e_key_record, unseal_channel_key, verified_mode,
};
pub use device_revocations::{
    OwnDeviceRevocations, OwnRevocationsStore, own_revocations_path, read_own_revocations,
    sync_own_revocations_on_start, sync_own_revocations_to_ratchet, without_own_revoked_devices,
};
pub use devices::{
    DEVICE_ACTIVITY_INTERVAL, DEVICE_LINK_TTL, DeviceEventView, DeviceLinkKeys, DeviceLinkState,
    DeviceLinkView, DeviceView, DeviceWarning, ERR_DEVICES_UNSUPPORTED, ERR_LINK_RESULT_UNKNOWN,
    HIDDEN_ROW, ProcessedDeviceEvent, build_activity_request, build_cancel_device_link_request,
    build_confirm_device_request, build_create_link_request, build_decide_device_link_request,
    build_device_link_view, build_list_devices_request, build_publish_key_claim_request,
    build_rename_device_request, build_report_read_request, build_signed_revoke_request,
    connected_host, device_key_number, device_label, device_link_qr, hidden_key_revoke_error,
    listed_keys, mark_trusted_devices, mark_unconfirmed_devices, own_device_listed,
    process_device_event, same_host, shared_key_revoke_error, valid_claimed_device_keys,
};
pub use dm_binding::{
    ERR_DEVICE_UNCONFIRMED, encrypt_failure, is_recipient_devices_stale, is_recipient_key_stale,
    is_self_device_trusted, send_chat_with_key_retry_ops,
};
pub use dm_changes::{
    DM_PENDING_MAX, DM_PENDING_TTL, DmChange, DmChangedEvent, DmPendingChanges,
    ERR_DM_CHANGE_NOT_DELIVERED, ERR_DM_CHANGE_NOT_OWN, ERR_DM_CHANGE_UNSUPPORTED,
    apply_dm_change_entry, dm_history_apply_change_with, own_direct_message_protocol,
    process_received_dm_change, record_dm_change,
};
pub use dm_context::{
    ChatExportResult, DM_HISTORY_EXT, DM_HISTORY_LOG_MAX, DM_SEARCH_DEFAULT_MAX, DmEntry,
    DmHistoryContext, DmHistoryContextGuard, DmHistoryHost, DmHistoryStore, DmLog, DmPeer,
    DmSearchResult, ERR_DM_HISTORY_CONTEXT_CHANGED, chat_export_line, dm_enc_mode, dm_enc_state,
    dm_export_messages, normalize_dm_encryption,
};
pub use dm_devices::{
    DM_DEVICE_TTL, DmDeviceCache, DmTrustedDevice, ERR_DM_DEVICES_UNVERIFIED, build_dm_copies,
    decrypt_device_copy_with, open_device_copy_with, parse_device_x25519, verify_dm_devices,
};
pub use dm_disappearing::{
    DM_DISAPPEAR_EVENT, DM_DISAPPEAR_MAX_TTL, DM_DISAPPEAR_OPTIONS, DM_DISAPPEAR_SWEEP_INTERVAL,
    DM_REDACT_GIVE_UP, DM_REDACT_RETRY, DmDisappearState, DmExpiredMessage, DmExpiry,
    RATCHET_EXPIRED_BODY, apply_ratchet_disappearing_entry, direct_message_ttl,
    is_offered_disappear_option, ratchet_body_disappearing, ratchet_chat_body_with,
    ratchet_redacted_archive, reopen_redaction_for_late_edit, valid_disappear_ttl,
};
pub use dm_history_copy::{
    HISTORY_SEAL_OVERHEAD, HistoryChunkEnv, HistoryCopyProgress, build_history_chunks,
    history_messages_since, open_history_chunk, seal_history_chunk, transferable_legacy_entry,
    transferable_ratchet_entry,
};
pub use dm_identity_trust::{
    ChangeEventEmitter, ContactIdentityChange, DmIdentityPin, DmTrustStore,
    ERR_DM_IDENTITY_CHANGED, ERR_DM_IDENTITY_SUBSTITUTED, MAX_DECLINED_RECORDS, MAX_DM_PIN_BYTES,
    MAX_PENDING_CONFIRMATIONS, MAX_RETIRED_IDENTITIES, NativeKeyConfirmer,
    PEER_CONFIRMATION_TIMEOUT, PeerChangeConfirmer, PeerConfirmationRegistry, PinTarget,
    read_dm_pin,
};
pub use known_devices::{KnownDevicesStore, hidden_devices};
pub use media_e2ee::{
    DOORBELL_DRAIN_INTERVAL, ERR_CONNECTION_BENCHMARK_E2EE, ERR_MEDIA_KEY_SCOPE,
    ERR_MEDIA_KEY_TARGET, MEDIA_KEY_CONTROL_KIND, MediaControlScope, MediaE2eeStatus, MediaKeyDiag,
    MediaKeyEvent, MediaKeyFailureLimiter, MediaKeyRequest, MediaKeyResult, MediaRosterEntry,
    OLM_PENDING_EVENT, build_secure_webrtc_offer, check_media_key_target, doorbell_drain_wait,
    is_olm_doorbell, log_code, log_counts, media_e2ee_status, media_e2ee_supported,
    media_key_event_from_control, media_key_status_line, send_media_key_with,
};
pub use nacl::{
    ANONYMOUS_OVERHEAD, NACL_NONCE_LEN, SECRETBOX_OVERHEAD, box_open, box_open_anonymous,
    box_precompute, box_seal, box_seal_anonymous, generate_keypair, is_contributory_public_key,
    random_bytes, secretbox_open, secretbox_seal,
};
pub use olm_directory::{
    OlmEvidenceError, OlmTrustExpectation, verify_olm_bundle_evidence, verify_olm_claim,
    verify_reserved_claim,
};
pub use signed_device_revocations::{
    AppliedRevocations, DeviceRevokedEvent, MAX_SIGNED_REVOCATION_PINS, RevocationNoticeTracker,
    SignedRevocationPin, SignedRevocationRecord, SignedRevocationsStore, apply_device_revocations,
    read_signed_revocations, revoked_device, signed_revocations_path, trusted_for_revocations,
    without_pinned_revocations, without_revoked_approvers,
};
pub use unreadable::{UnreadableStore, UnreadableUpdate};
