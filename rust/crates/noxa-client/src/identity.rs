//! Client Ed25519 + X25519 identity management, proof-of-work security level,
//! DPAPI/KeyProtector persistence, legacy migration, and multi-identity lifecycle
//! (port of `client/identity.go` and `client/identity_settings.go`).

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::macros::format_description;
use tracing::warn;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::e2ee::nacl::{
    NACL_NONCE_LEN, SECRETBOX_OVERHEAD, random_bytes, secretbox_open, secretbox_seal,
};
use crate::fs_util::{
    clean_path, create_dir_all_mode, open_parent_root, write_private_file_atomic,
};
use crate::identity_local_data::{
    DeletionFence, IDENTITY_LOCAL_BASE_NAME, RATCHET_CONFLICT, ServerScope, collect_server_scopes,
    erase_committed_tombstone, finish_identity_local_deletion, live_ratchet_keys, local_tombs,
    ratchet_store_key, restore_local_tomb, sweep_identity_local_tombs,
    tombstone_identity_local_data,
};
use crate::keyprotect::{KeyProtector, default_key_protector};
use crate::settings::decode_settings_json;
use crate::tofu::decode_known_servers;

/// Prefix marking a protected private-key field on disk (`dpapiPrefix`).
pub const DPAPI_PREFIX: &str = "dpapi:v1:";
/// Protection mode tag for OS-protected files (`protectionDPAPI`).
pub const PROTECTION_DPAPI: &str = "dpapi";
/// Default identity stem migrated from legacy `identity.json`.
pub const DEFAULT_IDENTITY_ID: &str = "default";
/// Magic header identifying an Argon2id + XSalsa20-Poly1305 encrypted identity backup.
pub const IDENTITY_EXPORT_MAGIC: &[u8] = b"NOXAID1\0";
/// Salt length (bytes) for encrypted identity backups.
pub const IDENTITY_EXPORT_SALT_LEN: usize = 16;
const IDENTITY_EXPORT_ARGON_TIME: u32 = 1;
const IDENTITY_EXPORT_ARGON_MEMORY_KIB: u32 = 64 * 1024;
const IDENTITY_EXPORT_ARGON_THREADS: u32 = 4;

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Client identity keypair (Ed25519 PEM + X25519 base64) and metadata.
/// Private keys are always plaintext in memory and zeroized on drop.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Identity {
    #[serde(default)]
    pub public_key: String,
    #[serde(default)]
    pub private_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x25519_public: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x25519_private: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub exported_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub security_counter: u64,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub security_level: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protection: String,

    #[serde(skip)]
    #[zeroize(skip)]
    pub needs_encryption_protection: bool,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("public_key", &self.public_key)
            .field("private_key", &"[REDACTED]")
            .field("x25519_public", &self.x25519_public)
            .field("x25519_private", &"[REDACTED]")
            .field("name", &self.name)
            .field("created_at", &self.created_at)
            .field("exported_at", &self.exported_at)
            .field("security_counter", &self.security_counter)
            .field("security_level", &self.security_level)
            .field("protection", &self.protection)
            .field(
                "needs_encryption_protection",
                &self.needs_encryption_protection,
            )
            .finish()
    }
}

impl Identity {
    /// Generates a fresh Ed25519 + X25519 identity labelled `name`.
    pub fn generate(name: &str) -> Result<Self, String> {
        let (pub_pem, priv_pem) =
            noxa_auth::generate_identity_key_pair().map_err(|e| e.to_string())?;
        let mut id = Self {
            public_key: pub_pem,
            private_key: priv_pem.to_string(),
            x25519_public: String::new(),
            x25519_private: String::new(),
            name: name.to_string(),
            created_at: unix_now(),
            exported_at: 0,
            security_counter: 0,
            security_level: 0,
            protection: String::new(),
            needs_encryption_protection: false,
        };
        id.generate_x25519()?;
        id.security_level = security_level(&id.public_key, id.security_counter);
        Ok(id)
    }

    /// Generates a fresh X25519 key pair for E2EE chat.
    pub fn generate_x25519(&mut self) -> Result<(), String> {
        let kp = noxa_e2ee::generate_x25519().map_err(|e| e.to_string())?;
        self.x25519_public = BASE64_STD.encode(&kp.public);
        self.x25519_private = BASE64_STD.encode(&kp.private);
        Ok(())
    }

    /// Decodes only the identity's 32-byte X25519 public key without decoding
    /// the private key.
    pub fn x25519_public(&self) -> Result<[u8; 32], String> {
        let pub_raw = BASE64_STD
            .decode(self.x25519_public.as_bytes())
            .map_err(|_| "invalid x25519 public key in identity".to_string())?;
        if pub_raw.len() != 32 {
            return Err("invalid x25519 public key in identity".to_string());
        }
        let mut pub_arr = [0u8; 32];
        pub_arr.copy_from_slice(&pub_raw);
        Ok(pub_arr)
    }

    /// Decodes the identity's 32-byte X25519 `(public, private)` pair.
    pub fn x25519(&self) -> Result<([u8; 32], [u8; 32]), String> {
        let pub_arr = self.x25519_public()?;
        let priv_raw = Zeroizing::new(
            BASE64_STD
                .decode(self.x25519_private.as_bytes())
                .map_err(|_| "invalid x25519 private key in identity".to_string())?,
        );
        if priv_raw.len() != 32 {
            return Err("invalid x25519 private key in identity".to_string());
        }
        let mut priv_arr = [0u8; 32];
        priv_arr.copy_from_slice(&priv_raw);
        Ok((pub_arr, priv_arr))
    }

    /// Derives the TS3-style unique ID from the identity's Ed25519 public key.
    pub fn unique_id(&self) -> Result<String, String> {
        noxa_auth::unique_id_from_public_key(&self.public_key).map_err(|e| e.to_string())
    }

    /// Fills in missing fields written by older clients and recomputes
    /// `security_level`. Returns `true` if any field changed.
    pub fn upgrade(&mut self, fallback_name: &str) -> bool {
        let mut changed = false;
        if (self.x25519_public.is_empty() || self.x25519_private.is_empty())
            && self.generate_x25519().is_ok()
        {
            changed = true;
        }
        if self.name.is_empty() {
            self.name = fallback_name.to_string();
            changed = true;
        }
        if self.created_at == 0 {
            self.created_at = unix_now();
            changed = true;
        }
        let lvl = security_level(&self.public_key, self.security_counter);
        if lvl != self.security_level {
            self.security_level = lvl;
            changed = true;
        }
        changed
    }
}

/// One row of the identity manager UI (`IdentityEntry`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityEntry {
    pub id: String,
    pub name: String,
    pub unique_id: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exported_at: String,
    pub security_level: i32,
    pub protection: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Outcome of a proof-of-work security-level search (`IdentityLevelResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityLevelResult {
    pub level: i32,
    pub counter: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cancelled: bool,
}

/// Validates an identity file stem: non-empty lowercase ASCII alphanumeric + `-`.
pub fn validate_identity_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("identity ID is required".to_string());
    }
    for ch in id.chars() {
        if !matches!(ch, 'a'..='z' | '0'..='9' | '-') {
            return Err("invalid identity ID".to_string());
        }
    }
    Ok(())
}

/// Validates that `path` names a single `<valid-id>.json` file and returns
/// `(parent_dir, file_name)`.
pub fn identity_file_location(path: &Path) -> Result<(PathBuf, String), String> {
    let clean = clean_path(path);
    let name = clean
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "identity path must name a .json file".to_string())?;
    let stem = name
        .strip_suffix(".json")
        .ok_or_else(|| "identity path must name a .json file".to_string())?;
    validate_identity_id(stem)?;
    let dir = clean
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    Ok((dir, name.to_string()))
}

/// Reads an identity file confined to its parent directory.
pub fn read_identity_at(path: &Path) -> io::Result<Vec<u8>> {
    let (dir, name) =
        identity_file_location(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let root = cap_std::fs::Dir::open_ambient_dir(&dir, cap_std::ambient_authority())?;
    root.read(&name)
}

/// Atomically writes an identity file after validating its filename stem.
pub fn write_identity_at(path: &Path, raw: &[u8]) -> io::Result<()> {
    let (dir, name) =
        identity_file_location(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    write_private_file_atomic(&dir.join(name), raw)
}

/// Lists sorted valid identity file stems inside `dir`, returning `Ok(vec![])`
/// only when `dir` does not exist and propagating directory-access errors.
fn identity_ids_checked(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if validate_identity_id(stem).is_ok() {
            out.push(stem.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// Lists sorted valid identity file stems inside `dir`.
pub fn identity_ids(dir: &Path) -> Vec<String> {
    identity_ids_checked(dir).unwrap_or_default()
}

/// Atomically creates a new identity file at `path` (mode `0600`) without ever
/// overwriting an existing file. Returns `Ok(false)` if `path` already exists.
fn write_identity_exclusive_at(path: &Path, raw: &[u8]) -> io::Result<bool> {
    let (dir, name) =
        identity_file_location(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    create_dir_all_mode(&dir, 0o700)?;
    let target = dir.join(&name);

    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
    let temp = dir.join(format!(".migrate-tmp-{}", hex::encode(nonce)));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&temp)?;
    let write_res = f.write_all(raw).and_then(|()| f.sync_all());
    drop(f);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }

    let link_res = fs::hard_link(&temp, &target);
    let _ = fs::remove_file(&temp);
    match link_res {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) => {
            // Filesystem without hardlink support: exclusive O_CREAT|O_EXCL fallback.
            let mut ex_opts = OpenOptions::new();
            ex_opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                ex_opts.mode(0o600);
            }
            match ex_opts.open(&target) {
                Ok(mut out) => {
                    if let Err(err) = out.write_all(raw).and_then(|()| out.sync_all()) {
                        drop(out);
                        let _ = fs::remove_file(&target);
                        return Err(err);
                    }
                    Ok(true)
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(err) => Err(err),
            }
        }
    }
}

/// Copies legacy `<root_dir>/identity.json` into `<identities_dir>/default.json`
/// when `identities_dir` has no identities yet (leaving legacy intact).
///
/// Propagates directory-enumeration and read/permission/copy failures so access
/// errors never look like an empty store and an existing `default.json` can
/// never be overwritten.
pub fn migrate_legacy_identity_checked(
    root_dir: &Path,
    identities_dir: &Path,
) -> Result<(), String> {
    let existing = identity_ids_checked(identities_dir).map_err(|err| {
        format!(
            "reading identities directory {}: {err}",
            identities_dir.display()
        )
    })?;
    if !existing.is_empty() {
        return Ok(());
    }
    let legacy = root_dir.join("identity.json");
    let raw = match read_identity_at(&legacy) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "migrating legacy identity {}: {err}",
                legacy.display()
            ));
        }
    };
    if raw.is_empty() {
        return Ok(());
    }
    let _ = write_identity_exclusive_at(
        &identities_dir.join(format!("{DEFAULT_IDENTITY_ID}.json")),
        &raw,
    )
    .map_err(|err| format!("migrating legacy identity failed: {err}"))?;
    Ok(())
}

/// Copies legacy `<root_dir>/identity.json` into `<identities_dir>/default.json`
/// when `identities_dir` has no identities yet (leaving legacy intact).
pub fn migrate_legacy_identity(root_dir: &Path, identities_dir: &Path) {
    if let Err(err) = migrate_legacy_identity_checked(root_dir, identities_dir) {
        warn!(error = %err, "migrating legacy identity failed");
    }
}

/// Atomically reserves an unused `<stem>.json` path inside `dir` via
/// `create_new(true)` so concurrent `IdentityManager` instances or processes
/// cannot select and overwrite the same stem.
fn reserve_unique_identity_stem(dir: &Path, name: &str) -> Result<(String, PathBuf), String> {
    create_dir_all_mode(dir, 0o700).map_err(|e| e.to_string())?;
    let mut b = String::new();
    for ch in name.trim().to_lowercase().chars() {
        match ch {
            'a'..='z' | '0'..='9' => b.push(ch),
            '-' | '_' | ' ' => b.push('-'),
            _ => {}
        }
    }
    let mut base = b.trim_matches('-');
    if base.len() > 40 {
        base = &base[..40];
    }
    let base = if base.is_empty() { "identity" } else { base };
    let mut candidate = base.to_string();
    let mut i = 2u64;
    loop {
        let path = dir.join(format!("{candidate}.json"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(_) => return Ok((candidate, path)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                candidate = format!("{base}-{i}");
                i += 1;
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

/// Turns a display name into a stable, collision-free file stem inside `dir`.
pub fn identity_id_from_name(dir: &Path, name: &str) -> String {
    let mut b = String::new();
    for ch in name.trim().to_lowercase().chars() {
        match ch {
            'a'..='z' | '0'..='9' => b.push(ch),
            '-' | '_' | ' ' => b.push('-'),
            _ => {}
        }
    }
    let mut base = b.trim_matches('-');
    if base.len() > 40 {
        base = &base[..40];
    }
    let base = if base.is_empty() { "identity" } else { base };
    let taken: HashSet<String> = identity_ids(dir).into_iter().collect();
    let mut candidate = base.to_string();
    let mut i = 2u64;
    while taken.contains(&candidate) {
        candidate = format!("{base}-{i}");
        i += 1;
    }
    candidate
}

/// Resolves the active identity `(id, path)` inside `identities_dir`, migrating
/// legacy `identity.json` first and falling back to an existing identity rather
/// than minting a new key when `want` is stale.
pub fn resolve_active_in(root_dir: &Path, identities_dir: &Path, want: &str) -> (String, PathBuf) {
    migrate_legacy_identity(root_dir, identities_dir);
    let ids = identity_ids(identities_dir);
    if let Some(found) = ids.iter().find(|id| id.as_str() == want) {
        return (found.clone(), identities_dir.join(format!("{found}.json")));
    }
    if let Some(first) = ids.first() {
        return (first.clone(), identities_dir.join(format!("{first}.json")));
    }
    (
        DEFAULT_IDENTITY_ID.to_string(),
        identities_dir.join(format!("{DEFAULT_IDENTITY_ID}.json")),
    )
}

fn protected_unreadable_error(protector: &dyn KeyProtector, detail: &str) -> String {
    format!(
        "identity key is protected by {} and cannot be unlocked here (it was protected on another machine or Windows account) — import a plaintext export of it instead ({detail})",
        protector.protection_name()
    )
}

/// Decodes an identity JSON file, unwrapping `dpapi:v1:`-protected private keys
/// via `protector` so in-memory keys are always plaintext.
pub fn decode_identity(raw: &[u8], protector: &dyn KeyProtector) -> Result<Identity, String> {
    let mut id: Identity =
        serde_json::from_slice(raw).map_err(|e| format!("not a valid identity file: {e}"))?;
    if id.public_key.is_empty() || id.private_key.is_empty() {
        return Err("not a valid identity file: missing key material".to_string());
    }
    id.protection.clear();
    let encryption_protected = id.x25519_private.starts_with(DPAPI_PREFIX);
    for field in [&mut id.private_key, &mut id.x25519_private] {
        let Some(encoded) = field.strip_prefix(DPAPI_PREFIX) else {
            continue;
        };
        let blob = BASE64_STD
            .decode(encoded.as_bytes())
            .map_err(|e| protected_unreadable_error(protector, &e.to_string()))?;
        let plain = protector
            .unprotect(&blob)
            .map_err(|e| protected_unreadable_error(protector, &e.to_string()))?;
        let plain_str = std::str::from_utf8(&plain)
            .map_err(|e| protected_unreadable_error(protector, &e.to_string()))?;
        *field = plain_str.to_string();
        id.protection = PROTECTION_DPAPI.to_string();
    }
    if id.x25519_public.is_empty() != id.x25519_private.is_empty() {
        return Err("not a valid identity file: incomplete encryption key pair".to_string());
    }
    id.needs_encryption_protection =
        id.protection == PROTECTION_DPAPI && !encryption_protected && !id.x25519_private.is_empty();
    Ok(id)
}

/// Reads and decodes an existing identity without migration or auto-creation.
pub fn load_identity_at_strict(
    path: &Path,
    protector: &dyn KeyProtector,
) -> Result<Identity, String> {
    let raw = read_identity_at(path).map_err(|e| e.to_string())?;
    if raw.is_empty() {
        return Err("identity file is empty".to_string());
    }
    decode_identity(&raw, protector)
}

/// Loads an existing identity at `path` (upgrading legacy fields in place), or
/// creates and persists a new identity when the file does not exist. Existing
/// corrupt or unreadable files always fail closed without overwriting.
pub fn load_or_create_identity_at(
    path: &Path,
    protector: &dyn KeyProtector,
    protection_wanted: bool,
) -> Result<Identity, String> {
    match read_identity_at(path) {
        Ok(data) => {
            let mut id = decode_identity(&data, protector)?;
            let fallback_name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(DEFAULT_IDENTITY_ID);
            let upgraded = id.upgrade(fallback_name);
            if upgraded
                || (id.needs_encryption_protection && protection_wanted && protector.available())
            {
                save_identity_with_protection(path, &mut id, protector, protection_wanted, false)?;
            }
            Ok(id)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(DEFAULT_IDENTITY_ID);
            let mut id = Identity::generate(name)?;
            save_identity_with_protection(path, &mut id, protector, protection_wanted, false)?;
            Ok(id)
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Persists `id` atomically with `0600` permissions, optionally protecting
/// private keys via `protector`. When `strict` is true, protection errors fail
/// closed; when `strict` is false, protection errors fall back to plaintext so
/// a newly generated key is never lost.
pub fn save_identity_with_protection(
    path: &Path,
    id: &mut Identity,
    protector: &dyn KeyProtector,
    wanted: bool,
    strict: bool,
) -> Result<(), String> {
    let mut out = id.clone();
    out.protection.clear();
    if wanted && !protector.available() && strict {
        return Err(format!(
            "protect identity: {} is unavailable on this platform",
            protector.protection_name()
        ));
    }
    if wanted && protector.available() {
        let mut protect_failed = false;
        for field in [&mut out.private_key, &mut out.x25519_private] {
            if field.is_empty() {
                continue;
            }
            match protector.protect(field.as_bytes()) {
                Ok(blob) => {
                    *field = format!("{DPAPI_PREFIX}{}", BASE64_STD.encode(&blob));
                    out.protection = PROTECTION_DPAPI.to_string();
                }
                Err(err) => {
                    if strict {
                        return Err(format!("protect identity: {err}"));
                    }
                    warn!(error = %err, "key protection unavailable, storing identity in plaintext");
                    protect_failed = true;
                    break;
                }
            }
        }
        if protect_failed {
            out = id.clone();
            out.protection.clear();
        }
    }
    let raw = Zeroizing::new(serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?);
    write_identity_at(path, &raw).map_err(|e| e.to_string())?;
    id.protection = out.protection.clone();
    id.needs_encryption_protection = false;
    Ok(())
}

/// Writes a portable plaintext backup to `dest` and stamps `exported_at` on
/// `src` only if `src` still holds the same identity UID.
pub fn export_identity_to(
    dest: &Path,
    src: &Path,
    id: &Identity,
    protector: &dyn KeyProtector,
    protection_wanted: bool,
) -> Result<(), String> {
    let mut out = id.clone();
    out.protection.clear();
    out.exported_at = unix_now();
    let raw = Zeroizing::new(serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?);
    write_private_file_atomic(dest, &raw).map_err(|e| e.to_string())?;
    stamp_identity_exported(src, id, out.exported_at, protector, protection_wanted)
}

/// Encrypts `id` into a portable Argon2id + XSalsa20-Poly1305 backup blob
/// (`NOXAID1\0 || salt[16] || nonce[24] || ciphertext`). Never returns
/// plaintext key material; rejects empty or whitespace-only passphrases.
pub fn seal_identity_backup(id: &Identity, passphrase: &str) -> Result<Vec<u8>, String> {
    if passphrase.trim().is_empty() {
        return Err("backup passphrase is required".to_owned());
    }
    let mut portable = id.clone();
    portable.protection.clear();
    if portable.exported_at == 0 {
        portable.exported_at = unix_now();
    }
    let plain = Zeroizing::new(serde_json::to_vec_pretty(&portable).map_err(|e| e.to_string())?);
    let salt = random_bytes::<IDENTITY_EXPORT_SALT_LEN>()?;
    let nonce = random_bytes::<NACL_NONCE_LEN>()?;
    let key = derive_identity_backup_key(passphrase, &salt)?;
    let sealed = secretbox_seal(&plain, &nonce, &key);
    let mut out =
        Vec::with_capacity(IDENTITY_EXPORT_MAGIC.len() + salt.len() + nonce.len() + sealed.len());
    out.extend_from_slice(IDENTITY_EXPORT_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Decrypts a portable encrypted identity backup produced by
/// [`seal_identity_backup`].
pub fn open_identity_backup(blob: &[u8], passphrase: &str) -> Result<Identity, String> {
    if passphrase.trim().is_empty() {
        return Err("backup passphrase is required".to_owned());
    }
    let header_len = IDENTITY_EXPORT_MAGIC.len() + IDENTITY_EXPORT_SALT_LEN + NACL_NONCE_LEN;
    if blob.len() < header_len + SECRETBOX_OVERHEAD || !blob.starts_with(IDENTITY_EXPORT_MAGIC) {
        return Err("not a valid encrypted identity backup".to_owned());
    }
    let salt_start = IDENTITY_EXPORT_MAGIC.len();
    let nonce_start = salt_start + IDENTITY_EXPORT_SALT_LEN;
    let salt = &blob[salt_start..nonce_start];
    let mut nonce = [0u8; NACL_NONCE_LEN];
    nonce.copy_from_slice(&blob[nonce_start..header_len]);
    let key = derive_identity_backup_key(passphrase, salt)?;
    let plain = secretbox_open(&blob[header_len..], &nonce, &key)
        .ok_or_else(|| "incorrect passphrase or corrupted identity backup".to_owned())?;
    let protector = default_key_protector();
    decode_identity(&plain, protector.as_ref())
}

fn resolve_export_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("export path must not be empty".to_owned());
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("resolve current directory: {e}"))?
            .join(path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return Ok(canon);
    }
    let cleaned = clean_path(&abs);
    if cleaned.file_name().is_none() {
        return Err("export path must name a file".to_owned());
    }
    let mut prefix = cleaned.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut resolved_base = None;
    loop {
        if let Ok(canon) = fs::canonicalize(prefix) {
            resolved_base = Some(canon);
            break;
        }
        let Some(name) = prefix.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        match prefix.parent() {
            Some(parent) if parent != prefix && !parent.as_os_str().is_empty() => {
                prefix = parent;
            }
            _ => break,
        }
    }
    let mut resolved =
        resolved_base.ok_or_else(|| format!("cannot resolve export path: {}", path.display()))?;
    for comp in tail.into_iter().rev() {
        resolved.push(comp);
    }
    Ok(resolved)
}

fn same_resolved_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Rejects export destinations that resolve to a protected identity file,
/// contain parent-directory (`..`) traversal, or cannot be resolved cleanly.
pub fn ensure_distinct_export_path(dest: &Path, src: &Path) -> Result<(), String> {
    let cleaned_src = clean_path(src);
    if dest == src || dest == cleaned_src {
        return Err("refusing to overwrite managed identity file with export backup".to_owned());
    }
    let resolved_dest = resolve_export_path(dest)?;
    // Apply `clean_path` to `src` before resolving so symlink + `..` roots
    // match `read_identity_at`'s normalization identically.
    let resolved_src = resolve_export_path(&cleaned_src)?;
    if same_resolved_path(&resolved_dest, &resolved_src) {
        return Err("refusing to overwrite managed identity file with export backup".to_owned());
    }
    if dest
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(
            "refusing export destination containing parent directory traversal (..)".to_owned(),
        );
    }
    Ok(())
}

fn derive_identity_backup_key(
    passphrase: &str,
    salt: &[u8],
) -> Result<Zeroizing<[u8; 32]>, String> {
    let params = Params::new(
        IDENTITY_EXPORT_ARGON_MEMORY_KIB,
        IDENTITY_EXPORT_ARGON_TIME,
        IDENTITY_EXPORT_ARGON_THREADS,
        Some(32),
    )
    .map_err(|e| format!("argon2 params: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, &mut key[..])
        .map_err(|e| format!("derive backup key: {e}"))?;
    Ok(key)
}

/// Seals `id` with `passphrase`, writes it atomically to `dest` with `0600`
/// permissions, and stamps `exported_at` on `src` if `src` still holds the same
/// identity UID.
pub fn export_identity_encrypted_to(
    dest: &Path,
    src: &Path,
    id: &Identity,
    passphrase: &str,
    protector: &dyn KeyProtector,
    protection_wanted: bool,
) -> Result<(), String> {
    ensure_distinct_export_path(dest, src)?;
    let mut out = id.clone();
    out.protection.clear();
    out.exported_at = unix_now();
    let blob = seal_identity_backup(&out, passphrase)?;
    write_private_file_atomic(dest, &blob).map_err(|e| e.to_string())?;
    stamp_identity_exported(src, id, out.exported_at, protector, protection_wanted)
}

/// Updates `exported_at` on `src` only when the live file still matches
/// `exported.unique_id()`. Never recreates a deleted file or overwrites a
/// regenerated key.
pub fn stamp_identity_exported(
    src: &Path,
    exported: &Identity,
    at: i64,
    protector: &dyn KeyProtector,
    protection_wanted: bool,
) -> Result<(), String> {
    let mut current = load_identity_at_strict(src, protector)?;
    let want = exported.unique_id()?;
    let got = current.unique_id()?;
    if got != want {
        return Ok(());
    }
    let strict = protection_wanted && !current.protection.is_empty();
    current.exported_at = at;
    save_identity_with_protection(src, &mut current, protector, protection_wanted, strict)
}

/// Returns the TS3-style proof-of-work level of a PEM public key and counter:
/// leading zero bits of `sha256(base64(rawPublicKey) + counter)`.
pub fn security_level(public_key_pem: &str, counter: u64) -> i32 {
    let Ok(pub_raw) = noxa_auth::load_public_key(public_key_pem) else {
        return 0;
    };
    security_level_of(&BASE64_STD.encode(pub_raw), counter)
}

/// Computes leading zero bits of `sha256(pub_b64 + counter)`.
pub fn security_level_of(pub_b64: &str, counter: u64) -> i32 {
    let input = format!("{pub_b64}{counter}");
    let sum = Sha256::digest(input.as_bytes());
    let mut bits = 0i32;
    for b in sum {
        if b != 0 {
            bits += b.leading_zeros() as i32;
            break;
        }
        bits += 8;
    }
    bits
}

/// Searches for a counter reaching `target` until `should_cancel()` returns
/// true. Always returns at least the starting `(counter, level)`.
pub fn improve_security_level<F>(id: &Identity, target: i32, mut should_cancel: F) -> (u64, i32)
where
    F: FnMut() -> bool,
{
    let Ok(pub_raw) = noxa_auth::load_public_key(&id.public_key) else {
        return (id.security_counter, id.security_level);
    };
    let pub_b64 = BASE64_STD.encode(pub_raw);
    let mut best_counter = id.security_counter;
    let mut best_level = security_level_of(&pub_b64, best_counter);
    if should_cancel() {
        return (best_counter, best_level);
    }
    let mut counter = id.security_counter.wrapping_add(1);
    while best_level < target {
        let lvl = security_level_of(&pub_b64, counter);
        if lvl > best_level {
            best_counter = counter;
            best_level = lvl;
        }
        if counter.is_multiple_of(20_000) && should_cancel() {
            break;
        }
        counter = counter.wrapping_add(1);
    }
    (best_counter, best_level)
}

/// Builds the identity manager row for `id` inside `dir`, reading public header
/// metadata even if the private key cannot be unlocked on this machine.
pub fn entry_for(
    dir: &Path,
    id: &str,
    active_id: &str,
    protector: &dyn KeyProtector,
) -> IdentityEntry {
    let path = dir.join(format!("{id}.json"));
    let mut entry = IdentityEntry {
        id: id.to_string(),
        name: id.to_string(),
        path: path.to_string_lossy().into_owned(),
        active: id == active_id,
        protection: "plaintext".to_string(),
        ..Default::default()
    };
    let raw = match read_identity_at(&path) {
        Ok(raw) => raw,
        Err(err) => {
            entry.error = err.to_string();
            return entry;
        }
    };
    if let Ok(head) = serde_json::from_slice::<Identity>(&raw) {
        if !head.name.is_empty() {
            entry.name = head.name.clone();
        }
        if head.created_at > 0 {
            entry.created_at = format_unix_timestamp(head.created_at);
        }
        if head.exported_at > 0 {
            entry.exported_at = format_unix_timestamp(head.exported_at);
        }
        if head.private_key.starts_with(DPAPI_PREFIX) {
            entry.protection = PROTECTION_DPAPI.to_string();
        }
        if let Ok(uid) = noxa_auth::unique_id_from_public_key(&head.public_key) {
            entry.unique_id = uid;
        }
    }
    match decode_identity(&raw, protector) {
        Ok(loaded) => {
            entry.security_level = security_level(&loaded.public_key, loaded.security_counter);
        }
        Err(err) => {
            entry.error = err;
        }
    }
    entry
}

/// Manages multiple on-disk identities, active selection, key protection
/// rewrites, PoW level calculations, import/export, and reset (`identity.go` +
/// `identity_settings.go`).
pub struct IdentityManager {
    root_dir: PathBuf,
    protector: Arc<dyn KeyProtector>,
    fence: Arc<DeletionFence>,
    state: Mutex<IdentityManagerState>,
    level_job: Mutex<Option<(String, Arc<AtomicBool>)>>,
}

struct IdentityManagerState {
    active_identity: String,
    protection_mode: String, // "" | "auto" | "off"
    generation: u64,
}

impl IdentityManager {
    /// Creates an `IdentityManager` rooted at `root_dir` (which holds
    /// `identities/` and optional legacy `identity.json`).
    pub fn new(
        root_dir: impl Into<PathBuf>,
        active_identity: impl Into<String>,
        protection_mode: impl Into<String>,
        protector: Option<Arc<dyn KeyProtector>>,
    ) -> Self {
        Self {
            root_dir: root_dir.into(),
            protector: protector.unwrap_or_else(default_key_protector),
            fence: Arc::new(DeletionFence::new()),
            state: Mutex::new(IdentityManagerState {
                active_identity: active_identity.into(),
                protection_mode: protection_mode.into(),
                generation: 0,
            }),
            level_job: Mutex::new(None),
        }
    }

    /// Returns `<root_dir>/identities`.
    pub fn identities_dir(&self) -> PathBuf {
        self.root_dir.join("identities")
    }

    /// Returns `<root_dir>/identity-deletion`.
    pub fn local_deletion_base(&self) -> PathBuf {
        self.root_dir.join(IDENTITY_LOCAL_BASE_NAME)
    }

    /// Returns the shared in-process deletion fence for this manager.
    pub fn deletion_fence(&self) -> Arc<DeletionFence> {
        Arc::clone(&self.fence)
    }

    /// Returns the key protector configured for this manager.
    #[must_use]
    pub fn protector(&self) -> &dyn KeyProtector {
        self.protector.as_ref()
    }

    /// Reports whether OS key protection is enabled (`protection_mode != "off"`).
    #[must_use]
    pub fn protection_wanted(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protection_mode
            != "off"
    }

    /// Resolves `(active_id, path)` for the currently selected identity.
    #[must_use]
    pub fn resolve_active(&self) -> (String, PathBuf) {
        let active = self.active_identity_id();
        resolve_active_in(&self.root_dir, &self.identities_dir(), &active)
    }

    /// Returns the file path for identity `id` after validating its identifier.
    pub fn identity_path_for(&self, id: &str) -> Result<PathBuf, String> {
        self.path_for(id)
    }

    /// Returns all managed identity file paths (the active identity, every
    /// stored identity under `identities/`, and any legacy `identity.json`).
    #[must_use]
    pub fn managed_identity_paths(&self) -> Vec<PathBuf> {
        let dir = self.identities_dir();
        let mut paths = Vec::new();
        paths.push(self.resolve_active().1);
        for id in identity_ids(&dir) {
            paths.push(dir.join(format!("{id}.json")));
        }
        let legacy = self.root_dir.join("identity.json");
        if legacy.exists() {
            paths.push(legacy);
        }
        paths
    }

    /// Loads or creates the currently active identity and returns `(identity, path)`.
    pub fn active_identity(&self) -> Result<(Identity, PathBuf), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.identities_dir();
        migrate_legacy_identity_checked(&self.root_dir, &dir)?;
        let (active_id, active_path) =
            resolve_active_in(&self.root_dir, &dir, &guard.active_identity);
        let wanted = guard.protection_mode != "off";
        let id = load_or_create_identity_at(&active_path, self.protector.as_ref(), wanted)?;
        if guard.active_identity != active_id {
            guard.active_identity = active_id;
        }
        Ok((id, active_path))
    }

    /// Sweeps interrupted local-data deletions under the manager's mutation lock.
    pub fn sweep_local_tombs(&self) -> bool {
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        sweep_identity_local_tombs(&self.local_deletion_base(), &self.identities_dir())
    }

    /// Returns the currently selected active identity ID.
    pub fn active_identity_id(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_identity
            .clone()
    }

    /// Sets the in-memory active identity ID without touching disk (used for
    /// rolling back an uncommitted settings update).
    pub fn set_active_identity_id(&self, id: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_identity = id.into();
    }

    /// Returns the identity change generation counter.
    pub fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Updates the protection preference (`"auto"` / `""` / `"off"`).
    pub fn set_protection_mode(&self, mode: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protection_mode = mode.into();
    }

    fn path_for(&self, id: &str) -> Result<PathBuf, String> {
        validate_identity_id(id)?;
        Ok(self.identities_dir().join(format!("{id}.json")))
    }

    /// Lists all stored identities, migrating legacy `identity.json` and
    /// materializing the default identity on first run.
    pub fn list_identities(&self) -> Vec<IdentityEntry> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.identities_dir();
        if let Err(err) = migrate_legacy_identity_checked(&self.root_dir, &dir) {
            warn!(error = %err, "cannot list identities while legacy migration fails");
            return Vec::new();
        }
        let (active_id, active_path) =
            resolve_active_in(&self.root_dir, &dir, &guard.active_identity);
        let mut ids = identity_ids(&dir);
        if ids.is_empty() {
            let wanted = guard.protection_mode != "off";
            if load_or_create_identity_at(&active_path, self.protector.as_ref(), wanted).is_err() {
                return Vec::new();
            }
            ids = identity_ids(&dir);
        }
        if guard.active_identity != active_id {
            guard.active_identity = active_id.clone();
        }
        ids.into_iter()
            .map(|id| entry_for(&dir, &id, &active_id, self.protector.as_ref()))
            .collect()
    }

    /// Generates a new identity labelled `name` without switching to it.
    pub fn create_identity(&self, name: &str) -> Result<String, String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let name = name.trim();
        if name.is_empty() {
            return Err("name is required".to_string());
        }
        let dir = self.identities_dir();
        migrate_legacy_identity_checked(&self.root_dir, &dir)?;
        let mut id = Identity::generate(name)?;
        let (stem, target) = reserve_unique_identity_stem(&dir, name)?;
        let wanted = guard.protection_mode != "off";
        if let Err(err) =
            save_identity_with_protection(&target, &mut id, self.protector.as_ref(), wanted, false)
        {
            let _ = fs::remove_file(&target);
            return Err(err);
        }
        Ok(stem)
    }

    /// Stores an already-decoded imported key as a new identity and switches
    /// to it; re-importing an existing UID simply selects the existing row.
    pub fn adopt_imported_identity(
        &self,
        mut id: Identity,
        fallback_name: &str,
    ) -> Result<String, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.identities_dir();
        migrate_legacy_identity_checked(&self.root_dir, &dir)?;
        if let Ok(import_uid) = id.unique_id() {
            for existing in identity_ids(&dir) {
                let row = entry_for(&dir, &existing, "", self.protector.as_ref());
                if !row.unique_id.is_empty() && row.unique_id == import_uid {
                    self.fence.restore(&id.public_key);
                    self.switch_locked(&mut guard, &existing)?;
                    return Ok(existing);
                }
            }
        }
        create_dir_all_mode(&dir, 0o700).map_err(|e| e.to_string())?;
        // Complete any pending deletion tombstones of this key before adopting
        // it again, so re-importing never resurrects previously deleted local
        // data (matching Go `adoptImportedIdentityLocked`).
        let (live, complete) = live_ratchet_keys(&dir);
        let store_key = ratchet_store_key(&id.public_key);
        if !live.contains(&store_key) {
            finish_identity_local_deletion(&self.local_deletion_base(), &id.public_key, complete)?;
        }
        self.fence.restore(&id.public_key);
        if id.name.is_empty() {
            id.name = fallback_name
                .strip_suffix(".json")
                .unwrap_or(fallback_name)
                .to_string();
        }
        if id.created_at == 0 {
            id.created_at = unix_now();
        }
        if id.exported_at == 0 {
            id.exported_at = unix_now();
        }
        if id.x25519_public.is_empty() || id.x25519_private.is_empty() {
            id.generate_x25519()?;
        }
        id.security_level = security_level(&id.public_key, id.security_counter);
        let (new_id, target) = reserve_unique_identity_stem(&dir, &id.name)?;
        let wanted = guard.protection_mode != "off";
        if let Err(err) =
            save_identity_with_protection(&target, &mut id, self.protector.as_ref(), wanted, false)
        {
            let _ = fs::remove_file(&target);
            return Err(err);
        }
        self.switch_locked(&mut guard, &new_id)?;
        Ok(new_id)
    }

    /// Switches the active identity to `id` (must exist and decode cleanly).
    pub fn switch_identity(&self, id: &str) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.switch_locked(&mut guard, id)
    }

    fn switch_locked(&self, guard: &mut IdentityManagerState, id: &str) -> Result<(), String> {
        let path = self.path_for(id)?;
        let _ = load_identity_at_strict(&path, self.protector.as_ref())?;
        guard.active_identity = id.to_string();
        guard.generation += 1;
        Ok(())
    }

    /// Changes an identity's display label without moving its file stem.
    pub fn rename_identity(&self, id: &str, name: &str) -> Result<(), String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let name = name.trim();
        if name.is_empty() {
            return Err("name is required".to_string());
        }
        let path = self.path_for(id)?;
        let mut loaded = load_identity_at_strict(&path, self.protector.as_ref())?;
        loaded.name = name.to_string();
        let wanted = guard.protection_mode != "off";
        save_identity_with_protection(&path, &mut loaded, self.protector.as_ref(), wanted, false)
    }

    /// Deletes an identity file and its owned local data via resumable
    /// tombstones (matching Go `deleteIdentityWithStores`). Refuses to delete
    /// the last identity or an unexported identity without
    /// `confirm_unexported == true`.
    pub fn delete_identity(&self, id: &str, confirm_unexported: bool) -> Result<(), String> {
        self.delete_identity_with_local_data(id, confirm_unexported, &[], &[], &[])
    }

    /// Same as [`Self::delete_identity`], additionally tombstoning caller-known
    /// server scopes, explicit DM log paths, and DM peers alongside any server
    /// scopes discovered from `known_servers.json` / `settings.json` under
    /// `root_dir`.
    pub fn delete_identity_with_local_data(
        &self,
        id: &str,
        confirm_unexported: bool,
        extra_scopes: &[ServerScope],
        dm_log_paths: &[PathBuf],
        dm_peers: &[String],
    ) -> Result<(), String> {
        self.delete_identity_with_commit(
            id,
            confirm_unexported,
            extra_scopes,
            dm_log_paths,
            dm_peers,
            |path| open_parent_root(path).and_then(|(root, name)| root.remove_file(&name)),
        )
    }

    pub(crate) fn delete_identity_with_commit<F>(
        &self,
        id: &str,
        confirm_unexported: bool,
        extra_scopes: &[ServerScope],
        dm_log_paths: &[PathBuf],
        dm_peers: &[String],
        remove_identity_file: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&Path) -> io::Result<()>,
    {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.path_for(id)?;
        let dir = self.identities_dir();
        let ids = identity_ids(&dir);
        if ids.len() <= 1 {
            return Err("the last identity cannot be deleted".to_string());
        }
        if fs::metadata(&path).is_err() {
            return Err("no such identity".to_string());
        }
        let loaded = load_identity_at_strict(&path, self.protector.as_ref())?;
        if loaded.exported_at == 0 && !confirm_unexported {
            return Err(
                "identity has never been exported; explicit confirmation is required".to_string(),
            );
        }

        let local_base = self.local_deletion_base();
        let _local_lock = crate::identity_local_data::lock_local_deletion(&local_base)
            .map_err(|e| format!("locking identity deletion state: {e}"))?;
        crate::identity_local_data::sweep_identity_local_tombs_locked(&local_base, &dir);
        self.fence.mark_deleted(&loaded.public_key);

        let scopes = self.discover_server_scopes(extra_scopes);
        let tomb_dir = match tombstone_identity_local_data(
            &self.root_dir,
            &self.root_dir,
            &loaded,
            &scopes,
            dm_log_paths,
            dm_peers,
        ) {
            Ok(tomb) => tomb,
            Err(err) => {
                self.fence.restore(&loaded.public_key);
                return Err(format!(
                    "local data of this identity could not be moved for deletion: {err}"
                ));
            }
        };

        if let Some(ref tomb) = tomb_dir
            && fs::symlink_metadata(tomb).is_err()
        {
            self.fence.restore(&loaded.public_key);
            return Err(
                "local data of this identity was restored by another noxa window or process; close it and try again"
                    .to_string(),
            );
        }

        // Commit point: remove the identity key file via confined parent root.
        if let Err(err) = remove_identity_file(&path) {
            if let Some(ref tomb) = tomb_dir
                && let Err(restore_err) = restore_local_tomb(tomb)
            {
                self.fence.restore(&loaded.public_key);
                return Err(format!(
                    "{err}; local data could not be restored yet: {restore_err}"
                ));
            }
            self.fence.restore(&loaded.public_key);
            return Err(err.to_string());
        }

        if let Some(ref tomb) = tomb_dir {
            let _ = erase_committed_tombstone(tomb);
        }
        let store_key = ratchet_store_key(&loaded.public_key);
        for tomb in local_tombs(&local_base, Some(&store_key)) {
            if tomb.marker == RATCHET_CONFLICT {
                let _ = fs::remove_dir_all(&tomb.path);
            }
        }

        if guard.active_identity == id || guard.active_identity.is_empty() {
            let (new_active, _) = resolve_active_in(&self.root_dir, &dir, "");
            guard.active_identity = new_active;
            guard.generation += 1;
        }
        Ok(())
    }

    fn discover_server_scopes(&self, extra: &[ServerScope]) -> Vec<ServerScope> {
        let mut pins = Vec::new();
        if let Ok(raw) = fs::read(self.root_dir.join("known_servers.json"))
            && let Ok(map) = decode_known_servers(&raw)
        {
            pins.extend(map);
        }
        let mut plain_addrs = Vec::new();
        if let Ok(raw) = fs::read(self.root_dir.join("settings.json")) {
            let s = decode_settings_json(&raw);
            for b in s.bookmarks {
                plain_addrs.push(b.addr);
            }
            for r in s.recents {
                plain_addrs.push(r.addr);
            }
        }
        let extra_pairs: Vec<(&str, &str)> = extra
            .iter()
            .map(|s| (s.canonical.as_str(), s.fingerprint.as_str()))
            .collect();
        collect_server_scopes(&pins, extra_pairs, plain_addrs.iter().map(String::as_str))
    }

    /// Exports identity `id` to `dest` as a portable plaintext backup and
    /// stamps `exported_at` on the live file under the manager's mutation lock.
    pub fn export_identity(&self, id: &str, dest: &Path) -> Result<(), String> {
        let (path, loaded) = {
            let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let path = self.path_for(id)?;
            let loaded = load_identity_at_strict(&path, self.protector.as_ref())?;
            (path, loaded)
        };
        let mut out = loaded.clone();
        out.protection.clear();
        out.exported_at = unix_now();
        let raw = Zeroizing::new(serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?);
        write_private_file_atomic(dest, &raw).map_err(|e| e.to_string())?;
        self.stamp_identity_exported(&path, &loaded, out.exported_at)
    }

    /// Serializes `exported_at` read, UID comparison, and write under the
    /// manager's mutation lock so a concurrent reset or delete cannot be
    /// overwritten or recreated.
    pub fn stamp_identity_exported(
        &self,
        src: &Path,
        exported: &Identity,
        at: i64,
    ) -> Result<(), String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let wanted = guard.protection_mode != "off";
        stamp_identity_exported(src, exported, at, self.protector.as_ref(), wanted)
    }

    /// Reports whether the active identity has never been exported (`exported_at == 0`).
    pub fn identity_backup_pending(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.identities_dir();
        let (_, path) = resolve_active_in(&self.root_dir, &dir, &guard.active_identity);
        let Ok(raw) = read_identity_at(&path) else {
            return false;
        };
        let Ok(head) = serde_json::from_slice::<Identity>(&raw) else {
            return false;
        };
        head.exported_at == 0
    }

    /// Rewrites all stored identities using the committed protection mode
    /// (`ApplyIdentityProtection` in `identity_settings.go`), failing closed
    /// without discarding unreadable or failing files.
    pub fn apply_identity_protection(&self) -> Result<(), String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let wanted = guard.protection_mode != "off";
        let dir = self.identities_dir();
        let mut failures = Vec::new();
        for id in identity_ids(&dir) {
            let path = match self.path_for(&id) {
                Ok(p) => p,
                Err(err) => {
                    failures.push(err);
                    continue;
                }
            };
            let mut loaded = match load_identity_at_strict(&path, self.protector.as_ref()) {
                Ok(loaded) => loaded,
                Err(err) => {
                    failures.push(format!("identity {id}: {err}"));
                    continue;
                }
            };
            if let Err(err) = save_identity_with_protection(
                &path,
                &mut loaded,
                self.protector.as_ref(),
                wanted,
                true,
            ) {
                failures.push(format!("identity {id}: {err}"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("\n"))
        }
    }

    /// Reports whether any readable stored identity disagrees with
    /// `want_protected` across both its signing and X25519 private keys.
    pub fn protection_needs_apply(&self, want_protected: bool) -> bool {
        if want_protected && !self.protector.available() {
            return false;
        }
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.identities_dir();
        for id in identity_ids(&dir) {
            let Ok(path) = self.path_for(&id) else {
                continue;
            };
            let Ok(raw) = read_identity_at(&path) else {
                continue;
            };
            let Ok(head) = serde_json::from_slice::<Identity>(&raw) else {
                continue;
            };
            if decode_identity(&raw, self.protector.as_ref()).is_err() {
                continue;
            }
            let signing_protected = head.private_key.starts_with(DPAPI_PREFIX);
            let x25519_protected = head.x25519_private.starts_with(DPAPI_PREFIX);
            let mismatch = if want_protected {
                !signing_protected || (!head.x25519_private.is_empty() && !x25519_protected)
            } else {
                signing_protected || x25519_protected
            };
            if mismatch {
                return true;
            }
        }
        false
    }

    /// Replaces the key for `id` only if its current UID matches `expected_uid`,
    /// preserving the identity's local display label (`ResetIdentity`).
    pub fn reset_identity(&self, id: &str, expected_uid: &str) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.path_for(id)?;
        let loaded = load_identity_at_strict(&path, self.protector.as_ref())?;
        let uid = loaded.unique_id()?;
        if uid != expected_uid {
            return Err("identity changed; refresh before resetting".to_string());
        }
        let mut replacement = Identity::generate(&loaded.name)?;
        let wanted = guard.protection_mode != "off";
        save_identity_with_protection(
            &path,
            &mut replacement,
            self.protector.as_ref(),
            wanted,
            false,
        )?;
        guard.generation += 1;
        Ok(())
    }

    /// Searches for a proof-of-work counter raising `id`'s security level up
    /// to `target` (1..=40) within `max_seconds`.
    pub fn improve_identity_level(
        &self,
        id: &str,
        target: i32,
        max_seconds: i32,
    ) -> IdentityLevelResult {
        if !(1..=40).contains(&target) {
            return IdentityLevelResult {
                error: "target level must be 1..40".to_string(),
                ..Default::default()
            };
        }
        let seconds = if (1..=300).contains(&max_seconds) {
            max_seconds as u64
        } else {
            30
        };
        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut job = self.level_job.lock().unwrap_or_else(|e| e.into_inner());
            if job.is_some() {
                return IdentityLevelResult {
                    error: "an identity calculation is already running".to_string(),
                    ..Default::default()
                };
            }
            *job = Some((id.to_string(), Arc::clone(&cancel_flag)));
        }
        struct JobGuard<'a>(&'a Mutex<Option<(String, Arc<AtomicBool>)>>);
        impl Drop for JobGuard<'_> {
            fn drop(&mut self) {
                let mut job = self.0.lock().unwrap_or_else(|e| e.into_inner());
                *job = None;
            }
        }
        let _job_guard = JobGuard(&self.level_job);

        let (path, loaded) = {
            let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let path = match self.path_for(id) {
                Ok(p) => p,
                Err(err) => {
                    return IdentityLevelResult {
                        error: err,
                        ..Default::default()
                    };
                }
            };
            match load_identity_at_strict(&path, self.protector.as_ref()) {
                Ok(loaded) => (path, loaded),
                Err(err) => {
                    return IdentityLevelResult {
                        error: err,
                        ..Default::default()
                    };
                }
            }
        };

        let deadline = Instant::now() + Duration::from_secs(seconds);
        let (counter, level) = improve_security_level(&loaded, target, || {
            cancel_flag.load(Ordering::Relaxed) || Instant::now() >= deadline
        });

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut current = match load_identity_at_strict(&path, self.protector.as_ref()) {
            Ok(c) => c,
            Err(err) => {
                return IdentityLevelResult {
                    error: err,
                    ..Default::default()
                };
            }
        };
        if current.public_key == loaded.public_key && level > current.security_level {
            current.security_counter = counter;
            current.security_level = level;
            let wanted = guard.protection_mode != "off";
            if let Err(err) = save_identity_with_protection(
                &path,
                &mut current,
                self.protector.as_ref(),
                wanted,
                false,
            ) {
                return IdentityLevelResult {
                    error: err,
                    ..Default::default()
                };
            }
            guard.generation += 1;
        }
        IdentityLevelResult {
            level: current.security_level,
            counter: current.security_counter,
            error: String::new(),
            cancelled: cancel_flag.load(Ordering::Relaxed),
        }
    }

    /// Cancels an in-flight security-level calculation for `id` without
    /// acquiring the identity store lock (`CancelIdentityLevel`).
    pub fn cancel_identity_level(&self, id: &str) -> bool {
        let job = self.level_job.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((active_id, flag)) = job.as_ref()
            && active_id == id
        {
            flag.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn format_unix_timestamp(secs: i64) -> String {
    let dt = OffsetDateTime::from_unix_timestamp(secs).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    dt.format(&fmt)
        .unwrap_or_else(|_| "1970-01-01 00:00:00".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity_local_data::{
        dm_pin_owner_tag, dm_pin_path_for, local_server_owner, local_tombs,
    };

    #[test]
    fn delete_identity_rollback_restores_local_data_on_commit_failure() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let root = std::env::temp_dir().join(format!("noxa-id-rollback-{}", hex::encode(rnd)));
        fs::create_dir_all(&root).unwrap();

        let mgr = IdentityManager::new(&root, "", "off", None);
        let _ = mgr.list_identities();
        let work_id = mgr.create_identity("Work").unwrap();
        let work_path = mgr.identities_dir().join(format!("{work_id}.json"));
        let loaded =
            load_identity_at_strict(&work_path, &crate::keyprotect::NoopKeyProtector).unwrap();
        let (x_pub, _) = loaded.x25519().unwrap();
        let ed_pub = noxa_auth::load_public_key(&loaded.public_key).unwrap();

        let scope = ServerScope {
            canonical: "noxa.example:7700".to_string(),
            fingerprint: "aa11".to_string(),
        };
        let owner = hex::encode(local_server_owner(
            x_pub,
            &scope.canonical,
            &scope.fingerprint,
        ));
        let outbox_file = root.join("outbox").join(format!("{owner}.sealed"));
        let pin_file = dm_pin_path_for(&root, &ed_pub, &scope.canonical, "peer-a");
        for p in [&outbox_file, &pin_file] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, format!(r#"{{"owner":"{}"}}"#, dm_pin_owner_tag(&ed_pub))).unwrap();
        }

        let err = mgr
            .delete_identity_with_commit(
                &work_id,
                true,
                &[scope],
                &[],
                &["peer-a".to_string()],
                |_| Err(io::Error::other("injected remove failure")),
            )
            .unwrap_err();
        assert!(err.contains("injected remove failure"), "{err}");
        assert!(outbox_file.exists(), "outbox must be restored on rollback");
        assert!(pin_file.exists(), "pin must be restored on rollback");
        assert!(
            work_path.exists(),
            "identity file must remain on commit failure"
        );
        assert!(local_tombs(&mgr.local_deletion_base(), None).is_empty());
        assert!(!mgr.deletion_fence().is_deleted(&loaded.public_key));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_identity_with_protection_strict_fails_closed_when_unavailable() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let root = std::env::temp_dir().join(format!("noxa-id-strict-{}", hex::encode(rnd)));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("default.json");

        let mut id = Identity::generate("Strict").unwrap();
        id.protection = PROTECTION_DPAPI.to_string();

        let err = save_identity_with_protection(
            &path,
            &mut id,
            &crate::keyprotect::NoopKeyProtector,
            true,
            true,
        )
        .expect_err("strict=true must fail closed when protector is unavailable");
        assert!(
            err.contains("unavailable"),
            "expected unavailable error, got: {err}"
        );
        assert!(
            !path.exists(),
            "plaintext identity file must not be written when strict protection fails"
        );
        assert_eq!(id.protection, PROTECTION_DPAPI);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_distinct_export_path_rejects_nonexistent_parent_traversal_without_creating_dirs() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let root = std::env::temp_dir().join(format!("noxa-id-export-guard-{}", hex::encode(rnd)));
        let identities_dir = root.join("identities");
        fs::create_dir_all(&identities_dir).unwrap();
        let default_json = identities_dir.join("default.json");
        let original_bytes = b"{\"name\":\"orig\"}";
        fs::write(&default_json, original_bytes).unwrap();

        let new_dir = identities_dir.join("new");
        let traversal_dest = new_dir.join("..").join("default.json");
        let err = ensure_distinct_export_path(&traversal_dest, &default_json)
            .expect_err("must reject /identities/new/../default.json traversal");
        assert!(
            err.contains("refusing"),
            "expected refusal error, got: {err}"
        );
        assert!(
            !new_dir.exists(),
            "non-existent intermediate directory must NOT be created"
        );
        assert_eq!(
            fs::read(&default_json).unwrap(),
            original_bytes,
            "default.json must remain untouched"
        );

        // Distinct non-existent subdirectory path without `..` is allowed.
        let safe_dest = root.join("backups").join("my-backup.noxaid");
        assert!(ensure_distinct_export_path(&safe_dest, &default_json).is_ok());

        // Empty destination path fails closed.
        assert!(ensure_distinct_export_path(Path::new(""), &default_json).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
