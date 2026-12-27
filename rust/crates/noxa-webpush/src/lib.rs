//! Web Push message encryption (RFC 8291 / RFC 8188 `aes128gcm`), VAPID sender
//! authentication (RFC 8292), and SSRF-guarded delivery (port of
//! `internal/webpush`).

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http::HeaderValue;
use http::header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER};
use time::OffsetDateTime;

mod client;
mod crypto;
mod pem;
mod retry_after;
mod url_util;

pub use client::{
    DeliveryClient, HttpResponse, HttpTransport, ProxyResolver, TransportFuture, post_request,
    proxy_from_env,
};
pub use crypto::{Vapid, decrypt_with_raw_key, encrypt, load_or_create_vapid};
pub use retry_after::{MAX_RETRY_AFTER, parse_retry_after};
pub use url_util::{proxy_dial_addr, proxy_target_allowed};

/// RFC 8188 record size; one record carries the payload.
pub const RECORD_SIZE: u32 = 4096;

/// Uncompressed P-256 public key length (65 bytes: `0x04 || x || y`).
pub const P256_PUBLIC_LEN: usize = 65;

/// Largest plaintext that fits one `aes128gcm` record after header, delimiter,
/// and AEAD tag (3993 bytes).
pub const MAX_PAYLOAD: usize = RECORD_SIZE as usize - 86 - 16 - 1;

/// Maximum response body bytes drained on delivery.
pub(crate) const MAX_RESPONSE_DRAIN: usize = 4096;

/// Push service rejection other than an expired subscription (`404`/`410`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusError {
    pub status: u16,
    pub retry_after: Duration,
}

impl StatusError {
    /// Reports a temporary condition: rate limiting (`429`) or a server error
    /// (`>= 500`).
    #[must_use]
    pub const fn retryable(&self) -> bool {
        self.status == 429 || self.status >= 500
    }
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "webpush: push service answered {}", self.status)
    }
}

impl std::error::Error for StatusError {}

/// Errors returned by subscription validation, encryption, VAPID loading, or
/// push delivery. Display texts match Go's `internal/webpush`.
#[derive(Debug)]
pub enum Error {
    /// Push service answered 404 or 410 (Go's `ErrGone`).
    Gone,
    /// Push service answered another non-2xx status.
    Status(StatusError),
    /// Endpoint resolved to or named a non-public address.
    DestinationNotPublic,
    /// Push service attempted an HTTP redirect.
    Redirect,
    InvalidEndpoint,
    InvalidP256dh,
    InvalidAuth,
    PayloadTooLarge {
        len: usize,
        max: usize,
    },
    MissingSubject,
    NotPem(PathBuf),
    WrongCurve,
    InvalidKey {
        path: PathBuf,
        cause: String,
    },
    Io(io::Error),
    Crypto(String),
    Transport(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gone => f.write_str("webpush: subscription expired or unsubscribed"),
            Self::Status(se) => se.fmt(f),
            Self::DestinationNotPublic => {
                f.write_str("webpush: push endpoint address is not public")
            }
            Self::Redirect => f.write_str("webpush: push service redirects are not followed"),
            Self::InvalidEndpoint => f.write_str("webpush: endpoint must be an https URL"),
            Self::InvalidP256dh => f.write_str("webpush: invalid p256dh key"),
            Self::InvalidAuth => f.write_str("webpush: auth secret must be 16 bytes"),
            Self::PayloadTooLarge { len, max } => {
                write!(f, "webpush: payload of {len} bytes exceeds {max}")
            }
            Self::MissingSubject => {
                f.write_str("webpush: a VAPID subject (mailto: or https:) is required")
            }
            Self::NotPem(path) => write!(f, "webpush: {} is not PEM", path.display()),
            Self::WrongCurve => f.write_str("webpush: VAPID key must be P-256"),
            Self::InvalidKey { path, cause } => {
                write!(f, "webpush: {}: {cause}", path.display())
            }
            Self::Io(err) => err.fmt(f),
            Self::Crypto(msg) | Self::Transport(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Status(se) => Some(se),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// Browser `PushSubscription`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub endpoint: String,
    /// User agent's 65-byte uncompressed P-256 public key.
    pub p256dh: Vec<u8>,
    /// 16-byte authentication secret.
    pub auth: Vec<u8>,
}

impl Subscription {
    /// Checks the endpoint URL and key shapes before storing a subscription.
    pub fn validate(&self) -> Result<(), Error> {
        if !url_util::validate_endpoint(&self.endpoint) {
            return Err(Error::InvalidEndpoint);
        }
        if !crypto::is_valid_p256_public_key(&self.p256dh) {
            return Err(Error::InvalidP256dh);
        }
        if self.auth.len() != 16 {
            return Err(Error::InvalidAuth);
        }
        Ok(())
    }
}

/// RFC 8030 `Urgency` header value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Normal,
    High,
}

impl Urgency {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

/// One Web Push delivery message.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub payload: Vec<u8>,
    pub ttl: Duration,
    pub urgency: Option<Urgency>,
    /// Lets a newer message replace a pending one (base64url, <=32 chars).
    pub topic: String,
}

/// Clock callback for deterministic VAPID `exp` and `Retry-After` evaluation.
pub type Clock = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;

/// Delivers encrypted Web Push messages to push services.
pub struct Sender {
    pub vapid: Arc<Vapid>,
    pub client: Option<Arc<dyn HttpTransport>>,
    pub now: Option<Clock>,
}

fn default_delivery_client() -> Result<&'static Arc<dyn HttpTransport>, Error> {
    static DEFAULT: OnceLock<Result<Arc<dyn HttpTransport>, String>> = OnceLock::new();
    match DEFAULT.get_or_init(|| {
        DeliveryClient::from_env()
            .map(|c| Arc::new(c) as Arc<dyn HttpTransport>)
            .map_err(|e| e.to_string())
    }) {
        Ok(client) => Ok(client),
        Err(msg) => Err(Error::Transport(msg.clone())),
    }
}

impl Sender {
    /// Creates a [`Sender`] using the default SSRF-guarded delivery client.
    #[must_use]
    pub fn new(vapid: Arc<Vapid>) -> Self {
        Self {
            vapid,
            client: None,
            now: None,
        }
    }

    /// Returns the VAPID public key subscriptions must use.
    #[must_use]
    pub fn public_key(&self) -> String {
        self.vapid.public_key()
    }

    /// Encrypts and posts one message. Returns [`Error::Gone`] on 404 or 410.
    pub async fn send(&self, sub: &Subscription, msg: &Message) -> Result<(), Error> {
        if self.client.is_none() {
            sub.validate()?;
        }
        let body = encrypt(sub, &msg.payload)?;
        let now_fn = || {
            self.now
                .as_ref()
                .map_or_else(OffsetDateTime::now_utc, |clock| clock())
        };
        let jwt = self.vapid.token(&sub.endpoint, now_fn())?;

        let mut req = post_request(&sub.endpoint, Bytes::from(body))?;
        let ttl = msg.ttl.as_secs().to_string();
        let auth_header = format!("vapid t={jwt}, k={}", self.vapid.public_key());

        let headers = req.headers_mut();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("aes128gcm"));
        headers.insert(
            "ttl",
            HeaderValue::from_str(&ttl).map_err(|e| Error::Transport(e.to_string()))?,
        );
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&auth_header).map_err(|e| Error::Transport(e.to_string()))?,
        );
        if let Some(urgency) = msg.urgency {
            headers.insert("urgency", HeaderValue::from_static(urgency.as_str()));
        }
        if !msg.topic.is_empty() {
            headers.insert(
                "topic",
                HeaderValue::from_str(&msg.topic).map_err(|e| Error::Transport(e.to_string()))?,
            );
        }

        let transport: &Arc<dyn HttpTransport> = match &self.client {
            Some(c) => c,
            None => default_delivery_client()?,
        };
        let resp = transport.send(req).await?;
        let code = resp.status.as_u16();
        if code == 404 || code == 410 {
            return Err(Error::Gone);
        }
        if (200..300).contains(&code) {
            return Ok(());
        }
        let retry_raw = resp
            .headers
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        Err(Error::Status(StatusError {
            status: code,
            retry_after: parse_retry_after(retry_raw, now_fn()),
        }))
    }
}
