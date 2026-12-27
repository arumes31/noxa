//! Trust-On-First-Use (TOFU) TLS certificate fingerprint store
//! (port of `client/tofu.go`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::fs_util::{user_config_dir, write_private_file_atomic};

/// Result of verifying a presented fingerprint against the TOFU store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustStatus {
    /// Server address has no pinned fingerprint yet.
    Unknown,
    /// Presented fingerprint matches the pinned one.
    Ok,
    /// Presented fingerprint differs from the pinned one (possible MITM).
    Mismatch,
}

/// Errors produced by TOFU address/fingerprint validation and persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TofuError {
    /// Local TOFU store failure (`errTrustStoreUnavailable` in Go).
    Unavailable(String),
    /// Presented certificate fingerprint differs from the pinned one.
    FingerprintMismatch,
    /// Address or fingerprint validation error.
    InvalidInput(String),
    /// Error while writing the trust store to disk.
    Write(String),
}

impl TofuError {
    /// Reports whether this error represents `errTrustStoreUnavailable`.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    /// Reports whether this error represents `errFingerprintMismatch`.
    pub fn is_mismatch(&self) -> bool {
        matches!(self, Self::FingerprintMismatch)
    }
}

impl fmt::Display for TofuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(f, "tls trust store unavailable: {detail}"),
            Self::FingerprintMismatch => f.write_str("tls fingerprint mismatch"),
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::Write(msg) => write!(f, "write TLS trust store: {msg}"),
        }
    }
}

impl std::error::Error for TofuError {}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedKnownServers {
    #[serde(default)]
    servers: BTreeMap<String, String>,
}

struct KnownServersInner {
    servers: BTreeMap<String, String>,
    load_err: Option<TofuError>,
}

/// JSON-backed `host:port -> SHA-256 fingerprint` TOFU store.
pub struct KnownServers {
    path: PathBuf,
    inner: Mutex<KnownServersInner>,
}

/// Returns the default TOFU store location: `<UserConfigDir>/noxa/known_servers.json`.
pub fn known_servers_path() -> io::Result<PathBuf> {
    Ok(user_config_dir()?.join("noxa").join("known_servers.json"))
}

impl KnownServers {
    /// Loads the store from `path`; a missing file yields an empty store.
    /// Any read/parse/conflict error puts the store in fail-closed unavailable state.
    pub fn load_at(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Self {
                    path,
                    inner: Mutex::new(KnownServersInner {
                        servers: BTreeMap::new(),
                        load_err: None,
                    }),
                };
            }
            Err(err) => {
                return Self {
                    path,
                    inner: Mutex::new(KnownServersInner {
                        servers: BTreeMap::new(),
                        load_err: Some(TofuError::Unavailable(format!("read: {err}"))),
                    }),
                };
            }
        };
        match decode_known_servers(&data) {
            Ok(servers) => Self {
                path,
                inner: Mutex::new(KnownServersInner {
                    servers,
                    load_err: None,
                }),
            },
            Err(err) => Self {
                path,
                inner: Mutex::new(KnownServersInner {
                    servers: BTreeMap::new(),
                    load_err: Some(TofuError::Unavailable(err)),
                }),
            },
        }
    }

    /// Compares `fp` against the pinned fingerprint for `addr`.
    pub fn verify(&self, addr: &str, fp: &str) -> Result<TrustStatus, TofuError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &guard.load_err {
            return Err(err.clone());
        }
        let key = normalize_server_addr(addr)
            .map_err(|e| TofuError::Unavailable(format!("normalize address {addr:?}: {e}")))?;
        let Some(known) = guard.servers.get(&key) else {
            return Ok(TrustStatus::Unknown);
        };
        if !secure_equal_fold(known, fp) {
            return Ok(TrustStatus::Mismatch);
        }
        Ok(TrustStatus::Ok)
    }

    /// Reports whether `addr` already has a TLS fingerprint on record.
    pub fn pinned(&self, addr: &str) -> Result<bool, TofuError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &guard.load_err {
            return Err(err.clone());
        }
        let key = normalize_server_addr(addr)
            .map_err(|e| TofuError::Unavailable(format!("normalize address {addr:?}: {e}")))?;
        Ok(guard.servers.contains_key(&key))
    }

    /// Pins `fp` for `addr` and persists the store atomically.
    pub fn trust(&self, addr: &str, fp: &str) -> Result<(), TofuError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &guard.load_err {
            return Err(err.clone());
        }
        let key = normalize_server_addr(addr)
            .map_err(|e| TofuError::Unavailable(format!("normalize address {addr:?}: {e}")))?;
        let mut next = guard.servers.clone();
        next.insert(key, fp.to_string());
        let raw = serde_json::to_vec_pretty(&PersistedKnownServers {
            servers: next.clone(),
        })
        .map_err(|e| TofuError::Write(e.to_string()))?;
        write_private_file_atomic(&self.path, &raw).map_err(|e| TofuError::Write(e.to_string()))?;
        guard.servers = next;
        Ok(())
    }

    /// Returns a snapshot of all canonical pinned servers (`addr -> fingerprint`).
    pub fn servers(&self) -> BTreeMap<String, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.servers.clone()
    }
}

/// Parses and canonicalizes a `known_servers.json` document without filesystem
/// access. Conflicting aliases are rejected so every canonical server address
/// has at most one pin.
pub fn decode_known_servers(data: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let persisted: PersistedKnownServers =
        serde_json::from_slice(data).map_err(|e| format!("parse: {e}"))?;
    let mut canonical = BTreeMap::<String, String>::new();
    for (addr, fingerprint) in persisted.servers {
        let key =
            normalize_server_addr(&addr).map_err(|e| format!("normalize address {addr:?}: {e}"))?;
        if let Some(prior) = canonical.get(&key)
            && !secure_equal_fold(prior, &fingerprint)
        {
            return Err(format!("conflicting pins for {key:?}"));
        }
        canonical.insert(key, fingerprint);
    }
    Ok(canonical)
}

/// Constant-time case-insensitive comparison for fingerprints and secrets.
pub fn secure_equal_fold(a: &str, b: &str) -> bool {
    let a = a.to_lowercase();
    let b = b.to_lowercase();
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    ab.len() == bb.len() && bool::from(ab.ct_eq(bb))
}

/// Splits a `host:port` string matching Go's `net.SplitHostPort`.
pub(crate) fn split_host_port(hostport: &str) -> Result<(&str, &str), String> {
    if hostport.is_empty() {
        return Err("missing port in address".to_string());
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err("missing ']' in address".to_string());
        };
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let Some(port) = after.strip_prefix(':') else {
            return Err("missing port in address".to_string());
        };
        if host.contains('[') || host.contains(']') || port.contains('[') || port.contains(']') {
            return Err("unexpected bracket in address".to_string());
        }
        return Ok((host, port));
    }
    let Some(colon) = hostport.rfind(':') else {
        return Err("missing port in address".to_string());
    };
    let host = &hostport[..colon];
    let port = &hostport[colon + 1..];
    if host.contains(':') {
        return Err("too many colons in address".to_string());
    }
    if host.contains('[') || host.contains(']') || port.contains('[') || port.contains(']') {
        return Err("unexpected bracket in address".to_string());
    }
    Ok((host, port))
}

/// Joins host and port matching Go's `net.JoinHostPort`.
pub(crate) fn join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Canonicalizes a `host:port` endpoint into the sole TOFU key.
pub fn normalize_server_addr(addr: &str) -> Result<String, String> {
    let (host, port_text) =
        split_host_port(addr.trim()).map_err(|e| format!("address must be host:port: {e}"))?;
    let host = host.trim();
    if host.is_empty() {
        return Err("address host is empty".to_string());
    }
    let port: i64 = port_text
        .parse()
        .map_err(|_| "address port must be 1..65535".to_string())?;
    if !(1..=65535).contains(&port) {
        return Err("address port must be 1..65535".to_string());
    }
    let canonical_host = if let Ok(ip) = host.parse::<IpAddr>() {
        // Match Go's `net.ParseIP`: IPv4-mapped IPv6 prints as IPv4.
        match ip {
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    v4.to_string()
                } else {
                    v6.to_string()
                }
            }
            IpAddr::V4(v4) => v4.to_string(),
        }
    } else {
        let lower = host.to_lowercase();
        let trimmed = lower.strip_suffix('.').unwrap_or(&lower);
        if trimmed.is_empty() {
            return Err("address host is empty".to_string());
        }
        trimmed.to_string()
    };
    Ok(join_host_port(&canonical_host, &port.to_string()))
}

/// Validates and normalizes a 32-byte colon-separated hex SHA-256 fingerprint.
pub fn normalize_fingerprint(fingerprint: &str) -> Result<String, String> {
    let parts: Vec<&str> = fingerprint.trim().split(':').collect();
    if parts.len() != 32 {
        return Err("fingerprint must contain 32 colon-separated bytes".to_string());
    }
    for part in &parts {
        if part.len() != 2 {
            return Err("fingerprint must contain two hex digits per byte".to_string());
        }
        if hex::decode(part).is_err() {
            return Err("fingerprint contains non-hexadecimal data".to_string());
        }
    }
    Ok(parts.join(":").to_lowercase())
}
