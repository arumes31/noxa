//! Complete PostgreSQL store, migration engine, role process lease, audit
//! partition maintenance, PII cipher, `roles-v1` RBAC, chat/conversations/
//! discussions, devices/passkeys/prekeys, push/webhooks/polls/calls, and Olm
//! directory/admission persistence (100% port of `internal/store`).

mod audit;
mod audit_detail;
mod audit_partitions;
mod bans;
mod call;
mod channel_invite;
mod chat;
mod chatkeys;
mod complaints;
mod conversation;
mod conversation_history_devices;
mod conversation_read;
mod custom;
mod device_messages;
mod device_trust;
mod devices;
mod discussion;
mod dsn;
mod echo_channel;
mod error;
mod files;
mod fresh_install;
mod home_channels;
mod migration_index;
mod migration_legacy;
mod migration_sql;
mod olm_admission;
mod olm_delivery;
mod olm_directory;
mod olm_expiry;
mod olm_pending;
mod olm_received_retention;
mod olm_reset;
mod olm_retirement;
mod olm_rosters;
mod passkeys;
mod pii;
mod poll;
mod pool;
mod prekeys;
mod push;
mod retention;
mod role_activation;
mod role_audit;
mod role_channels;
mod role_guest;
mod role_members;
mod role_process_lease;
mod role_setup;
mod roles;
mod rules;
mod runtime_schema;
mod store;
mod traffic;
mod users;
mod webhook;

pub use audit::AuditEntry;
pub use audit_detail::{AUDIT_DETAIL_VERSION, AuditDetail};
pub use audit_partitions::{
    AUDIT_PARTITION_MONTHS_AHEAD, AUDIT_ROW_RETENTION, AuditPartitionCoverage,
    AuditPartitionReport, add_months, audit_partition_for, audit_quote_ident, audit_quote_literal,
    checked_add_months, format_year_month, month_start, parse_audit_partition,
};
pub use bans::BanRecord;
pub use chat::{
    ChatMessage, LegacyChatRow, MAX_PINS_PER_CHANNEL, MAX_REACTION_LABELS_PER_MESSAGE,
    MAX_REACTIONS_PER_USER, PinnedMessage,
};
pub use chatkeys::ScopeKey;
pub use complaints::{Complaint, MAX_LISTED_COMPLAINTS, MAX_OPEN_COMPLAINTS};
pub use conversation::{
    ConversationResult, MAX_JOINED_CONVERSATIONS, MAX_PENDING_INVITES,
    MAX_PENDING_INVITES_PER_OWNER,
};
pub use custom::CustomEntry;
pub use device_messages::HistoryChunk;
pub use device_trust::dm_trusted;
pub use devices::{
    DEVICE_KIND_DESKTOP, DEVICE_KIND_WEB, DEVICE_REVOKED_BY_ADMIN_RESET,
    DEVICE_REVOKED_BY_INTEGRATION, DEVICE_REVOKED_BY_USER, DEVICE_REVOKED_IDLE, Device,
    DeviceRevocation, NewDevice, SignedRevocation, canonical_device_key, normalize_device_name,
};
pub use discussion::{ChatHistoryEntry, DiscussionResult, DiscussionThread};
pub use dsn::{ParsedDsn, SslMode, parse_dsn};
pub use error::{
    ERR_CHANNEL_INVITE_UNAVAILABLE, ERR_CHAT_EDIT_CONFLICT, ERR_COMPLAINT_LIMIT,
    ERR_DEVICE_KEY_IN_USE, ERR_DEVICE_LIMIT, ERR_DEVICE_NOT_FOUND, ERR_FILE_EXISTS,
    ERR_FILE_NOT_FOUND, ERR_FRESH_DATABASE_REQUIRED, ERR_HISTORY_LIMIT, ERR_NO_PII,
    ERR_NO_PREKEY_BUNDLE, ERR_NOT_FOUND, ERR_OLM_ACCOUNT_CHANGED, ERR_OLM_AUTHORITY,
    ERR_OLM_CONFLICT, ERR_OLM_EXHAUSTED, ERR_OLM_INCOMPLETE, ERR_OLM_LIMIT, ERR_OLM_RETIRED,
    ERR_PASSKEY_HANDLE_CONFLICT, ERR_PASSKEY_NOT_FOUND, ERR_PIN_LIMIT, ERR_REACTION_LIMIT,
    ERR_ROLE_PROCESS_BUSY, ERR_ROLE_PROCESS_LEASE_LOST, ERR_ROLE_SETUP_ALREADY_ACTIVE,
    ERR_ROLE_SETUP_NOT_READY, ERR_ROLE_SETUP_OWNER_NOT_FOUND, ERR_ROLE_SETUP_SCHEMA_UNAVAILABLE,
    ERR_SPOOL_FULL, ERR_STORED_ROLE_POLICY_INVALID, ERR_WEBHOOK_DENIED, ERR_WEBHOOK_RATE, Error,
};
pub use files::FileRecord;
pub use fresh_install::INSTALL_GENERATION;
pub use migration_index::{IndexFingerprint, compare_index_fingerprints};
pub use migration_legacy::{
    CHAT_REPLY_INDEX_FILENAME, LEGACY_CHAT_CONSISTENCY_CHECKSUM, LEGACY_CHAT_CONSISTENCY_FILENAME,
    LEGACY_CHAT_CONSISTENCY_SQL, verify_legacy_chat_consistency_descriptor,
};
pub use migration_sql::{
    ConcurrentIndexSpec, QualifiedIdentifier, canonical_migration_sql, no_transaction_migration,
    parse_concurrent_index_statement, parse_non_transactional_migration, quote_identifier,
    split_postgresql_statements,
};
pub use olm_admission::{OlmDeliveredDevice, OlmSource};
pub use olm_delivery::{
    OlmDelivery, OlmDeliveryPage, OlmKeyLifecycle, encode_olm_key_lifecycle,
    olm_key_lifecycle_proof,
};
pub use olm_directory::{OLM_DEVICE_PAIR_CLAIMS_PER_DAY, OLM_TOTAL_CLAIMS_PER_DAY, OlmClaim};
pub use olm_pending::{
    DEFAULT_OLM_PENDING_ACCOUNT_BYTES, DEFAULT_OLM_PENDING_ACCOUNT_CONTROL_BYTES,
    DEFAULT_OLM_PENDING_DEVICE_BYTES, DEFAULT_OLM_PENDING_DEVICE_COPIES,
    DEFAULT_OLM_PENDING_GLOBAL_BYTES, DEFAULT_OLM_PENDING_SENDER_BYTES,
    DEFAULT_OLM_PENDING_SENDER_CONTROL_BYTES, OLM_ABANDONED_EPOCH_GRACE,
    OLM_PENDING_CONTROL_RESERVE, OLM_PENDING_DEVICE_CONTROL_COPIES, OlmPendingBudgets,
    pending_limit,
};
pub use olm_reset::{OlmResetReceipt, encode_olm_reset, olm_reset_digest};
pub use olm_rosters::OlmRosterSnapshot;
pub use passkeys::Passkey;
pub use pii::{PIICipher, pii_aad};
pub use pool::{DbConn, DbPool, DbTransaction};
pub use prekeys::{MAX_PREKEYS_PER_PUBLISH, MAX_STORED_ONE_TIME_PREKEYS, PreKey, PreKeyBundle};
pub use push::{PUSH_AUTH_LEN, PushAccount, PushSubscription, push_auth_aad};
pub use role_activation::RoleActivationResult;
pub use role_channels::{RoleChannelCreate, RoleChannelSettings};
pub use role_process_lease::{ROLE_PROCESS_LOCK_ID, RoleProcessLease, acquire_role_process_lease};
pub use role_setup::{RoleSetupIdentity, RoleSetupOwner, RoleSetupReport};
pub use store::{
    DEFAULT_MAX_PENDING_PER_MAILBOX, DEFAULT_MAX_PENDING_PER_SENDER, DMKeyBinding, DbPoolStats,
    EmbeddedMigration, IDLE_TRIM_INTERVAL, MIGRATION_ADVISORY_LOCK_ID, PendingFilter,
    SpooledMessage, Store, load_embedded_migrations,
};
pub use webhook::{WEBHOOK_RATE_LIMIT, WEBHOOK_RATE_WINDOW, WebhookIdentity};
