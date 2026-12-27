//! Expiring download links (`/dl/<token>`) with capability confinement,
//! file-generation identity pinning, Range support, streaming HTTP body
//! delivery, and per-chunk `AccessGuard` re-authorization (port of `links.go`
//! and `link_authorization.go`).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, IF_MODIFIED_SINCE, IF_RANGE, IF_UNMODIFIED_SINCE,
    LAST_MODIFIED, RANGE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use time::OffsetDateTime;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{RwLock, mpsc, oneshot, watch};

use crate::authorization::{AccessGuard, Principal, RequestContext};
use crate::error::Error;
use crate::fs_confined::{
    BlobRoot, FileIdentity, is_encrypted_attachment, is_lower_hex, random_hex,
};

/// How long an issued download link stays valid (15 minutes).
pub const LINK_TTL: Duration = Duration::from_secs(15 * 60);

pub const MAX_ACTIVE_LINKS: usize = 4096;
pub const MAX_LINKS_PER_PRINCIPAL: usize = 64;
/// Maximum distinct file descriptors retained across active download links'
/// `FileIdentity` handles so link creation cannot exhaust process descriptor
/// headroom (e.g. a 1024 soft limit). Multiple links to the same file
/// generation share a single `Arc<FileIdentity>`.
pub const MAX_RETAINED_LINK_FDS: usize = 256;
pub const LINK_TOKEN_BYTES: usize = 16;
pub const LINK_TOKEN_HEX_LENGTH: usize = LINK_TOKEN_BYTES * 2;
pub const LINK_TOKEN_ATTEMPTS: usize = 4;

/// Grace period added to the per-download write deadline (5 minutes).
pub const LINK_WRITE_GRACE: Duration = Duration::from_secs(5 * 60);

/// Minimum sustained reader throughput assumed when sizing write deadlines (64 KiB/s).
pub const LINK_MIN_READ_RATE: u64 = 64 << 10;

/// Per-chunk write timeout for guarded link downloads (5 seconds, matching
/// Go's `linkResponseWriter.write`).
const LINK_GUARDED_CHUNK_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Body chunk size for guarded link streaming (32 KiB, matching Go's `io.Copy`).
const LINK_BODY_CHUNK_SIZE: usize = 32 * 1024;

/// Bounded in-flight chunk queue depth per unguarded streaming download response.
const LINK_STREAM_BUFFER_CHUNKS: usize = 2;

/// Clock override for deterministic link expiry tests.
pub type LinkClock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Token generator override for deterministic collision tests.
pub type TokenGenerator = Arc<dyn Fn() -> Result<String, Error> + Send + Sync>;

/// Streaming HTTP response body returned by [`LinkRegistry::serve_http_request`].
///
/// Holds [`ActiveLinkGuard`] for the full network transfer, reads 32 KiB chunks
/// off Tokio worker threads with bounded backpressure, and terminates with an
/// [`Error`] (rather than clean EOF with truncated framing) if access is
/// revoked or an I/O error occurs mid-download.
pub struct LinkBody {
    kind: LinkBodyKind,
}

enum LinkBodyKind {
    Static(Option<Bytes>),
    Stream {
        rx: mpsc::Receiver<Result<Bytes, Error>>,
        cancel_rx: watch::Receiver<bool>,
        timed_out: Arc<AtomicBool>,
        done_tx: Option<oneshot::Sender<()>>,
        remaining: u64,
        failed: bool,
    },
}

impl LinkBody {
    fn from_static(bytes: &'static [u8]) -> Self {
        Self {
            kind: LinkBodyKind::Static((!bytes.is_empty()).then(|| Bytes::from_static(bytes))),
        }
    }

    fn empty() -> Self {
        Self {
            kind: LinkBodyKind::Static(None),
        }
    }

    /// Collects all remaining body frames into a single [`Bytes`] buffer,
    /// returning the stream error if delivery was aborted or revoked.
    pub async fn collect_bytes(mut self) -> Result<Bytes, Error> {
        let mut out = Vec::new();
        loop {
            let next = std::future::poll_fn(|cx| Pin::new(&mut self).poll_frame(cx)).await;
            match next {
                None => return Ok(Bytes::from(out)),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        out.extend_from_slice(&data);
                    }
                }
                Some(Err(err)) => return Err(err),
            }
        }
    }
}

impl Body for LinkBody {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut self.kind {
            LinkBodyKind::Static(opt) => Poll::Ready(opt.take().map(|b| Ok(Frame::data(b)))),
            LinkBodyKind::Stream {
                rx,
                cancel_rx,
                timed_out,
                done_tx,
                remaining,
                failed,
            } => {
                if *failed {
                    return Poll::Ready(None);
                }
                if *remaining > 0 && *cancel_rx.borrow() {
                    *failed = true;
                    let _ = done_tx.take();
                    return Poll::Ready(Some(Err(Error::AccessRevoked)));
                }
                if *remaining > 0 && timed_out.load(Ordering::SeqCst) {
                    *failed = true;
                    let _ = done_tx.take();
                    return Poll::Ready(Some(Err(Error::Interrupted(
                        "download write deadline exceeded".into(),
                    ))));
                }
                match rx.poll_recv(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Some(Ok(chunk))) => {
                        *remaining = remaining.saturating_sub(chunk.len() as u64);
                        if *remaining == 0 {
                            let _ = done_tx.take();
                        }
                        Poll::Ready(Some(Ok(Frame::data(chunk))))
                    }
                    Poll::Ready(Some(Err(err))) => {
                        *failed = true;
                        let _ = done_tx.take();
                        Poll::Ready(Some(Err(err)))
                    }
                    Poll::Ready(None) => {
                        let _ = done_tx.take();
                        if *remaining > 0 {
                            *failed = true;
                            let err = if *cancel_rx.borrow() {
                                Error::AccessRevoked
                            } else if timed_out.load(Ordering::SeqCst) {
                                Error::Interrupted("download write deadline exceeded".into())
                            } else {
                                Error::Interrupted("download stream ended early".into())
                            };
                            Poll::Ready(Some(Err(err)))
                        } else {
                            Poll::Ready(None)
                        }
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.kind {
            LinkBodyKind::Static(opt) => opt.is_none(),
            LinkBodyKind::Stream {
                remaining, failed, ..
            } => *failed || *remaining == 0,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.kind {
            LinkBodyKind::Static(Some(b)) => SizeHint::with_exact(b.len() as u64),
            LinkBodyKind::Static(None) => SizeHint::with_exact(0),
            LinkBodyKind::Stream { remaining, .. } => SizeHint::with_exact(*remaining),
        }
    }
}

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
    max_retained_fds: usize,
    now: LinkClock,
    new_token: TokenGenerator,
    write_deadline_override: Option<Duration>,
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
                max_retained_fds: MAX_RETAINED_LINK_FDS,
                now: Arc::new(SystemTime::now),
                new_token: Arc::new(|| random_hex(LINK_TOKEN_BYTES)),
                write_deadline_override: None,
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

    /// Overrides the distinct retained-FD budget across active links (used by
    /// tests to verify descriptor-headroom enforcement).
    pub fn set_max_retained_fds(&self, max_retained_fds: usize) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_retained_fds = max_retained_fds;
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

    /// Overrides the per-download write deadline (used by tests to exercise
    /// stalled-client timeouts without waiting for [`LINK_WRITE_GRACE`]).
    pub fn set_write_deadline(&self, timeout: Option<Duration>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_deadline_override = timeout;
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

    /// Returns the number of active streaming downloads currently in flight.
    #[must_use]
    pub fn active_downloads(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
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
        let clean_path = validate_link_rel_path(path)?;
        let channel = link_channel(&clean_path);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.revoked_channels.contains(&channel) {
            return Err(Error::ChannelDeleted(None));
        }

        // Prune expired links and enforce link/principal/FD budgets BEFORE
        // opening any new file descriptors so create-only retries recover
        // after TTL expiry even under tight descriptor limits.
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
        let existing_same_path = st
            .links
            .values()
            .find(|l| l.path == clean_path)
            .map(|l| Arc::clone(&l.identity));
        let distinct_fds = distinct_identity_count(&st.links);
        if existing_same_path.is_none() && distinct_fds >= st.max_retained_fds {
            return Err(Error::TooManyLinks);
        }

        let root = BlobRoot::open_existing(&self.root_dir)
            .map_err(|_| Error::other("file not found on disk"))?;
        let file = root
            .open_regular_blob(&clean_path)
            .map_err(|_| Error::other("file not found on disk"))?;
        let opened_id =
            FileIdentity::from_file(&file).map_err(|_| Error::other("file not found on disk"))?;
        drop(file);
        drop(root);

        // Reuse an already-retained `Arc<FileIdentity>` when the on-disk file
        // is still the exact same generation, releasing `opened_id`'s duplicate
        // descriptor immediately. Otherwise enforce the distinct-FD budget.
        let identity = match existing_same_path {
            Some(existing) if existing.same_generation(&opened_id) => existing,
            _ => {
                if distinct_fds >= st.max_retained_fds {
                    return Err(Error::TooManyLinks);
                }
                Arc::new(opened_id)
            }
        };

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
                    path: clean_path,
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

    /// Authorizes one pre-reserved chunk under both the `AccessGuard` policy
    /// lease and `delivery_mu.read()` barrier, sending the chunk immediately
    /// without blocking while both guards are held.
    async fn deliver_guarded_chunk(
        &self,
        token: &str,
        entry: &LinkEntry,
        guard: &Arc<dyn AccessGuard>,
        cancel_rx: &watch::Receiver<bool>,
        permit: mpsc::OwnedPermit<Result<Bytes, Error>>,
        chunk: Bytes,
    ) -> Result<(), Error> {
        let pending = Arc::new(Mutex::new(Some((permit, chunk))));
        let Some(ref principal) = entry.principal else {
            if let Some((p, _)) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
                p.send(Err(Error::AccessRevoked));
            }
            return Err(Error::AccessRevoked);
        };
        let ctx = RequestContext::new().with_transfer_folder(entry.folder.clone());
        let token_owned = token.to_owned();
        let cancel_check = cancel_rx.clone();
        let pending_cb = Arc::clone(&pending);
        let res = guard
            .authorize(
                ctx,
                principal.clone(),
                entry.scope,
                "download",
                Box::new(move |_| {
                    Box::pin(async move {
                        let _delivery_read = self.delivery_mu.read().await;
                        if *cancel_check.borrow() || !self.contains_token(&token_owned) {
                            return Err(Error::AccessRevoked);
                        }
                        if let Some((p, data)) =
                            pending_cb.lock().unwrap_or_else(|e| e.into_inner()).take()
                        {
                            p.send(Ok(data));
                        }
                        Ok(())
                    })
                }),
            )
            .await;
        if let Err(err) = res {
            if let Some((p, _)) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
                p.send(Err(Error::AccessRevoked));
            }
            return Err(err);
        }
        Ok(())
    }

    /// Computes the sized write deadline for serving `file_size` bytes.
    #[must_use]
    pub fn write_deadline_for_size(file_size: u64) -> Duration {
        LINK_WRITE_GRACE + Duration::from_secs(file_size / LINK_MIN_READ_RATE)
    }

    fn effective_write_deadlines(&self, len: u64) -> (Duration, Duration) {
        let override_dur = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_deadline_override;
        match override_dur {
            Some(d) => (d, d),
            None => (
                Self::write_deadline_for_size(len),
                LINK_GUARDED_CHUNK_WRITE_TIMEOUT,
            ),
        }
    }

    /// Serves `GET /dl/<token>` as a true streaming [`LinkBody`] response with
    /// security headers, `Content-Type` detection, `Content-Disposition`,
    /// optional single-range `Range: bytes=start-end` support, file generation
    /// verification, and per-chunk `AccessGuard` re-authorization.
    pub async fn serve_http_request<B>(self: &Arc<Self>, req: &Request<B>) -> Response<LinkBody> {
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
        let token_owned = token.to_owned();

        // Offload open, generation check, metadata, and Content-Type sniffing
        // onto Tokio's blocking thread pool.
        let reg_open = Arc::clone(self);
        let tok_open = token_owned.clone();
        let opened =
            match tokio::task::spawn_blocking(move || reg_open.open_active(&tok_open)).await {
                Ok(Some(o)) => o,
                _ => {
                    return text_response(
                        StatusCode::NOT_FOUND,
                        "unknown or expired link\n",
                        base_headers,
                    );
                }
            };
        let OpenedActiveLink {
            entry,
            file,
            guard: active_guard,
            cancel_rx,
            access_guard: guard_opt,
            total_size,
            mod_time,
            content_type,
        } = opened;

        // Authorize and check cancellation BEFORE parsing Range headers so
        // denied or revoked links never leak total file size via 416
        // Content-Range or Content-Disposition/Last-Modified metadata.
        if let Some(ref guard) = guard_opt
            && self
                .check_link_access(&token_owned, &entry, guard)
                .await
                .is_err()
        {
            return text_response(
                StatusCode::NOT_FOUND,
                "unknown or expired link\n",
                base_headers,
            );
        }
        if *cancel_rx.borrow() {
            return text_response(
                StatusCode::NOT_FOUND,
                "unknown or expired link\n",
                base_headers,
            );
        }

        // Evaluate conditional request preconditions (`If-Unmodified-Since`,
        // `If-Modified-Since`) after authorization and before range selection,
        // matching Go's `http.ServeContent`.
        if let Some(precond_status) = check_preconditions(req.headers(), mod_time) {
            drop(file);
            drop(active_guard);
            let mut res = Response::new(LinkBody::empty());
            *res.status_mut() = precond_status;
            *res.headers_mut() = base_headers;
            if precond_status == StatusCode::NOT_MODIFIED
                && let Ok(lm) = HeaderValue::from_str(&format_http_date(mod_time))
            {
                res.headers_mut().insert(LAST_MODIFIED, lm);
            }
            return res;
        }

        // Honor `If-Range` before applying `Range` (matching Go `http.ServeContent`):
        // if an `If-Range` validator is present and does not match `mod_time`,
        // ignore `Range` and return the complete representation.
        let range_allowed = if_range_allows_range(req.headers(), mod_time);
        let (status, start, len) = if !range_allowed {
            (StatusCode::OK, 0, total_size)
        } else {
            match parse_range_header(req.headers(), total_size) {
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
            }
        };

        let file =
            match tokio::task::spawn_blocking(move || -> Result<std::fs::File, std::io::Error> {
                let mut f = file;
                f.seek(SeekFrom::Start(start))?;
                Ok(f)
            })
            .await
            {
                Ok(Ok(f)) => f,
                _ => {
                    return text_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "download unavailable\n",
                        base_headers,
                    );
                }
            };

        let body = if len == 0 {
            drop(file);
            drop(active_guard);
            LinkBody::empty()
        } else {
            let buffer_chunks = if guard_opt.is_some() {
                1
            } else {
                LINK_STREAM_BUFFER_CHUNKS
            };
            let (tx, rx) = mpsc::channel::<Result<Bytes, Error>>(buffer_chunks);
            let (done_tx, mut done_rx) = oneshot::channel::<()>();
            let timed_out = Arc::new(AtomicBool::new(false));
            let timed_out_prod = Arc::clone(&timed_out);
            let body_cancel = cancel_rx.clone();
            let registry = Arc::clone(self);
            let entry_stream = entry.clone();
            let token_stream = token_owned;
            let (total_timeout, chunk_timeout) = self.effective_write_deadlines(len);

            tokio::spawn(async move {
                // Producer exclusively owns `active_guard` and `file` so a
                // stalled consumer that never polls or drops `LinkBody` cannot
                // pin them past the write deadline.
                let _guard = active_guard;
                let mut file = tokio::fs::File::from_std(file);
                let mut cancel_rx = cancel_rx;
                let mut remaining = len;
                let mut buf = vec![0u8; LINK_BODY_CHUNK_SIZE];
                let transfer_deadline = tokio::time::Instant::now() + total_timeout;

                while remaining > 0 {
                    let wait_deadline = if guard_opt.is_some() {
                        (tokio::time::Instant::now() + chunk_timeout).min(transfer_deadline)
                    } else {
                        transfer_deadline
                    };
                    let permit = tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        _ = wait_true(&mut cancel_rx) => {
                            let _ = tx.try_send(Err(Error::AccessRevoked));
                            return;
                        }
                        _ = tokio::time::sleep_until(wait_deadline) => {
                            timed_out_prod.store(true, Ordering::SeqCst);
                            let _ = tx.try_send(Err(Error::Interrupted(
                                "download write deadline exceeded".into(),
                            )));
                            return;
                        }
                        res = tx.clone().reserve_owned() => match res {
                            Ok(p) => p,
                            Err(_) => return,
                        }
                    };

                    if *cancel_rx.borrow() {
                        permit.send(Err(Error::AccessRevoked));
                        return;
                    }

                    let want = usize::try_from(remaining)
                        .unwrap_or(buf.len())
                        .min(buf.len());
                    let read_res = tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        _ = wait_true(&mut cancel_rx) => {
                            permit.send(Err(Error::AccessRevoked));
                            return;
                        }
                        _ = tokio::time::sleep_until(transfer_deadline) => {
                            timed_out_prod.store(true, Ordering::SeqCst);
                            permit.send(Err(Error::Interrupted(
                                "download write deadline exceeded".into(),
                            )));
                            return;
                        }
                        res = file.read(&mut buf[..want]) => res,
                    };
                    let n = match read_res {
                        Ok(0) => {
                            permit.send(Err(Error::Interrupted(
                                "unexpected EOF reading linked file".into(),
                            )));
                            return;
                        }
                        Ok(n) => n,
                        Err(e) => {
                            permit.send(Err(Error::Io(e)));
                            return;
                        }
                    };

                    let chunk = Bytes::copy_from_slice(&buf[..n]);
                    if let Some(ref guard) = guard_opt {
                        let auth_deadline =
                            (tokio::time::Instant::now() + chunk_timeout).min(transfer_deadline);
                        let cancel_check = cancel_rx.clone();
                        let delivered = tokio::select! {
                            biased;
                            _ = tx.closed() => return,
                            _ = wait_true(&mut cancel_rx) => {
                                return;
                            }
                            _ = tokio::time::sleep_until(auth_deadline) => {
                                timed_out_prod.store(true, Ordering::SeqCst);
                                return;
                            }
                            res = registry.deliver_guarded_chunk(
                                &token_stream,
                                &entry_stream,
                                guard,
                                &cancel_check,
                                permit,
                                chunk,
                            ) => res,
                        };
                        if delivered.is_err() {
                            return;
                        }
                    } else {
                        let _delivery_read = registry.delivery_mu.read().await;
                        if *cancel_rx.borrow() {
                            permit.send(Err(Error::AccessRevoked));
                            return;
                        }
                        permit.send(Ok(chunk));
                    }

                    remaining -= n as u64;
                }

                // Close file handle once EOF is buffered, but keep ActiveLinkGuard
                // registered until the consumer drains the final buffered chunk,
                // drops the body, is revoked, or exceeds the write deadline.
                drop(file);
                let final_deadline = if guard_opt.is_some() {
                    (tokio::time::Instant::now() + chunk_timeout).min(transfer_deadline)
                } else {
                    transfer_deadline
                };
                tokio::select! {
                    biased;
                    _ = &mut done_rx => {}
                    _ = tx.closed() => {}
                    _ = wait_true(&mut cancel_rx) => {}
                    _ = tokio::time::sleep_until(final_deadline) => {
                        timed_out_prod.store(true, Ordering::SeqCst);
                    }
                }
            });

            LinkBody {
                kind: LinkBodyKind::Stream {
                    rx,
                    cancel_rx: body_cancel,
                    timed_out,
                    done_tx: Some(done_tx),
                    remaining: len,
                    failed: false,
                },
            }
        };

        let mut res = Response::new(body);
        *res.status_mut() = status;
        *res.headers_mut() = base_headers;
        res.headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Ok(ct) = HeaderValue::from_str(&content_type) {
            res.headers_mut().insert(CONTENT_TYPE, ct);
        }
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
        let mut file = root.open_regular_blob(&entry.path).ok()?;
        let opened_id = FileIdentity::from_file(&file).ok();
        if opened_id
            .as_ref()
            .is_none_or(|id| !entry.identity.same_generation(id))
        {
            st.links.remove(token);
            return None;
        }
        let meta = file.metadata().ok()?;
        let total_size = meta.len();
        let mod_time = meta.modified().unwrap_or(UNIX_EPOCH);
        let content_type = detect_content_type(&entry.name, &mut file);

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
            total_size,
            mod_time,
            content_type,
        })
    }
}

struct OpenedActiveLink {
    entry: LinkEntry,
    file: std::fs::File,
    guard: ActiveLinkGuard,
    cancel_rx: watch::Receiver<bool>,
    access_guard: Option<Arc<dyn AccessGuard>>,
    total_size: u64,
    mod_time: SystemTime,
    content_type: String,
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
) -> Response<LinkBody> {
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    let mut res = Response::new(LinkBody::from_static(body.as_bytes()));
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    res
}

/// Lexically cleans a path using forward slashes (matching Go `filepath.Clean`).
fn clean_lexical_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let is_abs = normalized.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last()
                    && last != ".."
                {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// Validates and canonicalizes a relative blob path for [`LinkRegistry::create_bound`],
/// rejecting empty, absolute, or `..`-containing paths.
fn validate_link_rel_path(path: &str) -> Result<String, Error> {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || Path::new(path).is_absolute()
    {
        return Err(Error::invalid_name(format!("{path:?}")));
    }
    let normalized = path.replace('\\', "/");
    if normalized.split('/').any(|seg| seg == "..") {
        return Err(Error::invalid_name(format!("{path:?}")));
    }
    let clean = clean_lexical_path(&normalized);
    if clean.is_empty()
        || clean == "."
        || clean == ".."
        || clean.starts_with('/')
        || clean.starts_with("../")
    {
        return Err(Error::invalid_name(format!("{path:?}")));
    }
    Ok(clean)
}

/// Extracts the channel ID prefix of a relative blob path after lexical
/// cleaning (matching Go `filepath.Clean`).
#[must_use]
pub fn link_channel(path: &str) -> String {
    let clean = clean_lexical_path(path);
    if clean.is_empty()
        || clean == "."
        || clean == ".."
        || clean.starts_with('/')
        || clean.starts_with("../")
    {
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

/// Determines `Content-Type` matching Go's `http.ServeContent`: filename
/// extension lookup first, falling back to sniffing up to 512 bytes.
fn detect_content_type(name: &str, file: &mut std::fs::File) -> String {
    if let Some(ct) = content_type_by_extension(name) {
        return ct.to_owned();
    }
    let mut head = [0u8; 512];
    let n = file.read(&mut head).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(0));
    sniff_content_type(&head[..n]).to_owned()
}

fn content_type_by_extension(name: &str) -> Option<&'static str> {
    let ext = Path::new(name).extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "txt" => Some("text/plain; charset=utf-8"),
        "html" | "htm" => Some("text/html; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "js" | "mjs" => Some("text/javascript; charset=utf-8"),
        "json" => Some("application/json"),
        "xml" => Some("text/xml; charset=utf-8"),
        "csv" => Some("text/csv; charset=utf-8"),
        "md" => Some("text/markdown; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "ico" => Some("image/vnd.microsoft.icon"),
        "pdf" => Some("application/pdf"),
        "zip" => Some("application/zip"),
        "gz" => Some("application/gzip"),
        "wasm" => Some("application/wasm"),
        "mp3" => Some("audio/mpeg"),
        "ogg" | "oga" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        _ => None,
    }
}

fn sniff_content_type(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg";
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "image/webp";
    }
    if data.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if data.starts_with(b"PK\x03\x04") {
        return "application/zip";
    }
    if data.starts_with(&[0x1f, 0x8b, 0x08]) {
        return "application/gzip";
    }
    if data.starts_with(b"OggS") {
        return "application/ogg";
    }
    if data.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return "video/webm";
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        return "video/mp4";
    }
    if data.is_empty() {
        return "text/plain; charset=utf-8";
    }
    // WHATWG binary byte check matching Go's http.DetectContentType.
    let is_binary = data.iter().any(|&b| {
        b <= 0x08 || b == 0x0b || (0x0e..=0x1a).contains(&b) || (0x1c..=0x1f).contains(&b)
    });
    if !is_binary {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn distinct_identity_count(links: &HashMap<String, LinkEntry>) -> usize {
    let mut seen: HashSet<*const FileIdentity> = HashSet::new();
    for entry in links.values() {
        seen.insert(Arc::as_ptr(&entry.identity));
    }
    seen.len()
}

/// Evaluates `If-Unmodified-Since` (412) and `If-Modified-Since` (304)
/// preconditions against `mod_time` (matching Go's `http.ServeContent`).
fn check_preconditions(headers: &HeaderMap, mod_time: SystemTime) -> Option<StatusCode> {
    let mod_unix = OffsetDateTime::from(mod_time).unix_timestamp();
    if let Some(raw) = headers
        .get(IF_UNMODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
        && let Some(ius_unix) = parse_http_date_unix(raw.trim())
        && mod_unix > ius_unix
    {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    if let Some(raw) = headers.get(IF_MODIFIED_SINCE).and_then(|v| v.to_str().ok())
        && let Some(ims_unix) = parse_http_date_unix(raw.trim())
        && mod_unix <= ims_unix
    {
        return Some(StatusCode::NOT_MODIFIED);
    }
    None
}

/// Evaluates an optional `If-Range` header against `mod_time` (matching Go's
/// `net/http.checkIfRange` for responses without an ETag).
fn if_range_allows_range(headers: &HeaderMap, mod_time: SystemTime) -> bool {
    let Some(raw) = headers.get(IF_RANGE) else {
        return true;
    };
    let Ok(val) = raw.to_str() else {
        return false;
    };
    let val = val.trim();
    if val.is_empty() {
        return true;
    }
    // We do not emit ETags on download links, so any entity-tag validator fails.
    if val.starts_with('"') || val.starts_with("W/") {
        return false;
    }
    let Some(if_range_unix) = parse_http_date_unix(val) else {
        return false;
    };
    let mod_unix = OffsetDateTime::from(mod_time).unix_timestamp();
    mod_unix == if_range_unix
}

fn parse_http_month(m: &str) -> Option<time::Month> {
    match m {
        "Jan" => Some(time::Month::January),
        "Feb" => Some(time::Month::February),
        "Mar" => Some(time::Month::March),
        "Apr" => Some(time::Month::April),
        "May" => Some(time::Month::May),
        "Jun" => Some(time::Month::June),
        "Jul" => Some(time::Month::July),
        "Aug" => Some(time::Month::August),
        "Sep" => Some(time::Month::September),
        "Oct" => Some(time::Month::October),
        "Nov" => Some(time::Month::November),
        "Dec" => Some(time::Month::December),
        _ => None,
    }
}

fn parse_hms(s: &str) -> Option<(u8, u8, u8)> {
    let mut parts = s.split(':');
    let h: u8 = parts.next()?.parse().ok()?;
    let m: u8 = parts.next()?.parse().ok()?;
    let sec: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((h, m, sec))
}

/// Parses RFC 7231 / Go `http.ParseTime` HTTP-date formats (IMF-fixdate,
/// RFC 850, and ANSI C `asctime`) into a UTC Unix timestamp.
fn parse_http_date_unix(s: &str) -> Option<i64> {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let (year, month, day, h, m, sec) = if tokens.len() == 6 && tokens[5] == "GMT" {
        // IMF-fixdate: "Mon, 02 Jan 2006 15:04:05 GMT"
        let day: u8 = tokens[1].parse().ok()?;
        let month = parse_http_month(tokens[2])?;
        let year: i32 = tokens[3].parse().ok()?;
        let (h, m, sec) = parse_hms(tokens[4])?;
        (year, month, day, h, m, sec)
    } else if tokens.len() == 4 && tokens[3] == "GMT" {
        // RFC 850: "Monday, 02-Jan-06 15:04:05 GMT"
        let mut dparts = tokens[1].split('-');
        let day: u8 = dparts.next()?.parse().ok()?;
        let month = parse_http_month(dparts.next()?)?;
        let yy: i32 = dparts.next()?.parse().ok()?;
        if dparts.next().is_some() {
            return None;
        }
        let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
        let (h, m, sec) = parse_hms(tokens[2])?;
        (year, month, day, h, m, sec)
    } else if tokens.len() == 5 {
        // ANSI C asctime: "Mon Jan  2 15:04:05 2006"
        let month = parse_http_month(tokens[1])?;
        let day: u8 = tokens[2].parse().ok()?;
        let (h, m, sec) = parse_hms(tokens[3])?;
        let year: i32 = tokens[4].parse().ok()?;
        (year, month, day, h, m, sec)
    } else {
        return None;
    };
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    let dt = date.with_hms(h, m, sec).ok()?.assume_utc();
    Some(dt.unix_timestamp())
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
    if spec.contains(',') {
        // Per RFC 9110 §14.1.2, servers that do not emit multipart byte ranges
        // ignore the Range header and return the complete representation rather
        // than rejecting satisfiable ranges with 416.
        return RangeParse::None;
    }
    if total == 0 {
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

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}
