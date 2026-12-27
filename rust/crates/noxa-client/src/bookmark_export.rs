//! Safe server bookmark export with default credential stripping and optional
//! OS-protected password attachment (port of `client/bookmark_export.go`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::login_passwords::LoginPasswords;

/// Maximum accepted bookmark export payload size (4 MiB).
pub const MAX_BOOKMARK_EXPORT_BYTES: usize = 4 << 20;

/// Default filename suggested to the native save dialog.
pub const DEFAULT_BOOKMARK_EXPORT_FILENAME: &str = "noxa-bookmarks.json";

const EXACT_CREDENTIAL_KEYS: &[&str] = &["pw", "spw", "server_pw", "account_pw"];

const CREDENTIAL_TOKENS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "credential",
    "api_key",
    "apikey",
    "private_key",
    "privatekey",
];

/// Reports whether `key` matches Go's `credentialKeyPattern`:
/// `(?i)(^|_|[a-z])(password|passwd|passphrase|secret|token|credential|api_?key|private_?key)s?($|_|[A-Z])|^(pw|spw|server_pw|account_pw)$`.
pub fn is_credential_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if EXACT_CREDENTIAL_KEYS.contains(&lower.as_str()) {
        return true;
    }
    let bytes = lower.as_bytes();
    for token in CREDENTIAL_TOKENS {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(token) {
            let start = search_from + rel;
            let end = start + token.len();
            let left_ok =
                start == 0 || bytes[start - 1] == b'_' || bytes[start - 1].is_ascii_alphabetic();
            if left_ok {
                // Match optional trailing 's' (check both with and without 's').
                let right_plain =
                    end == bytes.len() || bytes[end] == b'_' || bytes[end].is_ascii_alphabetic();
                let right_plural = bytes.get(end) == Some(&b's')
                    && (end + 1 == bytes.len()
                        || bytes[end + 1] == b'_'
                        || bytes[end + 1].is_ascii_alphabetic());
                if right_plain || right_plural {
                    return true;
                }
            }
            search_from = start + 1;
        }
    }
    false
}

/// Recursively removes credential-like object keys from decoded JSON.
pub fn strip_credential_fields(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, inner) in map {
                if is_credential_key(&key) {
                    continue;
                }
                out.insert(key, strip_credential_fields(inner));
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(strip_credential_fields).collect())
        }
        other => other,
    }
}

/// Validates and prepares bookmark export JSON. Without `include_credentials`,
/// every credential-like field is stripped; with `include_credentials`, saved
/// passwords for each bookmark's `(addr, nickname)` are attached in plaintext.
pub fn prepare_bookmark_export<F>(
    contents: &str,
    include_credentials: bool,
    mut lookup: Option<F>,
) -> Result<Vec<u8>, String>
where
    F: FnMut(&str, &str) -> Result<LoginPasswords, String>,
{
    if contents.is_empty()
        || contents.len() > MAX_BOOKMARK_EXPORT_BYTES
        || !contents.trim_start().starts_with('{')
    {
        return Err("invalid bookmark export".to_string());
    }
    let mut payload: Map<String, Value> =
        serde_json::from_str(contents).map_err(|e| e.to_string())?;
    let Some(Value::Array(raw_list)) = payload.remove("bookmarks") else {
        return Err("bookmark export has no bookmark list".to_string());
    };
    if !include_credentials {
        payload.insert("bookmarks".to_string(), Value::Array(raw_list));
        let Value::Object(mut stripped_payload) = strip_credential_fields(Value::Object(payload))
        else {
            return Err("invalid bookmark export".to_string());
        };
        stripped_payload.insert("include_credentials".to_string(), Value::Bool(false));
        return serde_json::to_vec_pretty(&Value::Object(stripped_payload))
            .map_err(|e| e.to_string());
    }
    payload.insert("include_credentials".to_string(), Value::Bool(true));

    let mut enriched = Vec::with_capacity(raw_list.len());
    for mut item in raw_list {
        if let (Value::Object(entry), Some(lookup_fn)) = (&mut item, &mut lookup) {
            let addr = entry
                .get("addr")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let nickname = entry
                .get("nickname")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if !addr.is_empty()
                && !nickname.is_empty()
                && let Ok(saved) = lookup_fn(&addr, &nickname)
            {
                if !saved.password.is_empty() {
                    entry.insert(
                        "password".to_string(),
                        Value::String(saved.password.clone()),
                    );
                }
                if !saved.server_password.is_empty() {
                    entry.insert(
                        "server_password".to_string(),
                        Value::String(saved.server_password.clone()),
                    );
                }
            }
        }
        enriched.push(item);
    }
    payload.insert("bookmarks".to_string(), Value::Array(enriched));
    serde_json::to_vec_pretty(&Value::Object(payload)).map_err(|e| e.to_string())
}

/// Outcome string matching Go's `SaveBookmarkExport` / `saveBookmarkExport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkExportOutcome {
    Saved,
    Cancelled,
    Busy,
    Error,
}

impl BookmarkExportOutcome {
    /// Returns Go's exact frontend return string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Cancelled => "cancelled",
            Self::Busy => "busy",
            Self::Error => "error",
        }
    }
}

/// Runs the bookmark export flow using injectable dialog and atomic writer
/// hooks. Never exposes filesystem paths or OS error text.
pub fn save_bookmark_export<L, D, W>(
    contents: &str,
    include_credentials: bool,
    lookup: Option<L>,
    dialog: D,
    writer: W,
) -> BookmarkExportOutcome
where
    L: FnMut(&str, &str) -> Result<LoginPasswords, String>,
    D: FnOnce(&str) -> Result<Option<PathBuf>, String>,
    W: FnOnce(&Path, &[u8]) -> Result<(), String>,
{
    let Ok(raw) =
        prepare_bookmark_export(contents, include_credentials, lookup).map(Zeroizing::new)
    else {
        return BookmarkExportOutcome::Error;
    };
    let Ok(chosen) = dialog(DEFAULT_BOOKMARK_EXPORT_FILENAME) else {
        return BookmarkExportOutcome::Error;
    };
    let Some(path) = chosen else {
        return BookmarkExportOutcome::Cancelled;
    };
    if path.as_os_str().is_empty() {
        return BookmarkExportOutcome::Cancelled;
    }
    if writer(&path, &raw).is_err() {
        return BookmarkExportOutcome::Error;
    }
    BookmarkExportOutcome::Saved
}

/// Serializes concurrent bookmark export invocations (`bookmarkExportMu`).
#[derive(Default)]
pub struct BookmarkExporter {
    busy: Mutex<()>,
}

impl BookmarkExporter {
    /// Attempts to run one bookmark export; returns `Busy` if another export is
    /// already in progress.
    pub fn export<L, D, W>(
        &self,
        contents: &str,
        include_credentials: bool,
        lookup: Option<L>,
        dialog: D,
        writer: W,
    ) -> BookmarkExportOutcome
    where
        L: FnMut(&str, &str) -> Result<LoginPasswords, String>,
        D: FnOnce(&str) -> Result<Option<PathBuf>, String>,
        W: FnOnce(&Path, &[u8]) -> Result<(), String>,
    {
        let Ok(_guard) = self.busy.try_lock() else {
            return BookmarkExportOutcome::Busy;
        };
        save_bookmark_export(contents, include_credentials, lookup, dialog, writer)
    }
}
