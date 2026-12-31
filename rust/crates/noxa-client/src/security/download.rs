//! Download destination reservation and completed-download folder tracking
//! (port of `client/download_destination.go` and `client/download_folder.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::fs_util::canonicalize;

/// Dedicated hidden subdirectory inside the destination parent directory holding
/// resumable partial downloads so completed downloads (including files ending in
/// `.vcxpart`) never collide with partial download state.
pub const PART_DIR_NAME: &str = ".noxa-downloads";

/// Alternate partial subdirectory used only when the destination leaf itself is
/// literally named [`PART_DIR_NAME`].
pub const PART_DIR_ALT_NAME: &str = ".noxa-downloads-part";

/// Suffix used for in-progress partial download files (`files.go`).
pub const PART_SUFFIX: &str = ".vcxpart";

/// Returns the confined subdirectory name for `leaf`'s partial download file.
#[must_use]
pub fn partial_download_dir_name(leaf: &str) -> &'static str {
    let matches_default = if cfg!(any(target_os = "windows", target_os = "macos")) {
        leaf.eq_ignore_ascii_case(PART_DIR_NAME)
    } else {
        leaf == PART_DIR_NAME
    };
    if matches_default {
        PART_DIR_ALT_NAME
    } else {
        PART_DIR_NAME
    }
}

/// Returns a deterministic, fixed-length (40-byte) partial filename for `leaf`,
/// independent of `leaf.len()` so 248–255-byte destination names never fail with
/// `ENAMETOOLONG` on `NAME_MAX=255` filesystems.
#[must_use]
pub fn partial_download_filename(leaf: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"noxa/download-part/v1|");
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        hasher.update(leaf.to_lowercase().as_bytes());
    } else {
        hasher.update(leaf.as_bytes());
    }
    let digest = hasher.finalize();
    format!("{}{PART_SUFFIX}", hex::encode(&digest[..16]))
}

/// Computes the partial download path for destination `dest` inside its
/// parent directory's dedicated partial-file namespace.
pub fn partial_download_path(dest: &Path) -> Result<PathBuf, String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let leaf = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "resolve download destination: missing file name".to_string())?;
    Ok(parent
        .join(partial_download_dir_name(leaf))
        .join(partial_download_filename(leaf)))
}

/// Maximum completed download entries remembered per connection tab.
pub const MAX_DOWNLOAD_HISTORY: usize = 100;

/// Registry of active download destinations preventing concurrent writers from
/// corrupting the same final or partial file across tabs.
#[derive(Default)]
pub struct DownloadReservationRegistry {
    active: Mutex<HashSet<String>>,
}

/// RAII reservation guard that releases both final and partial keys on drop.
pub struct DownloadReservation {
    registry: Arc<DownloadReservationRegistry>,
    keys: [String; 2],
}

impl Drop for DownloadReservation {
    fn drop(&mut self) {
        let mut active = self
            .registry
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            active.remove(key);
        }
    }
}

impl DownloadReservationRegistry {
    /// Creates an empty reservation registry.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Reserves both `path` and its bounded partial file path inside the
    /// dedicated partial-file namespace after resolving symlinks in the parent
    /// directory. Fails if either key is already reserved.
    pub fn reserve(self: &Arc<Self>, path: &Path) -> Result<DownloadReservation, String> {
        let abs = make_absolute(path).map_err(|e| format!("resolve download destination: {e}"))?;
        let parent = abs
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let resolved_dir =
            canonicalize(parent).map_err(|e| format!("resolve download directory: {e}"))?;
        let base = abs
            .file_name()
            .ok_or_else(|| "resolve download destination: missing file name".to_string())?;
        let base_str = base.to_string_lossy();
        let mut key = resolved_dir.join(base).to_string_lossy().into_owned();
        let mut part_key = resolved_dir
            .join(partial_download_dir_name(&base_str))
            .join(partial_download_filename(&base_str))
            .to_string_lossy()
            .into_owned();
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            key = key.to_lowercase();
            part_key = part_key.to_lowercase();
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.contains(&key) || active.contains(&part_key) {
            return Err("another download is already writing to this destination".to_string());
        }
        active.insert(key.clone());
        active.insert(part_key.clone());
        drop(active);
        Ok(DownloadReservation {
            registry: Arc::clone(self),
            keys: [key, part_key],
        })
    }
}

fn global_download_registry() -> &'static Arc<DownloadReservationRegistry> {
    static REGISTRY: OnceLock<Arc<DownloadReservationRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(DownloadReservationRegistry::new)
}

/// Reserves a download destination in the process-wide registry (matching
/// Go's `reserveDownloadDestination`).
pub fn reserve_download_destination(path: &Path) -> Result<DownloadReservation, String> {
    global_download_registry().reserve(path)
}

/// Bounded per-tab history mapping completed transfer IDs to their parent
/// download directory (`client/download_folder.go`).
#[derive(Default)]
pub struct DownloadHistory {
    inner: Mutex<DownloadHistoryInner>,
}

#[derive(Default)]
struct DownloadHistoryInner {
    folders: HashMap<String, PathBuf>,
    order: VecDeque<String>,
}

impl DownloadHistory {
    /// Creates an empty download history.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the parent directory of a completed download, keeping at most
    /// [`MAX_DOWNLOAD_HISTORY`] entries (evicting the oldest).
    pub fn remember(&self, id: &str, destination: &Path) {
        if id.is_empty() {
            return;
        }
        let Ok(abs) = make_absolute(destination) else {
            return;
        };
        let parent = abs
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.order.retain(|old| old != id);
        guard.order.push_back(id.to_string());
        guard.folders.insert(id.to_string(), parent);
        while guard.order.len() > MAX_DOWNLOAD_HISTORY {
            if let Some(evicted) = guard.order.pop_front() {
                guard.folders.remove(&evicted);
            }
        }
    }

    /// Looks up the recorded parent folder for a completed transfer ID.
    pub fn folder_for(&self, transfer_id: &str) -> Option<PathBuf> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.folders.get(transfer_id).cloned()
    }

    /// Reveals the recorded folder using `reveal`, failing closed if the
    /// transfer ID is unknown or evicted.
    pub fn open_folder<F>(&self, transfer_id: &str, reveal: F) -> Result<(), String>
    where
        F: FnOnce(&Path) -> Result<(), String>,
    {
        let Some(folder) = self.folder_for(transfer_id) else {
            return Err("completed download is no longer available".to_string());
        };
        reveal(&folder)
    }

    /// Returns the number of remembered completed downloads.
    pub fn len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.folders.len()
    }

    /// Reports whether the history is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Replaces this history with a detached clone of `other` without holding
    /// both locks simultaneously (`inheritTransferHistory` in
    /// `client/tab_transfer_reconnect.go`).
    pub fn clone_state_from(&self, other: &DownloadHistory) {
        let (folders, order) = {
            let src = other.inner.lock().unwrap_or_else(|e| e.into_inner());
            (src.folders.clone(), src.order.clone())
        };
        let mut dst = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        dst.folders = folders;
        dst.order = order;
    }
}

fn make_absolute(path: &Path) -> std::io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    // Resolve symlinks along the longest existing ancestor BEFORE lexical
    // cleaning so `/tmp/link/../out.bin` and `/srv/out.bin` map to the same
    // canonical key.
    if let Ok(canon) = canonicalize(&abs) {
        return Ok(canon);
    }
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = canonicalize(parent) {
            for comp in tail.into_iter().rev() {
                canon.push(comp);
            }
            return Ok(crate::fs_util::clean_path(&canon));
        }
        cur = parent;
    }
    Ok(crate::fs_util::clean_path(&abs))
}
