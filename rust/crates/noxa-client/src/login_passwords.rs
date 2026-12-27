//! OS-protected saved login passwords and per-connection credential state
//! (port of `client/login_passwords.go` and `client/login_memory.go`).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::fs_util::{open_parent_root, write_private_file_atomic};
use crate::keyprotect::KeyProtector;

/// Account and optional server password pair. Never serialized into `Settings`
/// or returned to a frontend.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct LoginPasswords {
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub server_password: String,
}

impl fmt::Debug for LoginPasswords {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginPasswords")
            .field("password", &"[REDACTED]")
            .field("server_password", &"[REDACTED]")
            .finish()
    }
}

impl LoginPasswords {
    /// Reports whether both password fields are empty.
    pub fn is_empty(&self) -> bool {
        self.password.is_empty() && self.server_password.is_empty()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct LoginPasswordEnvelope {
    addr: String,
    nickname: String,
    #[serde(flatten)]
    passwords: LoginPasswords,
}

/// Encodes a Go-compatible JSON string literal (`encoding/json` rules: escapes
/// `<`, `>`, `&`, `\u2028`, `\u2029`, and control chars).
pub(crate) fn go_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Computes the hex SHA-256 filename stem for `(addr, nickname)` matching Go's
/// `loginPasswordKey`: `sha256(json.Marshal([2]string{addr, nickname}))`.
pub fn login_password_key(addr: &str, nickname: &str) -> String {
    let raw = format!("[{},{}]", go_json_string(addr), go_json_string(nickname));
    let digest = Sha256::digest(raw.as_bytes());
    hex::encode(digest)
}

/// Per-connection OS-protected password store (`<settings_dir>/login-passwords`).
#[derive(Clone)]
pub struct LoginPasswordStore {
    dir: PathBuf,
    protector: Arc<dyn KeyProtector>,
}

impl LoginPasswordStore {
    /// Creates a store rooted at `dir` using `protector`.
    pub fn new(dir: impl Into<PathBuf>, protector: Arc<dyn KeyProtector>) -> Self {
        Self {
            dir: dir.into(),
            protector,
        }
    }

    /// Reports whether OS protection is available and `dir` is configured.
    pub fn is_available(&self) -> bool {
        self.protector.available() && !self.dir.as_os_str().is_empty()
    }

    /// Returns the store directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the `.protected` file path for `(addr, nickname)`.
    pub fn path(&self, addr: &str, nickname: &str) -> PathBuf {
        self.dir
            .join(format!("{}.protected", login_password_key(addr, nickname)))
    }

    /// Loads and authenticates saved passwords for `(addr, nickname)`.
    /// Missing files return empty `LoginPasswords::default()`.
    pub fn load(&self, addr: &str, nickname: &str) -> Result<LoginPasswords, String> {
        if self.dir.as_os_str().is_empty() {
            return Err("password storage is unavailable".to_string());
        }
        let target = self.path(addr, nickname);
        let (root, name) = match open_parent_root(&target) {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(LoginPasswords::default());
            }
            Err(err) => return Err(err.to_string()),
        };
        let mut file = match root.open(&name) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(LoginPasswords::default());
            }
            Err(err) => return Err(err.to_string()),
        };
        if !self.protector.available() {
            return Err("OS password protection is unavailable".to_string());
        }
        let mut blob = Vec::new();
        file.by_ref()
            .take(65_537)
            .read_to_end(&mut blob)
            .map_err(|_| "cannot read protected passwords".to_string())?;
        if blob.len() > 65_536 {
            return Err("cannot read protected passwords".to_string());
        }
        let plain = self.protector.unprotect(&blob).map_err(|_| {
            "saved passwords cannot be unlocked by this OS account; enter them again".to_string()
        })?;
        let envelope: LoginPasswordEnvelope = serde_json::from_slice(&plain)
            .map_err(|_| "saved passwords do not match this connection".to_string())?;
        if envelope.addr != addr || envelope.nickname != nickname {
            return Err("saved passwords do not match this connection".to_string());
        }
        Ok(envelope.passwords)
    }

    /// Saves OS-protected passwords for `(addr, nickname)`. Empty passwords
    /// remove any existing record.
    pub fn save(
        &self,
        addr: &str,
        nickname: &str,
        passwords: &LoginPasswords,
    ) -> Result<(), String> {
        if !self.protector.available() || self.dir.as_os_str().is_empty() {
            return Err("OS password protection is unavailable".to_string());
        }
        if passwords.password.len() > 4096 || passwords.server_password.len() > 4096 {
            return Err("password is too long to store".to_string());
        }
        if passwords.is_empty() {
            return self.remove(addr, nickname);
        }
        let raw = Zeroizing::new(
            serde_json::to_vec(&LoginPasswordEnvelope {
                addr: addr.to_string(),
                nickname: nickname.to_string(),
                passwords: passwords.clone(),
            })
            .map_err(|e| e.to_string())?,
        );
        let blob = self
            .protector
            .protect(&raw)
            .map_err(|_| "OS password protection failed; passwords were not saved".to_string())?;
        write_private_file_atomic(&self.path(addr, nickname), &blob).map_err(|e| e.to_string())
    }

    /// Removes the stored password record for `(addr, nickname)`.
    pub fn remove(&self, addr: &str, nickname: &str) -> Result<(), String> {
        if self.dir.as_os_str().is_empty() {
            return Err("password storage is unavailable".to_string());
        }
        let target = self.path(addr, nickname);
        let (root, name) = match open_parent_root(&target) {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.to_string()),
        };
        match root.remove_file(&name) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }
}

/// Presence-only status exposed to the UI; never carries password values.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginPasswordStatus {
    pub supported: bool,
    pub available: bool,
    pub account_saved: bool,
    pub server_saved: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Login parameters passed from the frontend (`client/login_memory.go`).
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct LoginRequest {
    #[serde(default)]
    pub bookmark: String,
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub server_password: String,
    #[serde(default)]
    pub remember_passwords: bool,
    #[serde(default)]
    pub use_saved_account: bool,
    #[serde(default)]
    pub use_saved_server: bool,
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("bookmark", &self.bookmark)
            .field("addr", &self.addr)
            .field("nickname", &self.nickname)
            .field("display_name", &self.display_name)
            .field("password", &"[REDACTED]")
            .field("server_password", &"[REDACTED]")
            .field("remember_passwords", &self.remember_passwords)
            .field("use_saved_account", &self.use_saved_account)
            .field("use_saved_server", &self.use_saved_server)
            .finish()
    }
}

/// Resolved credentials + revision token produced before dialing a login.
#[derive(Clone)]
pub struct PreparedLogin {
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    pub bookmark: String,
    pub passwords: LoginPasswords,
    pub remember_passwords: bool,
    scope_key: String,
    revision: u64,
}

impl fmt::Debug for PreparedLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedLogin")
            .field("addr", &self.addr)
            .field("nickname", &self.nickname)
            .field("display_name", &self.display_name)
            .field("bookmark", &self.bookmark)
            .field("passwords", &"[REDACTED]")
            .field("remember_passwords", &self.remember_passwords)
            .field("scope_key", &self.scope_key)
            .field("revision", &self.revision)
            .finish()
    }
}

/// Coordinates saved login password lookup, forget-while-connecting revision
/// invalidation, and post-connect persistence (`loginCredentialState`).
pub struct LoginCredentialManager {
    store: LoginPasswordStore,
    revisions: Mutex<HashMap<String, u64>>,
}

impl LoginCredentialManager {
    /// Creates a manager backed by `store`.
    pub fn new(store: LoginPasswordStore) -> Self {
        Self {
            store,
            revisions: Mutex::new(HashMap::new()),
        }
    }

    /// Returns a reference to the underlying store.
    pub fn store(&self) -> &LoginPasswordStore {
        &self.store
    }

    /// Returns presence-only status for `(addr, nickname)`.
    pub fn status(&self, addr: &str, nickname: &str) -> LoginPasswordStatus {
        let addr = addr.trim();
        let nickname = nickname.trim();
        let _guard = self.revisions.lock().unwrap_or_else(|e| e.into_inner());
        let mut status = LoginPasswordStatus {
            supported: true,
            available: self.store.is_available(),
            account_saved: false,
            server_saved: false,
            error: String::new(),
        };
        if addr.is_empty() || nickname.is_empty() {
            return status;
        }
        match self.store.load(addr, nickname) {
            Ok(passwords) => {
                status.account_saved = !passwords.password.is_empty();
                status.server_saved = !passwords.server_password.is_empty();
            }
            Err(err) => {
                status.error = err;
            }
        }
        status
    }

    /// Removes saved passwords and bumps the scope revision so any in-flight
    /// connect will not re-save stale credentials on completion.
    pub fn forget(&self, addr: &str, nickname: &str) -> Result<(), String> {
        let addr = addr.trim();
        let nickname = nickname.trim();
        let mut guard = self.revisions.lock().unwrap_or_else(|e| e.into_inner());
        let key = login_password_key(addr, nickname);
        let entry = guard.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
        self.store.remove(addr, nickname)
    }

    /// Validates a [`LoginRequest`] and resolves any `use_saved_*` flags from
    /// the OS-protected store without exposing secrets to the frontend.
    pub fn prepare_login(&self, mut request: LoginRequest) -> Result<PreparedLogin, String> {
        let addr = request.addr.trim().to_string();
        let nickname = request.nickname.trim().to_string();
        if addr.is_empty() || nickname.is_empty() || addr.len() > 2048 || nickname.len() > 256 {
            return Err("server address and account / guest name are required".to_string());
        }
        let mut passwords = LoginPasswords {
            password: std::mem::take(&mut request.password),
            server_password: std::mem::take(&mut request.server_password),
        };
        let scope_key = login_password_key(&addr, &nickname);
        let guard = self.revisions.lock().unwrap_or_else(|e| e.into_inner());
        let revision = guard.get(&scope_key).copied().unwrap_or(0);
        if request.use_saved_account || request.use_saved_server {
            let saved = self.store.load(&addr, &nickname)?;
            if request.use_saved_account {
                passwords.password = saved.password.clone();
            }
            if request.use_saved_server {
                passwords.server_password = saved.server_password.clone();
            }
            if (request.use_saved_account && passwords.password.is_empty())
                || (request.use_saved_server && passwords.server_password.is_empty())
            {
                return Err("saved password is no longer available; enter it again".to_string());
            }
        }
        drop(guard);
        Ok(PreparedLogin {
            addr,
            nickname,
            display_name: std::mem::take(&mut request.display_name),
            bookmark: std::mem::take(&mut request.bookmark),
            passwords,
            remember_passwords: request.remember_passwords,
            scope_key,
            revision,
        })
    }

    /// Persists credentials after a successful login if `remember_passwords`
    /// was requested and `forget` did not race while connecting.
    /// Returns an optional non-fatal warning message matching Go's `ConnectLogin`.
    pub fn commit_after_connect(&self, prepared: &PreparedLogin) -> Option<String> {
        if !prepared.remember_passwords {
            return None;
        }
        let guard = self.revisions.lock().unwrap_or_else(|e| e.into_inner());
        let current_rev = guard.get(&prepared.scope_key).copied().unwrap_or(0);
        if current_rev != prepared.revision {
            return None;
        }
        if let Err(err) = self
            .store
            .save(&prepared.addr, &prepared.nickname, &prepared.passwords)
        {
            return Some(format!(
                "Connected, but passwords could not be saved: {err}"
            ));
        }
        None
    }
}
