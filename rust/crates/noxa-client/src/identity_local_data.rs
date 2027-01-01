//! Per-identity local data scoping, in-process deletion fence, and resumable
//! tombstone deletion/rollback/sweep (port of `client/identity_local_data.go`
//! and tombstone helpers from `client/ratchet_tombstone.go`).

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::fs_util::{create_dir_all_mode, write_private_file_atomic};
use crate::identity::{Identity, read_identity_at, validate_identity_id};
use crate::login_passwords::go_json_string;
use crate::security::srv::canonical_server_destination;

pub const IDENTITY_LOCAL_BASE_NAME: &str = "identity-deletion";
pub const IDENTITY_LOCAL_MANIFEST: &str = "manifest.json";

pub const LOCAL_KIND_DM_HISTORY: &str = "dmhistory";
pub const LOCAL_KIND_OUTBOX: &str = "outbox";
pub const LOCAL_KIND_SAVED: &str = "saved-messages";
pub const LOCAL_KIND_TAB_LAYOUT: &str = "chat-tab-layout";
pub const LOCAL_KIND_CONTACT_PIN: &str = "contact-pin";

pub const RATCHET_TOMBSTONE: &str = ".deleted-";
pub const RATCHET_ERASING: &str = ".erasing-";
pub const RATCHET_CONFLICT: &str = ".conflict-";

pub const CHAT_TAB_LAYOUT_LABEL: &str = "noxa/chat-tab-layout/v1";

/// Error returned when a local-store write targets a deleted identity.
pub const ERR_IDENTITY_DELETED: &str = "this identity was deleted from this device";

/// In-process deletion fence preventing writers from recreating local data
/// while or after an identity is deleted (`ratchetDeleted`).
#[derive(Default)]
pub struct DeletionFence {
    deleted: Mutex<HashSet<String>>,
}

impl DeletionFence {
    /// Creates an empty deletion fence.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `public_key` as deleted in this process.
    pub fn mark_deleted(&self, public_key: &str) {
        if !public_key.is_empty() {
            self.deleted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(public_key.to_string());
        }
    }

    /// Lifts the deletion fence for `public_key` (e.g. on rollback or re-import).
    pub fn restore(&self, public_key: &str) {
        if !public_key.is_empty() {
            self.deleted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(public_key);
        }
    }

    /// Reports whether `public_key` is currently fenced as deleted.
    pub fn is_deleted(&self, public_key: &str) -> bool {
        if public_key.is_empty() {
            return false;
        }
        self.deleted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(public_key)
    }
}

/// Computes the 32-hex-char store directory name for an identity's PEM public
/// key (`ratchetStoreKey`).
pub fn ratchet_store_key(public_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"noxa-ratchet-identity-v1\x00");
    hasher.update(public_key.as_bytes());
    let sum = hasher.finalize();
    hex::encode(&sum[..16])
}

/// Computes the `(identity, server, certificate)` scope string (`localServerScope`).
pub fn local_server_scope(pub_key: [u8; 32], canonical: &str, fingerprint: &str) -> String {
    format!("{}\x00{canonical}\x00{fingerprint}", hex::encode(pub_key))
}

/// Computes the 32-byte owner digest naming an outbox or saved-messages file.
pub fn local_server_owner(pub_key: [u8; 32], canonical: &str, fingerprint: &str) -> [u8; 32] {
    let scope = local_server_scope(pub_key, canonical, fingerprint);
    Sha256::digest(scope.as_bytes()).into()
}

/// Computes the 32-byte digest naming a chat tab layout file.
pub fn chat_tab_layout_name(pub_key: [u8; 32], canonical: &str, fingerprint: &str) -> [u8; 32] {
    let scope = local_server_scope(pub_key, canonical, fingerprint);
    let input = format!("{CHAT_TAB_LAYOUT_LABEL}|name|{scope}");
    Sha256::digest(input.as_bytes()).into()
}

/// Computes the contact-pin owner tag for a raw Ed25519 public key (`dmPinOwnerTag`).
pub fn dm_pin_owner_tag(local: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"noxa-dm-pin-owner-v1\n");
    hasher.update(local);
    hex::encode(hasher.finalize())
}

/// Computes the contact trust pin file path for `(local_ed25519_pub, server, uid)`.
pub fn dm_pin_path_for(root: &Path, local: &[u8], server: &str, uid: &str) -> PathBuf {
    let binding = format!(
        "[{},{},{}]",
        go_json_string(&hex::encode(local)),
        go_json_string(server),
        go_json_string(uid)
    );
    let hash = Sha256::digest(binding.as_bytes());
    root.join("dm-identities")
        .join(format!("{}.json", hex::encode(hash)))
}

/// Canonical `(server, fingerprint)` pair for local-data discovery.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerScope {
    pub canonical: String,
    pub fingerprint: String,
}

/// Collects deduplicated `(canonical_server, fingerprint)` scopes from known
/// pins, live tab destinations, bookmarks, and recent servers (each also paired
/// with an empty fingerprint for plaintext connections).
pub fn collect_server_scopes<'a>(
    pins: &[(String, String)],
    extra_pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    plain_addrs: impl IntoIterator<Item = &'a str>,
) -> Vec<ServerScope> {
    let mut pin_map = std::collections::HashMap::new();
    for (addr, fp) in pins {
        pin_map.insert(addr.as_str(), fp.as_str());
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut add = |addr: &str, fp: &str| {
        let Ok(canonical) = canonical_server_destination(addr) else {
            return;
        };
        if canonical.is_empty() {
            return;
        }
        let pinned_fp = pin_map.get(canonical.as_str()).copied().unwrap_or("");
        for candidate_fp in [fp, pinned_fp, ""] {
            let scope = ServerScope {
                canonical: canonical.clone(),
                fingerprint: candidate_fp.to_string(),
            };
            if seen.insert(scope.clone()) {
                out.push(scope);
            }
        }
    };
    for (addr, fp) in pins {
        add(addr, fp);
    }
    for (addr, fp) in extra_pairs {
        add(addr, fp);
    }
    for addr in plain_addrs {
        add(addr, "");
    }
    out
}

/// One moved local-data file inside a deletion tombstone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalTombEntry {
    pub kind: String,
    pub path: String,
    pub name: String,
}

/// Persisted manifest written atomically before each batch of file moves.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalTombManifest {
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub entries: Vec<LocalTombEntry>,
}

/// Collects one identity deletion's moved local-data files into a `.deleted-`
/// tombstone directory before the commit point.
pub struct LocalTomb {
    pub dir: PathBuf,
    pub manifest: LocalTombManifest,
}

impl LocalTomb {
    /// Creates a new tombstone collector targeting `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            manifest: LocalTombManifest::default(),
        }
    }

    /// Moves existing `paths` of `kind` into the tombstone, validating that
    /// every path is absolute and writing the updated manifest atomically
    /// before moving files.
    pub fn move_files(&mut self, kind: &str, paths: &[PathBuf]) -> io::Result<()> {
        let mut batch = Vec::new();
        let mut seen = HashSet::new();
        for p in paths {
            if !p.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("tombstone path must be absolute: {}", p.display()),
                ));
            }
            if !seen.insert(p.clone()) {
                continue;
            }
            match fs::symlink_metadata(p) {
                Ok(_) => {
                    let idx = self.manifest.entries.len() + batch.len();
                    batch.push(LocalTombEntry {
                        kind: kind.to_string(),
                        path: p.to_string_lossy().into_owned(),
                        name: format!("{idx:04}"),
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        create_dir_all_mode(&self.dir, 0o700)?;
        self.manifest.version = 1;
        self.manifest.entries.extend(batch.iter().cloned());
        let raw = serde_json::to_vec(&self.manifest)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_private_file_atomic(&self.dir.join(IDENTITY_LOCAL_MANIFEST), &raw)?;
        for entry in &batch {
            fs::rename(&entry.path, self.dir.join(&entry.name))?;
        }
        Ok(())
    }
}

/// Reads and validates a tombstone's `manifest.json`. A missing manifest yields
/// an empty manifest (crash before first move).
pub fn read_local_tomb(dir: &Path) -> Result<LocalTombManifest, String> {
    let raw = match fs::read(dir.join(IDENTITY_LOCAL_MANIFEST)) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(LocalTombManifest::default());
        }
        Err(err) => return Err(err.to_string()),
    };
    let manifest: LocalTombManifest = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    for entry in &manifest.entries {
        let name_path = Path::new(&entry.name);
        let is_single = name_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == entry.name);
        if entry.name.is_empty()
            || !is_single
            || entry.name == IDENTITY_LOCAL_MANIFEST
            || !Path::new(&entry.path).is_absolute()
        {
            return Err("invalid identity deletion manifest".to_string());
        }
    }
    Ok(manifest)
}

/// Restores an uncommitted deletion's moved files back to their original paths.
/// If any original path was recreated meanwhile, the tombstone is renamed to
/// `.conflict-` and preserved aside.
pub fn restore_local_tomb(dir: &Path) -> Result<(), String> {
    let manifest = read_local_tomb(dir)?;
    let mut conflict = false;
    let mut failed: Option<io::Error> = None;
    for entry in &manifest.entries {
        let src = dir.join(&entry.name);
        let src_meta = match fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                failed = Some(err);
                continue;
            }
        };
        let dst = Path::new(&entry.path);
        match fs::symlink_metadata(dst) {
            Ok(_) => {
                conflict = true;
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                failed = Some(err);
            }
            Err(_) => {
                let parent = dst.parent().unwrap_or_else(|| Path::new("."));
                if let Err(err) = create_dir_all_mode(parent, 0o700) {
                    failed = Some(err);
                } else if src_meta.is_file() {
                    // Use atomic no-replacement link+unlink for regular files so a
                    // destination recreated concurrently is preserved as a conflict.
                    match fs::hard_link(&src, dst) {
                        Ok(()) => {
                            let _ = fs::remove_file(&src);
                        }
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                            conflict = true;
                        }
                        Err(err) => {
                            if fs::symlink_metadata(dst).is_ok() {
                                conflict = true;
                            } else if let Err(ren_err) = fs::rename(&src, dst) {
                                failed = Some(ren_err);
                            } else {
                                let _ = err;
                            }
                        }
                    }
                } else if let Err(err) = fs::rename(&src, dst) {
                    failed = Some(err);
                }
            }
        }
    }
    if let Some(err) = failed {
        return Err(err.to_string());
    }
    if conflict {
        if let Some(name) = dir.file_name().and_then(|n| n.to_str())
            && let Some(idx) = name.rfind(RATCHET_TOMBSTONE)
            && idx > 0
        {
            let aside_name = format!(
                "{}{}{}",
                &name[..idx],
                RATCHET_CONFLICT,
                &name[idx + RATCHET_TOMBSTONE.len()..]
            );
            let aside = dir.with_file_name(aside_name);
            fs::rename(dir, &aside).map_err(|e| e.to_string())?;
            warn!(aside = %aside.display(), "identity deletion: kept recreated local data aside");
        }
        return Ok(());
    }
    fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

/// Converts a `.deleted-` tombstone path to its `.erasing-` path (`erasingName`).
pub fn erasing_name(tomb: &Path) -> PathBuf {
    if let Some(base) = tomb.file_name().and_then(|n| n.to_str())
        && let Some(idx) = base.rfind(RATCHET_TOMBSTONE)
        && idx > 0
    {
        let next = format!(
            "{}{}{}",
            &base[..idx],
            RATCHET_ERASING,
            &base[idx + RATCHET_TOMBSTONE.len()..]
        );
        return tomb.with_file_name(next);
    }
    let mut os = tomb.as_os_str().to_os_string();
    os.push(RATCHET_ERASING);
    os.push("x");
    PathBuf::from(os)
}

/// Marks a committed tombstone `.erasing-` (so it can never be restored) and
/// removes it. Returns `true` when nothing remains.
pub fn erase_committed_tombstone(tomb: &Path) -> bool {
    let mut path = tomb.to_path_buf();
    if let Some(base) = tomb.file_name().and_then(|n| n.to_str())
        && base.contains(RATCHET_TOMBSTONE)
    {
        let erasing = erasing_name(tomb);
        if fs::rename(tomb, &erasing).is_ok() {
            path = erasing;
        }
    }
    fs::remove_dir_all(&path).is_ok()
}

/// Parses a directory entry name into `(store_key, marker)` if it is a
/// non-symlink directory carrying `.deleted-`, `.erasing-`, or `.conflict-`.
pub fn split_ratchet_tombstone(entry: &fs::DirEntry) -> Option<(String, &'static str)> {
    let ft = entry.file_type().ok()?;
    if !ft.is_dir() {
        return None;
    }
    let name = entry.file_name();
    let name = name.to_str()?;
    for marker in [RATCHET_TOMBSTONE, RATCHET_ERASING, RATCHET_CONFLICT] {
        if let Some(idx) = name.find(marker)
            && idx > 0
        {
            return Some((name[..idx].to_string(), marker));
        }
    }
    None
}

/// Metadata for a discovered tombstone directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTomb {
    pub path: PathBuf,
    pub key: String,
    pub marker: &'static str,
}

/// Lists all tombstones in `base`, optionally filtered to `only_key`.
pub fn local_tombs(base: &Path, only_key: Option<&str>) -> Vec<DiscoveredTomb> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some((key, marker)) = split_ratchet_tombstone(&entry) else {
            continue;
        };
        if let Some(want) = only_key
            && key != want
        {
            continue;
        }
        out.push(DiscoveredTomb {
            path: entry.path(),
            key,
            marker,
        });
    }
    out
}

/// Reads the store keys of all stored identities in `identities_dir`.
/// Returns `(keys, complete)` where `complete` is `false` if the directory or
/// any identity file could not be read.
pub fn live_ratchet_keys(identities_dir: &Path) -> (HashSet<String>, bool) {
    let mut keys = HashSet::new();
    let Ok(entries) = fs::read_dir(identities_dir) else {
        return (keys, false);
    };
    let mut complete = true;
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            complete = false;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            complete = false;
            continue;
        };
        if ft.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if validate_identity_id(stem).is_err() {
            continue;
        }
        #[derive(Deserialize)]
        struct PubHead {
            #[serde(default)]
            public_key: String,
        }
        match read_identity_at(&entry.path())
            .ok()
            .and_then(|raw| serde_json::from_slice::<PubHead>(&raw).ok())
            .filter(|h| !h.public_key.is_empty())
        {
            Some(head) => {
                keys.insert(ratchet_store_key(&head.public_key));
            }
            None => {
                complete = false;
            }
        }
    }
    (keys, complete)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RatchetLiveness {
    Unknown,
    No,
    Yes,
}

/// Acquires an OS-level exclusive advisory lock on `<base>/.identity-local.lock`
/// coordinating tombstoning, sweeping, deletion commit, and rollback across
/// concurrent `IdentityManager` instances and processes.
pub(crate) fn lock_local_deletion(base: &Path) -> io::Result<fs::File> {
    create_dir_all_mode(base, 0o700)?;
    let lock_path = base.join(".identity-local.lock");
    let mut opts = fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path)?;
    file.lock()?;
    Ok(file)
}

/// Sweeps interrupted local-data deletions in `base` against `identities_dir`:
/// - `.erasing-` is always erased;
/// - tombstones of deleted identities (`complete && !live`) are erased;
/// - `.deleted-` tombstones of live identities are restored;
/// - tombstones with unknown liveness are untouched (returns `false`).
pub fn sweep_identity_local_tombs(base: &Path, identities_dir: &Path) -> bool {
    let _lock = lock_local_deletion(base).ok();
    sweep_identity_local_tombs_locked(base, identities_dir)
}

pub(crate) fn sweep_identity_local_tombs_locked(base: &Path, identities_dir: &Path) -> bool {
    let tombs = local_tombs(base, None);
    if tombs.is_empty() {
        return true;
    }
    let (live, complete) = live_ratchet_keys(identities_dir);
    let mut done = true;
    for tomb in tombs {
        let state = if live.contains(&tomb.key) {
            RatchetLiveness::Yes
        } else if complete {
            RatchetLiveness::No
        } else {
            RatchetLiveness::Unknown
        };
        if tomb.marker == RATCHET_ERASING {
            if fs::remove_dir_all(&tomb.path).is_err() {
                done = false;
            }
        } else if state == RatchetLiveness::No {
            if tomb.marker == RATCHET_CONFLICT {
                if fs::remove_dir_all(&tomb.path).is_err() {
                    done = false;
                }
            } else if !erase_committed_tombstone(&tomb.path) {
                done = false;
            }
        } else if state == RatchetLiveness::Yes && tomb.marker == RATCHET_TOMBSTONE {
            if restore_local_tomb(&tomb.path).is_err() {
                done = false;
            }
        } else if state == RatchetLiveness::Unknown && tomb.marker != RATCHET_CONFLICT {
            done = false;
        }
    }
    done
}

/// Finishes any pending local-data deletion leftovers for `public_key` before
/// re-importing it (`finishIdentityLocalDeletion`). Refuses import when
/// liveness is incomplete and an uncommitted `.deleted-` tombstone exists.
pub fn finish_identity_local_deletion(
    base: &Path,
    public_key: &str,
    complete: bool,
) -> Result<(), String> {
    let _lock = lock_local_deletion(base).map_err(|e| e.to_string())?;
    let key = ratchet_store_key(public_key);
    let tombs = local_tombs(base, Some(&key));
    if !complete {
        for tomb in &tombs {
            if tomb.marker == RATCHET_TOMBSTONE {
                return Err(
                    "an identity file could not be read; fix or remove it, then import this identity again"
                        .to_string(),
                );
            }
        }
        return Ok(());
    }
    for tomb in tombs {
        let ok = if tomb.marker == RATCHET_TOMBSTONE {
            erase_committed_tombstone(&tomb.path)
        } else {
            fs::remove_dir_all(&tomb.path).is_ok()
        };
        if !ok {
            return Err(
                "an earlier deletion of this identity's local data is still being finished; try the import again shortly"
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// Lists contact pin files in `<root>/dm-identities/` tagged with `local`'s
/// owner tag (`ownedDMPins`).
pub fn owned_dm_pins(root: &Path, local: &[u8]) -> Vec<PathBuf> {
    let dir = root.join("dm-identities");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let tag = dm_pin_owner_tag(local);
    #[derive(Deserialize)]
    struct PinHeader {
        #[serde(default)]
        owner: String,
    }
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        if let Ok(raw) = fs::read(&path)
            && let Ok(header) = serde_json::from_slice::<PinHeader>(&raw)
            && header.owner == tag
        {
            out.push(path);
        }
    }
    out
}

/// Structured error from [`tombstone_identity_local_data`].
/// If partial moves occurred and automatic rollback failed, `tomb_dir` holds
/// the tombstone directory path so callers or a startup sweep can finish
/// restoring it; otherwise `tomb_dir` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TombstoneError {
    pub tomb_dir: Option<PathBuf>,
    pub message: String,
}

impl fmt::Display for TombstoneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TombstoneError {}

fn rollback_partial_tombstone(tomb: &LocalTomb, cause: String) -> TombstoneError {
    if tomb.manifest.entries.is_empty() {
        let _ = fs::remove_dir_all(&tomb.dir);
        return TombstoneError {
            tomb_dir: None,
            message: cause,
        };
    }
    match restore_local_tomb(&tomb.dir) {
        Ok(()) => TombstoneError {
            tomb_dir: None,
            message: cause,
        },
        Err(restore_err) => TombstoneError {
            tomb_dir: Some(tomb.dir.clone()),
            message: format!("{cause}; rollback failed: {restore_err}"),
        },
    }
}

/// Moves an identity's per-server local files (outbox, saved-messages,
/// chat-tab-layout), explicit DM history files, and contact pins into a fresh
/// `.deleted-<nonce>` tombstone directory under `<data_root>/identity-deletion/`.
/// Returns `Ok(Some(tomb_dir))` when at least one file was moved, or `Ok(None)`
/// when nothing existed. On partial failure, already-moved files are rolled
/// back via [`restore_local_tomb`] so partial moves are never stranded.
pub fn tombstone_identity_local_data(
    data_root: &Path,
    pin_root: &Path,
    id: &Identity,
    scopes: &[ServerScope],
    dm_log_paths: &[PathBuf],
    dm_peers: &[String],
) -> Result<Option<PathBuf>, TombstoneError> {
    let base = data_root.join(IDENTITY_LOCAL_BASE_NAME);
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| TombstoneError {
        tomb_dir: None,
        message: e.to_string(),
    })?;
    let tomb_dir = base.join(format!(
        "{}{}{}",
        ratchet_store_key(&id.public_key),
        RATCHET_TOMBSTONE,
        hex::encode(nonce)
    ));
    let mut tomb = LocalTomb::new(tomb_dir);

    if !dm_log_paths.is_empty()
        && let Err(e) = tomb.move_files(LOCAL_KIND_DM_HISTORY, dm_log_paths)
    {
        return Err(rollback_partial_tombstone(&tomb, e.to_string()));
    }

    if let Ok((x_pub, x_priv)) = id.x25519() {
        let x_priv = zeroize::Zeroizing::new(x_priv);
        let mut owners = Vec::with_capacity(scopes.len());
        let mut outbox = Vec::with_capacity(scopes.len());
        let mut saved = Vec::with_capacity(scopes.len());
        let mut layouts = Vec::with_capacity(scopes.len());
        for s in scopes {
            let owner = local_server_owner(x_pub, &s.canonical, &s.fingerprint);
            owners.push(owner);
            let owner = hex::encode(owner);
            let layout = hex::encode(chat_tab_layout_name(x_pub, &s.canonical, &s.fingerprint));
            outbox.push(data_root.join("outbox").join(format!("{owner}.sealed")));
            saved.push(
                data_root
                    .join("saved-messages")
                    .join(format!("{owner}.json")),
            );
            layouts.push(
                data_root
                    .join("chat-tab-layout")
                    .join(format!("{layout}.sealed")),
            );
        }
        // Also backups and files for earlier certificates.
        match crate::app::chat_tools::outbox_files_of(&data_root.join("outbox"), &x_priv, &owners) {
            Ok(files) => outbox.extend(files),
            Err(e) => return Err(rollback_partial_tombstone(&tomb, e)),
        }
        if let Err(e) = tomb.move_files(LOCAL_KIND_OUTBOX, &outbox) {
            return Err(rollback_partial_tombstone(&tomb, e.to_string()));
        }
        if let Err(e) = tomb.move_files(LOCAL_KIND_SAVED, &saved) {
            return Err(rollback_partial_tombstone(&tomb, e.to_string()));
        }
        if let Err(e) = tomb.move_files(LOCAL_KIND_TAB_LAYOUT, &layouts) {
            return Err(rollback_partial_tombstone(&tomb, e.to_string()));
        }
    }

    if let Ok(local_pub) = noxa_auth::load_public_key(&id.public_key) {
        let servers: BTreeSet<&str> = scopes.iter().map(|s| s.canonical.as_str()).collect();
        let mut pins = Vec::new();
        for server in servers {
            for peer in dm_peers {
                pins.push(dm_pin_path_for(pin_root, &local_pub, server, peer));
            }
        }
        pins.extend(owned_dm_pins(pin_root, &local_pub));
        if let Err(e) = tomb.move_files(LOCAL_KIND_CONTACT_PIN, &pins) {
            return Err(rollback_partial_tombstone(&tomb, e.to_string()));
        }
    }

    if tomb.manifest.entries.is_empty() {
        Ok(None)
    } else {
        Ok(Some(tomb.dir))
    }
}
