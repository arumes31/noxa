//! PostgreSQL store, migration engine, role process lease, audit partition
//! maintenance, PII cipher, core repository queries, and full `roles-v1` RBAC
//! persistence (port of `internal/store`).

mod audit;
mod audit_detail;
mod audit_partitions;
mod bans;
mod channel_invite;
mod complaints;
mod custom;
mod dsn;
mod echo_channel;
mod error;
mod files;
mod fresh_install;
mod home_channels;
mod migration_index;
mod migration_legacy;
mod migration_sql;
mod pii;
mod retention;
mod role_activation;
mod role_audit;
mod role_channels;
mod role_guest;
mod role_members;
mod role_process_lease;
mod role_setup;
mod roles;
mod runtime_schema;
mod store;
mod traffic;
mod users;

pub use audit::AuditEntry;
pub use audit_detail::{AUDIT_DETAIL_VERSION, AuditDetail};
pub use audit_partitions::{
    AUDIT_PARTITION_MONTHS_AHEAD, AUDIT_ROW_RETENTION, AuditPartitionCoverage,
    AuditPartitionReport, add_months, audit_partition_for, audit_quote_ident, audit_quote_literal,
    checked_add_months, format_year_month, month_start, parse_audit_partition,
};
pub use bans::BanRecord;
pub use complaints::{Complaint, MAX_LISTED_COMPLAINTS, MAX_OPEN_COMPLAINTS};
pub use custom::CustomEntry;
pub use dsn::{ParsedDsn, SslMode, parse_dsn};
pub use error::{
    ERR_CHANNEL_INVITE_UNAVAILABLE, ERR_COMPLAINT_LIMIT, ERR_FILE_EXISTS, ERR_FILE_NOT_FOUND,
    ERR_FRESH_DATABASE_REQUIRED, ERR_NO_PII, ERR_ROLE_PROCESS_BUSY, ERR_ROLE_PROCESS_LEASE_LOST,
    ERR_ROLE_SETUP_ALREADY_ACTIVE, ERR_ROLE_SETUP_NOT_READY, ERR_ROLE_SETUP_OWNER_NOT_FOUND,
    ERR_ROLE_SETUP_SCHEMA_UNAVAILABLE, ERR_SPOOL_FULL, ERR_STORED_ROLE_POLICY_INVALID, Error,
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
pub use pii::{PIICipher, pii_aad};
pub use role_activation::RoleActivationResult;
pub use role_channels::{RoleChannelCreate, RoleChannelSettings};
pub use role_process_lease::{ROLE_PROCESS_LOCK_ID, RoleProcessLease, acquire_role_process_lease};
pub use role_setup::{RoleSetupIdentity, RoleSetupOwner, RoleSetupReport};
pub use store::{
    DEFAULT_MAX_PENDING_PER_MAILBOX, DEFAULT_MAX_PENDING_PER_SENDER, DMKeyBinding, DbPoolStats,
    EmbeddedMigration, MIGRATION_ADVISORY_LOCK_ID, PendingFilter, SpooledMessage, Store,
    load_embedded_migrations,
};
