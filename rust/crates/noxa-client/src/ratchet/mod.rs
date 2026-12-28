//! Client Double Ratchet orchestration layer (Phase 7 Wave 7C-1 — port of
//! `client/ratchet_*.go`).
//!
//! Binds the stateless native Olm ratchet core (`noxa-e2ee-ratchet`),
//! transactional encrypted store (`noxa-e2ee-durable`), admission manifests
//! (`noxa-admission`), and signed Olm directory (`noxa-olmdir`) into a
//! session-owned consumer with explicit recovery, targeted media controls,
//! trust promotion/revocation, and resumable tombstone deletion.

pub mod consumer;
pub mod control;
pub mod readiness;
pub mod receive;
pub mod recovery;
pub mod send;
pub mod session;
pub mod store;
pub mod tombstone;
pub mod trust;
pub mod wire;

pub use consumer::{
    AssertCurrentFn, BeforeCommitFn, ClockFn, ControlHandlerFn, ProjectorFn,
    RATCHET_DEADLINE_MARGIN, RATCHET_HISTORICAL_RECEIVE_WINDOW, RATCHET_LOCAL_RETRY,
    RATCHET_MAX_DIRECT, RATCHET_MAX_GROUP, RATCHET_PRE_KEYS, RATCHET_PROTOCOL, RATCHET_REFILL,
    RATCHET_RETIRE_WIN, RatchetConsumer, RatchetCore, RatchetDeps, RatchetDeviceKeyProvider,
    RatchetError, RatchetIntent, RatchetOutcome, RatchetQuarantine, RatchetRecord, RatchetSigner,
    RatchetStore, RatchetTransport, RatchetTransportClient, RatchetTrustResetStore, StoreFullFn,
    durable_error_code, is_deterministic_receive_code, is_transient_receive_code,
    ratchet_body_sent_at, ratchet_body_text, ratchet_check_fanout, ratchet_claim_error,
    ratchet_code, ratchet_detail, ratchet_deterministic, ratchet_initial_one_time_key,
    ratchet_json, ratchet_latest_attempts, ratchet_receive_disposition, ratchet_same_content,
    ratchet_semantic_key, ratchet_short_id, ratchet_valid_delivery_id, rfail, with_committed,
};
pub use control::{
    ControlDispatcher, RatchetControl, RatchetControlIntent, ratchet_control_disposition,
};
pub use receive::{compact_json, ratchet_envelope_digest};
pub use recovery::{recovery_failure_text, recovery_receipt};
pub use send::{
    RATCHET_CLAIM_BUCKET, RATCHET_CLAIM_SLOTS, ratchet_attempt_seq, ratchet_claim_id,
    ratchet_resolve_order, ratchet_terminal,
};
pub use session::{
    ApplyRecordResult, ConversationSendResult, DM_HISTORY_MAX, DM_TIMER_SKEW_SECS,
    ERR_LEGACY_READ_ONLY, ERR_RATCHET_GUEST, ERR_RATCHET_IDENTITY_DELETED,
    ERR_RATCHET_SERVER_OUTDATED, ERR_RATCHET_UNAVAILABLE, IdentityRatchetSigner, RatchetConfig,
    RatchetConnectionContext, RatchetDmChange, RatchetDmEntry, RatchetDmLog, RatchetMessageEvent,
    RatchetSession, RatchetSessionHost, RatchetSessionManager, RatchetTextBody, apply_dm_change,
    apply_ratchet_disappearing, apply_ratchet_record, ratchet_binding_for, ratchet_chat_body,
    ratchet_failure, ratchet_pending_ref, ratchet_sent, shared_ratchet_engine,
};
pub use store::{
    key_protection_required, open_durable_ratchets, open_durable_ratchets_with_policy,
};
pub use tombstone::{
    DEFAULT_RATCHET_WIPE_RETRY_DELAY, DeletionOutcome, ERR_RATCHET_ERASED_LATER, OwnedStoreLocks,
    RatchetDeletionHost, RatchetLiveness, StoreKeyGuard, delete_identity_with_stores,
    erase_committed_tombstone_with, erase_ratchet_conflicts, finish_ratchet_deletion,
    finish_ratchet_deletion_with_eraser, ratchet_store_dir, resolve_ratchet_tombstones,
    sweep_ratchet_tombstones,
};
pub use trust::ratchet_trust_id;
pub use wire::{
    DM_DISAPPEAR_MAX_TTL, DOORBELL_DRAIN_INTERVAL, OLM_PENDING_EVENT, OlmEvidenceError,
    OlmTrustExpectation, RATCHET_EXPIRED_BODY, doorbell_drain_wait, is_olm_doorbell, log_code,
    new_client_msg_id, ratchet_body_disappearing, ratchet_chat_body_with, ratchet_redacted_archive,
    valid_disappear_ttl, verify_olm_bundle_evidence, verify_olm_claim, verify_reserved_claim,
};
