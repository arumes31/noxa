//! Mobile web app listener configuration (`internal/config/web.go`).

use ipnet::IpNet;

use crate::config::validate_address;
use crate::download_origin::{parse_ip_with_zone, parse_proxy_cidrs, validate_https_origin};
use crate::url::GoUrl;

/// Mobile web listener default address.
pub const DEFAULT_WEB_ADDR: &str = ":12342";

/// Applies when `max_devices_per_account` is unset (<= 0).
pub const DEFAULT_MAX_DEVICES_PER_ACCOUNT: i64 = 10;

/// Configures the mobile web app listener: the PWA bundle, the WebSocket
/// control transport and the device-link, passkey and push routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    pub enabled: bool,
    pub addr: String,
    pub public_url: String,
    pub cert_file: String,
    pub key_file: String,
    pub acme: bool,
    pub acme_email: String,
    pub acme_cache_dir: String,
    pub trusted_proxies: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub app_dir: String,
    pub max_devices_per_account: i64,
    pub ws_connections_per_ip: i64,
    pub ws_attempts_per_minute: i64,
    pub push_enabled: bool,
    pub push_vapid_key_file: String,
    pub push_subject: String,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            addr: DEFAULT_WEB_ADDR.to_string(),
            public_url: String::new(),
            cert_file: String::new(),
            key_file: String::new(),
            acme: false,
            acme_email: String::new(),
            acme_cache_dir: "./data/acme".to_string(),
            trusted_proxies: Vec::new(),
            allowed_origins: Vec::new(),
            app_dir: "./web/app".to_string(),
            max_devices_per_account: DEFAULT_MAX_DEVICES_PER_ACCOUNT,
            ws_connections_per_ip: 8,
            ws_attempts_per_minute: 30,
            push_enabled: true,
            push_vapid_key_file: "./data/keys/vapid.pem".to_string(),
            push_subject: String::new(),
        }
    }
}

impl WebConfig {
    /// Returns the VAPID subject: `push_subject` or the public origin.
    pub fn push_contact(&self) -> String {
        let s = self.push_subject.trim();
        if !s.is_empty() {
            return s.to_string();
        }
        self.public_origin().unwrap_or_default()
    }

    /// Returns the effective linked-device limit per account.
    pub fn device_limit(&self) -> i64 {
        if self.max_devices_per_account <= 0 {
            return DEFAULT_MAX_DEVICES_PER_ACCOUNT;
        }
        self.max_devices_per_account
    }

    /// Reports configuration errors; a disabled listener only checks the device limit.
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if self.max_devices_per_account < 0 || self.max_devices_per_account > 100 {
            errs.push(format!(
                "web.max_devices_per_account {} must be between 1 and 100",
                self.max_devices_per_account
            ));
        }
        if !self.enabled {
            return errs;
        }
        if let Err(err) = validate_address("web.addr", &self.addr) {
            errs.push(err);
        }
        if let Err(err) = self.public_origin() {
            errs.push(err);
        }
        for raw in &self.allowed_origins {
            if validate_https_origin(raw).is_err() {
                errs.push(
                    "web.allowed_origins must contain HTTPS origins without credentials, path, query or fragment"
                        .to_string(),
                );
                break;
            }
        }
        let file_tls = !self.cert_file.is_empty() || !self.key_file.is_empty();
        if file_tls && (self.cert_file.is_empty() || self.key_file.is_empty()) {
            errs.push("web.cert_file and web.key_file must be set together".to_string());
        }
        if file_tls && self.acme {
            errs.push("web.acme excludes web.cert_file and web.key_file".to_string());
        }
        if self.acme && self.acme_cache_dir.trim().is_empty() {
            errs.push("web.acme_cache_dir must not be empty when web.acme=true".to_string());
        }
        if !file_tls && !self.acme && self.trusted_proxies.is_empty() {
            errs.push(
                "web requires cert_file/key_file, acme, or trusted_proxies for a TLS-terminating proxy"
                    .to_string(),
            );
        }
        if parse_proxy_cidrs(&self.trusted_proxies).is_err() {
            errs.push(
                "web.trusted_proxies must contain canonical, specific IPv4/IPv6 CIDRs (not /0 or mapped IPv6)"
                    .to_string(),
            );
        }
        if self.ws_connections_per_ip < 1 {
            errs.push("web.ws_connections_per_ip must be positive".to_string());
        }
        if self.ws_attempts_per_minute < 1 {
            errs.push("web.ws_attempts_per_minute must be positive".to_string());
        }
        if self.push_enabled {
            if self.push_vapid_key_file.trim().is_empty() {
                errs.push(
                    "web.push_vapid_key_file must not be empty when web.push_enabled=true"
                        .to_string(),
                );
            }
            let s = self.push_subject.trim();
            if !s.is_empty() && !s.starts_with("mailto:") && !s.starts_with("https://") {
                errs.push("web.push_subject must be a mailto: or https: URL".to_string());
            }
        }
        errs
    }

    /// Returns the canonical HTTPS origin of `public_url`. Passkeys bind to its
    /// host, so IP literals and single-label names are rejected.
    pub fn public_origin(&self) -> Result<String, String> {
        let invalid = || {
            "web.public_url must be an HTTPS origin on a domain name, without credentials, path, query or fragment"
                .to_string()
        };
        let origin = validate_https_origin(&self.public_url).map_err(|_| invalid())?;
        let u = GoUrl::parse(&origin).map_err(|_| invalid())?;
        let host = u.hostname();
        if parse_ip_with_zone(host).is_some() || !host.contains('.') {
            return Err(invalid());
        }
        Ok(origin)
    }

    /// The WebAuthn relying-party ID: the public host without port.
    pub fn rpid(&self) -> String {
        let Ok(origin) = self.public_origin() else {
            return String::new();
        };
        GoUrl::parse(&origin)
            .map(|u| u.hostname().to_string())
            .unwrap_or_default()
    }

    /// Every origin accepted on `/ws`: `public_url` plus `allowed_origins`.
    pub fn origins(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(origin) = self.public_origin() {
            out.push(origin);
        }
        for raw in &self.allowed_origins {
            if let Ok(origin) = validate_https_origin(raw) {
                out.push(origin);
            }
        }
        out
    }

    /// Validated immediate proxy networks for the web listener.
    pub fn proxy_networks(&self) -> Vec<IpNet> {
        parse_proxy_cidrs(&self.trusted_proxies).unwrap_or_default()
    }
}
