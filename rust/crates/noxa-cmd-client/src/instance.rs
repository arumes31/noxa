//! Keeps one client at a time on a data directory, also across an update.
//!
//! Two locks form one claim: `noxa-client.lock` (held by every Rust client since
//! the first release) and the old Go client's mutex with its message window.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_client::desktop::{
    FileSingleInstanceLock, SINGLE_INSTANCE_ADOPT_RETRY, SINGLE_INSTANCE_ID, SecondInstanceData,
};
use noxa_client_updater::UpdaterEngine;
use noxa_client_win32::InstanceLink;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

/// How long an update-started client waits for the previous version to close.
pub(crate) const PREVIOUS_VERSION_TIMEOUT: Duration = Duration::from_secs(90);
/// The updater that started this process may still roll back until it has seen a
/// stable start; leftovers of the update are only removed well after that.
const BACKUP_SWEEP_DELAY: Duration = Duration::from_secs(30);

/// Launches forwarded by later processes, drained by the bridge.
#[derive(Default)]
pub struct LaunchInbox(Mutex<Vec<SecondInstanceData>>);

impl LaunchInbox {
    /// Queues one forwarded launch.
    pub fn push(&self, launch: SecondInstanceData) {
        let mut queue = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // The sender is any program of this user; keep the queue bounded.
        if queue.len() < 16 {
            queue.push(launch);
        }
    }

    pub(crate) fn drain(&self) -> Vec<SecondInstanceData> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Exclusive claim on the data directory, held for the life of the process.
pub(crate) struct InstanceClaim {
    _file: FileSingleInstanceLock,
    _link: InstanceLink,
}

/// Slot filled at start, or later once the previous version has closed.
pub(crate) type ClaimSlot = Arc<Mutex<Option<InstanceClaim>>>;

/// Name of the shared mutex. The Go client only knows the default directory, so
/// every other directory gets a name of its own.
pub fn instance_id(explicit_data_dir: Option<&Path>) -> String {
    let Some(dir) = explicit_data_dir else {
        return SINGLE_INSTANCE_ID.to_owned();
    };
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let digest = Sha256::digest(dir.to_string_lossy().as_bytes());
    let suffix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{SINGLE_INSTANCE_ID}-{suffix}")
}

/// Takes both locks, or neither: `Ok(None)` while another client holds one.
pub(crate) fn try_claim(
    lock_path: &Path,
    id: &str,
    inbox: &Arc<LaunchInbox>,
) -> Result<Option<InstanceClaim>, String> {
    let Some(file) = FileSingleInstanceLock::try_acquire(lock_path)
        .map_err(|e| format!("acquire single-instance lock: {e}"))?
    else {
        return Ok(None);
    };
    let inbox = Arc::clone(inbox);
    let link = InstanceLink::try_acquire(id, Arc::new(move |launch| inbox.push(launch)))?;
    Ok(link.map(|link| InstanceClaim {
        _file: file,
        _link: link,
    }))
}

/// Takes the claim as soon as the previous version has closed and runs
/// `on_adopted`; runs `on_timeout` instead when it does not close in time.
pub(crate) async fn adopt_when_free(
    lock_path: &Path,
    id: &str,
    inbox: &Arc<LaunchInbox>,
    slot: &ClaimSlot,
    timeout: Duration,
    on_adopted: impl FnOnce(),
    on_timeout: impl FnOnce(),
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match try_claim(lock_path, id, inbox) {
            Ok(Some(claim)) => {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(claim);
                info!("previous version has closed; this client now owns its data");
                on_adopted();
                return;
            }
            Ok(None) => {}
            Err(err) => warn!(error = %err, "cannot take the single-instance lock yet"),
        }
        if tokio::time::Instant::now() >= deadline {
            warn!("previous version is still running; closing this one to protect its data");
            on_timeout();
            return;
        }
        tokio::time::sleep(SINGLE_INSTANCE_ADOPT_RETRY).await;
    }
}

/// Removes what earlier updates left beside the running executable.
pub(crate) async fn sweep_update_leftovers(updater: Arc<UpdaterEngine>) {
    tokio::time::sleep(BACKUP_SWEEP_DELAY).await;
    let removed = tokio::task::spawn_blocking(move || {
        std::env::current_exe().map_or(0, |exe| updater.recovery().sweep_stale_backups(&exe))
    })
    .await
    .unwrap_or(0);
    if removed > 0 {
        info!(removed, "removed previous client executables");
    }
}
