//! Token-authorized TLS 1.3 file-transfer server, resumable uploads, quotas,
//! version rotation, content deduplication, expiring download links, orphan
//! sweeps, and startup reconciliation (port of `internal/filetransfer`).

pub mod authorization;
pub mod error;
pub mod fs_confined;
pub mod links;
pub mod orphan_sweep;
pub mod protocol;
pub mod quota;
pub mod ratelimit;
pub mod server;
pub mod store_trait;
pub mod transfer;

pub use authorization::{
    AccessGuard, BoxFuture, GuardEffect, MutationRights, Principal, RequestContext,
};
pub use error::{
    ERR_ACCESS_REVOKED_MSG, ERR_CHANNEL_DELETED_MSG, ERR_CONNECTION_REJECTED_MSG,
    ERR_ENCRYPTED_ATTACHMENT_MSG, ERR_INVALID_NAME_MSG, ERR_NAME_ALIASES_EXISTING_FILE_MSG,
    ERR_QUOTA_EXCEEDED_MSG, ERR_TOO_LARGE_MSG, ERR_TOO_MANY_ACTIVE_TRANSFERS_MSG,
    ERR_TOO_MANY_LINKS_MSG, ERR_TOO_MANY_PENDING_TRANSFERS_MSG, ERR_UPLOAD_IN_PROGRESS_MSG,
    ERR_UPLOADER_QUOTA_EXCEEDED_MSG, Error,
};
pub use fs_confined::{
    BlobRoot, ENCRYPTED_NAME_LEN, ENCRYPTED_SUFFIX, FileIdentity, LEGACY_PARTIAL_PREFIX,
    MAX_CREATABLE_NAME_BYTES, MAX_FILE_VERSIONS, MAX_FOLDER_LEN, RESUMABLE_PARTIAL_PREFIX,
    blob_path, creatable_name, hex_encode, is_dos_device_name, is_encrypted_attachment,
    is_legacy_partial_name, is_lower_hex, is_resumable_partial_name, is_version_name, random_hex,
    rel_base, rel_parent, resumable_partial_path, sanitize_folder, sanitize_name, sha256_hex,
    split_blob_path, valid_sha256,
};
pub use links::{
    LINK_MIN_READ_RATE, LINK_TOKEN_ATTEMPTS, LINK_TOKEN_BYTES, LINK_TOKEN_HEX_LENGTH, LINK_TTL,
    LINK_WRITE_GRACE, LinkBody, LinkClock, LinkRegistry, MAX_ACTIVE_LINKS, MAX_LINKS_PER_PRINCIPAL,
    MAX_RETAINED_LINK_FDS, TokenGenerator, format_content_disposition, link_channel,
    link_token_from_path, valid_link_token,
};
pub use orphan_sweep::{
    DEFAULT_ORPHAN_GRACE, MIN_ORPHAN_GRACE, ORPHAN_SWEEP_INTERVAL, OrphanPolicy, OrphanSweepResult,
};
pub use protocol::{
    CHUNK_SIZE, DigestMsg, FRAME_CHUNK, FRAME_DIGEST, FRAME_INIT, FRAME_STATUS, INIT_FRAME_LIMIT,
    InitMsg, StatusMsg, decode_json, read_frame_async, read_frame_limit_async, write_frame_async,
    write_json_async, write_status_async,
};
pub use quota::{Quota, quota_for};
pub use ratelimit::{RateLimiter, in_quiet_hours};
pub use server::{
    CONN_TIMEOUT, Config, DEFAULT_MAX_CONNECTIONS, DEFAULT_TOKEN_TTL, DEFAULT_UPLOAD_IDLE_TIMEOUT,
    LEGACY_PARTIAL_TTL, MAX_ACTIVE_PER_PRINCIPAL, MAX_PENDING_TRANSFERS, MAX_PREAUTH_PER_SOURCE,
    MAX_RESUMABLE_PARTIALS_PER_UPLOADER, MoveBlobHook, OrphanSweepHook, PARTIAL_TAKEOVER_WAIT,
    RESUMABLE_PARTIAL_TTL, RemoveChannelHook, RotateRenameHook, Server, TransferCompleteHook,
    parse_listen_port,
};
pub use store_trait::FileStore;
