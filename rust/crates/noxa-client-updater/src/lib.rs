//! Portable client auto-updater engine for noXa (port of `client/updater*.go`
//! and `client/update_*.go`).
//!
//! Covers:
//! - [`platform`]: target platform/arch matching, release channels, SemVer
//!   upgrade comparison (`noxa-version`), install directory layout, and
//!   pure-Rust Windows AMD64 PE32+ executable structural validation.
//! - [`operation`]: single-flight update operation state machine, non-cancellable
//!   verification/install transitions, progress snapshots, and startup
//!   transition guards.
//! - [`url_policy`] & [`http_client`]: strict GitHub/CDN HTTPS allowlist with
//!   exact-origin loopback test exceptions, pre-request redirect validation,
//!   bounded downloads, progress sampling, and TLS via `noxa-tlscert::provider()`
//!   (`aws-lc-rs`, zero `ring`).
//! - [`manifest`] & [`engine`]: Ed25519 signed manifest verification
//!   (`noxa-update`), delta patch application (`noxa-updatepatch`) with automatic
//!   full-client fallback, and complete download/apply/restart orchestration.
//! - [`commit`], [`restore_rename`], [`cleanup`], [`recovery`], [`startup`]:
//!   atomic staged replacement, pre-move sharing-violation retry, atomic
//!   no-replace rollback renames, verified updater-owned backup cleanup, and
//!   authenticated loopback readiness challenges.
//! - [`handover`], [`reconnect`], [`window`]: live handover-v1 signaling,
//!   OS-protected reconnect envelopes (with zeroized plaintext buffers),
//!   bounded exponential reconnect backoff, and ephemeral window placement
//!   handoff behind portable platform traits.

pub mod cleanup;
pub mod commit;
pub mod engine;
pub mod error;
pub mod handover;
pub mod http_client;
pub mod manifest;
pub mod operation;
pub mod platform;
pub mod reconnect;
pub mod recovery;
pub mod restore_rename;
pub mod startup;
pub mod url_policy;
pub mod window;

pub use cleanup::{canonical_executable, plain_windows_path, sweep_stale_backups};
pub use commit::FileIdentity;
pub use engine::{RestartHooks, UpdateInfo, UpdaterConfig, UpdaterEngine};
pub use error::{Error, UPDATE_RESTORED_MESSAGE};
pub use handover::{
    HandoverLaunchOutcome, HandoverPlatform, HandoverSignal, HandoverSilence,
    IncomingHandoverHooks, IncomingUpdateHandover, ParentWatchFuture, UPDATE_HANDOVER_ENV,
    UpdateHandoverConfig, decline_incoming_handover,
};
pub use http_client::{
    HttpsUpdateTransport, MAX_CLIENT_ASSET_SIZE, MAX_RELEASE_METADATA_SIZE, METADATA_TIMEOUT,
    ResponseBody, RoundTripFuture, UPDATE_TIMEOUT, UpdateHttpClient, UpdateProgress,
    UpdateProgressSampler, UpdateRequest, UpdateResponse, UpdateTransport,
};
pub use manifest::{
    MAX_MANIFEST_SIZE, MAX_SIGNATURE_SIZE, decode_manifest_checksum, manifest_checksum,
    verify_checksum, verify_checksum_bytes, verify_signed_manifest,
};
pub use operation::{
    CancelToken, OperationGuard, OperationSnapshot, TransitionGuard,
    UPDATE_STARTUP_PENDING_MESSAGE, UpdateOperation, UpdatePhase,
};
pub use platform::{
    CHECKSUMS_NAME, CHECKSUMS_SIGNATURE_NAME, CLIENT_ASSET_NAME, CLIENT_PATCH_FILE,
    CLIENT_PATCH_PREFIX, InstallLayout, ReleaseChannel, TargetPlatform, client_patch_name,
    is_newer_version, validate_client_executable, validate_client_executable_bytes,
};
pub use reconnect::{
    AudioPrivacyState, ConnectOutcome, HandoverBeginFn, LoginPasswords, ReconnectBackend,
    ReconnectBackoff, ReconnectCoordinator, RestoreConnectionResult, SecretProtector,
    UPDATE_RECONNECT_ENV, UPDATE_RECONNECT_MAX_BYTES, UpdateIdentity, UpdateReconnectEnvelope,
    UpdateStreamCustom, UpdateStreamResume, WAITING_FOR_PREVIOUS_VERSION_MESSAGE,
    check_reconnect_allowed, decode_update_reconnect, encode_update_reconnect, valid_update_stream,
};
pub use recovery::{
    AppliedClientUpdate, ChildProcess, OsProcessLauncher, ProcessLauncher, RecoveryManager,
    StartupVerificationConfig, hash_update_executable, restore_failed_client_update,
    restore_failed_client_update_with, try_lock_target_install,
};
pub use restore_rename::{DefaultExclusiveRename, ExclusiveRename};
pub use startup::{
    StartupConfirmation, UPDATE_READY_ADDRESS_ENV, UPDATE_READY_NONCE_ENV, UPDATE_RESTORED_ENV,
    UpdateReadiness, confirm_update_readiness, restored_child_environment,
    update_child_environment, update_launched_process,
};
pub use url_policy::{
    DEFAULT_UPDATE_API_BASE, MAX_UPDATE_REDIRECTS, UpdateUrlPolicy, is_permitted_update_host,
    normalized_update_host, valid_repo_part,
};
pub use window::{
    NoopWindowBackend, UPDATE_WINDOW_ENV, UpdateWindowPlacement, WindowHandoff,
    WindowPlacementBackend, decode_update_window, encode_update_window,
};
