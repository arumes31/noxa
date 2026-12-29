//! High-level client auto-updater engine tying together GitHub release checks,
//! signed manifest authentication, delta patch application with automatic
//! full-client fallback, PE32+ executable validation, atomic staged replacement,
//! and restart/handover orchestration (port of `client/updater.go`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::handover::{
    DEFAULT_HANDOVER_WAIT, HandoverPlatform, HandoverSilence, UnsupportedHandoverPlatform,
    launch_handover_client,
};
use crate::http_client::{
    HttpsUpdateTransport, MAX_CLIENT_ASSET_SIZE, MAX_RELEASE_METADATA_SIZE, METADATA_TIMEOUT,
    UPDATE_TIMEOUT, UpdateHttpClient, UpdateProgress, UpdateTransport, format_status,
};
use crate::manifest::{
    MAX_MANIFEST_SIZE, MAX_SIGNATURE_SIZE, decode_manifest_checksum, manifest_checksum,
    verify_checksum, verify_signed_manifest,
};
use crate::operation::{CancelToken, TransitionGuard, UpdateOperation, UpdatePhase};
use crate::platform::{
    CHECKSUMS_NAME, CHECKSUMS_SIGNATURE_NAME, CLIENT_PATCH_FILE, ReleaseChannel, TargetPlatform,
    validate_client_executable,
};
use crate::reconnect::{ReconnectCoordinator, UPDATE_RECONNECT_ENV};
use crate::recovery::{
    OsProcessLauncher, ProcessLauncher, RecoveryManager, StartupVerificationConfig,
};
use crate::url_policy::{DEFAULT_UPDATE_API_BASE, UpdateUrlPolicy, valid_repo_part};
use crate::window::{NoopWindowBackend, UPDATE_WINDOW_ENV, WindowHandoff, WindowPlacementBackend};

/// Describes an available update (or the absence of one).
///
/// JSON field names match Go's `UpdateInfo` struct in `client/updater.go`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub available: bool,
    pub version: String,
    pub url: String,
    #[serde(rename = "sha256url")]
    pub sha256_url: String,
    #[serde(rename = "signatureUrl")]
    pub signature_url: String,
    pub size: i64,
    /// Delta patch URL from the running version, if offered by the release.
    #[serde(skip)]
    pub patch_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: i64,
}

/// Configuration for an [`UpdaterEngine`] instance.
#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    /// GitHub `"owner/repo"` slug (defaults to `noxa_version::UPDATE_REPO`).
    pub repo: String,
    /// GitHub API base URL (defaults to `https://api.github.com`).
    pub api_base: String,
    /// Comma-separated base64-encoded Ed25519 public keys (defaults to
    /// `noxa_version::UPDATE_PUBLIC_KEYS`; empty fails closed).
    pub public_keys: String,
    /// Running client version string used for comparison and delta patch naming.
    pub current_version: String,
    /// Path to the currently running executable (patch base and install target).
    pub current_executable: PathBuf,
    /// Target platform/architecture for asset matching (defaults to Windows AMD64).
    pub target_platform: TargetPlatform,
    /// Release channel filter (defaults to `ReleaseChannel::Stable`).
    pub channel: ReleaseChannel,
    /// Metadata request timeout.
    pub metadata_timeout: Duration,
    /// Overall download/apply timeout.
    pub update_timeout: Duration,
    /// Startup readiness & stability verification timings.
    pub startup_timing: StartupVerificationConfig,
    /// Handover wait timeout after replacement readiness.
    pub handover_wait: Duration,
    /// Optional base directory for temporary download staging dirs.
    pub temp_dir: Option<PathBuf>,
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            repo: noxa_version::UPDATE_REPO.to_owned(),
            api_base: DEFAULT_UPDATE_API_BASE.to_owned(),
            public_keys: noxa_version::UPDATE_PUBLIC_KEYS.to_owned(),
            current_version: noxa_version::string(),
            current_executable: std::env::current_exe().unwrap_or_default(),
            target_platform: TargetPlatform::WINDOWS_AMD64,
            channel: ReleaseChannel::Stable,
            metadata_timeout: METADATA_TIMEOUT,
            update_timeout: UPDATE_TIMEOUT,
            startup_timing: StartupVerificationConfig::default(),
            handover_wait: DEFAULT_HANDOVER_WAIT,
            temp_dir: None,
        }
    }
}

/// Hooks supplied by the host application for `apply_and_restart`.
pub trait RestartHooks: Send + Sync {
    /// Returns whether the application window is available for restart.
    fn has_window(&self) -> bool {
        true
    }
    /// Reports whether the prepared session can be handed over live.
    fn handover_possible(&self, session_id: &str, token: &str) -> bool {
        let _ = (session_id, token);
        false
    }
    /// Emits a plain event such as `("update_handover", "commit" | "abandon")`.
    fn emit_handover_event(&self, _stage: &str) {}
    /// Replays a deferred `"disconnected"` event if handover was abandoned.
    fn replay_disconnected(&self, _session_id: &str) {}
    /// Requests the current application process to quit cleanly.
    fn quit(&self);
    /// Current environment variables passed to the successor process.
    fn base_env(&self) -> Vec<(String, String)> {
        std::env::vars().collect()
    }
}

/// Complete portable client auto-updater engine.
pub struct UpdaterEngine {
    config: UpdaterConfig,
    http: UpdateHttpClient,
    operation: UpdateOperation,
    recovery: RecoveryManager,
    transition: TransitionGuard,
    silence: HandoverSilence,
    launcher: Arc<dyn ProcessLauncher>,
    handover_platform: Arc<dyn HandoverPlatform>,
    window_backend: Arc<dyn WindowPlacementBackend>,
}

impl UpdaterEngine {
    /// Builds an updater engine with production HTTPS transport and portable defaults.
    #[must_use]
    pub fn new(config: UpdaterConfig) -> Self {
        let policy = UpdateUrlPolicy::with_api_base(config.api_base.clone());
        Self {
            config,
            http: UpdateHttpClient::with_transport(policy, Arc::new(HttpsUpdateTransport::new())),
            operation: UpdateOperation::new(),
            recovery: RecoveryManager::new(),
            transition: TransitionGuard::new(),
            silence: HandoverSilence::new(),
            launcher: Arc::new(OsProcessLauncher),
            handover_platform: Arc::new(UnsupportedHandoverPlatform),
            window_backend: Arc::new(NoopWindowBackend),
        }
    }

    /// Overrides the HTTP transport (for tests or custom TLS roots).
    #[must_use]
    pub fn with_transport(mut self, transport: Arc<dyn UpdateTransport>) -> Self {
        let policy = UpdateUrlPolicy::with_api_base(self.config.api_base.clone());
        self.http = UpdateHttpClient::with_transport(policy, transport);
        self
    }

    /// Overrides the phase callback on the internal [`UpdateOperation`].
    #[must_use]
    pub fn with_phase_callback(
        mut self,
        callback: impl Fn(UpdatePhase) + Send + Sync + 'static,
    ) -> Self {
        self.operation = UpdateOperation::new().with_phase_callback(callback);
        self
    }

    /// Overrides the child process launcher.
    #[must_use]
    pub fn with_launcher(mut self, launcher: Arc<dyn ProcessLauncher>) -> Self {
        self.launcher = launcher;
        self
    }

    /// Overrides the handover platform hooks.
    #[must_use]
    pub fn with_handover_platform(mut self, platform: Arc<dyn HandoverPlatform>) -> Self {
        self.handover_platform = platform;
        self
    }

    /// Overrides the window placement backend.
    #[must_use]
    pub fn with_window_backend(mut self, backend: Arc<dyn WindowPlacementBackend>) -> Self {
        self.window_backend = backend;
        self
    }

    /// Overrides the exclusive no-replace rename adapter used during automatic
    /// rollback (required on Windows hosts where `DefaultExclusiveRename` fails
    /// closed with `Unsupported`).
    #[must_use]
    pub fn with_exclusive_rename(
        mut self,
        renamer: Arc<dyn crate::restore_rename::ExclusiveRename>,
    ) -> Self {
        self.recovery = self.recovery.with_exclusive_rename(renamer);
        self
    }

    /// Overrides the recovery manager directly.
    #[must_use]
    pub fn with_recovery_manager(mut self, recovery: RecoveryManager) -> Self {
        self.recovery = recovery;
        self
    }

    /// Atomically captures the active connection for restart while checking
    /// `self.operation.is_running()` under `reconnect`'s lock.
    pub fn prepare_update_reconnect(
        &self,
        reconnect: &ReconnectCoordinator,
        muted: bool,
        deafened: bool,
        muted_before_deafen: bool,
        backend: &dyn crate::reconnect::ReconnectBackend,
        protector: &dyn crate::reconnect::SecretProtector,
    ) -> Result<(), Error> {
        reconnect.prepare_update_reconnect_with_operation(
            &self.operation,
            muted,
            deafened,
            muted_before_deafen,
            backend,
            protector,
        )
    }

    /// Atomically attaches screen-share resume preferences while checking
    /// `self.operation.is_running()` under `reconnect`'s lock.
    pub fn prepare_update_stream_resume(
        &self,
        reconnect: &ReconnectCoordinator,
        raw_json: &str,
        backend: &dyn crate::reconnect::ReconnectBackend,
        protector: &dyn crate::reconnect::SecretProtector,
    ) -> Result<(), Error> {
        reconnect.prepare_update_stream_resume_with_operation(
            &self.operation,
            raw_json,
            backend,
            protector,
        )
    }

    /// Returns a reference to the engine's configuration.
    #[must_use]
    pub fn config(&self) -> &UpdaterConfig {
        &self.config
    }

    /// Returns a reference to the underlying [`UpdateHttpClient`].
    #[must_use]
    pub fn http(&self) -> &UpdateHttpClient {
        &self.http
    }

    /// Returns a reference to the single-flight [`UpdateOperation`] state machine.
    #[must_use]
    pub fn operation(&self) -> &UpdateOperation {
        &self.operation
    }

    /// Returns a reference to the [`RecoveryManager`].
    #[must_use]
    pub fn recovery(&self) -> &RecoveryManager {
        &self.recovery
    }

    /// Returns a reference to the [`TransitionGuard`].
    #[must_use]
    pub fn transition(&self) -> &TransitionGuard {
        &self.transition
    }

    /// Returns a reference to the [`HandoverSilence`] tracker.
    #[must_use]
    pub fn silence(&self) -> &HandoverSilence {
        &self.silence
    }

    /// Cancels an active download (verification and installation are not cancellable).
    #[must_use]
    pub fn cancel_update(&self) -> bool {
        self.operation.cancel()
    }

    /// Returns the current update phase.
    #[must_use]
    pub fn phase(&self) -> UpdatePhase {
        self.operation.phase()
    }

    /// Queries the configured GitHub repository for the latest release and
    /// checks whether it is a valid upgrade over `config.current_version`.
    pub async fn check_for_update(&self, cancel: &CancelToken) -> Result<UpdateInfo, Error> {
        let rel = self.fetch_latest_release(cancel).await?;
        if !self
            .config
            .channel
            .is_upgrade(&rel.tag_name, &self.config.current_version)
        {
            return Ok(UpdateInfo {
                available: false,
                version: self.config.current_version.clone(),
                ..Default::default()
            });
        }

        let asset_name = self.config.target_platform.client_asset_name();
        let patch_name = self
            .config
            .target_platform
            .client_patch_name(&self.config.current_version);

        let mut info = UpdateInfo {
            available: true,
            version: rel.tag_name.clone(),
            ..Default::default()
        };
        for asset in rel.assets {
            if asset.name == asset_name {
                info.url = asset.browser_download_url;
                info.size = asset.size;
            } else if asset.name == CHECKSUMS_NAME {
                info.sha256_url = asset.browser_download_url;
            } else if asset.name == CHECKSUMS_SIGNATURE_NAME {
                info.signature_url = asset.browser_download_url;
            } else if asset.name == patch_name {
                info.patch_url = asset.browser_download_url;
            }
        }

        if info.url.is_empty() {
            return Err(Error::msg(format!(
                "release {} has no {asset_name} asset",
                rel.tag_name
            )));
        }
        if info.sha256_url.is_empty() {
            return Err(Error::msg(format!(
                "release {} has no {CHECKSUMS_NAME}",
                rel.tag_name
            )));
        }
        if info.signature_url.is_empty() {
            return Err(Error::msg(format!(
                "release {} has no {CHECKSUMS_SIGNATURE_NAME}",
                rel.tag_name
            )));
        }
        if info.size <= 0 || (info.size as u64) > MAX_CLIENT_ASSET_SIZE {
            return Err(Error::msg(format!(
                "release {} has invalid client size {}",
                rel.tag_name, info.size
            )));
        }

        for raw in [&info.url, &info.sha256_url, &info.signature_url] {
            if let Err(err) = self.http.policy().parse_url(raw) {
                return Err(Error::UrlPolicy(format!(
                    "release {} has unsafe asset URL: {err}",
                    rel.tag_name
                )));
            }
        }
        if !info.patch_url.is_empty() && self.http.policy().parse_url(&info.patch_url).is_err() {
            // Unsafe patch URL is ignored so the full download stays available.
            info.patch_url.clear();
        }
        Ok(info)
    }

    async fn fetch_latest_release(&self, parent: &CancelToken) -> Result<GithubRelease, Error> {
        if self.config.repo.is_empty() || self.config.repo == "noxa/noxa" {
            return Err(Error::msg(
                "no update source configured (UpdateRepo placeholder)",
            ));
        }
        let Some((owner, repo)) = self.config.repo.split_once('/') else {
            return Err(Error::msg("invalid update repository"));
        };
        if !valid_repo_part(owner) || !valid_repo_part(repo) {
            return Err(Error::msg("invalid update repository"));
        }

        let mut base = self
            .http
            .policy()
            .parse_url(&self.config.api_base)
            .map_err(|e| Error::UrlPolicy(format!("invalid update API base: {e}")))?;
        let trimmed = base.path().trim_end_matches('/');
        base.set_path(&format!("{trimmed}/repos/{owner}/{repo}/releases/latest"));
        base.set_query(None);
        base.set_fragment(None);

        let ua = format!("noxa-client/{}", self.config.current_version);
        // Enforce one single metadata deadline across both the HTTP request
        // and bounded body read so a stalled body cannot bypass metadata_timeout.
        let body = tokio::time::timeout(self.config.metadata_timeout, async {
            let resp = self
                .http
                .get(
                    base.as_str(),
                    Some("application/vnd.github+json"),
                    Some(&ua),
                    parent,
                )
                .await
                .map_err(|e| match e {
                    Error::Cancelled => Error::Cancelled,
                    other => Error::Http(format!("checking for updates: {other}")),
                })?;
            if resp.status != StatusCode::OK {
                return Err(Error::Http(format!(
                    "update check failed: GitHub returned {}",
                    format_status(resp.status)
                )));
            }
            UpdateHttpClient::read_limited(resp.body, MAX_RELEASE_METADATA_SIZE, parent)
                .await
                .map_err(|e| match e {
                    Error::Cancelled => Error::Cancelled,
                    other => Error::Http(format!("reading release info: {other}")),
                })
        })
        .await
        .map_err(|_| Error::Http("checking for updates: timed out".into()))??;
        serde_json::from_slice(&body).map_err(|e| Error::msg(format!("parsing release info: {e}")))
    }

    /// Downloads the client asset into `root`, preferring a signed delta patch
    /// and automatically falling back to the full client on any patch error
    /// (unless cancelled).
    pub async fn download_client_asset<F>(
        &self,
        cancel: &CancelToken,
        root: &Dir,
        info: &UpdateInfo,
        sums: &str,
        mut on_progress: F,
    ) -> Result<(), Error>
    where
        F: FnMut(UpdateProgress),
    {
        let asset_name = self.config.target_platform.client_asset_name();
        let patch_name = self
            .config
            .target_platform
            .client_patch_name(&self.config.current_version);

        if !info.patch_url.is_empty() && manifest_checksum(sums, &patch_name).is_some() {
            let patch_res = self
                .download_patched_client(
                    cancel,
                    root,
                    info,
                    sums,
                    &asset_name,
                    &patch_name,
                    |mut p| {
                        p.patch = true;
                        on_progress(p);
                    },
                )
                .await;
            match patch_res {
                Ok(()) => return Ok(()),
                Err(err) if err.is_cancelled() || cancel.is_cancelled() => return Err(err),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "delta update failed, downloading the full client"
                    );
                    let _ = root.remove_file(&asset_name);
                    let _ = root.remove_file(CLIENT_PATCH_FILE);
                }
            }
        }

        self.http
            .download_to(
                cancel,
                &info.url,
                root,
                &asset_name,
                MAX_CLIENT_ASSET_SIZE,
                Some(on_progress),
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_patched_client<F>(
        &self,
        cancel: &CancelToken,
        root: &Dir,
        info: &UpdateInfo,
        sums: &str,
        asset_name: &str,
        patch_name: &str,
        on_progress: F,
    ) -> Result<(), Error>
    where
        F: FnMut(UpdateProgress),
    {
        // A patch larger than the full executable (or global asset ceiling)
        // would save nothing.
        let patch_limit = u64::try_from(info.size)
            .unwrap_or(0)
            .min(MAX_CLIENT_ASSET_SIZE);
        self.http
            .download_to(
                cancel,
                &info.patch_url,
                root,
                CLIENT_PATCH_FILE,
                patch_limit,
                Some(on_progress),
            )
            .await?;
        verify_checksum(root, CLIENT_PATCH_FILE, sums, patch_name)
            .map_err(|e| Error::msg(format!("patch: {e}")))?;

        let base_bytes = read_file_limited(
            &self.config.current_executable,
            noxa_updatepatch::MAX_FILE_SIZE as u64,
        )
        .map_err(|e| Error::msg(format!("read running executable: {e}")))?;

        let patch_file = root.open(CLIENT_PATCH_FILE)?.into_std();
        let patched =
            noxa_updatepatch::apply(&base_bytes, patch_file, MAX_CLIENT_ASSET_SIZE as i64)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut out = root.open_with(asset_name, &opts)?;
        out.write_all(&patched)?;
        out.sync_all()?;
        drop(out);
        verify_checksum(root, asset_name, sums, asset_name)
            .map_err(|e| Error::msg(format!("patched client: {e}")))?;
        Ok(())
    }

    /// Full download, signed manifest authentication, delta/full fetch,
    /// checksum & PE32+ executable validation, and atomic staged replacement.
    ///
    /// Port of `App.DownloadAndApply` in `client/updater.go`.
    pub async fn download_and_apply<F>(
        &self,
        info: &UpdateInfo,
        mut on_progress: F,
    ) -> Result<(), Error>
    where
        F: FnMut(UpdateProgress),
    {
        let (cancel, _guard) = self.operation.begin(self.config.update_timeout)?;
        let res = self
            .download_and_apply_inner(&cancel, info, &mut on_progress)
            .await;
        match res {
            Ok(()) => Ok(()),
            Err(_) if cancel.is_explicitly_cancelled() => Err(Error::Cancelled),
            Err(err) => Err(err),
        }
    }

    async fn download_and_apply_inner<F>(
        &self,
        cancel: &CancelToken,
        info: &UpdateInfo,
        on_progress: &mut F,
    ) -> Result<(), Error>
    where
        F: FnMut(UpdateProgress),
    {
        // Always revalidate metadata against the trusted API base so caller-
        // supplied URLs or sizes can never bypass policy.
        let fresh = self.check_for_update(cancel).await.map_err(|e| match e {
            Error::Cancelled => Error::Cancelled,
            other => Error::msg(format!("update metadata could not be revalidated: {other}")),
        })?;
        if !fresh.available {
            return Err(Error::msg("update is no longer available"));
        }
        if fresh.version != info.version {
            return Err(Error::msg(format!(
                "update changed from {} to {}; confirm the new version",
                info.version, fresh.version
            )));
        }

        let staging = TempStagingDir::create(self.config.temp_dir.as_deref())?;
        let root = Dir::open_ambient_dir(staging.path(), ambient_authority())?;

        on_progress(UpdateProgress::default());

        self.http
            .download_to::<fn(UpdateProgress)>(
                cancel,
                &fresh.sha256_url,
                &root,
                CHECKSUMS_NAME,
                MAX_MANIFEST_SIZE as u64,
                None,
            )
            .await?;
        self.http
            .download_to::<fn(UpdateProgress)>(
                cancel,
                &fresh.signature_url,
                &root,
                CHECKSUMS_SIGNATURE_NAME,
                MAX_SIGNATURE_SIZE as u64,
                None,
            )
            .await?;

        let sums_bytes = root.read(CHECKSUMS_NAME)?;
        let sig_bytes = root.read(CHECKSUMS_SIGNATURE_NAME)?;
        verify_signed_manifest(
            &sums_bytes,
            &sig_bytes,
            &self.config.public_keys,
            &fresh.version,
        )
        .map_err(|e| Error::msg(format!("update rejected: {e}")))?;

        let sums_text = String::from_utf8_lossy(&sums_bytes);
        self.download_client_asset(cancel, &root, &fresh, &sums_text, on_progress)
            .await?;

        // Transition atomically to non-cancellable verification.
        self.operation.set_phase(cancel, UpdatePhase::Verifying)?;

        let asset_name = self.config.target_platform.client_asset_name();
        verify_checksum(&root, &asset_name, &sums_text, &asset_name)
            .map_err(|e| Error::msg(format!("update rejected: {e}")))?;
        let signed_hash = decode_manifest_checksum(&sums_text, &asset_name)
            .map_err(|_| Error::msg("update rejected: invalid checksum in signed manifest"))?;

        let mut asset_file = root.open(&asset_name)?.into_std();
        if self.config.target_platform.is_windows_amd64() {
            validate_client_executable(&mut asset_file).map_err(|e| {
                Error::InvalidExecutable(format!(
                    "update rejected: invalid Windows AMD64 executable: {e}"
                ))
            })?;
        }

        // Rewind to beginning before staged apply reads the verified file.
        use std::io::{Seek, SeekFrom};
        asset_file.seek(SeekFrom::Start(0))?;

        self.operation.set_phase(cancel, UpdatePhase::Installing)?;
        self.recovery
            .apply_client_update(&self.config.current_executable, asset_file, signed_hash)
            .map_err(|e| {
                Error::msg(format!(
                    "self-update failed (old version still running): {e}"
                ))
            })?;

        // Installing is synchronous and non-cancellable: once replaced, the
        // update is ready even if the download deadline elapsed during disk I/O.
        self.operation.force_phase(UpdatePhase::Ready);
        Ok(())
    }

    /// Relaunches the just-updated executable (attempting live session handover
    /// first when supported and prepared, falling back to normal restart) and
    /// quits the current process on success.
    ///
    /// Port of `App.ApplyAndRestart` in `client/updater.go`.
    pub async fn apply_and_restart(
        &self,
        reconnect: &ReconnectCoordinator,
        hooks: &dyn RestartHooks,
    ) -> Result<(), Error> {
        if !hooks.has_window() {
            return Err(Error::msg("application window is not available"));
        }
        let _restart_guard = self.operation.begin_restart()?;
        let (resume, session_id, token) = reconnect.take_prepared();

        // Build successor-only child environment without mutating parent process env.
        // Strip stale window, reconnect, and handover variables so a normal restart
        // never inherits a previous live-handover configuration.
        let mut child_env: Vec<(String, String)> = hooks
            .base_env()
            .into_iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case(UPDATE_WINDOW_ENV)
                    && !k.eq_ignore_ascii_case(UPDATE_RECONNECT_ENV)
                    && !k.eq_ignore_ascii_case(crate::handover::UPDATE_HANDOVER_ENV)
            })
            .collect();
        if let Some(window_raw) = WindowHandoff::prepare_for_child(&*self.window_backend) {
            child_env.push((UPDATE_WINDOW_ENV.to_owned(), window_raw));
        }
        if let Some(resume_raw) = &resume {
            child_env.push((UPDATE_RECONNECT_ENV.to_owned(), resume_raw.clone()));
        }

        // Attempt live session handover first when supported and still valid.
        if self.handover_platform.is_supported()
            && resume.is_some()
            && let (Some(sid), Some(tok)) =
                (session_id.as_deref(), token.as_ref().map(|t| t.as_str()))
            && hooks.handover_possible(sid, tok)
        {
            let outcome = launch_handover_client(
                &self.recovery,
                &self.config.current_executable,
                &child_env,
                &*self.launcher,
                &*self.handover_platform,
                self.config.startup_timing.startup_timeout,
                self.config.handover_wait,
                |pid| {
                    self.silence.begin(sid);
                    self.handover_platform.allow_foreground(pid);
                    hooks.emit_handover_event("commit");
                },
            )
            .await;

            if outcome.moved {
                let _ = self.silence.end(false);
                self.transition.set_quit_for_update(true);
                hooks.quit();
                return Ok(());
            }
            if let Some(deferred_sid) = self.silence.end(true) {
                hooks.replay_disconnected(&deferred_sid);
            }
            hooks.emit_handover_event("abandon");
            if !outcome.fallback {
                return Err(outcome
                    .error
                    .unwrap_or_else(|| Error::msg("handover failed without fallback")));
            }
            if let Some(err) = outcome.error {
                tracing::warn!(error = %err, "update handover fell back to a restart");
            }
        }

        // Normal verified launch with automatic rollback on failure.
        if let Err(err) = self
            .recovery
            .launch_updated_client(
                &self.config.current_executable,
                &child_env,
                &*self.launcher,
                self.config.startup_timing,
            )
            .await
        {
            if err.is_restored() {
                self.operation.force_phase(UpdatePhase::Restored);
            }
            return Err(err);
        }

        self.transition.set_quit_for_update(true);
        hooks.quit();
        Ok(())
    }
}

/// RAII temporary staging directory removed automatically on drop.
struct TempStagingDir {
    path: PathBuf,
}

impl TempStagingDir {
    fn create(base: Option<&Path>) -> Result<Self, Error> {
        let root = base
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        for _ in 0..32 {
            let mut rnd = [0u8; 8];
            getrandom::fill(&mut rnd)
                .map_err(|e| Error::msg(format!("create staging dir: {e}")))?;
            let path = root.join(format!("noxa-update-{}", hex::encode(rnd)));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Err(Error::msg("could not create temporary update directory"))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempStagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn read_file_limited(path: &Path, limit: u64) -> Result<Vec<u8>, Error> {
    let mut file = File::open(path)?;
    let mut out = Vec::new();
    let mut limited = Read::by_ref(&mut file).take(limit.saturating_add(1));
    limited.read_to_end(&mut out)?;
    if (out.len() as u64) > limit {
        return Err(Error::msg(format!("response exceeds {limit}-byte limit")));
    }
    Ok(out)
}
