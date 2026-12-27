//! PostgreSQL store foundation, migration engine, role process lease, audit
//! partition maintenance, and PII field cipher (port of `internal/store`,
//! foundation slice).

mod audit_partitions;
mod dsn;
mod error;
mod fresh_install;
mod migration_index;
mod migration_legacy;
mod migration_sql;
mod pii;
mod role_process_lease;
mod runtime_schema;
mod store;

pub use audit_partitions::{
    AUDIT_PARTITION_MONTHS_AHEAD, AUDIT_ROW_RETENTION, AuditPartitionCoverage,
    AuditPartitionReport, add_months, audit_partition_for, audit_quote_ident, audit_quote_literal,
    checked_add_months, format_year_month, month_start, parse_audit_partition,
};
pub use dsn::{ParsedDsn, SslMode, parse_dsn};
pub use error::{
    ERR_FRESH_DATABASE_REQUIRED, ERR_NO_PII, ERR_ROLE_PROCESS_BUSY, ERR_ROLE_PROCESS_LEASE_LOST,
    ERR_SPOOL_FULL, Error,
};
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
pub use role_process_lease::{ROLE_PROCESS_LOCK_ID, RoleProcessLease, acquire_role_process_lease};
pub use store::{
    DbPoolStats, EmbeddedMigration, MIGRATION_ADVISORY_LOCK_ID, Store, load_embedded_migrations,
};
