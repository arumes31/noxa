//! Expiring download links (`/dl/<token>`) with capability confinement,
//! file-generation identity pinning, Range support, and per-chunk `AccessGuard`
//! re-authorization (port of `links.go` and `link_authorization.go`).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, LAST_MODIFIED, RANGE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use time::OffsetDateTime;
use tokio::sync::{RwLock, watch};

use crate::authorization::{AccessGuard, Principal, RequestContext};
use crate::error::Error;
use crate::fs_confined::{
    BlobRoot, FileIdentity, is_encrypted_attachment, is_lower_hex, random_hex,
};

/// How long an issued download link stays valid (15 minutes).
pub const LINK_TTL: Duration = Duration::from_secs(15 * 60);

pub const MAX_ACTIVE_LINKS: usize = 4096;
pub const MAX_LINKS_PER_PRINCIPAL: usize = 64;
pub const LINK_TOKEN_BYTES: usize = 16;
pub const LINK_TOKEN_HEX_LENGTH: usize = LINK_TOKEN_BYTES * 2;
pub const LINK_TOKEN_ATTEMPTS: usize = 4;

/// Grace period added to the per-download write deadline (5 minutes).
pub const LINK_WRITE_GRACE: Duration = Duration::from_secs(5 * 60);

/// Minimum sustained reader throughput assumed when sizing write deadlines (64 KiB/s).
pub const LINK_MIN_READ_RATE: u64 = 64 << 10;

/// Body chunk size for guarded link streaming (32 KiB, matching Go's `io.Copy`).
const LINK_BODY_CHUNK_SIZE: usize = 32 * 1024;

/// Clock override for deterministic link expiry tests.
pub type LinkClock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Token generator override for deterministic collision tests.
pub type TokenGenerator = Arc<dyn Fn() -> Result<String, Error> + Send + Sync>;

#[derive(Clone)]
struct LinkEntry {
    principal: Option<Principal>,
    scope: i64,
    folder: String,
    path: String,
    name: String,
    expires: SystemTime,
    identity: Arc<FileIdentity>,
}

struct ActiveLinkHandle {
    channel: String,
    principal: Option<Principal>,
    scope: i64,
    cancel_tx: watch::Sender<bool>,
}

struct LinkState {
    access_guard: Option<Arc<dyn AccessGuard>>,
    links: HashMap<String, LinkEntry>,
    max_links: usize,
    now: LinkClock,
    new_token: TokenGenerator,
    revoked_channels: HashSet<String>,
    active: HashMap<u64, ActiveLinkHandle>,
    serving: HashMap<String, usize>,
}

/// Tracks issued expiring download links and serves `GET /dl/<token>`.
pub struct LinkRegistry {
    /// Spans each guarded access check; revocation acquires write lock to drain.
    delivery_mu: RwLock<()>,
    root_dir: PathBuf,
    state: Mutex<LinkState>,
    next_active_id: AtomicU64,
}

impl LinkRegistry {
    #[must_use]
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            delivery_mu: RwLock::new(()),
            root_dir: root_dir.into(),
            state: Mutex::new(LinkState {
                access_guard: None,
                links: HashMap::new(),
                max_links: MAX_ACTIVE_LINKS,
                now: Arc::new(SystemTime::now),
                new_token: Arc::new(|| random_hex(LINK_TOKEN_BYTES)),
                revoked_channels: HashSet::new(),
                active: HashMap::new(),
                serving: HashMap::new(),
            }),
            next_active_id: AtomicU64::new(1),
        }
    }

    pub fn set_access_guard(&self, guard: Option<Arc<dyn AccessGuard>>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .access_guard = guard;
    }

    pub fn set_max_links(&self, max_links: usize) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_links = max_links;
    }

    pub fn set_clock(&self, clock: LinkClock) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).now = clock;
    }

    pub fn set_token_generator(&self, generator: TokenGenerator) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .new_token = generator;
    }

    /// Returns the number of currently registered links (for tests/metrics).
    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .links
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Issues an unbound download link for a regular file beneath `root_dir`.
    pub fn create(&self, path: &str, name: &str) -> Result<(String, SystemTime), Error> {
        self.create_bound(path, name, None, 0, "")
    }

    /// Issues a download link optionally bound to a principal, scope, and virtual folder.
    pub fn create_bound(
        &self,
        path: &str,
        name: &str,
        principal: Option<Principal>,
        scope: i64,
        folder: &str,
    ) -> Result<(String, SystemTime), Error> {
        if is_encrypted_attachment(name) {
            return Err(Error::EncryptedAttachment);
        }
        let channel = link_channel(path);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.revoked_channels.contains(&channel) {
            return Err(Error::ChannelDeleted(None));
        }
        let root = BlobRoot::open_existing(&self.root_dir)
            .map_err(|_| Error::other("file not found on disk"))?;
        let file = root
            .open_regular_blob(path)
            .map_err(|_| Error::other("file not found on disk"))?;
        let identity = Arc::new(
            FileIdentity::from_file(&file).map_err(|_| Error::other("file not found on disk"))?,
        );
        drop(file);

        let now = (st.now)();
        prune_expired_locked(&mut st, now);
        if st.links.len() >= st.max_links {
            return Err(Error::TooManyLinks);
        }
        if let Some(ref p) = principal {
            let key = p.key();
            let count = st
                .links
                .values()
                .filter(|l| l.principal.as_ref().is_some_and(|lp| lp.key() == key))
                .count();
            if count >= MAX_LINKS_PER_PRINCIPAL {
                return Err(Error::TooManyLinks);
            }
        }
        let generator = Arc::clone(&st.new_token);
        for _ in 0..LINK_TOKEN_ATTEMPTS {
            let token = generator()?;
            if !valid_link_token(&token) {
                return Err(Error::other(
                    "download link token generator returned an invalid token",
                ));
            }
            if st.links.contains_key(&token) {
                continue;
            }
            let expires = now + LINK_TTL;
            st.links.insert(
                token.clone(),
                LinkEntry {
                    principal,
                    scope,
                    folder: folder.to_owned(),
                    path: path.to_owned(),
                    name: name.to_owned(),
                    expires,
                    identity,
                },
            );
            return Ok((token, expires));
        }
        Err(Error::other("download link token collision limit exceeded"))
    }

    /// Invalidates every download link for `channel_id`, tombstones the channel
    /// permanently, and cancels active downloads for that channel.
    pub async fn revoke_channel(&self, channel_id: i64) {
        let _delivery_write = self.delivery_mu.write().await;
        let channel = channel_id.to_string();
        let cancels: Vec<watch::Sender<bool>> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.revoked_channels.insert(channel.clone());
            st.links.retain(|_, l| link_channel(&l.path) != channel);
            let mut to_cancel = Vec::new();
            st.active.retain(|_, h| {
                if h.channel == channel {
                    to_cancel.push(h.cancel_tx.clone());
                    false
                } else {
                    true
                }
            });
            to_cancel
        };
        for tx in cancels {
            let _ = tx.send(true);
        }
    }

    /// Revokes every link (and cancels active downloads) for which `allowed`
    /// returns `false`.
    pub async fn revoke_access<F>(&self, allowed: F)
    where
        F: Fn(&Principal, i64, &str) -> bool,
    {
        let _delivery_write = self.delivery_mu.write().await;
        let cancels: Vec<watch::Sender<bool>> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.links.retain(|_, l| {
                l.principal
                    .as_ref()
                    .is_some_and(|p| allowed(p, l.scope, "download"))
            });
            let mut to_cancel = Vec::new();
            for h in st.active.values() {
                let keep = h
                    .principal
                    .as_ref()
                    .is_some_and(|p| allowed(p, h.scope, "download"));
                if !keep {
                    to_cancel.push(h.cancel_tx.clone());
                }
            }
            to_cancel
        };
        for tx in cancels {
            let _ = tx.send(true);
        }
    }

    /// Reports whether `token` is currently live (pruning expired unused links).
    #[must_use]
    pub fn contains_token(&self, token: &str) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = (st.now)();
        prune_expired_locked(&mut st, now);
        st.links.contains_key(token)
    }

    async fn check_link_access(
        &self,
        token: &str,
        entry: &LinkEntry,
        guard: &Arc<dyn AccessGuard>,
    ) -> Result<(), Error> {
        let Some(ref principal) = entry.principal else {
            return Err(Error::AccessRevoked);
        };
        let ctx = RequestContext::new().with_transfer_folder(entry.folder.clone());
        let token_owned = token.to_owned();
        guard
            .authorize(
                ctx,
                principal.clone(),
                entry.scope,
                "download",
                Box::new(move |_| {
                    Box::pin(async move {
                        let _delivery_read = self.delivery_mu.read().await;
                        if !self.contains_token(&token_owned) {
                            return Err(Error::AccessRevoked);
                        }
                        Ok(())
                    })
                }),
            )
            .await
    }

    /// Computes the sized write deadline for serving `file_size` bytes.
    #[must_use]
    pub fn write_deadline_for_size(file_size: u64) -> Duration {
        LINK_WRITE_GRACE + Duration::from_secs(file_size / LINK_MIN_READ_RATE)
    }

    /// Serves `GET /dl/<token>` with security headers, `Content-Disposition`,
    /// optional single-range `Range: bytes=start-end` support, file generation
    /// verification, and per-chunk `AccessGuard` checks.
    pub async fn serve_http_request<B>(self: &Arc<Self>, req: &Request<B>) -> Response<Bytes> {
        let mut base_headers = HeaderMap::new();
        set_link_security_headers(&mut base_headers);

        if req.method() != Method::GET {
            let mut res = text_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "method not allowed\n",
                base_headers,
            );
            res.headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET"));
            return res;
        }
        let Some(token) = link_token_from_path(req.uri().path()) else {
            return text_response(
                StatusCode::NOT_FOUND,
                "unknown or expired link\n",
                base_headers,
            );
        };

        let Some(opened) = self.open_active(token) else {
            return text_response(
                StatusCode::NOT_FOUND,
                "unknown or expired link\n",
                base_headers,
            );
        };
        let OpenedActiveLink {
            entry,
            mut file,
            guard: _active_guard,
            cancel_rx,
            access_guard: guard_opt,
        } = opened;

        let Ok(meta) = file.metadata() else {
            return text_response(StatusCode::NOT_FOUND, "file not found\n", base_headers);
        };
        let total_size = meta.len();
        let mod_time = meta.modified().unwrap_or(UNIX_EPOCH);

        // Parse optional Range header (`bytes=start-end`).
        let (status, start, len) = match parse_range_header(req.headers(), total_size) {
            RangeParse::None => (StatusCode::OK, 0, total_size),
            RangeParse::Valid(s, e) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1),
            RangeParse::Unsatisfiable => {
                let mut res = text_response(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "invalid range\n",
                    base_headers,
                );
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
                    res.headers_mut().insert(CONTENT_RANGE, v);
                }
                return res;
            }
        };

        // Check AccessGuard before committing headers so denied links never leak
        // Content-Disposition or Last-Modified metadata.
        if let Some(ref guard) = guard_opt
            && self.check_link_access(token, &entry, guard).await.is_err()
        {
            return text_response(
                StatusCode::NOT_FOUND,
                "unknown or expired link\n",
                base_headers,
            );
        }

        if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "download unavailable\n",
                base_headers,
            );
        }

        let mut body = Vec::with_capacity(usize::try_from(len).unwrap_or(0).min(1 << 20));
        let mut remaining = len;
        let mut buf = vec![0u8; LINK_BODY_CHUNK_SIZE];
        while remaining > 0 {
            if *cancel_rx.borrow() {
                break;
            }
            let want = usize::try_from(remaining)
                .unwrap_or(buf.len())
                .min(buf.len());
            let n = match file.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            if let Some(ref guard) = guard_opt
                && self.check_link_access(token, &entry, guard).await.is_err()
            {
                break;
            }
            body.extend_from_slice(&buf[..n]);
            remaining -= n as u64;
        }

        let mut res = Response::new(Bytes::from(body));
        *res.status_mut() = status;
        *res.headers_mut() = base_headers;
        res.headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Ok(disp) = HeaderValue::from_str(&format_content_disposition(&entry.name)) {
            res.headers_mut().insert(CONTENT_DISPOSITION, disp);
        }
        if let Ok(lm) = HeaderValue::from_str(&format_http_date(mod_time)) {
            res.headers_mut().insert(LAST_MODIFIED, lm);
        }
        if status == StatusCode::PARTIAL_CONTENT {
            let end = start + len.saturating_sub(1);
            if let Ok(cr) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total_size}")) {
                res.headers_mut().insert(CONTENT_RANGE, cr);
            }
        }
        if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
            res.headers_mut().insert(CONTENT_LENGTH, cl);
        }
        res
    }

    fn open_active(self: &Arc<Self>, token: &str) -> Option<OpenedActiveLink> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = (st.now)();
        prune_expired_locked(&mut st, now);
        let entry = st.links.get(token)?.clone();
        if now >= entry.expires {
            return None;
        }
        let channel = link_channel(&entry.path);
        if st.revoked_channels.contains(&channel) {
            return None;
        }
        let root = BlobRoot::open_existing(&self.root_dir).ok()?;
        let file = root.open_regular_blob(&entry.path).ok()?;
        let opened_id = FileIdentity::from_file(&file).ok();
        if opened_id
            .as_ref()
            .is_none_or(|id| !entry.identity.same_generation(id))
        {
            st.links.remove(token);
            return None;
        }
        let id = self.next_active_id.fetch_add(1, Ordering::SeqCst);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        st.active.insert(
            id,
            ActiveLinkHandle {
                channel,
                principal: entry.principal.clone(),
                scope: entry.scope,
                cancel_tx,
            },
        );
        *st.serving.entry(token.to_owned()).or_insert(0) += 1;
        let access_guard = st.access_guard.clone();
        Some(OpenedActiveLink {
            entry,
            file,
            guard: ActiveLinkGuard {
                registry: Arc::clone(self),
                active_id: id,
                token: token.to_owned(),
            },
            cancel_rx,
            access_guard,
        })
    }
}

struct OpenedActiveLink {
    entry: LinkEntry,
    file: std::fs::File,
    guard: ActiveLinkGuard,
    cancel_rx: watch::Receiver<bool>,
    access_guard: Option<Arc<dyn AccessGuard>>,
}

struct ActiveLinkGuard {
    registry: Arc<LinkRegistry>,
    active_id: u64,
    token: String,
}

impl Drop for ActiveLinkGuard {
    fn drop(&mut self) {
        let mut st = self
            .registry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.active.remove(&self.active_id);
        if let Some(count) = st.serving.get_mut(&self.token) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                st.serving.remove(&self.token);
            }
        }
    }
}

fn prune_expired_locked(st: &mut LinkState, now: SystemTime) {
    let serving = &st.serving;
    st.links
        .retain(|t, l| now < l.expires || serving.get(t).copied().unwrap_or(0) > 0);
}

fn set_link_security_headers(headers: &mut HeaderMap) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

fn text_response(
    status: StatusCode,
    body: &'static str,
    mut headers: HeaderMap,
) -> Response<Bytes> {
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    let mut res = Response::new(Bytes::from_static(body.as_bytes()));
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    res
}

/// Extracts the channel ID prefix of a relative blob path.
#[must_use]
pub fn link_channel(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let clean = normalized.trim_start_matches("./");
    if clean.is_empty() || clean == "." || clean.starts_with('/') {
        return String::new();
    }
    clean.split('/').next().unwrap_or("").to_owned()
}

/// Validates `/dl/<32 lowercase hex>` and returns the token.
#[must_use]
pub fn link_token_from_path(path: &str) -> Option<&str> {
    let token = path.strip_prefix("/dl/")?;
    valid_link_token(token).then_some(token)
}

/// Reports whether `token` is exactly 32 lowercase hex characters.
#[must_use]
pub fn valid_link_token(token: &str) -> bool {
    is_lower_hex(token, LINK_TOKEN_HEX_LENGTH)
}

/// Formats a safe RFC 6266 `Content-Disposition: attachment; filename=...`
/// header value without CR/LF injection.
#[must_use]
pub fn format_content_disposition(name: &str) -> String {
    if name.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
        return "attachment".to_owned();
    }
    if name.is_ascii() {
        let mut quoted = String::with_capacity(name.len() + 2);
        quoted.push('"');
        for ch in name.chars() {
            if ch == '"' || ch == '\\' {
                quoted.push('\\');
            }
            quoted.push(ch);
        }
        quoted.push('"');
        format!("attachment; filename={quoted}")
    } else {
        // RFC 5987 UTF-8 percent-encoded filename*
        let mut encoded = String::with_capacity(name.len() * 3);
        for b in name.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                encoded.push(*b as char);
            } else {
                encoded.push_str(&format!("%{b:02X}"));
            }
        }
        format!("attachment; filename*=utf-8''{encoded}")
    }
}

fn format_http_date(t: SystemTime) -> String {
    let dt = OffsetDateTime::from(t);
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let wd = DAYS[usize::from(dt.weekday().number_days_from_sunday())];
    let mon = MONTHS[usize::from(dt.month() as u8).saturating_sub(1)];
    format!(
        "{wd}, {:02} {mon} {:04} {:02}:{:02}:{:02} GMT",
        dt.day(),
        dt.year(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

enum RangeParse {
    None,
    Valid(u64, u64),
    Unsatisfiable,
}

fn parse_range_header(headers: &HeaderMap, total: u64) -> RangeParse {
    let Some(raw) = headers.get(RANGE).and_then(|v| v.to_str().ok()) else {
        return RangeParse::None;
    };
    let Some(spec) = raw.strip_prefix("bytes=") else {
        return RangeParse::None;
    };
    if spec.contains(',') || total == 0 {
        return RangeParse::Unsatisfiable;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return RangeParse::Unsatisfiable;
    };
    let (start, end) = if start_s.is_empty() {
        let Ok(suffix) = end_s.parse::<u64>() else {
            return RangeParse::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeParse::Unsatisfiable;
        }
        (total.saturating_sub(suffix), total - 1)
    } else {
        let Ok(s) = start_s.parse::<u64>() else {
            return RangeParse::Unsatisfiable;
        };
        if s >= total {
            return RangeParse::Unsatisfiable;
        }
        let e = if end_s.is_empty() {
            total - 1
        } else {
            let Ok(e) = end_s.parse::<u64>() else {
                return RangeParse::Unsatisfiable;
            };
            if e < s {
                return RangeParse::Unsatisfiable;
            }
            e.min(total - 1)
        };
        (s, e)
    };
    RangeParse::Valid(start, end)
}
