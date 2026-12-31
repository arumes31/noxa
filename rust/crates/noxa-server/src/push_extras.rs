//! Web Push notifications, delivery retry/throttling, read sync, activity
//! tracking, profile/server/channel image assets, client info query,
//! complaints, and screen-share controls (port of `internal/server/push.go`
//! and `extras.go`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use image::{ImageFormat, Limits as ImageLimits};
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_netproto::{
    ASSET_CHUNK_SIZE, AssetChunk, AssetChunkRequest, AssetMutationSaved, AvatarData, AvatarGet,
    AvatarSet, ChannelIconData, ChannelIconGet, ChannelIconSet, ClientInfoQuery,
    ClientInfoResponse, Complaint, ComplaintClear, ComplaintEntry, ComplaintList, Complaints,
    DEVICE_ACTION_ACTIVITY, DEVICE_ACTION_PUSH_PREFERENCES, DEVICE_ACTION_PUSH_SUBSCRIBE,
    DEVICE_ACTION_PUSH_UNSUBSCRIBE, DEVICE_ACTION_READ, DEVICE_EVENT_READ, DeviceEvent,
    DeviceRequest, DeviceResult, Frame, MSG_ASSET_MUTATION_SAVED, MSG_AVATAR_DATA, MSG_AVATAR_SET,
    MSG_CHANNEL_ICON_DATA, MSG_CLIENT_INFO_RESPONSE, MSG_COMPLAINTS, MSG_DEVICE_RESULT,
    MSG_MEDIA_CONTROL_SAVED, MSG_ROLE_CHANNEL_ICON_SAVED, MSG_SERVER_BANNER_DAT,
    MSG_SERVER_BANNER_SET, MSG_SERVER_ICON_DATA, MSG_SERVER_ICON_SET, MediaControlSaved,
    MessageType, PushFilters, PushPreferences, READ_SCOPE_CHANNEL, READ_SCOPE_DM, ReadMarker,
    RoleChannelIconSaved, ScreenShare, ServerBannerData, ServerBannerGet, ServerBannerSet,
    ServerIconData, ServerIconGet, ServerIconSet, WireDecode, WireEncode, clock_minutes, decode,
};
use noxa_store::PushSubscription;
use noxa_webpush::{
    Error as WebPushError, Message as WebPushMessage, Subscription as WebPushSubscription,
    Urgency as WebPushUrgency,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use url::Url;

use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, TcpServer, UserEvent, event_envelope,
};

// --- Push constants (push.go) ---

pub const PUSH_DESKTOP_ACTIVE_WINDOW: Duration = Duration::from_secs(120);
pub const PUSH_MAX_FAILURES: i32 = 5;
pub const PUSH_SHOWN_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);
pub const PUSH_CONCURRENCY: usize = 16;
pub const PUSH_PER_USER: usize = 2;
pub const PUSH_CALL_TTL: Duration = Duration::from_secs(30);
pub const PUSH_MESSAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub const PUSH_SEND_DEADLINE: Duration = Duration::from_secs(20);
pub const PUSH_RECORD_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_PUSH_DESKTOP_DELAY: Duration = Duration::from_secs(60);
pub const MAX_MENTION_PUSHES: usize = 200;

pub const PUSH_KIND_DM: &str = "dm";
pub const PUSH_KIND_CONVERSATION: &str = "conversation";
pub const PUSH_KIND_MENTION: &str = "mention";
pub const PUSH_KIND_POKE: &str = "poke";
pub const PUSH_KIND_CALL: &str = "call";
pub const PUSH_KIND_CLEAR: &str = "clear";

// --- Extras constants (extras.go) ---

pub const MAX_IMAGE_BYTES: usize = 256 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 4096;
pub const MAX_IMAGE_PIXELS: u64 = 4 * 1024 * 1024;
pub const MAX_COMPLAINT_REASON_BYTES: usize = 2048;
pub const MAX_UNIQUE_ID_BYTES: usize = 256;

pub const EVENT_AVATAR_CHANGED: &str = "avatar_changed";
pub const EVENT_CHANNEL_ICON_CHANGED: &str = "channel_icon_changed";
pub const EVENT_SCREENSHARE_CHANGED: &str = "screenshare_changed";
pub const EVENT_SERVER_BANNER_CHANGED: &str = "server_banner_changed";

/// One event to notify an account's web devices about (`pushNotice` in `push.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushNotice {
    pub kind: String,
    pub tag: String,
    pub from: String,
    pub place: String,
    pub video: bool,
}

#[derive(Debug, Serialize)]
struct PushPayload<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    to: &'a str,
    kind: &'a str,
    tag: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    from: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    place: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    video: bool,
    at: i64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PushKey {
    principal: String,
    device: String,
    tag: String,
}

struct PendingPush {
    generation: u64,
    handle: JoinHandle<()>,
    sub: PushSubscription,
    notice: PushNotice,
}

struct UserSlots {
    sem: Arc<Semaphore>,
    refs: usize,
}

struct PushStateInner {
    next_gen: u64,
    pending: HashMap<PushKey, PendingPush>,
    shown: HashMap<PushKey, Instant>,
    last_sweep: Instant,
    user_sem: HashMap<String, UserSlots>,
    desktop_delay: Duration,
    retry_delays: Vec<Duration>,
}

/// Tracks delayed Web Push notifications, shown tags, and concurrency slots
/// (`pushState` in `push.go`).
pub struct PushState {
    inner: Mutex<PushStateInner>,
    global_sem: Arc<Semaphore>,
}

impl Default for PushState {
    fn default() -> Self {
        Self::new()
    }
}

impl PushState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PushStateInner {
                next_gen: 1,
                pending: HashMap::new(),
                shown: HashMap::new(),
                last_sweep: Instant::now(),
                user_sem: HashMap::new(),
                desktop_delay: DEFAULT_PUSH_DESKTOP_DELAY,
                retry_delays: vec![Duration::from_secs(2), Duration::from_secs(6)],
            }),
            global_sem: Arc::new(Semaphore::new(PUSH_CONCURRENCY)),
        }
    }

    /// Overrides the desktop-active delay and retry delays (for deterministic tests).
    pub fn set_test_timings(&self, desktop_delay: Duration, retry_delays: Vec<Duration>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.desktop_delay = desktop_delay;
        inner.retry_delays = retry_delays;
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .len()
    }

    #[must_use]
    pub fn shown_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shown
            .len()
    }
}

/// Maps a conversation tag to an RFC 8030 topic keyed with the subscription's
/// private auth secret (`pushTopic` in `push.go`).
#[must_use]
pub fn push_topic(auth: &[u8], tag: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(auth);
    hasher.update(tag.as_bytes());
    let sum = hasher.finalize();
    URL_SAFE_NO_PAD.encode(&sum[..24])
}

/// Reports whether `endpoint` belongs to Apple's push service, which revokes
/// subscriptions after silent pushes (`silentPushRevokes` in `push.go`).
#[must_use]
pub fn silent_push_revokes(endpoint: &str) -> bool {
    let Ok(u) = Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("push.apple.com")
        || host.to_ascii_lowercase().ends_with(".push.apple.com")
}

/// Reports whether `now` falls in the device's daily quiet hours (`inQuietHours`).
#[must_use]
pub fn in_quiet_hours(f: &PushFilters, now: SystemTime) -> bool {
    let (Some(from), Some(to)) = (clock_minutes(&f.quiet_from), clock_minutes(&f.quiet_to)) else {
        return false;
    };
    if from == to {
        return false;
    }
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;
    let local_secs = now_secs + f.utc_offset_minutes * 60;
    let minute = local_secs.rem_euclid(86_400) / 60;
    if from < to {
        minute >= from && minute < to
    } else {
        minute >= from || minute < to
    }
}

/// Reports whether the device's filters suppress `notice` at `now`. Clear
/// notices always pass (`pushFiltered` in `push.go`).
#[must_use]
pub fn push_filtered(raw: &[u8], notice: &PushNotice, now: SystemTime) -> bool {
    if notice.kind == PUSH_KIND_CLEAR || raw.is_empty() {
        return false;
    }
    let mut f = PushFilters::default();
    if f.wire_decode(raw).is_err() {
        return false;
    }
    let now_unix = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;
    if f.dnd_until > now_unix || in_quiet_hours(&f, now) {
        return true;
    }
    if f.muted_kinds.iter().any(|k| k == &notice.kind) {
        return true;
    }
    if f.muted_tags.iter().any(|t| t == &notice.tag) {
        return true;
    }
    if notice.kind == PUSH_KIND_MENTION
        && let Some(id_str) = notice.tag.strip_prefix(&format!("{READ_SCOPE_CHANNEL}:"))
        && let Ok(ch_id) = id_str.parse::<i64>()
        && f.muted_channels.contains(&ch_id)
    {
        return true;
    }
    match f.chat_level.as_str() {
        "mentions" => notice.kind == PUSH_KIND_CONVERSATION,
        "dm" => notice.kind == PUSH_KIND_CONVERSATION || notice.kind == PUSH_KIND_MENTION,
        _ => false,
    }
}

/// Maps a read marker to its Web Push notification tag.
#[must_use]
pub fn read_tag(m: &ReadMarker) -> String {
    format!("{}:{}", m.scope, m.id)
}

fn decode_b64url(v: &str) -> Result<Vec<u8>, base64::DecodeError> {
    URL_SAFE_NO_PAD.decode(v.trim_end_matches('='))
}

fn is_tls_cert_error_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "invalid peer certificate",
        "invalid tls server name",
        "unknown issuer",
        "unknown ca",
        "bad certificate",
        "certificate verify failed",
        "certificate expired",
        "certificate is not valid",
        "not valid for name",
        "certificate verification",
        "unknownauthority",
        "hostnameerror",
        "certificateinvalid",
        "self signed certificate",
        "self-signed certificate",
        "x509:",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn push_retryable(err: &WebPushError) -> bool {
    match err {
        WebPushError::Status(se) => se.retryable(),
        WebPushError::Io(io_err) => {
            if let Some(tls_err) = io_err
                .get_ref()
                .and_then(|e| e.downcast_ref::<rustls::Error>())
                && matches!(
                    tls_err,
                    rustls::Error::InvalidCertificate(_)
                        | rustls::Error::InvalidCertRevocationList(_)
                        | rustls::Error::UnsupportedNameType
                )
            {
                return false;
            }
            !is_tls_cert_error_message(&io_err.to_string())
        }
        WebPushError::Transport(msg) => !is_tls_cert_error_message(msg),
        _ => false,
    }
}

// --- Image validation & confined asset storage (extras.go + assets.go subset) ---

/// Maximum concurrent full image decodes (matches `maxConcurrentImageDecodes` in `assets.go`).
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;

struct ImageDecodeSlots {
    in_use: Mutex<usize>,
    cvar: Condvar,
}

struct ImageDecodeGuard {
    slots: &'static ImageDecodeSlots,
}

impl ImageDecodeGuard {
    fn acquire() -> Self {
        static SLOTS: OnceLock<ImageDecodeSlots> = OnceLock::new();
        let slots = SLOTS.get_or_init(|| ImageDecodeSlots {
            in_use: Mutex::new(0),
            cvar: Condvar::new(),
        });
        let mut count = slots.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while *count >= MAX_CONCURRENT_IMAGE_DECODES {
            count = slots.cvar.wait(count).unwrap_or_else(|e| e.into_inner());
        }
        *count += 1;
        Self { slots }
    }
}

impl Drop for ImageDecodeGuard {
    fn drop(&mut self) {
        let mut count = self.slots.in_use.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        self.slots.cvar.notify_one();
    }
}

/// Decoded and validated image metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedImage {
    pub raw: Vec<u8>,
    pub extension: &'static str,
    pub content_type: &'static str,
}

/// Validates a base64-encoded avatar, channel icon, or server branding image
/// (`decodeImage` in `extras.go`).
pub fn decode_image(data_base64: &str) -> Result<ValidatedImage, &'static str> {
    let max_encoded = MAX_IMAGE_BYTES.div_ceil(3) * 4;
    if data_base64.len() > max_encoded {
        return Err("image too large (max 256 KiB)");
    }
    let raw = STANDARD
        .decode(data_base64)
        .map_err(|_| "invalid base64 data")?;
    if raw.is_empty() {
        return Err("empty image data");
    }
    if raw.len() > MAX_IMAGE_BYTES {
        return Err("image too large (max 256 KiB)");
    }
    inspect_image(&raw)
}

async fn decode_image_async(data_base64: String) -> Result<ValidatedImage, &'static str> {
    tokio::task::spawn_blocking(move || decode_image(&data_base64))
        .await
        .map_err(|_| "unsupported image type (want png, jpeg, gif, or webp)")?
}

fn inspect_image(raw: &[u8]) -> Result<ValidatedImage, &'static str> {
    let fmt = image::guess_format(raw)
        .map_err(|_| "unsupported image type (want png, jpeg, gif, or webp)")?;
    let (extension, content_type) = match fmt {
        ImageFormat::Png => (".png", "image/png"),
        ImageFormat::Jpeg => (".jpg", "image/jpeg"),
        ImageFormat::Gif => (".gif", "image/gif"),
        ImageFormat::WebP => (".webp", "image/webp"),
        _ => return Err("unsupported image type (want png, jpeg, gif, or webp)"),
    };
    let reader = image::ImageReader::with_format(std::io::Cursor::new(raw), fmt);
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| "unsupported image type (want png, jpeg, gif, or webp)")?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIMENSION
        || h > MAX_IMAGE_DIMENSION
        || u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS
    {
        return Err("unsupported image type (want png, jpeg, gif, or webp)");
    }
    // Bounded full decode guarded by a 4-slot concurrency gate (assets.go:1024-1046)
    // so truncated, corrupt, or polyglot payloads are rejected.
    let _slot = ImageDecodeGuard::acquire();
    let mut full_reader = image::ImageReader::with_format(std::io::Cursor::new(raw), fmt);
    let mut limits = ImageLimits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(64 * 1024 * 1024);
    full_reader.limits(limits);
    full_reader
        .decode()
        .map_err(|_| "unsupported image type (want png, jpeg, gif, or webp)")?;
    Ok(ValidatedImage {
        raw: raw.to_vec(),
        extension,
        content_type,
    })
}

fn avatar_asset_base(unique_id: &str) -> String {
    hex::encode(Sha256::digest(unique_id.as_bytes()))
}

fn safe_component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains(['/', '\\', '\0'])
        && s != "."
        && s != ".."
        && Path::new(s)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

const IMAGE_EXTS: [(&str, &str); 4] = [
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
];

fn asset_dir_path(root: &str, subdir: &str) -> Result<PathBuf, &'static str> {
    if root.trim().is_empty() {
        return Err("asset root is empty");
    }
    let mut p = PathBuf::from(root);
    if !subdir.is_empty() {
        if !safe_component(subdir) {
            return Err("unsafe asset directory");
        }
        p.push(subdir);
    }
    Ok(p)
}

fn reject_if_symlink(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symlink not permitted in asset path",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn ensure_asset_dir(root: &str, subdir: &str) -> std::io::Result<PathBuf> {
    let dir = asset_dir_path(root, subdir)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let root_path = Path::new(root);
    reject_if_symlink(root_path)?;
    #[cfg(unix)]
    {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(root_path)?;
        let _ = fs::set_permissions(root_path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(root_path)?;
    }
    reject_if_symlink(root_path)?;
    if !subdir.is_empty() {
        reject_if_symlink(&dir)?;
        #[cfg(unix)]
        {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir)?;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(&dir)?;
        }
        reject_if_symlink(&dir)?;
    }
    Ok(dir)
}

fn write_asset_image(
    root: &str,
    subdir: &str,
    base: &str,
    ext: &str,
    raw: &[u8],
) -> Result<bool, std::io::Error> {
    if !safe_component(base) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsafe asset name",
        ));
    }
    let dir = ensure_asset_dir(root, subdir)?;

    // Reject symlinks on target and sibling extensions.
    let target = dir.join(format!("{base}{ext}"));
    reject_if_symlink(&target)?;
    if let Ok(meta) = fs::symlink_metadata(&target)
        && !meta.file_type().is_file()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "asset target is not a regular file",
        ));
    }
    if let Ok(existing) = fs::read(&target)
        && existing == raw
    {
        for (other_ext, _) in IMAGE_EXTS {
            if other_ext != ext {
                let other = dir.join(format!("{base}{other_ext}"));
                if reject_if_symlink(&other).is_ok() {
                    let _ = fs::remove_file(&other);
                }
            }
        }
        return Ok(false);
    }

    let mut rand_suffix = [0u8; 8];
    getrandom::fill(&mut rand_suffix)
        .map_err(|e| std::io::Error::other(format!("generating asset temp suffix: {e}")))?;
    let tmp = dir.join(format!(".{base}.{}.tmp", hex::encode(rand_suffix)));
    reject_if_symlink(&tmp)?;
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        f.write_all(raw)?;
        f.sync_all()?;
    }
    if let Err(err) = reject_if_symlink(&target).and_then(|()| fs::rename(&tmp, &target)) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    for (other_ext, _) in IMAGE_EXTS {
        if other_ext != ext {
            let other = dir.join(format!("{base}{other_ext}"));
            if reject_if_symlink(&other).is_ok() {
                let _ = fs::remove_file(&other);
            }
        }
    }
    Ok(true)
}

fn read_asset_image(
    root: &str,
    subdir: &str,
    base: &str,
) -> Result<ValidatedImage, std::io::Error> {
    if !safe_component(base) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsafe asset name",
        ));
    }
    let root_path = Path::new(root);
    reject_if_symlink(root_path)?;
    let dir = asset_dir_path(root, subdir)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    reject_if_symlink(&dir)?;
    for (ext, ct) in IMAGE_EXTS {
        let path = dir.join(format!("{base}{ext}"));
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "symlink or non-regular file in asset path",
            ));
        }
        if meta.len() > MAX_IMAGE_BYTES as u64 {
            continue;
        }
        match fs::read(&path) {
            Ok(raw) if raw.len() <= MAX_IMAGE_BYTES => {
                if inspect_image(&raw).is_ok() {
                    return Ok(ValidatedImage {
                        raw,
                        extension: ext,
                        content_type: ct,
                    });
                }
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "asset not found",
    ))
}

async fn write_asset_image_async(
    root: String,
    subdir: &'static str,
    base: String,
    ext: &'static str,
    raw: Vec<u8>,
) -> Result<bool, std::io::Error> {
    tokio::task::spawn_blocking(move || write_asset_image(&root, subdir, &base, ext, &raw))
        .await
        .map_err(|e| std::io::Error::other(format!("asset write task failed: {e}")))?
}

async fn read_asset_image_async(
    root: String,
    subdir: &'static str,
    base: String,
) -> Result<ValidatedImage, std::io::Error> {
    tokio::task::spawn_blocking(move || read_asset_image(&root, subdir, &base))
        .await
        .map_err(|e| std::io::Error::other(format!("asset read task failed: {e}")))?
}

async fn remove_asset_image_async(
    root: String,
    subdir: &'static str,
    base: String,
    ext: &'static str,
) {
    let _ = tokio::task::spawn_blocking(move || {
        if !safe_component(&base) {
            return;
        }
        if let Ok(dir) = asset_dir_path(&root, subdir)
            && reject_if_symlink(Path::new(&root)).is_ok()
            && reject_if_symlink(&dir).is_ok()
        {
            let target = dir.join(format!("{base}{ext}"));
            if reject_if_symlink(&target).is_ok() {
                let _ = fs::remove_file(&target);
            }
        }
    })
    .await;
}

fn asset_reply(raw: &[u8], req: AssetChunkRequest) -> Option<(String, AssetChunk)> {
    if !req.chunked {
        return Some((STANDARD.encode(raw), AssetChunk::default()));
    }
    let total = raw.len() as i64;
    if req.offset < 0 || (req.offset > 0 && req.offset >= total) {
        return None;
    }
    let start = req.offset as usize;
    let end = (start + ASSET_CHUNK_SIZE).min(raw.len());
    let sha = if start == 0 {
        hex::encode(Sha256::digest(raw))
    } else {
        String::new()
    };
    Some((
        STANDARD.encode(&raw[start..end]),
        AssetChunk {
            offset: req.offset,
            total,
            sha256: sha,
        },
    ))
}

/// Reports whether `c` is a Unicode combining mark (Mn/Mc/Me common blocks)
/// matching Go's `unicode.IsMark`.
fn is_unicode_mark(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

fn is_mention_token_char(c: char) -> bool {
    c == '_' || c == '-' || c.is_alphanumeric() || is_unicode_mark(c)
}

/// Checks whether a lowercase body mentions `@nickname` on a Unicode word
/// boundary (matching Go `mentionsNickname` in `chatx.go:849-876`).
fn mentions_nickname(lower_body: &str, nickname: &str) -> bool {
    let needle = nickname.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let pattern = format!("@{needle}");
    let mut rest = lower_body;
    while let Some(idx) = rest.find(&pattern) {
        let before_ok = rest[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_mention_token_char(c));
        let after = &rest[idx + pattern.len()..];
        let after_ok = after
            .chars()
            .next()
            .is_none_or(|c| !is_mention_token_char(c));
        if before_ok && after_ok {
            return true;
        }
        // `@` is 1 ASCII byte, so `idx + 1` is always a valid UTF-8 boundary.
        rest = &rest[idx + 1..];
    }
    false
}

struct UserSlotGuard<'a> {
    push: &'a PushState,
    principal: String,
}

impl Drop for UserSlotGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.push.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = st.user_sem.get_mut(&self.principal) {
            entry.refs = entry.refs.saturating_sub(1);
            if entry.refs == 0 {
                st.user_sem.remove(&self.principal);
            }
        }
    }
}

impl TcpServer {
    /// Reports whether any desktop session of `principal` reported input
    /// recently (`desktopActive` in `push.go`).
    #[must_use]
    pub fn desktop_active(&self, principal: &str, now: Instant) -> bool {
        for c in self.sessions_of(principal) {
            if c.is_web_transport() {
                continue;
            }
            if let Some(at) = c.last_input_at()
                && now.saturating_duration_since(at) < PUSH_DESKTOP_ACTIVE_WINDOW
            {
                return true;
            }
        }
        false
    }

    /// Lists web devices of `principal` currently in the foreground.
    #[must_use]
    pub fn foreground_web_devices(&self, principal: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        for c in self.sessions_of(principal) {
            if !c.is_web_transport() {
                continue;
            }
            let id = c.current_device_id();
            if !id.is_empty() && !c.web_hidden() {
                out.insert(id);
            }
        }
        out
    }

    /// Notifies `principal`'s web devices about an incoming direct message.
    pub fn push_direct(&self, sender: &Client, to_unique_id: &str) {
        if to_unique_id.is_empty() || to_unique_id == sender.unique_id() {
            return;
        }
        self.push_notify(
            to_unique_id.to_string(),
            PushNotice {
                kind: PUSH_KIND_DM.to_string(),
                tag: format!("{READ_SCOPE_DM}:{}", sender.unique_id()),
                from: sender.nickname(),
                ..Default::default()
            },
        );
    }

    /// Notifies `principal`'s web devices in the background (`pushNotify`).
    pub fn push_notify(&self, principal: String, notice: PushNotice) {
        if self.deps.push_store.is_none()
            || self.deps.push_sender.is_none()
            || principal.is_empty()
            || principal.starts_with("guest:")
        {
            return;
        }
        let Some(weak) = self.weak_self() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let Some(srv) = weak.upgrade() else {
                return;
            };
            srv.push_notify_now(&principal, notice).await;
        });
    }

    /// Runs push dispatch directly (useful in tests for deterministic awaiting).
    pub async fn push_notify_now(&self, principal: &str, notice: PushNotice) {
        let (Some(store), Some(_sender)) = (
            self.deps.push_store.as_ref(),
            self.deps.push_sender.as_ref(),
        ) else {
            return;
        };
        if principal.is_empty() || principal.starts_with("guest:") {
            return;
        }
        let subs =
            match tokio::time::timeout(PUSH_SEND_DEADLINE, store.push_subscriptions(principal))
                .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "loading push subscriptions failed");
                    return;
                }
                Err(_) => return,
            };
        if subs.is_empty() {
            return;
        }
        let foreground = self.foreground_web_devices(principal);
        let delay = notice.kind != PUSH_KIND_CALL && self.desktop_active(principal, Instant::now());
        let now = SystemTime::now();
        for sub in subs {
            if self.is_stopping() {
                return;
            }
            if foreground.contains(&sub.device_id) || push_filtered(&sub.filters, &notice, now) {
                continue;
            }
            if delay && !sub.always_notify {
                self.schedule_push(sub, notice.clone());
                continue;
            }
            self.deliver_push(sub, notice.clone()).await;
        }
    }

    fn schedule_push(&self, sub: PushSubscription, notice: PushNotice) {
        let key = PushKey {
            principal: sub.principal.clone(),
            device: sub.device_id.clone(),
            tag: notice.tag.clone(),
        };
        let mut state = self.push.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = state.pending.get_mut(&key) {
            p.sub = sub;
            p.notice = notice;
            return;
        }
        let Some(weak) = self.weak_self() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let delay = state.desktop_delay;
        let generation = state.next_gen;
        state.next_gen += 1;
        let key_clone = key.clone();
        let handle = rt.spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(srv) = weak.upgrade() else {
                return;
            };
            let removed = {
                let mut st = srv.push.inner.lock().unwrap_or_else(|e| e.into_inner());
                if st
                    .pending
                    .get(&key_clone)
                    .is_some_and(|p| p.generation == generation)
                {
                    st.pending.remove(&key_clone)
                } else {
                    None
                }
            };
            if let Some(p) = removed {
                srv.deliver_push(p.sub, p.notice).await;
            }
        });
        state.pending.insert(
            key,
            PendingPush {
                generation,
                handle,
                sub,
                notice,
            },
        );
    }

    /// Delivers one Web Push notification with concurrency limits, re-checking
    /// bans and filters, and retrying temporary 429/5xx/transport errors.
    pub async fn deliver_push(&self, mut sub: PushSubscription, notice: PushNotice) {
        let (Some(store), Some(sender)) = (
            self.deps.push_store.as_ref(),
            self.deps.push_sender.as_ref(),
        ) else {
            return;
        };
        let deadline = Instant::now() + PUSH_SEND_DEADLINE;
        if let Some(auth_backend) = self.deps.auth.as_ref() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return;
            }
            match tokio::time::timeout(rem, auth_backend.lookup_active_ban(&sub.principal, ""))
                .await
            {
                Ok(Ok(None)) => {}
                Ok(Ok(Some(_))) | Ok(Err(_)) | Err(_) => return,
            }
        }
        let rem_init = deadline.saturating_duration_since(Instant::now());
        if rem_init.is_zero() {
            return;
        }
        let current = match tokio::time::timeout(
            rem_init,
            store.push_subscription_for_device(&sub.principal, &sub.device_id),
        )
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(_)) | Err(_) => return,
        };
        if push_filtered(&current.filters, &notice, SystemTime::now()) {
            return;
        }
        sub = current;

        let retry_delays = self
            .push
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retry_delays
            .clone();

        let mut last_err: Option<WebPushError> = None;
        let mut attempt = 0usize;
        let send_outcome: Result<(), Option<WebPushError>> = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.is_stopping() {
                break Err(last_err);
            }
            let principal_key = sub.principal.clone();
            let user_sem = {
                let mut st = self.push.inner.lock().unwrap_or_else(|e| e.into_inner());
                let entry = st
                    .user_sem
                    .entry(principal_key.clone())
                    .or_insert_with(|| UserSlots {
                        sem: Arc::new(Semaphore::new(PUSH_PER_USER)),
                        refs: 0,
                    });
                entry.refs += 1;
                Arc::clone(&entry.sem)
            };
            // Declared before permits so LIFO drop order releases permits first,
            // then decrements `refs` even if this future is cancelled mid-await.
            let _user_slot_guard = UserSlotGuard {
                push: &self.push,
                principal: principal_key,
            };

            let user_permit =
                tokio::time::timeout(remaining, user_sem.clone().acquire_owned()).await;
            let Ok(Ok(_user_permit)) = user_permit else {
                break Err(last_err);
            };
            let rem2 = deadline.saturating_duration_since(Instant::now());
            if rem2.is_zero() {
                break Err(last_err);
            }
            let global_permit =
                tokio::time::timeout(rem2, self.push.global_sem.clone().acquire_owned()).await;
            let Ok(Ok(_global_permit)) = global_permit else {
                break Err(last_err);
            };

            let rem_db = deadline.saturating_duration_since(Instant::now());
            if rem_db.is_zero() {
                break Err(last_err.or(Some(WebPushError::Transport("timeout".into()))));
            }
            let fresh = match tokio::time::timeout(
                rem_db,
                store.push_subscription_for_device(&sub.principal, &sub.device_id),
            )
            .await
            {
                Ok(Ok(f)) => f,
                Ok(Err(_)) => break Err(None),
                Err(_) => break Err(last_err.or(Some(WebPushError::Transport("timeout".into())))),
            };
            if push_filtered(&fresh.filters, &notice, SystemTime::now()) {
                break Err(None);
            }
            sub = fresh;
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_secs() as i64;
            let payload = PushPayload {
                to: &sub.principal,
                kind: &notice.kind,
                tag: &notice.tag,
                from: if sub.hide_details { "" } else { &notice.from },
                place: if sub.hide_details { "" } else { &notice.place },
                video: notice.video,
                at: now_unix,
            };
            let Ok(body) = serde_json::to_vec(&payload) else {
                break Err(None);
            };
            let (ttl, urgency) = match notice.kind.as_str() {
                PUSH_KIND_CALL => (PUSH_CALL_TTL, Some(WebPushUrgency::High)),
                PUSH_KIND_CLEAR => (Duration::from_secs(3600), Some(WebPushUrgency::Normal)),
                _ => (PUSH_MESSAGE_TTL, Some(WebPushUrgency::Normal)),
            };
            let wp_sub = WebPushSubscription {
                endpoint: sub.endpoint.clone(),
                p256dh: sub.p256dh.clone(),
                auth: sub.auth.clone(),
            };
            let wp_msg = WebPushMessage {
                payload: body,
                ttl,
                urgency,
                topic: push_topic(&sub.auth, &notice.tag),
            };
            let rem3 = deadline.saturating_duration_since(Instant::now());
            let res = tokio::time::timeout(rem3, sender.send(&wp_sub, &wp_msg)).await;
            drop(_global_permit);
            drop(_user_permit);
            drop(_user_slot_guard);

            let err = match res {
                Ok(Ok(())) => break Ok(()),
                Ok(Err(e)) => e,
                Err(_) => break Err(last_err.or(Some(WebPushError::Transport("timeout".into())))),
            };
            if attempt >= retry_delays.len() || !push_retryable(&err) {
                break Err(Some(err));
            }
            let mut delay = retry_delays[attempt];
            if let WebPushError::Status(ref se) = err
                && !se.retry_after.is_zero()
            {
                delay = se.retry_after;
            }
            if deadline.saturating_duration_since(Instant::now()) < delay {
                break Err(Some(err));
            }
            last_err = Some(err);
            attempt += 1;
            self.metrics_sink().inc_push_delivery("retry");
            let mut stop_rx = self.stop_tx.subscribe();
            tokio::select! {
                _ = stop_rx.wait_for(|&s| s) => break Err(None),
                _ = tokio::time::sleep(delay) => {}
            }
        };

        match send_outcome {
            Ok(()) => {
                self.metrics_sink().inc_push_delivery("ok");
                let _ = tokio::time::timeout(
                    PUSH_RECORD_TIMEOUT,
                    store.record_push_result(&sub.endpoint, true, PUSH_MAX_FAILURES),
                )
                .await;
                let key = PushKey {
                    principal: sub.principal.clone(),
                    device: sub.device_id.clone(),
                    tag: notice.tag.clone(),
                };
                let now = Instant::now();
                let mut st = self.push.inner.lock().unwrap_or_else(|e| e.into_inner());
                if notice.kind == PUSH_KIND_CLEAR {
                    st.shown.remove(&key);
                    return;
                }
                st.shown.insert(key, now);
                if now.saturating_duration_since(st.last_sweep) > Duration::from_secs(600) {
                    st.last_sweep = now;
                    st.shown.retain(|_, &mut at| {
                        now.saturating_duration_since(at) <= PUSH_SHOWN_MEMORY
                    });
                }
            }
            Err(None) => {}
            Err(Some(WebPushError::Gone)) => {
                self.metrics_sink().inc_push_delivery("gone");
                if let Ok(Err(_)) = tokio::time::timeout(
                    PUSH_RECORD_TIMEOUT,
                    store.delete_push_endpoint(&sub.endpoint),
                )
                .await
                {
                    tracing::warn!(
                        error_kind = "store",
                        "dropping expired push subscription failed"
                    );
                }
            }
            Err(Some(err)) => {
                self.metrics_sink().inc_push_delivery("failed");
                match &err {
                    WebPushError::Status(se) => tracing::info!(
                        error_kind = "provider_status",
                        http_status = se.status,
                        device_id = %sub.device_id,
                        "push delivery failed"
                    ),
                    _ => tracing::info!(
                        error_kind = "transport",
                        device_id = %sub.device_id,
                        "push delivery failed"
                    ),
                }
                if let Ok(Err(_)) = tokio::time::timeout(
                    PUSH_RECORD_TIMEOUT,
                    store.record_push_result(&sub.endpoint, false, PUSH_MAX_FAILURES),
                )
                .await
                {
                    tracing::warn!(error_kind = "store", "recording push failure failed");
                }
            }
        }
    }

    /// Cancels pending delayed pushes for `tag` and dispatches silent clear
    /// pushes to non-Apple devices that already received `tag` (`pushClear`).
    pub fn push_clear(&self, principal: &str, tag: &str, skip_device: &str) {
        if self.deps.push_store.is_none() || self.deps.push_sender.is_none() || principal.is_empty()
        {
            return;
        }
        let shown = {
            let mut st = self.push.inner.lock().unwrap_or_else(|e| e.into_inner());
            let cancel_keys: Vec<PushKey> = st
                .pending
                .keys()
                .filter(|k| k.principal == principal && k.tag == tag)
                .cloned()
                .collect();
            for k in cancel_keys {
                if let Some(p) = st.pending.remove(&k) {
                    p.handle.abort();
                }
            }
            st.shown
                .keys()
                .any(|k| k.principal == principal && k.tag == tag && k.device != skip_device)
        };
        if !shown {
            return;
        }
        let Some(weak) = self.weak_self() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let principal = principal.to_owned();
        let tag = tag.to_owned();
        let skip = skip_device.to_owned();
        handle.spawn(async move {
            let Some(srv) = weak.upgrade() else {
                return;
            };
            let Some(store) = srv.deps.push_store.as_ref() else {
                return;
            };
            let Ok(subs) = store.push_subscriptions(&principal).await else {
                return;
            };
            for sub in subs {
                if srv.is_stopping() {
                    return;
                }
                let key = PushKey {
                    principal: principal.clone(),
                    device: sub.device_id.clone(),
                    tag: tag.clone(),
                };
                let was_shown = srv
                    .push
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .shown
                    .contains_key(&key);
                if was_shown && sub.device_id != skip && !silent_push_revokes(&sub.endpoint) {
                    srv.deliver_push(
                        sub,
                        PushNotice {
                            kind: PUSH_KIND_CLEAR.to_string(),
                            tag: tag.clone(),
                            ..Default::default()
                        },
                    )
                    .await;
                }
            }
        });
    }

    /// Synchronizes a conversation read marker across sibling devices and
    /// clears pending/shown push notifications (`syncRead`).
    pub fn sync_read(&self, client: &Client, marker: ReadMarker) {
        let principal = client.unique_id();
        self.push_clear(&principal, &read_tag(&marker), &client.current_device_id());
        let event = DeviceEvent {
            event: DEVICE_EVENT_READ.to_string(),
            read: Some(marker),
            ..Default::default()
        };
        let self_id = client.id();
        for c in self.sessions_of(&principal) {
            if c.id() != self_id {
                self.send_device_event_async(c, event.clone(), "read sync delivery failed");
            }
        }
    }

    /// Dispatches `push_config`, `push_subscribe`, `push_unsubscribe`,
    /// `push_preferences`, `activity`, and `read` device actions (`handlePushRequest`).
    pub(crate) async fn handle_push_request(
        &self,
        client: &Client,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let principal = client.unique_id();
        match req.action.as_str() {
            DEVICE_ACTION_ACTIVITY => {
                if client.is_web_transport() {
                    client.set_web_hidden(!req.active);
                } else if req.active {
                    client.note_desktop_input(Instant::now());
                }
                return Ok(());
            }
            DEVICE_ACTION_READ => {
                if let Some(marker) = req.read {
                    self.sync_read(client, marker);
                }
                return Ok(());
            }
            _ => {}
        }

        let device_id = client.current_device_id();
        if !client.is_web_transport() || device_id.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "notifications are for linked phones",
                )
                .await;
        }
        let (Some(store), Some(sender)) = (
            self.deps.push_store.as_ref(),
            self.deps.push_sender.as_ref(),
        ) else {
            return self
                .write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        preferences: Some(PushPreferences::default()),
                        ..Default::default()
                    },
                )
                .await;
        };

        match req.action.as_str() {
            DEVICE_ACTION_PUSH_SUBSCRIBE => {
                let Some(sub_keys) = req.subscription.as_ref() else {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "invalid push subscription",
                        )
                        .await;
                };
                let (Ok(p256dh), Ok(auth)) = (
                    decode_b64url(&sub_keys.p256dh),
                    decode_b64url(&sub_keys.auth),
                ) else {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "invalid push subscription",
                        )
                        .await;
                };
                let wp_sub = WebPushSubscription {
                    endpoint: sub_keys.endpoint.clone(),
                    p256dh: p256dh.clone(),
                    auth: auth.clone(),
                };
                if wp_sub.validate().is_err() {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "invalid push subscription",
                        )
                        .await;
                }
                let now_ts = time::OffsetDateTime::now_utc();
                let mut record = PushSubscription {
                    device_id: device_id.clone(),
                    principal: principal.clone(),
                    endpoint: wp_sub.endpoint,
                    p256dh,
                    auth,
                    hide_details: false,
                    always_notify: false,
                    filters: Vec::new(),
                    failures: 0,
                    created_at: now_ts,
                    updated_at: now_ts,
                };
                if let Some(prefs) = req.preferences.as_ref() {
                    record.hide_details = prefs.hide_details;
                    record.always_notify = prefs.always_notify;
                } else if let Ok(current) = store
                    .push_subscription_for_device(&principal, &device_id)
                    .await
                {
                    record.hide_details = current.hide_details;
                    record.always_notify = current.always_notify;
                }
                if let Err(err) = store.save_push_subscription(&record).await {
                    return self.device_failure(client, origin, &err).await;
                }
                if let Some(filters) = req.preferences.as_ref().and_then(|p| p.filters.as_ref()) {
                    let mut raw = Vec::new();
                    if let Err(e) = filters.wire_encode(&mut raw) {
                        return self
                            .device_failure(client, origin, &BackendError::Internal(e))
                            .await;
                    }
                    if let Err(err) = store.set_push_filters(&principal, &device_id, &raw).await
                        && !matches!(err, BackendError::DeviceNotFound)
                    {
                        return self.device_failure(client, origin, &err).await;
                    }
                }
            }
            DEVICE_ACTION_PUSH_UNSUBSCRIBE => {
                if let Err(err) = store.delete_push_subscription(&principal, &device_id).await {
                    return self.device_failure(client, origin, &err).await;
                }
            }
            DEVICE_ACTION_PUSH_PREFERENCES => {
                if let Some(prefs) = req.preferences.as_ref() {
                    if let Err(err) = store
                        .set_push_preferences(
                            &principal,
                            &device_id,
                            prefs.hide_details,
                            prefs.always_notify,
                        )
                        .await
                        && !matches!(err, BackendError::DeviceNotFound)
                    {
                        return self.device_failure(client, origin, &err).await;
                    }
                    if let Some(filters) = prefs.filters.as_ref() {
                        let mut raw = Vec::new();
                        if let Err(e) = filters.wire_encode(&mut raw) {
                            return self
                                .device_failure(client, origin, &BackendError::Internal(e))
                                .await;
                        }
                        if let Err(err) = store.set_push_filters(&principal, &device_id, &raw).await
                            && !matches!(err, BackendError::DeviceNotFound)
                        {
                            return self.device_failure(client, origin, &err).await;
                        }
                    }
                }
            }
            _ => {}
        }

        let current_prefs = match store
            .push_subscription_for_device(&principal, &device_id)
            .await
        {
            Ok(sub) => {
                let mut filters = PushFilters::default();
                if !sub.filters.is_empty() {
                    let _ = filters.wire_decode(&sub.filters);
                }
                PushPreferences {
                    subscribed: true,
                    hide_details: sub.hide_details,
                    always_notify: sub.always_notify,
                    filters: Some(filters),
                }
            }
            Err(BackendError::DeviceNotFound) => PushPreferences::default(),
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: req.action,
                vapid_public_key: sender.public_key(),
                preferences: Some(current_prefs),
                ..Default::default()
            },
        )
        .await
    }

    /// Notifies mentioned members' web devices (`pushMentions` in `push.go`).
    pub async fn push_mentions(
        &self,
        sender: &Client,
        channel_id: i64,
        body: &str,
        mentioned: &[String],
    ) {
        let Some(store) = self.deps.push_store.as_ref() else {
            return;
        };
        // This runs for every channel message; most mention nobody.
        if self.deps.push_sender.is_none() || (mentioned.is_empty() && !body.contains('@')) {
            return;
        }
        let mut targets: HashSet<String> = HashSet::new();
        let accounts = store.push_accounts().await.ok().unwrap_or_default();
        let account_user_ids: HashMap<&str, i64> = accounts
            .iter()
            .map(|a| (a.principal.as_str(), a.user_id))
            .collect();

        // The caller holds a policy lease, so no change can be running.
        let evaluator = if self.deps.authority.is_some() {
            match self.role_evaluator() {
                Ok(eval) => Some(eval),
                Err(_) if channel_id > 0 => return,
                Err(_) => None,
            }
        } else {
            None
        };

        for uid in mentioned {
            if let Some(eval) = evaluator.as_ref()
                && channel_id > 0
            {
                let mut user_id = account_user_ids.get(uid.as_str()).copied().unwrap_or(0);
                if user_id <= 0
                    && let Some(session) = self.client_by_unique_id(uid)
                {
                    user_id = session.user_id();
                }
                if user_id <= 0
                    && let Some(auth_backend) = self.deps.auth.as_ref()
                    && let Ok(user) = auth_backend.lookup_user(uid).await
                {
                    user_id = user.id;
                }
                if user_id <= 0
                    || !eval
                        .evaluate(user_id, channel_id, &Capability::VIEW_CHANNEL)
                        .allowed
                {
                    continue;
                }
            }
            targets.insert(uid.clone());
        }

        if body.contains('@') {
            let lower = body.to_lowercase();
            let candidates: Vec<_> = accounts
                .into_iter()
                .filter(|a| {
                    !targets.contains(&a.principal) && mentions_nickname(&lower, &a.nickname)
                })
                .collect();
            if !candidates.is_empty() {
                if let Some(eval) = evaluator.as_ref() {
                    for account in candidates {
                        if account.user_id > 0
                            && eval
                                .evaluate(account.user_id, channel_id, &Capability::VIEW_CHANNEL)
                                .allowed
                        {
                            targets.insert(account.principal);
                        }
                    }
                } else if self.deps.authority.is_none() {
                    for account in candidates {
                        if account.user_id > 0 {
                            targets.insert(account.principal);
                        }
                    }
                }
            }
        }
        targets.remove(&sender.unique_id());
        let place = self
            .deps
            .state
            .as_ref()
            .filter(|_| channel_id != 0)
            .and_then(|sm| sm.get_channel(channel_id))
            .map(|c| c.name)
            .unwrap_or_default();
        let tag = format!("{READ_SCOPE_CHANNEL}:{channel_id}");
        for uid in targets.into_iter().take(MAX_MENTION_PUSHES) {
            self.push_notify(
                uid,
                PushNotice {
                    kind: PUSH_KIND_MENTION.to_string(),
                    tag: tag.clone(),
                    from: sender.nickname(),
                    place: place.clone(),
                    video: false,
                },
            );
        }
    }

    // --- Extras handlers (extras.go) ---

    fn file_root(&self) -> String {
        self.cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_root
            .clone()
    }

    async fn acknowledge_asset(
        &self,
        client: &Client,
        ack_requested: bool,
        operation: MessageType,
        name: &str,
        new_name: &str,
    ) -> Result<(), DispatchError> {
        if !ack_requested {
            return Ok(());
        }
        self.write_committed_reply(
            client,
            MSG_ASSET_MUTATION_SAVED,
            &AssetMutationSaved {
                operation,
                client_id: client.id(),
                name: name.to_string(),
                new_name: new_name.to_string(),
            },
        )
        .await
    }

    /// Handles `MsgAvatarSet` (`handleAvatarSet` in `extras.go`).
    pub async fn handle_avatar_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<AvatarSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed avatar_set: {err}"),
                    )
                    .await;
            }
        };
        let _action = if self.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) = self.require_role_access(client, 0, &Capability::UPLOAD_AVATAR) {
                drop(guard);
                return self.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        if client.user_id() == 0 {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "guests cannot upload avatars",
                )
                .await;
        }
        let root = self.file_root();
        let base = avatar_asset_base(&client.unique_id());
        let img = if msg.data_base64.is_empty() && !msg.sha256.is_empty() {
            match read_asset_image_async(root.clone(), "avatars", base.clone()).await {
                Ok(cached) if hex::encode(Sha256::digest(&cached.raw)) == msg.sha256 => cached,
                Ok(_) => {
                    return self
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "avatar not cached")
                        .await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return self
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "avatar not cached")
                        .await;
                }
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "reading avatar failed",
                        )
                        .await;
                }
            }
        } else {
            match decode_image_async(msg.data_base64).await {
                Ok(v) => v,
                Err(err) => {
                    return self
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, err)
                        .await;
                }
            }
        };
        let changed =
            match write_asset_image_async(root, "avatars", base, img.extension, img.raw).await {
                Ok(c) => c,
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "storing avatar failed",
                        )
                        .await;
                }
            };
        if changed {
            self.broadcast_event(
                EVENT_AVATAR_CHANGED,
                &UserEvent {
                    client_id: client.id(),
                    unique_id: client.unique_id(),
                    ..Default::default()
                },
            );
        }
        self.acknowledge_asset(client, msg.ack_requested, MSG_AVATAR_SET, "", "")
            .await
    }

    /// Handles `MsgAvatarGet` (`handleAvatarGet` + `roleAvatarGet` in `extras.go`).
    pub async fn handle_avatar_get(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<AvatarGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed avatar_get: {err}"),
                    )
                    .await;
            }
        };
        if self.deps.authority.is_some() {
            let visible = {
                let _meta = self.role_metadata_mu.lock().await;
                let eval = match self.require_role_session(client) {
                    Ok(e) => e,
                    Err(err) => {
                        drop(_meta);
                        return self.send_role_error(client, origin, err).await;
                    }
                };
                if msg.unique_id == client.unique_id() {
                    Some(true)
                } else if let Some(sm) = self.deps.state.as_ref() {
                    let can_see_hidden = eval
                        .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed;
                    let mut found = false;
                    for sid in self.session_ids_by_unique_id(&msg.unique_id) {
                        if let Some(member) = sm.get_client(&sid)
                            && eval
                                .evaluate(
                                    client.user_id(),
                                    member.channel_id,
                                    &Capability::VIEW_CHANNEL,
                                )
                                .allowed
                            && (!sm.presence_hidden(&member) || can_see_hidden)
                        {
                            found = true;
                            break;
                        }
                    }
                    Some(found)
                } else {
                    None
                }
            };
            match visible {
                None => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "state backend unavailable",
                        )
                        .await;
                }
                Some(false) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_NOT_FOUND,
                            "no avatar for this user",
                        )
                        .await;
                }
                Some(true) => {}
            }
        }

        let root = self.file_root();
        let base = avatar_asset_base(&msg.unique_id);
        let (raw, content_type) = match read_asset_image_async(root, "avatars", base).await {
            Ok(img) => (img.raw, img.content_type),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match noxa_defaultavatars::get(&msg.unique_id) {
                    Some(bytes) => (bytes.to_vec(), "image/webp"),
                    None => {
                        return self
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_NOT_FOUND,
                                "no avatar for this user",
                            )
                            .await;
                    }
                }
            }
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "no avatar for this user",
                    )
                    .await;
            }
        };
        let Some((data_base64, chunk)) = asset_reply(&raw, msg.chunk) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "avatar offset out of range",
                )
                .await;
        };
        self.write_message(
            client,
            MSG_AVATAR_DATA,
            &AvatarData {
                unique_id: msg.unique_id,
                data_base64,
                content_type: content_type.to_string(),
                chunk,
            },
        )
        .await
    }

    /// Handles `MsgChannelIconSet` (`handleChannelIconSet`).
    pub async fn handle_channel_icon_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelIconSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed channel_icon_set: {err}"),
                    )
                    .await;
            }
        };
        self.set_channel_icon(client, origin, msg, false).await
    }

    /// Handles `MsgRoleChannelIconSet` (`handleRoleChannelIconSet`).
    pub async fn handle_role_channel_icon_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelIconSet>(Some(frame)) {
            Ok(m)
                if m.channel_id >= 1
                    && m.copy_from_channel_id >= 0
                    && (m.copy_from_channel_id == 0 || m.data_base64.is_empty()) =>
            {
                m
            }
            _ => {
                return self
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid request")
                    .await;
            }
        };
        if self.deps.authority.is_none() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "authorization service unavailable",
                )
                .await;
        }
        self.set_channel_icon(client, origin, msg, true).await
    }

    async fn set_channel_icon(
        &self,
        client: &Client,
        origin: MessageType,
        msg: ChannelIconSet,
        acknowledge: bool,
    ) -> Result<(), DispatchError> {
        let _action = if self.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) =
                self.require_role_access(client, msg.channel_id, &Capability::MANAGE_CHANNELS)
            {
                drop(guard);
                return self.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        if sm.get_channel(msg.channel_id).is_none() {
            return self
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                .await;
        }
        let root = self.file_root();
        let img = if msg.copy_from_channel_id != 0 && msg.data_base64.is_empty() {
            if self.deps.authority.is_some()
                && let Err(err) = self.require_role_access(
                    client,
                    msg.copy_from_channel_id,
                    &Capability::VIEW_CHANNEL,
                )
            {
                return self.send_role_error(client, origin, err).await;
            }
            if sm.get_channel(msg.copy_from_channel_id).is_none() {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "source channel not found",
                    )
                    .await;
            }
            match read_asset_image_async(
                root.clone(),
                "icons",
                msg.copy_from_channel_id.to_string(),
            )
            .await
            {
                Ok(v) => v,
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_NOT_FOUND,
                            "source channel has no icon",
                        )
                        .await;
                }
            }
        } else {
            match decode_image_async(msg.data_base64).await {
                Ok(v) => v,
                Err(err) => {
                    return self
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, err)
                        .await;
                }
            }
        };
        let name = msg.channel_id.to_string();
        let ext = img.extension;
        if write_asset_image_async(root.clone(), "icons", name.clone(), ext, img.raw)
            .await
            .is_err()
        {
            return self
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "storing icon failed")
                .await;
        }
        let mark_res = if let Some(channels) = self.deps.channels.as_ref() {
            let sm_arc = Arc::clone(sm);
            let ch_id = msg.channel_id;
            channels
                .with_channel_lifecycle(
                    ch_id,
                    Box::new(move || {
                        if sm_arc.set_channel_has_icon(ch_id, true) {
                            Ok(())
                        } else {
                            Err(BackendError::NotFound)
                        }
                    }),
                )
                .await
        } else if sm.set_channel_has_icon(msg.channel_id, true) {
            Ok(())
        } else {
            Err(BackendError::NotFound)
        };
        if let Err(err) = mark_res {
            // Channel was concurrently deleted: remove the orphan file.
            remove_asset_image_async(root, "icons", name, ext).await;
            return match err {
                BackendError::NotFound => {
                    self.send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                        .await
                }
                _ => {
                    self.send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "storing icon failed")
                        .await
                }
            };
        }
        self.broadcast_event(
            EVENT_CHANNEL_ICON_CHANGED,
            &serde_json::json!({ "channel_id": msg.channel_id }),
        );
        if let Some(audit) = self.deps.audit.as_ref() {
            audit
                .audit_scoped(
                    &client.unique_id(),
                    "channel_icon_set",
                    &name,
                    "",
                    &[msg.channel_id],
                )
                .await;
        }
        if acknowledge {
            return self
                .write_committed_reply(
                    client,
                    MSG_ROLE_CHANNEL_ICON_SAVED,
                    &RoleChannelIconSaved {
                        channel_id: msg.channel_id,
                    },
                )
                .await;
        }
        Ok(())
    }

    /// Handles `MsgChannelIconGet` (`handleChannelIconGet`).
    pub async fn handle_channel_icon_get(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelIconGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed channel_icon_get: {err}"),
                    )
                    .await;
            }
        };
        let _action = if self.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) =
                self.require_role_access(client, msg.channel_id, &Capability::VIEW_CHANNEL)
            {
                drop(guard);
                return self.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        let has_icon = sm.get_channel(msg.channel_id).is_some_and(|c| c.has_icon);
        if has_icon
            && let Ok(img) =
                read_asset_image_async(self.file_root(), "icons", msg.channel_id.to_string()).await
        {
            return self
                .write_message(
                    client,
                    MSG_CHANNEL_ICON_DATA,
                    &ChannelIconData {
                        channel_id: msg.channel_id,
                        data_base64: STANDARD.encode(&img.raw),
                        content_type: img.content_type.to_string(),
                    },
                )
                .await;
        }
        self.write_message(
            client,
            MSG_CHANNEL_ICON_DATA,
            &ChannelIconData {
                channel_id: msg.channel_id,
                ..Default::default()
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn store_branding(
        &self,
        client: &Client,
        origin: MessageType,
        base: &str,
        data_base64: &str,
        action: &str,
        ack_requested: bool,
        operation: MessageType,
    ) -> Result<(), DispatchError> {
        let _action = if self.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) = self.require_role_access(client, 0, &Capability::MANAGE_SERVER) {
                drop(guard);
                return self.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        let img = match decode_image_async(data_base64.to_owned()).await {
            Ok(v) => v,
            Err(err) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, err)
                    .await;
            }
        };
        if write_asset_image_async(
            self.file_root(),
            "",
            base.to_owned(),
            img.extension,
            img.raw,
        )
        .await
        .is_err()
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "branding write failed",
                )
                .await;
        }
        self.audit(&client.unique_id(), action, "", img.extension)
            .await;
        if base == "server_banner" {
            self.broadcast_event(
                EVENT_SERVER_BANNER_CHANGED,
                &serde_json::json!({ "by": client.unique_id() }),
            );
        }
        self.acknowledge_asset(client, ack_requested, operation, "", "")
            .await
    }

    /// Handles `MsgServerBannerSet`.
    pub async fn handle_server_banner_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerBannerSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed server_banner_set: {err}"),
                    )
                    .await;
            }
        };
        self.store_branding(
            client,
            origin,
            "server_banner",
            &msg.data_base64,
            "server_banner_set",
            msg.ack_requested,
            MSG_SERVER_BANNER_SET,
        )
        .await
    }

    /// Handles `MsgServerBannerGet`.
    pub async fn handle_server_banner_get(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if let Err(err) = decode::<ServerBannerGet>(Some(frame)) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed server_banner_get: {err}"),
                )
                .await;
        }
        let resp =
            match read_asset_image_async(self.file_root(), "", "server_banner".to_owned()).await {
                Ok(img) => ServerBannerData {
                    data_base64: STANDARD.encode(&img.raw),
                    content_type: img.content_type.to_string(),
                },
                Err(_) => ServerBannerData::default(),
            };
        self.write_message(client, MSG_SERVER_BANNER_DAT, &resp)
            .await
    }

    /// Handles `MsgServerIconSet`.
    pub async fn handle_server_icon_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerIconSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed server_icon_set: {err}"),
                    )
                    .await;
            }
        };
        self.store_branding(
            client,
            origin,
            "server_icon",
            &msg.data_base64,
            "server_icon_set",
            msg.ack_requested,
            MSG_SERVER_ICON_SET,
        )
        .await
    }

    /// Handles `MsgServerIconGet`.
    pub async fn handle_server_icon_get(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerIconGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed server_icon_get: {err}"),
                    )
                    .await;
            }
        };
        let Ok(img) = read_asset_image_async(self.file_root(), "", "server_icon".to_owned()).await
        else {
            return self
                .write_message(client, MSG_SERVER_ICON_DATA, &ServerIconData::default())
                .await;
        };
        let Some((data_base64, chunk)) = asset_reply(&img.raw, msg.chunk) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "server icon offset out of range",
                )
                .await;
        };
        self.write_message(
            client,
            MSG_SERVER_ICON_DATA,
            &ServerIconData {
                data_base64,
                content_type: img.content_type.to_string(),
                chunk,
            },
        )
        .await
    }

    /// Handles `MsgClientInfoQuery` (`handleClientInfoQuery` + `roleClientInfo`).
    pub async fn handle_client_info_query(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ClientInfoQuery>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed client_info_query: {err}"),
                    )
                    .await;
            }
        };
        let _meta = self.role_metadata_mu.lock().await;
        let eval = if self.deps.authority.is_some() {
            match self.require_role_session(client) {
                Ok(e) => Some(e),
                Err(err) => {
                    drop(_meta);
                    return self.send_role_error(client, origin, err).await;
                }
            }
        } else {
            None
        };
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "client not found")
                .await;
        };
        let Some(target) = self.client_by_id(&msg.client_id) else {
            return self
                .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "client not found")
                .await;
        };
        if !target.is_authed() {
            return self
                .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "client not found")
                .await;
        }
        let Some(member) = sm.get_client(&msg.client_id) else {
            return self
                .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "client not found")
                .await;
        };
        let is_self = msg.client_id == client.id();
        let show_stats = is_self
            || eval.as_ref().is_none_or(|e| {
                e.evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed
            });
        if !is_self
            && let Some(e) = eval.as_ref()
            && (!e
                .evaluate(
                    client.user_id(),
                    member.channel_id,
                    &Capability::VIEW_CHANNEL,
                )
                .allowed
                || (sm.presence_hidden(&member)
                    && member.unique_id != client.unique_id()
                    && !show_stats))
        {
            return self
                .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "client not found")
                .await;
        }

        let st = target.stats();
        let mut resp = ClientInfoResponse {
            client_version: target.client_version(),
            client_id: member.client_id,
            unique_id: member.unique_id,
            nickname: member.nickname,
            channel_id: member.channel_id,
            ping_ms: if st.rtt_known {
                st.rtt_ns / 1_000_000
            } else {
                -1
            },
            ..Default::default()
        };
        if show_stats {
            if let Some(connected) = member.connected_at {
                resp.connected_at = connected
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or(Duration::ZERO)
                    .as_secs() as i64;
            }
            if !member.is_speaking
                && let Some(idle_since) = member.last_spoke_at.or(member.connected_at)
                && let Ok(elapsed) = SystemTime::now().duration_since(idle_since)
            {
                resp.idle_seconds = elapsed.as_secs() as i64;
            }
            resp.bytes_in = st.bytes_in;
            resp.bytes_out = st.bytes_out;
            resp.transport = target.transport_label().to_string();
        }
        let show_addr = is_self
            || eval.as_ref().is_some_and(|e| {
                e.evaluate(client.user_id(), 0, &Capability::VIEW_REMOTE_ADDRESSES)
                    .allowed
            });
        if show_addr && let Ok(addr) = target.remote_addr().parse::<SocketAddr>() {
            resp.ip = addr.ip().to_string();
            resp.port = i64::from(addr.port());
        }
        self.write_metadata_reply(client, MSG_CLIENT_INFO_RESPONSE, &resp)
            .await
    }

    /// Handles `MsgComplaint` (`handleComplaint` in `extras.go`).
    pub async fn handle_complaint(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            return self.send_role_error(client, origin, err).await;
        }
        let msg = match decode::<Complaint>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed complaint: {err}"),
                    )
                    .await;
            }
        };
        if client.user_id() == 0 {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "guests cannot file complaints",
                )
                .await;
        }
        let (Some(complaints), Some(auth_backend)) =
            (self.deps.complaints.as_ref(), self.deps.auth.as_ref())
        else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "complaint backend unavailable",
                )
                .await;
        };
        if msg.reason.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "reason must not be empty",
                )
                .await;
        }
        if msg.reason.len() > MAX_COMPLAINT_REASON_BYTES
            || msg.target_unique_id.len() > MAX_UNIQUE_ID_BYTES
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "complaint reason too long",
                )
                .await;
        }
        if auth_backend
            .lookup_user(&msg.target_unique_id)
            .await
            .is_err()
        {
            return self
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "target user not found")
                .await;
        }
        match complaints
            .add_complaint(&client.unique_id(), &msg.target_unique_id, &msg.reason)
            .await
        {
            Ok(()) => Ok(()),
            Err(BackendError::ComplaintLimit) => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "too many open complaints",
                )
                .await
            }
            Err(_) => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "filing complaint failed",
                )
                .await
            }
        }
    }

    async fn resolve_nickname(
        &self,
        unique_id: &str,
        cache: &mut HashMap<String, String>,
    ) -> String {
        if unique_id.is_empty() {
            return String::new();
        }
        if let Some(n) = cache.get(unique_id) {
            return n.clone();
        }
        let mut nick = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client_by_unique_id(unique_id))
            .map(|c| c.nickname)
            .unwrap_or_default();
        if nick.is_empty()
            && let Some(auth_backend) = self.deps.auth.as_ref()
            && let Ok(u) = auth_backend.lookup_user(unique_id).await
        {
            nick = u.nickname;
        }
        cache.insert(unique_id.to_owned(), nick.clone());
        nick
    }

    async fn complaints_response(&self) -> Result<Complaints, BackendError> {
        let Some(complaints) = self.deps.complaints.as_ref() else {
            return Err(BackendError::Unavailable(
                "complaint backend unavailable".into(),
            ));
        };
        let rows = complaints.list_complaints().await?;
        let mut cache = HashMap::new();
        let mut entries = Vec::with_capacity(rows.len());
        for c in rows {
            let target_nickname = self.resolve_nickname(&c.target, &mut cache).await;
            let from_nickname = self.resolve_nickname(&c.reporter, &mut cache).await;
            entries.push(ComplaintEntry {
                target_unique_id: c.target,
                target_nickname,
                from_unique_id: c.reporter,
                from_nickname,
                reason: c.reason,
                created_at: c.created_at.unix_timestamp(),
            });
        }
        Ok(Complaints { entries })
    }

    /// Handles `MsgComplaintList` (`handleComplaintList`).
    pub async fn handle_complaint_list(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if let Err(err) = decode::<ComplaintList>(Some(frame)) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed complaint_list: {err}"),
                )
                .await;
        }
        let _action = if self.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) = self.require_role_access(client, 0, &Capability::BAN_MEMBERS) {
                drop(guard);
                return self.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        if self.deps.complaints.is_none() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "complaint backend unavailable",
                )
                .await;
        }
        let resp = match self.complaints_response().await {
            Ok(r) => r,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "complaint list failed",
                    )
                    .await;
            }
        };
        self.write_message(client, MSG_COMPLAINTS, &resp).await
    }

    /// Handles `MsgComplaintClear` (`handleComplaintClear`).
    pub async fn handle_complaint_clear(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ComplaintClear>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed complaint_clear: {err}"),
                    )
                    .await;
            }
        };
        let _action = if self.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) = self.require_role_access(client, 0, &Capability::BAN_MEMBERS) {
                drop(guard);
                return self.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        let Some(complaints) = self.deps.complaints.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "complaint backend unavailable",
                )
                .await;
        };
        if msg.target_unique_id.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "target_unique_id must not be empty",
                )
                .await;
        }
        let deleted = match complaints
            .delete_complaints_against(&msg.target_unique_id, &msg.from_unique_id)
            .await
        {
            Ok(n) => n,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "complaint clear failed",
                    )
                    .await;
            }
        };
        if deleted == 0 {
            return self
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "no matching complaint")
                .await;
        }
        let detail = if msg.from_unique_id.is_empty() {
            format!("count={deleted}")
        } else {
            format!("from={} count={deleted}", msg.from_unique_id)
        };
        self.audit(
            &client.unique_id(),
            "complaint_clear",
            &msg.target_unique_id,
            &detail,
        )
        .await;
        let resp = match self.complaints_response().await {
            Ok(r) => r,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "complaint list failed",
                    )
                    .await;
            }
        };
        self.write_message(client, MSG_COMPLAINTS, &resp).await
    }

    /// Handles `MsgScreenShare` (`handleScreenShare` + `roleScreenShare`).
    pub async fn handle_screen_share(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ScreenShare>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed screen_share: {err}"),
                    )
                    .await;
            }
        };
        let (Some(sm), Some(bc)) = (self.deps.state.as_ref(), self.deps.broadcast.as_ref()) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        // Lock order: role_metadata_mu -> client.role_action_mu (matching on_disconnect
        // and Go's withRoleChannelLease in role_media_controls.go:39-57).
        let _meta = if self.deps.authority.is_some() {
            Some(self.role_metadata_mu.lock().await)
        } else {
            None
        };
        let _action = if self.deps.authority.is_some() {
            Some(client.lock_role_action().await)
        } else {
            None
        };
        let eval = if self.deps.authority.is_some() {
            match self.require_role_session(client) {
                Ok(e) => {
                    if client.rules_blocked() {
                        drop(_action);
                        drop(_meta);
                        return self
                            .send_role_error(client, origin, AuthzError::RoleForbidden)
                            .await;
                    }
                    Some(e)
                }
                Err(err) => {
                    drop(_action);
                    drop(_meta);
                    return self.send_role_error(client, origin, err).await;
                }
            }
        } else {
            None
        };
        let channel_id = sm
            .get_client(&client.id())
            .map(|c| c.channel_id)
            .unwrap_or(0);
        if channel_id <= 0 {
            drop(_action);
            drop(_meta);
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "join a channel before sharing your screen",
                )
                .await;
        }
        if msg.active
            && let Some(e) = eval.as_ref()
            && !e
                .evaluate(client.user_id(), channel_id, &Capability::SHARE_SCREEN)
                .allowed
        {
            drop(_action);
            drop(_meta);
            return self
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        }
        sm.set_sharing(&client.id(), msg.active);
        #[derive(Serialize)]
        struct ScreenShareEvent {
            client_id: String,
            channel_id: i64,
            active: bool,
            #[serde(skip_serializing_if = "is_zero_i64")]
            max_height: i64,
        }
        fn is_zero_i64(v: &i64) -> bool {
            *v == 0
        }
        let payload = match event_envelope(
            EVENT_SCREENSHARE_CHANGED,
            &ScreenShareEvent {
                client_id: client.id(),
                channel_id,
                active: msg.active,
                max_height: msg.max_height,
            },
        ) {
            Ok(p) => p,
            Err(e) => {
                drop(_action);
                drop(_meta);
                return Err(DispatchError::Protocol(e.to_string()));
            }
        };
        bc.broadcast_to_channel(channel_id, &payload);
        // Drop global role_metadata_mu before the 5-second committed ack write.
        drop(_meta);
        if msg.ack_requested {
            self.write_committed_reply(
                client,
                MSG_MEDIA_CONTROL_SAVED,
                &MediaControlSaved {
                    operation: origin,
                    active: msg.active,
                    max_height: msg.max_height,
                    ..Default::default()
                },
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_retryable_rejects_tls_certificate_errors() {
        assert!(!push_retryable(&WebPushError::Transport(
            "TLS handshake: invalid peer certificate: UnknownIssuer".to_string()
        )));
        assert!(!push_retryable(&WebPushError::Transport(
            "TLS handshake: invalid peer certificate: NotValidForName".to_string()
        )));
        assert!(!push_retryable(&WebPushError::Transport(
            "proxy TLS handshake: certificate expired".to_string()
        )));
        assert!(!push_retryable(&WebPushError::Io(std::io::Error::other(
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)
        ))));
        assert!(push_retryable(&WebPushError::Transport(
            "connection reset by peer".to_string()
        )));
    }

    #[test]
    fn mentions_nickname_unicode_boundaries_and_case_folding() {
        assert!(mentions_nickname("hello @ärger!", "Ärger"));
        assert!(mentions_nickname("привет @иван.", "Иван"));
        assert!(mentions_nickname("😀@alice", "alice"));
        assert!(mentions_nickname("@@alice", "alice"));
        assert!(!mentions_nickname("hello @bob_1", "bob"));
        assert!(!mentions_nickname("hello @bob-2", "bob"));
        assert!(!mentions_nickname("foo_@alice", "alice"));
        assert!(!mentions_nickname("hi @cafe\u{0301}!", "cafe"));
        assert!(!mentions_nickname("email user@alice.com", "alice"));
    }

    #[test]
    fn decode_image_rejects_corrupt_truncated_png() {
        // Valid 1x1 PNG header + IHDR chunk (so into_dimensions() succeeds),
        // followed by corrupt IDAT data so full decode must reject it.
        let mut corrupt_png = Vec::new();
        corrupt_png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        // IHDR: length=13, type=IHDR, 1x1, 8-bit RGB
        corrupt_png.extend_from_slice(&13u32.to_be_bytes());
        corrupt_png.extend_from_slice(b"IHDR");
        corrupt_png.extend_from_slice(&1u32.to_be_bytes());
        corrupt_png.extend_from_slice(&1u32.to_be_bytes());
        corrupt_png.extend_from_slice(&[8, 2, 0, 0, 0]);
        corrupt_png.extend_from_slice(&[0x90, 0x77, 0x53, 0xde]); // valid CRC for 1x1 RGB IHDR
        // Corrupt IDAT chunk
        corrupt_png.extend_from_slice(&4u32.to_be_bytes());
        corrupt_png.extend_from_slice(b"IDAT");
        corrupt_png.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        corrupt_png.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        let b64 = STANDARD.encode(&corrupt_png);
        assert!(
            decode_image(&b64).is_err(),
            "corrupt PNG payload must fail full decode"
        );
    }

    #[cfg(unix)]
    #[test]
    fn asset_storage_rejects_symlinks_and_enforces_unix_modes() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base_dir = std::env::temp_dir().join(format!(
            "noxa-asset-sec-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base_dir.join("root");
        let outside = base_dir.join("outside.png");
        fs::create_dir_all(&root).unwrap();
        let mut png = Vec::new();
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        fs::write(&outside, &png).unwrap();

        // Normal write sets 0700 dir and 0600 file.
        let changed =
            write_asset_image(root.to_str().unwrap(), "icons", "42", ".png", &png).unwrap();
        assert!(changed);
        let dir_mode = fs::metadata(root.join("icons"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(root.join("icons").join("42.png"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        // Symlinked target file must be rejected for both read and write.
        let sym_target = root.join("icons").join("99.png");
        symlink(&outside, &sym_target).unwrap();
        assert!(read_asset_image(root.to_str().unwrap(), "icons", "99").is_err());
        assert!(write_asset_image(root.to_str().unwrap(), "icons", "99", ".png", &png).is_err());

        // Symlinked subdir must be rejected.
        let sym_dir = root.join("avatars");
        symlink(&base_dir, &sym_dir).unwrap();
        assert!(write_asset_image(root.to_str().unwrap(), "avatars", "aa", ".png", &png).is_err());
        assert!(read_asset_image(root.to_str().unwrap(), "avatars", "aa").is_err());

        let _ = fs::remove_dir_all(&base_dir);
    }

    #[tokio::test]
    async fn user_slot_guard_releases_refcount_on_future_cancellation() {
        let push = PushState::new();
        {
            let mut st = push.inner.lock().unwrap();
            st.user_sem.insert(
                "alice".to_string(),
                UserSlots {
                    sem: Arc::new(Semaphore::new(PUSH_PER_USER)),
                    refs: 1,
                },
            );
        }
        let guard = UserSlotGuard {
            push: &push,
            principal: "alice".to_string(),
        };
        drop(guard);
        assert!(
            push.inner.lock().unwrap().user_sem.is_empty(),
            "UserSlotGuard drop must clean up zero-ref user_sem entries"
        );
    }
}
