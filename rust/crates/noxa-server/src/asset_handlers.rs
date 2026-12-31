//! Confined filesystem asset storage, static image validation, bounded
//! concurrent decoding, atomic temp-file replacement with rollback, chunked
//! asset replies, asset mutation acknowledgements, and avatar / channel-icon /
//! server-branding control handlers (port of `internal/server/assets.go`,
//! `internal/server/asset_ack.go`, `internal/server/asset_chunks.go`,
//! `internal/server/role_assets.go`, and asset handlers in
//! `internal/server/extras.go`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Cursor, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
use image::{ImageFormat, ImageReader, Limits};
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_netproto::{
    ASSET_CHUNK_SIZE, AssetChunk, AssetChunkRequest, AssetMutationSaved, AvatarData, AvatarGet,
    AvatarSet, ChannelIconData, ChannelIconGet, ChannelIconSet, Frame, MSG_ASSET_MUTATION_SAVED,
    MSG_AVATAR_DATA, MSG_AVATAR_SET, MSG_CHANNEL_ICON_DATA, MSG_ROLE_CHANNEL_ICON_SAVED,
    MSG_SERVER_BANNER_DAT, MSG_SERVER_BANNER_SET, MSG_SERVER_ICON_DATA, MSG_SERVER_ICON_SET,
    MessageType, RoleChannelIconSaved, ServerBannerData, ServerBannerGet, ServerBannerSet,
    ServerIconData, ServerIconGet, ServerIconSet, decode,
};
#[cfg(windows)]
use same_file::Handle;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::avatar_cache::{
    AVATAR_PREVIOUS_DIR, AVATAR_PREVIOUS_TTL, AvatarChunkCache, AvatarChunkEntry, avatar_sum,
    decode_avatar_image, validate_image_for_directory, webp_bitstream_dimensions,
};
use crate::content_store::{ContentStoreError, EmojiAssetInfo, EmojiAssetStore};
use crate::deps::BackendError;
use crate::files_assets_ext::FilesAssetsExtension;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, TcpServer, UserEvent,
};
use crate::shield::audit_with_detail;

/// Directory permissions on Unix (`0o700`).
pub const ASSET_DIR_MODE: u32 = 0o700;

/// File permissions on Unix (`0o600`).
pub const ASSET_FILE_MODE: u32 = 0o600;

/// Maximum decoded image size (256 KiB).
pub const MAX_ASSET_IMAGE_BYTES: usize = 256 * 1024;

/// Maximum image width or height (4096 px).
pub const MAX_ASSET_IMAGE_DIMENSION: u32 = 4096;

/// Maximum decoded pixel area (4 megapixels).
pub const MAX_ASSET_IMAGE_PIXELS: u64 = 4 * 1024 * 1024;

/// Maximum concurrent full image decodes across the process.
pub const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;

/// Maximum entries in per-root validated-asset metadata cache.
pub const MAX_ASSET_VALIDATION_ENTRIES: usize = 8192;

/// Broadcast event type when a user changes their avatar.
pub const EVENT_AVATAR_CHANGED: &str = "avatar_changed";

/// Broadcast event type when a channel icon changes.
pub const EVENT_CHANNEL_ICON_CHANGED: &str = "channel_icon_changed";

/// Broadcast event type when the server banner changes.
pub const EVENT_SERVER_BANNER_CHANGED: &str = "server_banner_changed";

const STATIC_PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Async semaphore bounding concurrent image decoding tasks without blocking
/// the Tokio executor.
pub static ASSET_IMAGE_DECODE_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_IMAGE_DECODES);

/// Blocking semaphore used inside `spawn_blocking` / synchronous helpers so
/// direct storage scans also respect `MAX_CONCURRENT_IMAGE_DECODES`.
pub struct DecodeSlots {
    state: Mutex<usize>,
    cvar: Condvar,
    cap: usize,
}

impl DecodeSlots {
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(0),
            cvar: Condvar::new(),
            cap: cap.max(1),
        }
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn run<T, F>(&self, decode: F) -> T
    where
        F: FnOnce() -> T,
    {
        let mut active = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= self.cap {
            active = self.cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        drop(active);

        struct SlotRelease<'a>(&'a DecodeSlots);
        impl Drop for SlotRelease<'_> {
            fn drop(&mut self) {
                let mut active = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                *active = active.saturating_sub(1);
                self.0.cvar.notify_one();
            }
        }
        let _guard = SlotRelease(self);
        decode()
    }
}

static SYNC_DECODE_SLOTS: OnceLock<DecodeSlots> = OnceLock::new();

fn default_decode_slots() -> &'static DecodeSlots {
    SYNC_DECODE_SLOTS.get_or_init(|| DecodeSlots::new(MAX_CONCURRENT_IMAGE_DECODES))
}

/// Runs `decode` while holding one of the process-wide synchronous decode slots.
pub fn with_asset_image_decode_slot<T, F>(decode: F) -> T
where
    F: FnOnce() -> T,
{
    default_decode_slots().run(decode)
}

/// Structured asset storage & validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetError {
    NotFound,
    AlreadyExists,
    Unsafe(String),
    Invalid(String),
    Io(String),
}

impl fmt::Display for AssetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("asset not found"),
            Self::AlreadyExists => f.write_str("asset already exists"),
            Self::Unsafe(m) => write!(f, "unsafe asset path: {m}"),
            Self::Invalid(m) | Self::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for AssetError {}

impl From<io::Error> for AssetError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            _ => Self::Io(err.to_string()),
        }
    }
}

impl From<AssetError> for ContentStoreError {
    fn from(err: AssetError) -> Self {
        match err {
            AssetError::NotFound => Self::NotFound,
            AssetError::AlreadyExists => Self::AlreadyExists,
            AssetError::Unsafe(m) | AssetError::Invalid(m) => Self::Invalid(m),
            AssetError::Io(m) => Self::Unavailable(m),
        }
    }
}

/// Supported image format descriptor in canonical preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetImageFormat {
    pub content_type: &'static str,
    pub extension: &'static str,
    pub decoder_name: &'static str,
}

/// Canonical supported image formats in rank order (`.png`, `.jpg`, `.gif`, `.webp`).
pub const ASSET_IMAGE_FORMATS: [AssetImageFormat; 4] = [
    AssetImageFormat {
        content_type: "image/png",
        extension: ".png",
        decoder_name: "png",
    },
    AssetImageFormat {
        content_type: "image/jpeg",
        extension: ".jpg",
        decoder_name: "jpeg",
    },
    AssetImageFormat {
        content_type: "image/gif",
        extension: ".gif",
        decoder_name: "gif",
    },
    AssetImageFormat {
        content_type: "image/webp",
        extension: ".webp",
        decoder_name: "webp",
    },
];

/// Metadata of a stored asset image file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetImage {
    pub base: String,
    pub file_name: String,
    pub content_type: &'static str,
    pub extension: &'static str,
}

#[derive(Debug, Clone)]
struct AssetImageSnapshot {
    image: AssetImage,
    data: Vec<u8>,
}

/// Looks up an [`AssetImageFormat`] by canonical dot-prefixed extension.
#[must_use]
pub fn asset_format_for_extension(extension: &str) -> Option<AssetImageFormat> {
    ASSET_IMAGE_FORMATS
        .iter()
        .copied()
        .find(|f| f.extension == extension)
}

/// Looks up an [`AssetImageFormat`] by decoder name (`"png"`, `"jpeg"`, `"gif"`, `"webp"`).
#[must_use]
pub fn asset_format_for_decoder(decoder_name: &str) -> Option<AssetImageFormat> {
    ASSET_IMAGE_FORMATS
        .iter()
        .copied()
        .find(|f| f.decoder_name == decoder_name)
}

#[must_use]
fn asset_format_rank(extension: &str) -> usize {
    ASSET_IMAGE_FORMATS
        .iter()
        .position(|f| f.extension == extension)
        .unwrap_or(ASSET_IMAGE_FORMATS.len())
}

/// Deterministic cross-platform file basename for a user's avatar
/// (`avatarAssetBase` in `assets.go`).
#[must_use]
pub fn avatar_asset_base(unique_id: &str) -> String {
    let sum = Sha256::digest(unique_id.as_bytes());
    hex::encode(sum)
}

/// Reports whether POSIX `0o700`/`0o600` mode bits enforce access control on
/// this platform (`assetModesEnforceAccess` in `assets.go`).
#[must_use]
pub const fn asset_modes_enforce_access() -> bool {
    cfg!(not(windows))
}

/// Returns platform-specific security warnings operators should review at
/// startup (`AssetStorageSecurityWarnings` in `assets.go`).
#[must_use]
pub fn asset_storage_security_warnings() -> Vec<&'static str> {
    if cfg!(windows) {
        vec![
            "Windows os.Chmod does not restrict NTFS DACLs: provision FileRoot with a restricted inheritable ACL before serving untrusted assets",
            "Windows directory fsync is unavailable in this asset path: transaction recovery is best-effort across sudden power loss",
        ]
    } else {
        Vec::new()
    }
}

/// Validates a single local path component (`validateAssetComponent`).
pub fn validate_asset_component(label: &str, value: &str) -> Result<(), AssetError> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', '\0'])
        || Path::new(value).is_absolute()
    {
        return Err(AssetError::Unsafe(format!("invalid {label} {value:?}")));
    }
    let mut comps = Path::new(value).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(s)), None) if s.to_str() == Some(value) => Ok(()),
        _ => Err(AssetError::Unsafe(format!("invalid {label} {value:?}"))),
    }
}

/// Validates an asset subdirectory name (`""` or `"."` for root, or a single
/// safe path component).
pub fn validate_asset_dir(dir: &str) -> Result<(), AssetError> {
    if dir.is_empty() || dir == "." {
        return Ok(());
    }
    validate_asset_component("asset directory", dir)
}

/// Constructs a validated confined relative path for `(dir, base, extension)`.
pub fn asset_image_path(dir: &str, base: &str, extension: &str) -> Result<String, AssetError> {
    validate_asset_dir(dir)?;
    validate_asset_component("asset name", base)?;
    if asset_format_for_extension(extension).is_none() {
        return Err(AssetError::Unsafe(format!(
            "unsupported asset extension {extension:?}"
        )));
    }
    if dir.is_empty() || dir == "." {
        Ok(format!("{base}{extension}"))
    } else {
        Ok(format!("{dir}/{base}{extension}"))
    }
}

// --- Static Image Container Validation & Bounded Decoding ---

/// Skips GIF data sub-blocks starting at `position`, returning the offset
/// immediately following the `0x00` block terminator.
pub fn skip_gif_sub_blocks(raw: &[u8], mut position: usize) -> Result<usize, AssetError> {
    while position < raw.len() {
        let size = usize::from(raw[position]);
        position += 1;
        if size == 0 {
            return Ok(position);
        }
        if size > raw.len() - position {
            return Err(AssetError::Invalid("malformed GIF sub-block".to_string()));
        }
        position += size;
    }
    Err(AssetError::Invalid(
        "unterminated GIF sub-block".to_string(),
    ))
}

/// Rejects animated PNG, animated GIF, and animated WebP containers before any
/// full pixel decode allocates memory (`validateStaticImageContainer`).
pub fn validate_static_image_container(raw: &[u8]) -> Result<(), AssetError> {
    if raw.starts_with(&STATIC_PNG_SIGNATURE) {
        return validate_static_png(raw);
    }
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        return validate_static_gif(raw);
    }
    if raw.len() >= 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        return validate_static_webp(raw);
    }
    Ok(())
}

fn validate_static_png(raw: &[u8]) -> Result<(), AssetError> {
    if raw.len() < STATIC_PNG_SIGNATURE.len()
        || raw[..STATIC_PNG_SIGNATURE.len()] != STATIC_PNG_SIGNATURE
    {
        return Err(AssetError::Invalid("malformed PNG signature".to_string()));
    }
    let mut position = STATIC_PNG_SIGNATURE.len();
    while position < raw.len() {
        if raw.len() - position < 12 {
            return Err(AssetError::Invalid("malformed PNG chunk".to_string()));
        }
        let data_length = u32::from_be_bytes([
            raw[position],
            raw[position + 1],
            raw[position + 2],
            raw[position + 3],
        ]) as usize;
        if data_length > raw.len() - position - 12 {
            return Err(AssetError::Invalid(
                "malformed PNG chunk length".to_string(),
            ));
        }
        let chunk_end = position
            .checked_add(12)
            .and_then(|v| v.checked_add(data_length))
            .ok_or_else(|| AssetError::Invalid("malformed PNG chunk length".to_string()))?;
        let chunk_type = &raw[position + 4..position + 8];
        if matches!(chunk_type, b"acTL" | b"fcTL" | b"fdAT") {
            return Err(AssetError::Invalid(
                "animated PNG images are not supported".to_string(),
            ));
        }
        position = chunk_end;
        if chunk_type == b"IEND" {
            if data_length != 0 || position != raw.len() {
                return Err(AssetError::Invalid("malformed PNG IEND chunk".to_string()));
            }
            return Ok(());
        }
    }
    Err(AssetError::Invalid(
        "malformed PNG container without IEND".to_string(),
    ))
}

fn validate_static_gif(raw: &[u8]) -> Result<(), AssetError> {
    if raw.len() < 13 {
        return Err(AssetError::Invalid("malformed GIF container".to_string()));
    }
    let mut position = 13usize;
    if raw[10] & 0x80 != 0 {
        let color_table_bytes = 3usize << ((raw[10] & 0x07) + 1);
        if color_table_bytes > raw.len() - position {
            return Err(AssetError::Invalid(
                "malformed GIF global color table".to_string(),
            ));
        }
        position += color_table_bytes;
    }
    let mut frames = 0usize;
    while position < raw.len() {
        match raw[position] {
            0x3b => {
                if position != raw.len() - 1 {
                    return Err(AssetError::Invalid(
                        "malformed GIF trailing data".to_string(),
                    ));
                }
                return Ok(());
            }
            0x2c => {
                frames += 1;
                if frames > 1 {
                    return Err(AssetError::Invalid(
                        "animated GIF images are not supported".to_string(),
                    ));
                }
                if raw.len() - position < 10 {
                    return Err(AssetError::Invalid(
                        "malformed GIF image descriptor".to_string(),
                    ));
                }
                let packed = raw[position + 9];
                position += 10;
                if packed & 0x80 != 0 {
                    let color_table_bytes = 3usize << ((packed & 0x07) + 1);
                    if color_table_bytes > raw.len() - position {
                        return Err(AssetError::Invalid(
                            "malformed GIF local color table".to_string(),
                        ));
                    }
                    position += color_table_bytes;
                }
                if position >= raw.len() {
                    return Err(AssetError::Invalid("malformed GIF image data".to_string()));
                }
                position += 1; // LZW minimum code size
                position = skip_gif_sub_blocks(raw, position)?;
            }
            0x21 => {
                if raw.len() - position < 2 {
                    return Err(AssetError::Invalid("malformed GIF extension".to_string()));
                }
                position = skip_gif_sub_blocks(raw, position + 2)?;
            }
            _ => return Err(AssetError::Invalid("malformed GIF block".to_string())),
        }
    }
    Err(AssetError::Invalid(
        "malformed GIF without trailer".to_string(),
    ))
}

fn validate_static_webp(raw: &[u8]) -> Result<(), AssetError> {
    if raw.len() < 12 {
        return Err(AssetError::Invalid("malformed WebP container".to_string()));
    }
    let declared_size = u64::from(u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]))
        .checked_add(8)
        .ok_or_else(|| AssetError::Invalid("malformed WebP RIFF length".to_string()))?;
    if declared_size != raw.len() as u64 {
        return Err(AssetError::Invalid(
            "malformed WebP RIFF length".to_string(),
        ));
    }
    let mut vp8x_dims: Option<(u32, u32)> = None;
    let mut saw_image = false;
    let mut position = 12usize;
    while (position as u64) < declared_size {
        if raw.len() - position < 8 {
            return Err(AssetError::Invalid(
                "malformed WebP chunk header".to_string(),
            ));
        }
        let chunk_name = [
            raw[position],
            raw[position + 1],
            raw[position + 2],
            raw[position + 3],
        ];
        let chunk_size = u32::from_le_bytes([
            raw[position + 4],
            raw[position + 5],
            raw[position + 6],
            raw[position + 7],
        ]) as usize;
        let data_start = position + 8;
        let data_end = data_start
            .checked_add(chunk_size)
            .ok_or_else(|| AssetError::Invalid("malformed WebP chunk length".to_string()))?;
        if data_end > raw.len() {
            return Err(AssetError::Invalid(
                "malformed WebP chunk length".to_string(),
            ));
        }
        let chunk_data = &raw[data_start..data_end];
        match &chunk_name {
            b"ANIM" | b"ANMF" => {
                return Err(AssetError::Invalid(
                    "animated WebP images are not supported".to_string(),
                ));
            }
            b"VP8X" => {
                if vp8x_dims.is_some() || chunk_size != 10 {
                    return Err(AssetError::Invalid(
                        "malformed WebP extended header".to_string(),
                    ));
                }
                if chunk_data[0] & 0x02 != 0 {
                    return Err(AssetError::Invalid(
                        "animated WebP images are not supported".to_string(),
                    ));
                }
                let xw = (u32::from(chunk_data[4])
                    | (u32::from(chunk_data[5]) << 8)
                    | (u32::from(chunk_data[6]) << 16))
                    .saturating_add(1);
                let xh = (u32::from(chunk_data[7])
                    | (u32::from(chunk_data[8]) << 8)
                    | (u32::from(chunk_data[9]) << 16))
                    .saturating_add(1);
                if xw == 0
                    || xh == 0
                    || xw > MAX_ASSET_IMAGE_DIMENSION
                    || xh > MAX_ASSET_IMAGE_DIMENSION
                    || u64::from(xw).saturating_mul(u64::from(xh)) > MAX_ASSET_IMAGE_PIXELS
                {
                    return Err(AssetError::Invalid(format!(
                        "image dimensions {xw}x{xh} exceed the limit"
                    )));
                }
                vp8x_dims = Some((xw, xh));
            }
            b"VP8 " | b"VP8L" => {
                if saw_image {
                    return Err(AssetError::Invalid(
                        "duplicate WebP image chunk".to_string(),
                    ));
                }
                let (bw, bh) = webp_bitstream_dimensions(&chunk_name, chunk_data)?;
                if let Some((xw, xh)) = vp8x_dims
                    && (bw, bh) != (xw, xh)
                {
                    return Err(AssetError::Invalid(
                        "WebP bitstream dimensions disagree with VP8X header".to_string(),
                    ));
                }
                saw_image = true;
            }
            _ => {}
        }
        position = data_end
            .checked_add(chunk_size % 2)
            .ok_or_else(|| AssetError::Invalid("malformed WebP chunk padding".to_string()))?;
        if position > raw.len() {
            return Err(AssetError::Invalid(
                "malformed WebP chunk padding".to_string(),
            ));
        }
    }
    if !saw_image {
        return Err(AssetError::Invalid(
            "malformed WebP container without image chunk".to_string(),
        ));
    }
    Ok(())
}

/// Validates and fully decodes a static image under bounded concurrency
/// (`inspectAssetImage` in `assets.go`).
pub fn inspect_asset_image(raw: &[u8]) -> Result<AssetImageFormat, AssetError> {
    inspect_asset_image_with_slots(raw, default_decode_slots())
}

/// Like [`inspect_asset_image`], using a caller-provided [`DecodeSlots`]
/// (useful for deterministic concurrency tests).
pub fn inspect_asset_image_with_slots(
    raw: &[u8],
    slots: &DecodeSlots,
) -> Result<AssetImageFormat, AssetError> {
    if raw.is_empty() {
        return Err(AssetError::Invalid("empty image data".to_string()));
    }
    if raw.len() > MAX_ASSET_IMAGE_BYTES {
        return Err(AssetError::Invalid(format!(
            "image exceeds {MAX_ASSET_IMAGE_BYTES} bytes"
        )));
    }
    validate_static_image_container(raw)?;
    slots.run(|| {
        let guessed = image::guess_format(raw)
            .map_err(|e| AssetError::Invalid(format!("decoding image configuration: {e}")))?;
        let decoder_name = match guessed {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpeg",
            ImageFormat::Gif => "gif",
            ImageFormat::WebP => "webp",
            other => {
                return Err(AssetError::Invalid(format!(
                    "unsupported decoded image type {other:?}"
                )));
            }
        };
        let format = asset_format_for_decoder(decoder_name).ok_or_else(|| {
            AssetError::Invalid(format!("unsupported decoded image type {decoder_name:?}"))
        })?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_ASSET_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_ASSET_IMAGE_DIMENSION);
        limits.max_alloc = Some(64 * 1024 * 1024);

        let mut dim_reader = ImageReader::with_format(Cursor::new(raw), guessed);
        dim_reader.limits(limits.clone());
        let (w, h) = dim_reader
            .into_dimensions()
            .map_err(|e| AssetError::Invalid(format!("decoding image configuration: {e}")))?;
        if w == 0
            || h == 0
            || w > MAX_ASSET_IMAGE_DIMENSION
            || h > MAX_ASSET_IMAGE_DIMENSION
            || u64::from(w).saturating_mul(u64::from(h)) > MAX_ASSET_IMAGE_PIXELS
        {
            return Err(AssetError::Invalid(format!(
                "image dimensions {w}x{h} exceed the limit"
            )));
        }
        let mut decode_reader = ImageReader::with_format(Cursor::new(raw), guessed);
        decode_reader.limits(limits);
        let decoded = decode_reader
            .decode()
            .map_err(|e| AssetError::Invalid(format!("decoding image: {e}")))?;
        if decoded.width() != w || decoded.height() != h {
            return Err(AssetError::Invalid(
                "decoded image dimensions changed between validation passes".to_string(),
            ));
        }
        Ok(format)
    })
}

/// Validates that `raw` is a static image matching `expected_extension`
/// (`validateAssetImage` in `assets.go`).
pub fn validate_asset_image(raw: &[u8], expected_extension: &str) -> Result<(), AssetError> {
    let expected = asset_format_for_extension(expected_extension).ok_or_else(|| {
        AssetError::Invalid(format!(
            "unsupported image extension {expected_extension:?}"
        ))
    })?;
    let actual = inspect_asset_image(raw)?;
    if actual.extension != expected.extension {
        return Err(AssetError::Invalid(format!(
            "decoded {} image does not match {} extension",
            actual.decoder_name, expected.extension
        )));
    }
    Ok(())
}

/// Decodes and validates a base64-encoded static asset image (`decodeImage` in
/// `extras.go`).
pub fn decode_image(data_base64: &str) -> Result<(Vec<u8>, &'static str), AssetError> {
    let max_b64 = MAX_ASSET_IMAGE_BYTES.div_ceil(3) * 4;
    if data_base64.len() > max_b64 {
        return Err(AssetError::Invalid(
            "image too large (max 256 KiB)".to_string(),
        ));
    }
    let raw = BASE64_STANDARD
        .decode(data_base64)
        .map_err(|_| AssetError::Invalid("invalid base64 data".to_string()))?;
    if raw.is_empty() {
        return Err(AssetError::Invalid("empty image data".to_string()));
    }
    if raw.len() > MAX_ASSET_IMAGE_BYTES {
        return Err(AssetError::Invalid(
            "image too large (max 256 KiB)".to_string(),
        ));
    }
    let format = inspect_asset_image(&raw).map_err(|_| {
        AssetError::Invalid("unsupported image type (want png, jpeg, gif, or webp)".to_string())
    })?;
    Ok((raw, format.extension))
}

// --- Asset Chunking & Acknowledgement (asset_chunks.go & asset_ack.go) ---

/// Encodes `raw` whole or slices out the requested chunk (`assetReply` in
/// `asset_chunks.go`). Returns `None` if `req.offset` is out of range.
#[must_use]
pub fn asset_reply(raw: &[u8], req: AssetChunkRequest) -> Option<(String, AssetChunk)> {
    if !req.chunked || raw.is_empty() {
        return Some((BASE64_STANDARD.encode(raw), AssetChunk::default()));
    }
    if req.offset < 0 {
        return None;
    }
    let offset = usize::try_from(req.offset).ok()?;
    if offset >= raw.len() {
        return None;
    }
    let end = offset.saturating_add(ASSET_CHUNK_SIZE).min(raw.len());
    let total = i64::try_from(raw.len()).ok()?;
    Some((
        BASE64_STANDARD.encode(&raw[offset..end]),
        AssetChunk {
            offset: req.offset,
            total,
            sha256: avatar_sum(raw),
        },
    ))
}

/// Sends `MsgAssetMutationSaved` when `requested` is true (`acknowledgeAsset`
/// in `asset_ack.go`).
pub async fn acknowledge_asset(
    server: &TcpServer,
    client: &Client,
    requested: bool,
    operation: MessageType,
    name: &str,
    new_name: &str,
) -> Result<(), DispatchError> {
    if !requested {
        return Ok(());
    }
    server
        .write_committed_reply(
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

// --- Per-Root Lock Set & Validation Cache (assets.go) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentityKey {
    size: u64,
    mode: u32,
    mod_time_nanos: i128,
}

impl FileIdentityKey {
    fn from_meta(meta: &cap_std::fs::Metadata) -> Self {
        let mod_time_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        #[cfg(unix)]
        let mode = {
            use cap_std::fs::MetadataExt;
            meta.mode()
        };
        #[cfg(not(unix))]
        let mode = u32::from(meta.permissions().readonly());
        Self {
            size: meta.len(),
            mode,
            mod_time_nanos,
        }
    }
}

#[derive(Default)]
struct AssetValidationCache {
    entries: Mutex<HashMap<String, (FileIdentityKey, bool)>>,
}

impl AssetValidationCache {
    fn lookup(&self, rel: &str, id: FileIdentityKey) -> Option<bool> {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let (stored_id, valid) = map.get(rel)?;
        if *stored_id == id { Some(*valid) } else { None }
    }

    fn store(&self, rel: String, id: FileIdentityKey, valid: bool) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_ASSET_VALIDATION_ENTRIES {
            map.clear();
        }
        map.insert(rel, (id, valid));
    }
}

// Ref-counted reader-writer lock using `Mutex + Condvar` so RAII guards own
// `Arc<FairRwEntry>` with zero `unsafe` and strict ABA-safe eviction.
struct FairRwEntry {
    state: Mutex<FairRwState>,
    cvar: Condvar,
}

#[derive(Default)]
struct FairRwState {
    readers: usize,
    writer: bool,
    waiting_writers: usize,
    refs: usize,
}

#[derive(Default)]
struct FairLockTable {
    entries: Mutex<HashMap<String, Arc<FairRwEntry>>>,
}

struct FairLockGuard {
    table: Arc<FairLockTable>,
    key: String,
    entry: Arc<FairRwEntry>,
    write: bool,
}

impl Drop for FairLockGuard {
    fn drop(&mut self) {
        {
            let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.write {
                st.writer = false;
            } else {
                st.readers = st.readers.saturating_sub(1);
            }
            self.entry.cvar.notify_all();
        }
        let mut map = self.table.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.refs = st.refs.saturating_sub(1);
        if st.refs == 0
            && map
                .get(&self.key)
                .is_some_and(|e| Arc::ptr_eq(e, &self.entry))
        {
            map.remove(&self.key);
        }
    }
}

impl FairLockTable {
    fn lock(self: &Arc<Self>, key: &str, write: bool) -> FairLockGuard {
        let entry = {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry(key.to_string())
                .or_insert_with(|| {
                    Arc::new(FairRwEntry {
                        state: Mutex::new(FairRwState::default()),
                        cvar: Condvar::new(),
                    })
                })
                .clone();
            entry.state.lock().unwrap_or_else(|e| e.into_inner()).refs += 1;
            entry
        };

        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if write {
            st.waiting_writers += 1;
            while st.writer || st.readers > 0 {
                st = entry.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.waiting_writers = st.waiting_writers.saturating_sub(1);
            st.writer = true;
        } else {
            while st.writer || st.waiting_writers > 0 {
                st = entry.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.readers += 1;
        }
        drop(st);

        FairLockGuard {
            table: Arc::clone(self),
            key: key.to_string(),
            entry,
            write,
        }
    }

    fn waiters_for(&self, key: &str) -> usize {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.get(key).map_or(0, |e| {
            e.state.lock().unwrap_or_else(|x| x.into_inner()).refs
        })
    }
}

/// Drop guard holding a namespace lock and sorted per-base locks in strict
/// acquisition order.
pub struct AssetOperationGuard {
    _bases: Vec<FairLockGuard>,
    _namespace: FairLockGuard,
}

/// Drop guard holding an exclusive namespace lock.
pub struct NamespaceLockGuard {
    _namespace: FairLockGuard,
}

struct AssetLockSet {
    namespaces: Arc<FairLockTable>,
    bases: Arc<FairLockTable>,
    validated: AssetValidationCache,
}

impl Default for AssetLockSet {
    fn default() -> Self {
        Self {
            namespaces: Arc::new(FairLockTable::default()),
            bases: Arc::new(FairLockTable::default()),
            validated: AssetValidationCache::default(),
        }
    }
}

static ASSET_STORAGE_LOCKS: OnceLock<Mutex<HashMap<String, Arc<AssetLockSet>>>> = OnceLock::new();

/// Confined filesystem storage for avatars, channel icons, emojis, and server
/// branding (`assetStorage` in `assets.go`).
#[derive(Debug, Clone)]
pub struct AssetStorage {
    root_dir: PathBuf,
}

fn lexical_root_key(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut cleaned = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(cleaned.components().next_back(), Some(Component::Normal(_))) {
                    cleaned.pop();
                } else if !cleaned.is_absolute() {
                    cleaned.push(comp.as_os_str());
                }
            }
            other => cleaned.push(other.as_os_str()),
        }
    }
    let mut key = cleaned.to_string_lossy().into_owned();
    if cfg!(windows) {
        key = key.to_ascii_lowercase();
    }
    key
}

fn normalize_namespace(dir: &str) -> &str {
    if dir == "." { "" } else { dir }
}

impl AssetStorage {
    #[must_use]
    pub fn new(root_dir: impl AsRef<Path>) -> Self {
        Self {
            root_dir: root_dir.as_ref().to_path_buf(),
        }
    }

    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    #[must_use]
    pub fn root_dir_key(&self) -> String {
        lexical_root_key(&self.root_dir)
    }

    fn lock_set(&self) -> Arc<AssetLockSet> {
        let key = lexical_root_key(&self.root_dir);
        let registry = ASSET_STORAGE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(AssetLockSet::default()))
            .clone()
    }

    /// Acquires the namespace lock (shared) followed by sorted per-base locks.
    pub fn lock_assets(&self, dir: &str, write: bool, bases: &[&str]) -> AssetOperationGuard {
        let dir = normalize_namespace(dir);
        let locks = self.lock_set();
        let ns_guard = locks.namespaces.lock(dir, false);
        let ordered: BTreeSet<&str> = bases.iter().copied().collect();
        let mut base_guards = Vec::with_capacity(ordered.len());
        for base in ordered {
            let key = format!("{dir}\0{base}");
            base_guards.push(locks.bases.lock(&key, write));
        }
        AssetOperationGuard {
            _bases: base_guards,
            _namespace: ns_guard,
        }
    }

    /// Acquires an exclusive lock on an entire asset namespace directory.
    pub fn lock_namespace(&self, dir: &str) -> NamespaceLockGuard {
        let dir = normalize_namespace(dir);
        let locks = self.lock_set();
        let ns_guard = locks.namespaces.lock(dir, true);
        NamespaceLockGuard {
            _namespace: ns_guard,
        }
    }

    /// Returns the number of active holders/waiters on `dir` (for tests).
    #[must_use]
    pub fn namespace_ref_count(&self, dir: &str) -> usize {
        let dir = normalize_namespace(dir);
        self.lock_set().namespaces.waiters_for(dir)
    }

    /// Opens `root_dir` as a capability-confined `cap_std::fs::Dir`, rejecting
    /// symlinks, non-directories, and concurrent path swaps.
    pub fn open_root(&self) -> Result<Dir, AssetError> {
        let raw_str = self.root_dir.to_string_lossy();
        if raw_str.trim().is_empty() {
            return Err(AssetError::Invalid("asset root is empty".to_string()));
        }
        create_dir_all_restricted(&self.root_dir)?;
        let before = fs::symlink_metadata(&self.root_dir)
            .map_err(|e| AssetError::Io(format!("inspecting asset root: {e}")))?;
        if before.file_type().is_symlink() || !before.is_dir() {
            return Err(AssetError::Unsafe(
                "asset root is not a real directory".to_string(),
            ));
        }
        #[cfg(windows)]
        let before_handle = Handle::from_path(&self.root_dir)
            .map_err(|e| AssetError::Io(format!("inspecting asset root handle: {e}")))?;
        let root = Dir::open_ambient_dir(&self.root_dir, cap_std::ambient_authority())
            .map_err(|e| AssetError::Io(format!("opening asset root: {e}")))?;
        let opened_meta = root
            .dir_metadata()
            .map_err(|e| AssetError::Io(format!("inspecting opened asset root: {e}")))?;
        if !opened_meta.is_dir() {
            return Err(AssetError::Unsafe(
                "asset root changed while opening".to_string(),
            ));
        }
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as CapMetaExt;
            use std::os::unix::fs::MetadataExt as StdMetaExt;
            if before.dev() != opened_meta.dev() || before.ino() != opened_meta.ino() {
                return Err(AssetError::Unsafe(
                    "asset root changed while opening".to_string(),
                ));
            }
            restrict_opened_dir_permissions(&root, "asset root")?;
        }
        #[cfg(windows)]
        {
            // Windows refuses to open "." like a file.
            let opened_file = root
                .try_clone()
                .map_err(|e| AssetError::Io(format!("opening asset root handle: {e}")))?;
            let opened_handle = Handle::from_file(opened_file.into_std_file())
                .map_err(|e| AssetError::Io(format!("verifying asset root handle: {e}")))?;
            if before_handle != opened_handle {
                return Err(AssetError::Unsafe(
                    "asset root changed while opening".to_string(),
                ));
            }
        }
        Ok(root)
    }

    /// Atomically writes an image, removing superseded extension variants and
    /// rolling back on failure (`writeImage` in `assets.go`).
    pub fn write_image(
        &self,
        dir: &str,
        base: &str,
        extension: &str,
        data: &[u8],
    ) -> Result<String, AssetError> {
        asset_image_path(dir, base, extension)?;
        let _guard = self.lock_assets(dir, true, &[base]);
        let root = self.open_root()?;
        write_image_at_root(&root, dir, base, extension, data)
    }

    /// Writes a user's avatar under its SHA-256 basename and cleans up any safe
    /// legacy raw-ID variants (`writeAvatar`).
    pub fn write_avatar(
        &self,
        unique_id: &str,
        extension: &str,
        data: &[u8],
    ) -> Result<String, AssetError> {
        let base = avatar_asset_base(unique_id);
        asset_image_path("avatars", &base, extension)?;
        let has_legacy =
            unique_id != base && validate_asset_component("legacy avatar name", unique_id).is_ok();
        let _guard = if has_legacy {
            self.lock_assets("avatars", true, &[&base, unique_id])
        } else {
            self.lock_assets("avatars", true, &[&base])
        };
        let root = self.open_root()?;
        write_avatar_at_root(&root, unique_id, &base, extension, data)
    }

    /// Reads one validated image variant (`readImage`).
    pub fn read_image(&self, dir: &str, base: &str) -> Result<(Vec<u8>, AssetImage), AssetError> {
        validate_asset_component("asset name", base)?;
        let _guard = self.lock_assets(dir, false, &[base]);
        let root = self.open_root()?;
        read_valid_image_variant(&root, dir, base)
    }

    /// Reads a user's avatar or lazily migrates a safe legacy raw-ID file
    /// (`readAvatar` in `assets.go`).
    pub fn read_avatar(&self, unique_id: &str) -> Result<(Vec<u8>, AssetImage), AssetError> {
        self.read_avatar_with_hook(unique_id, None)
    }

    /// Like [`Self::read_avatar`] with an optional test hook invoked after
    /// reading a legacy avatar and before writing its migrated hashed name.
    pub fn read_avatar_with_hook(
        &self,
        unique_id: &str,
        after_legacy_read: Option<&dyn Fn()>,
    ) -> Result<(Vec<u8>, AssetImage), AssetError> {
        let base = avatar_asset_base(unique_id);
        let has_legacy =
            unique_id != base && validate_asset_component("legacy avatar name", unique_id).is_ok();

        // Fast path: hashed avatar present with no legacy raw-ID files to remove.
        {
            let _read_guard = if has_legacy {
                self.lock_assets("avatars", false, &[&base, unique_id])
            } else {
                self.lock_assets("avatars", false, &[&base])
            };
            let root = self.open_root()?;
            match read_valid_image_variant(&root, "avatars", &base) {
                Ok((raw, img)) => {
                    let legacy = safe_legacy_avatar_variants(&root, unique_id, &base);
                    if legacy.is_ok_and(|v| v.is_empty()) {
                        return Ok((raw, img));
                    }
                }
                Err(AssetError::NotFound) if has_legacy => {}
                Err(err) => return Err(err),
            }
        }

        // Write path: linearize legacy cleanup or migration with concurrent sets.
        let _write_guard = if has_legacy {
            self.lock_assets("avatars", true, &[&base, unique_id])
        } else {
            self.lock_assets("avatars", true, &[&base])
        };
        let root = self.open_root()?;
        match read_valid_image_variant(&root, "avatars", &base) {
            Ok((raw, img)) => {
                let legacy = safe_legacy_avatar_variants(&root, unique_id, &base)?;
                remove_known_variants(&root, "avatars", &legacy)?;
                return Ok((raw, img));
            }
            Err(AssetError::NotFound) => {}
            Err(err) => return Err(err),
        }
        if !has_legacy {
            return Err(AssetError::NotFound);
        }
        let legacy_files = existing_image_variants(&root, "avatars", unique_id)?;
        let (raw, legacy_img) = read_valid_image_variant(&root, "avatars", unique_id)?;
        if let Some(hook) = after_legacy_read {
            hook();
        }
        let file_name = write_image_at_root(&root, "avatars", &base, legacy_img.extension, &raw)?;
        remove_known_variants(&root, "avatars", &legacy_files)?;
        Ok((
            raw,
            AssetImage {
                base,
                file_name,
                content_type: legacy_img.content_type,
                extension: legacy_img.extension,
            },
        ))
    }

    /// Stores `data` as the user's current avatar, preserving any replaced
    /// avatar (including a legacy raw-ID file) in `avatars-previous` and
    /// invalidating `chunk_cache`.
    /// Returns `Ok(false)` when `data` is byte-identical to the current avatar
    /// (`storeAvatar` in `avatar_cache.go`).
    pub fn store_avatar(
        &self,
        unique_id: &str,
        extension: &str,
        data: &[u8],
        chunk_cache: Option<&AvatarChunkCache>,
    ) -> Result<bool, AssetError> {
        let base = avatar_asset_base(unique_id);
        let has_legacy =
            unique_id != base && validate_asset_component("legacy avatar name", unique_id).is_ok();
        let _guard = if has_legacy {
            self.lock_assets("avatars", true, &[&base, unique_id])
        } else {
            self.lock_assets("avatars", true, &[&base])
        };
        let root = self.open_root()?;
        let current = match read_valid_image_variant(&root, "avatars", &base) {
            Ok(v) => Some(v),
            Err(AssetError::NotFound) if has_legacy => {
                match read_valid_image_variant(&root, "avatars", unique_id) {
                    Ok(v) => Some(v),
                    Err(AssetError::NotFound) => None,
                    Err(err) => return Err(err),
                }
            }
            Err(AssetError::NotFound) => None,
            Err(err) => return Err(err),
        };
        if let Some((raw, cur)) = current {
            if raw == data {
                if cur.base != base {
                    write_avatar_at_root(&root, unique_id, &base, extension, data)?;
                }
                return Ok(false);
            }
            write_image_at_root(&root, AVATAR_PREVIOUS_DIR, &base, cur.extension, &raw)?;
        }
        write_avatar_at_root(&root, unique_id, &base, extension, data)?;
        if let Some(cache) = chunk_cache {
            cache.delete(&format!("{}\0{unique_id}", self.root_dir_key()));
        }
        Ok(true)
    }

    /// Returns the user's current or non-expired previous avatar matching
    /// `sum` (lowercase hex SHA-256), removing any expired previous avatar
    /// (`cachedAvatar` in `avatar_cache.go`).
    pub fn cached_avatar(
        &self,
        unique_id: &str,
        sum: &str,
    ) -> Result<(Vec<u8>, &'static str), AssetError> {
        let base = avatar_asset_base(unique_id);
        let _guard = self.lock_assets("avatars", true, &[&base]);
        let root = self.open_root()?;
        match read_valid_image_variant(&root, "avatars", &base) {
            Ok((raw, img)) if avatar_sum(&raw) == sum => return Ok((raw, img.extension)),
            Ok(_) | Err(AssetError::NotFound) => {}
            Err(err) => return Err(err),
        }
        let (raw, img) = read_valid_image_variant(&root, AVATAR_PREVIOUS_DIR, &base)?;
        let rel = format!("{AVATAR_PREVIOUS_DIR}/{}", img.file_name);
        let expired = match regular_asset_info(&root, &rel) {
            Ok(info) => info.modified().map_or(true, |m| {
                SystemTime::now()
                    .duration_since(m.into_std())
                    .unwrap_or(Duration::ZERO)
                    > AVATAR_PREVIOUS_TTL
            }),
            Err(_) => true,
        };
        if expired {
            let _ = root.remove_file(&rel);
            return Err(AssetError::NotFound);
        }
        if avatar_sum(&raw) != sum {
            return Err(AssetError::NotFound);
        }
        Ok((raw, img.extension))
    }

    /// Removes previous avatars older than [`AVATAR_PREVIOUS_TTL`]
    /// (`pruneAvatarPrevious` in `avatar_cache.go`).
    pub fn prune_avatar_previous(&self, now: SystemTime) -> Result<usize, AssetError> {
        let root = self.open_root()?;
        match normalize_asset_dir(&root, AVATAR_PREVIOUS_DIR) {
            Ok(()) => {}
            Err(AssetError::NotFound) => return Ok(0),
            Err(err) => return Err(err),
        }
        let entries = match root.read_dir(AVATAR_PREVIOUS_DIR) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(AssetError::from(err)),
        };
        let names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        let mut removed = 0usize;
        for name in names {
            if name.starts_with('.') {
                continue;
            }
            let lock_base = split_supported_filename(&name)
                .map(|(base, _)| base)
                .unwrap_or(name.as_str());
            let _avatar_guard = self.lock_assets("avatars", true, &[lock_base]);
            let rel = format!("{AVATAR_PREVIOUS_DIR}/{name}");
            let Ok(meta) = regular_asset_info(&root, &rel) else {
                continue;
            };
            let Ok(mtime) = meta.modified() else {
                continue;
            };
            let age = now
                .duration_since(mtime.into_std())
                .unwrap_or(Duration::ZERO);
            if age <= AVATAR_PREVIOUS_TTL {
                continue;
            }
            if root.remove_file(&rel).is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            let _ = sync_asset_dir(&root, AVATAR_PREVIOUS_DIR);
        }
        Ok(removed)
    }

    /// Removes all extension variants of `(dir, base)` (`removeImage`).
    pub fn remove_image(&self, dir: &str, base: &str) -> Result<String, AssetError> {
        validate_asset_component("asset name", base)?;
        let _guard = self.lock_assets(dir, true, &[base]);
        let root = self.open_root()?;
        let img = remove_images_at_root(&root, dir, base, true)?;
        Ok(img.file_name)
    }

    /// Renames `(dir, old_base)` to `(dir, new_base)`, refusing collision if
    /// any destination variant exists (`renameImage`).
    pub fn rename_image(
        &self,
        dir: &str,
        old_base: &str,
        new_base: &str,
    ) -> Result<String, AssetError> {
        validate_asset_component("old asset name", old_base)?;
        validate_asset_component("new asset name", new_base)?;
        let _guard = self.lock_assets(dir, true, &[old_base, new_base]);
        let root = self.open_root()?;
        let sources = existing_image_variants(&root, dir, old_base)?;
        if sources.is_empty() {
            return Err(AssetError::NotFound);
        }
        let valid_sources = valid_image_variants(&root, dir, old_base)?;
        if valid_sources.is_empty() {
            return Err(AssetError::NotFound);
        }
        let destinations = existing_image_variants(&root, dir, new_base)?;
        if !destinations.is_empty() {
            return Err(AssetError::AlreadyExists);
        }
        let chosen = &valid_sources[0];
        let old_path = join_rel(dir, &chosen.file_name);
        let new_path = asset_image_path(dir, new_base, chosen.extension)?;
        root.rename(&old_path, &root, &new_path)
            .map_err(|e| AssetError::Io(format!("renaming asset: {e}")))?;
        let other_sources: Vec<AssetImage> = sources
            .into_iter()
            .filter(|s| s.file_name != chosen.file_name)
            .collect();
        remove_known_variants(&root, dir, &other_sources)?;
        sync_asset_dir(&root, dir)?;
        Ok(format!("{new_base}{}", chosen.extension))
    }

    /// Lists all valid images in `dir`, deduplicating extensions by format rank
    /// and caching validation outcomes (`listImages`).
    pub fn list_images(&self, dir: &str) -> Result<Vec<AssetImage>, AssetError> {
        validate_asset_dir(dir)?;
        let _guard = self.lock_namespace(dir);
        let root = self.open_root()?;
        match normalize_asset_dir(&root, dir) {
            Ok(()) => {}
            Err(AssetError::NotFound) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        }
        let entries = read_asset_dir(&root, dir)?;
        let locks = self.lock_set();
        let mut by_base: HashMap<String, AssetImage> = HashMap::new();
        for name in entries {
            let Some((base, format)) = split_supported_filename(&name) else {
                continue;
            };
            if validate_asset_component("asset name", base).is_err() {
                continue;
            }
            let rel = join_rel(dir, &name);
            let info = match regular_asset_info(&root, &rel) {
                Ok(i) => i,
                Err(AssetError::NotFound | AssetError::Unsafe(_)) => continue,
                Err(err) => return Err(err),
            };
            let id_key = FileIdentityKey::from_meta(&info);
            let valid = match locks.validated.lookup(&rel, id_key) {
                Some(cached) => cached,
                None => match read_regular_asset(&root, &rel, MAX_ASSET_IMAGE_BYTES) {
                    Ok(raw) => {
                        let ok = validate_image_for_directory(&raw, format.extension, dir).is_ok();
                        locks.validated.store(rel, id_key, ok);
                        ok
                    }
                    Err(_) => false,
                },
            };
            if !valid {
                continue;
            }
            let base_owned = base.to_string();
            let candidate = AssetImage {
                base: base_owned.clone(),
                file_name: name,
                content_type: format.content_type,
                extension: format.extension,
            };
            match by_base.get(&base_owned) {
                Some(current)
                    if asset_format_rank(candidate.extension)
                        >= asset_format_rank(current.extension) => {}
                _ => {
                    by_base.insert(base_owned, candidate);
                }
            }
        }
        let mut images: Vec<AssetImage> = by_base.into_values().collect();
        images.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(images)
    }
}

impl EmojiAssetStore for AssetStorage {
    fn write_image(
        &self,
        dir: &str,
        base: &str,
        extension: &str,
        data: &[u8],
    ) -> Result<String, ContentStoreError> {
        Self::write_image(self, dir, base, extension, data).map_err(ContentStoreError::from)
    }

    fn remove_image(&self, dir: &str, base: &str) -> Result<bool, ContentStoreError> {
        Self::remove_image(self, dir, base)
            .map(|_| true)
            .map_err(ContentStoreError::from)
    }

    fn rename_image(
        &self,
        dir: &str,
        base: &str,
        new_base: &str,
    ) -> Result<String, ContentStoreError> {
        Self::rename_image(self, dir, base, new_base).map_err(ContentStoreError::from)
    }

    fn list_images(&self, dir: &str) -> Result<Vec<EmojiAssetInfo>, ContentStoreError> {
        Self::list_images(self, dir)
            .map(|list| {
                list.into_iter()
                    .map(|img| EmojiAssetInfo {
                        base: img.base,
                        file_name: img.file_name,
                        content_type: img.content_type.to_string(),
                        extension: img.extension.to_string(),
                    })
                    .collect()
            })
            .map_err(ContentStoreError::from)
    }

    fn read_image(
        &self,
        dir: &str,
        base: &str,
    ) -> Result<(Vec<u8>, EmojiAssetInfo), ContentStoreError> {
        Self::read_image(self, dir, base)
            .map(|(raw, img)| {
                (
                    raw,
                    EmojiAssetInfo {
                        base: img.base,
                        file_name: img.file_name,
                        content_type: img.content_type.to_string(),
                        extension: img.extension.to_string(),
                    },
                )
            })
            .map_err(ContentStoreError::from)
    }
}

/// Scans `<root_dir>/icons` and returns sorted positive canonical channel IDs
/// backed by valid static regular image files (`DiscoverChannelIconIDs`).
pub fn discover_channel_icon_ids(root_dir: &Path) -> Result<Vec<i64>, AssetError> {
    let storage = AssetStorage::new(root_dir);
    let _guard = storage.lock_namespace("icons");
    let root = storage.open_root()?;
    match normalize_asset_dir(&root, "icons") {
        Ok(()) => {}
        Err(AssetError::NotFound) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    }
    let entries = read_asset_dir(&root, "icons")?;
    let mut ids = BTreeSet::new();
    for name in entries {
        let Some((base, format)) = split_supported_filename(&name) else {
            continue;
        };
        let Ok(id) = base.parse::<i64>() else {
            continue;
        };
        if id <= 0 || id.to_string() != base {
            continue;
        }
        let rel = join_rel("icons", &name);
        let Ok(raw) = read_regular_asset(&root, &rel, MAX_ASSET_IMAGE_BYTES) else {
            continue;
        };
        if validate_asset_image(&raw, format.extension).is_ok() {
            ids.insert(id);
        }
    }
    Ok(ids.into_iter().collect())
}

// --- Low-Level Confined Root Operations ---

fn join_rel(dir: &str, file_name: &str) -> String {
    if dir.is_empty() || dir == "." {
        file_name.to_string()
    } else {
        format!("{dir}/{file_name}")
    }
}

fn split_supported_filename(name: &str) -> Option<(&str, AssetImageFormat)> {
    for format in ASSET_IMAGE_FORMATS {
        if let Some(base) = name.strip_suffix(format.extension) {
            return Some((base, format));
        }
    }
    None
}

fn create_dir_all_restricted(path: &Path) -> Result<(), AssetError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(ASSET_DIR_MODE);
        builder
            .create(path)
            .map_err(|e| AssetError::Io(format!("creating asset root: {e}")))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .map_err(|e| AssetError::Io(format!("creating asset root: {e}")))?;
        Ok(())
    }
}

#[cfg(unix)]
fn restrict_opened_dir_permissions(dir: &Dir, label: &str) -> Result<(), AssetError> {
    use cap_std::fs::PermissionsExt;
    let handle = dir
        .open(".")
        .map_err(|e| AssetError::Io(format!("opening {label} for chmod: {e}")))?;
    let perms = cap_std::fs::Permissions::from_mode(ASSET_DIR_MODE);
    handle
        .set_permissions(perms)
        .map_err(|e| AssetError::Io(format!("restricting {label} permissions: {e}")))?;
    Ok(())
}

fn ensure_asset_dir(root: &Dir, dir: &str) -> Result<(), AssetError> {
    if dir.is_empty() || dir == "." {
        return Ok(());
    }
    validate_asset_dir(dir)?;
    match normalize_asset_dir(root, dir) {
        Ok(()) => return Ok(()),
        Err(AssetError::NotFound) => {
            let mut builder = DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use cap_std::fs::DirBuilderExt;
                builder.mode(ASSET_DIR_MODE);
            }
            root.create_dir_with(dir, &builder)
                .map_err(|e| AssetError::Io(format!("creating asset directory: {e}")))?;
        }
        Err(err) => return Err(err),
    }
    normalize_asset_dir(root, dir)
}

fn normalize_asset_dir(root: &Dir, dir: &str) -> Result<(), AssetError> {
    if dir.is_empty() || dir == "." {
        return Ok(());
    }
    validate_asset_dir(dir)?;
    let before = root.symlink_metadata(dir)?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(AssetError::Unsafe(format!(
            "asset directory {dir:?} is not a real directory"
        )));
    }
    let opened_dir = root.open_dir(dir)?;
    let opened = opened_dir.dir_metadata()?;
    if !opened.is_dir() || !same_metadata_identity(&before, &opened) {
        return Err(AssetError::Unsafe(format!(
            "asset directory {dir:?} changed while opening"
        )));
    }
    #[cfg(unix)]
    restrict_opened_dir_permissions(&opened_dir, "asset directory")?;
    Ok(())
}

fn read_asset_dir(root: &Dir, dir: &str) -> Result<Vec<String>, AssetError> {
    let rd = if dir.is_empty() || dir == "." {
        root.entries()?
    } else {
        root.read_dir(dir)?
    };
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

fn same_metadata_identity(a: &cap_std::fs::Metadata, b: &cap_std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.is_dir() == b.is_dir() && a.is_file() == b.is_file()
    }
}

fn regular_asset_lstat(root: &Dir, rel: &str) -> Result<cap_std::fs::Metadata, AssetError> {
    let info = root.symlink_metadata(rel)?;
    if info.file_type().is_symlink() || !info.is_file() {
        return Err(AssetError::Unsafe(format!(
            "asset {rel:?} is not a regular file"
        )));
    }
    Ok(info)
}

fn open_verified_regular_asset(
    root: &Dir,
    rel: &str,
    expected: &cap_std::fs::Metadata,
) -> Result<(File, cap_std::fs::Metadata), AssetError> {
    let file = root.open(rel)?;
    let opened = file.metadata()?;
    if !opened.is_file() || !same_metadata_identity(expected, &opened) {
        return Err(AssetError::Unsafe(format!(
            "asset {rel:?} changed while opening"
        )));
    }
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        let perms = cap_std::fs::Permissions::from_mode(ASSET_FILE_MODE);
        file.set_permissions(perms)
            .map_err(|e| AssetError::Io(format!("restricting asset permissions: {e}")))?;
    }
    Ok((file.into_std(), opened))
}

fn regular_asset_info(root: &Dir, rel: &str) -> Result<cap_std::fs::Metadata, AssetError> {
    let before = regular_asset_lstat(root, rel)?;
    let (_file, opened) = open_verified_regular_asset(root, rel, &before)?;
    Ok(opened)
}

fn read_regular_asset(root: &Dir, rel: &str, max_bytes: usize) -> Result<Vec<u8>, AssetError> {
    let before = regular_asset_lstat(root, rel)?;
    if before.len() > max_bytes as u64 {
        return Err(AssetError::Invalid(format!(
            "asset {rel:?} exceeds {max_bytes} bytes"
        )));
    }
    let (file, opened) = open_verified_regular_asset(root, rel, &before)?;
    if opened.len() > max_bytes as u64 {
        return Err(AssetError::Invalid(format!(
            "asset {rel:?} exceeds {max_bytes} bytes"
        )));
    }
    let mut raw = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit)
        .read_to_end(&mut raw)
        .map_err(|e| AssetError::Io(format!("reading asset: {e}")))?;
    if raw.len() > max_bytes {
        return Err(AssetError::Invalid(format!(
            "asset {rel:?} exceeds {max_bytes} bytes"
        )));
    }
    Ok(raw)
}

fn sync_asset_dir(root: &Dir, dir: &str) -> Result<(), AssetError> {
    #[cfg(windows)]
    {
        let _ = (root, dir);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let target = if dir.is_empty() { "." } else { dir };
        let directory = root
            .open(target)
            .map_err(|e| AssetError::Io(format!("opening asset directory for sync: {e}")))?;
        directory
            .sync_all()
            .map_err(|e| AssetError::Io(format!("syncing asset directory: {e}")))?;
        Ok(())
    }
}

fn write_asset_atomic(root: &Dir, rel: &str, data: &[u8]) -> Result<(), AssetError> {
    let (parent, base_name) = match rel.rsplit_once('/') {
        Some((p, b)) => (p, b),
        None => (".", rel),
    };
    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|e| AssetError::Io(format!("generating asset temporary name: {e}")))?;
    let temp_name = format!(".{base_name}.{}.tmp", hex::encode(random));
    let temp_path = join_rel(parent, &temp_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.mode(ASSET_FILE_MODE);
    }
    let mut temp = root
        .open_with(&temp_path, &opts)
        .map_err(|e| AssetError::Io(format!("creating asset temporary file: {e}")))?
        .into_std();

    let write_res = temp.write_all(data).and_then(|()| temp.sync_all());
    drop(temp);
    if let Err(err) = write_res {
        let _ = root.remove_file(&temp_path);
        return Err(AssetError::Io(format!("writing asset: {err}")));
    }
    if let Err(err) = root.rename(&temp_path, root, rel) {
        let _ = root.remove_file(&temp_path);
        return Err(AssetError::Io(format!("installing asset: {err}")));
    }
    sync_asset_dir(root, parent)
}

fn image_variants(root: &Dir, dir: &str, base: &str) -> Result<Vec<AssetImage>, AssetError> {
    validate_asset_dir(dir)?;
    validate_asset_component("asset name", base)?;
    normalize_asset_dir(root, dir)?;
    let mut variants = Vec::with_capacity(ASSET_IMAGE_FORMATS.len());
    for format in ASSET_IMAGE_FORMATS {
        let rel = asset_image_path(dir, base, format.extension)?;
        match regular_asset_info(root, &rel) {
            Ok(_) => {
                variants.push(AssetImage {
                    base: base.to_string(),
                    file_name: format!("{base}{}", format.extension),
                    content_type: format.content_type,
                    extension: format.extension,
                });
            }
            Err(AssetError::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(variants)
}

fn existing_image_variants(
    root: &Dir,
    dir: &str,
    base: &str,
) -> Result<Vec<AssetImage>, AssetError> {
    match image_variants(root, dir, base) {
        Ok(v) => Ok(v),
        Err(AssetError::NotFound) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn valid_image_variants(root: &Dir, dir: &str, base: &str) -> Result<Vec<AssetImage>, AssetError> {
    let variants = existing_image_variants(root, dir, base)?;
    let mut valid = Vec::with_capacity(variants.len());
    for candidate in variants {
        let rel = join_rel(dir, &candidate.file_name);
        let Ok(raw) = read_regular_asset(root, &rel, MAX_ASSET_IMAGE_BYTES) else {
            continue;
        };
        if validate_image_for_directory(&raw, candidate.extension, dir).is_ok() {
            valid.push(candidate);
        }
    }
    Ok(valid)
}

fn read_valid_image_variant(
    root: &Dir,
    dir: &str,
    base: &str,
) -> Result<(Vec<u8>, AssetImage), AssetError> {
    let variants = existing_image_variants(root, dir, base)?;
    for candidate in variants {
        let rel = join_rel(dir, &candidate.file_name);
        let Ok(raw) = read_regular_asset(root, &rel, MAX_ASSET_IMAGE_BYTES) else {
            continue;
        };
        if validate_image_for_directory(&raw, candidate.extension, dir).is_ok() {
            return Ok((raw, candidate));
        }
    }
    Err(AssetError::NotFound)
}

fn safe_legacy_avatar_variants(
    root: &Dir,
    unique_id: &str,
    hashed_base: &str,
) -> Result<Vec<AssetImage>, AssetError> {
    if unique_id == hashed_base
        || validate_asset_component("legacy avatar name", unique_id).is_err()
    {
        return Ok(Vec::new());
    }
    existing_image_variants(root, "avatars", unique_id)
}

fn remove_known_variants(root: &Dir, dir: &str, variants: &[AssetImage]) -> Result<(), AssetError> {
    if variants.is_empty() {
        return Ok(());
    }
    for img in variants {
        let rel = join_rel(dir, &img.file_name);
        match root.remove_file(&rel) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(AssetError::Io(format!(
                    "removing asset variant {:?}: {err}",
                    img.file_name
                )));
            }
        }
    }
    sync_asset_dir(root, dir)
}

fn remove_images_at_root(
    root: &Dir,
    dir: &str,
    base: &str,
    required: bool,
) -> Result<AssetImage, AssetError> {
    let variants = existing_image_variants(root, dir, base)?;
    if variants.is_empty() {
        if required {
            return Err(AssetError::NotFound);
        }
        return Ok(AssetImage {
            base: base.to_string(),
            file_name: String::new(),
            content_type: "",
            extension: "",
        });
    }
    remove_known_variants(root, dir, &variants)?;
    Ok(variants.into_iter().next().expect("checked non-empty"))
}

fn snapshot_image_variants(
    root: &Dir,
    dir: &str,
    base: &str,
) -> Result<Vec<AssetImageSnapshot>, AssetError> {
    let variants = existing_image_variants(root, dir, base)?;
    let mut snapshots = Vec::with_capacity(variants.len());
    for img in variants {
        let rel = join_rel(dir, &img.file_name);
        let data = read_regular_asset(root, &rel, MAX_ASSET_IMAGE_BYTES)?;
        snapshots.push(AssetImageSnapshot { image: img, data });
    }
    Ok(snapshots)
}

fn restore_image_variants(
    root: &Dir,
    dir: &str,
    base: &str,
    snapshots: &[AssetImageSnapshot],
) -> Result<(), AssetError> {
    if snapshots.is_empty() {
        let _ = remove_images_at_root(root, dir, base, false)?;
        return Ok(());
    }
    ensure_asset_dir(root, dir)?;
    // Restore or verify every original variant BEFORE unlinking any extra
    // variants, skipping rewrites when on-disk bytes still match the snapshot.
    for snap in snapshots {
        let rel = asset_image_path(dir, base, snap.image.extension)?;
        if let Ok(existing) = read_regular_asset(root, &rel, MAX_ASSET_IMAGE_BYTES)
            && existing == snap.data
        {
            continue;
        }
        write_asset_atomic(root, &rel, &snap.data)?;
    }
    let expected_exts: HashSet<&str> = snapshots.iter().map(|s| s.image.extension).collect();
    let current = existing_image_variants(root, dir, base)?;
    let extras: Vec<AssetImage> = current
        .into_iter()
        .filter(|img| !expected_exts.contains(img.extension))
        .collect();
    remove_known_variants(root, dir, &extras)?;
    sync_asset_dir(root, dir)
}

fn verify_image_variants(
    root: &Dir,
    dir: &str,
    base: &str,
    snapshots: &[AssetImageSnapshot],
) -> Result<(), AssetError> {
    let mut expected: HashMap<&str, &[u8]> = HashMap::with_capacity(snapshots.len());
    for snap in snapshots {
        let rel = asset_image_path(dir, base, snap.image.extension)?;
        let expected_name = rel.rsplit('/').next().unwrap_or(&rel);
        if expected_name != snap.image.file_name {
            return Err(AssetError::Invalid(
                "invalid asset rollback snapshot identity".to_string(),
            ));
        }
        if expected
            .insert(snap.image.extension, snap.data.as_slice())
            .is_some()
        {
            return Err(AssetError::Invalid(
                "duplicate asset rollback snapshot extension".to_string(),
            ));
        }
    }
    let actual = existing_image_variants(root, dir, base)?;
    if actual.len() != expected.len() {
        return Err(AssetError::Io(format!(
            "restored asset variant count is {}, want {}",
            actual.len(),
            expected.len()
        )));
    }
    for img in actual {
        let Some(want) = expected.get(img.extension) else {
            return Err(AssetError::Io(format!(
                "restored asset has unexpected variant {:?}",
                img.file_name
            )));
        };
        let got = read_regular_asset(root, &join_rel(dir, &img.file_name), MAX_ASSET_IMAGE_BYTES)?;
        if got.as_slice() != *want {
            return Err(AssetError::Io(format!(
                "restored asset {:?} does not match its snapshot",
                img.file_name
            )));
        }
    }
    Ok(())
}

fn write_image_at_root(
    root: &Dir,
    dir: &str,
    base: &str,
    extension: &str,
    data: &[u8],
) -> Result<String, AssetError> {
    let rel = asset_image_path(dir, base, extension)?;
    let prior = snapshot_image_variants(root, dir, base)?;
    match mutate_image_at_root(root, dir, base, extension, &rel, data) {
        Ok(file_name) => Ok(file_name),
        Err(mutation_err) => {
            if let Err(rollback_err) = restore_image_variants(root, dir, base, &prior)
                .and_then(|()| verify_image_variants(root, dir, base, &prior))
            {
                return Err(AssetError::Io(format!(
                    "{mutation_err}; rolling back failed asset write: {rollback_err}"
                )));
            }
            Err(mutation_err)
        }
    }
}

fn mutate_image_at_root(
    root: &Dir,
    dir: &str,
    base: &str,
    extension: &str,
    rel: &str,
    data: &[u8],
) -> Result<String, AssetError> {
    ensure_asset_dir(root, dir)?;
    let existing = image_variants(root, dir, base)?;
    write_asset_atomic(root, rel, data)?;
    for img in existing {
        if img.extension == extension {
            continue;
        }
        let old_rel = join_rel(dir, &img.file_name);
        match root.remove_file(&old_rel) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(AssetError::Io(format!("removing superseded asset: {err}")));
            }
        }
    }
    sync_asset_dir(root, dir)?;
    Ok(format!("{base}{extension}"))
}

fn write_avatar_at_root(
    root: &Dir,
    unique_id: &str,
    base: &str,
    extension: &str,
    data: &[u8],
) -> Result<String, AssetError> {
    let legacy = safe_legacy_avatar_variants(root, unique_id, base)?;
    let file_name = write_image_at_root(root, "avatars", base, extension, data)?;
    if let Err(err) = remove_known_variants(root, "avatars", &legacy) {
        tracing::warn!(error = %err, "removing legacy avatar variants failed");
    }
    Ok(file_name)
}

// --- Control-Channel Handlers for Avatars, Channel Icons, Server Banner & Icon ---

#[derive(Serialize)]
struct ChannelIconEvent {
    channel_id: i64,
}

#[derive(Serialize)]
struct BannerChangedEvent<'a> {
    by: &'a str,
}

struct BrandingTarget {
    base: &'static str,
    action: &'static str,
    operation: MessageType,
}

impl FilesAssetsExtension {
    fn asset_storage(&self, server: &TcpServer) -> AssetStorage {
        if let Some(override_root) = self.asset_root_override.as_ref() {
            return AssetStorage::new(override_root);
        }
        let root = server
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_root
            .clone();
        AssetStorage::new(root)
    }

    async fn decode_avatar_bounded(encoded: String) -> Result<(Vec<u8>, &'static str), AssetError> {
        let _permit = ASSET_IMAGE_DECODE_SEMAPHORE
            .acquire()
            .await
            .map_err(|_| AssetError::Io("image decoder unavailable".to_string()))?;
        tokio::task::spawn_blocking(move || decode_avatar_image(&encoded))
            .await
            .map_err(|e| AssetError::Io(e.to_string()))?
    }

    async fn decode_static_image_bounded(
        encoded: String,
    ) -> Result<(Vec<u8>, &'static str), AssetError> {
        let _permit = ASSET_IMAGE_DECODE_SEMAPHORE
            .acquire()
            .await
            .map_err(|_| AssetError::Io("image decoder unavailable".to_string()))?;
        tokio::task::spawn_blocking(move || decode_image(&encoded))
            .await
            .map_err(|e| AssetError::Io(e.to_string()))?
    }

    /// Handles `MsgAvatarSet` (`handleAvatarSet` + `setAvatar` in `extras.go`).
    pub async fn handle_avatar_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<AvatarSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed avatar_set: {err}"),
                    )
                    .await;
            }
        };
        let _role_guard = if server.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) = server.require_role_access(client, 0, &Capability::UPLOAD_AVATAR) {
                drop(guard);
                return server.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        if client.user_id() == 0 {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "guests cannot upload avatars",
                )
                .await;
        }

        let storage = self.asset_storage(server);
        let uid = client.unique_id();
        let (raw, ext) = if msg.data_base64.is_empty() && !msg.sha256.is_empty() {
            let st = storage.clone();
            let uid_owned = uid.clone();
            let sha = msg.sha256.clone();
            let res = tokio::task::spawn_blocking(move || st.cached_avatar(&uid_owned, &sha))
                .await
                .map_err(|e| AssetError::Io(e.to_string()))
                .and_then(|r| r);
            match res {
                Ok(v) => v,
                Err(AssetError::NotFound) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "avatar not cached")
                        .await;
                }
                Err(_) => {
                    return server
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
            match Self::decode_avatar_bounded(msg.data_base64).await {
                Ok(v) => v,
                Err(err) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                        .await;
                }
            }
        };

        let chunk_cache = Arc::clone(&self.avatar_chunks);
        let uid_owned = uid.clone();
        let store_res = tokio::task::spawn_blocking(move || {
            storage.store_avatar(&uid_owned, ext, &raw, Some(&chunk_cache))
        })
        .await
        .map_err(|e| AssetError::Io(e.to_string()))
        .and_then(|r| r);

        let changed = match store_res {
            Ok(c) => c,
            Err(_) => {
                return server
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
            server.broadcast_user_event(
                EVENT_AVATAR_CHANGED,
                &UserEvent {
                    client_id: client.id(),
                    unique_id: uid,
                    ..Default::default()
                },
            );
        }
        acknowledge_asset(server, client, msg.ack_requested, MSG_AVATAR_SET, "", "").await
    }

    /// Handles `MsgAvatarGet` (`handleAvatarGet` + `roleAvatarGet` + `readAvatar`).
    pub async fn handle_avatar_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<AvatarGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed avatar_get: {err}"),
                    )
                    .await;
            }
        };
        if server.deps.authority.is_some() {
            // Check session & live member visibility under the short metadata lock,
            // then drop it BEFORE any disk read, image decode, or socket write
            // (matching `push_extras::handle_avatar_get` and preventing AB-BA
            // deadlock with `role_metadata_mu` -> `lock_role_action`).
            let (visible, unavailable) = {
                let _meta = server.role_metadata_mu.lock().await;
                let evaluator = match server.require_role_session(client) {
                    Ok(e) => e,
                    Err(err) => {
                        drop(_meta);
                        return server.send_role_error(client, origin, err).await;
                    }
                };
                if msg.unique_id == client.unique_id() {
                    (true, false)
                } else if let Some(state) = server.deps.state.as_ref() {
                    let can_see_hidden = evaluator
                        .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed;
                    let mut found = false;
                    for peer in server.all_clients() {
                        if peer.unique_id() != msg.unique_id {
                            continue;
                        }
                        if let Some(member) = state.get_client(&peer.id())
                            && evaluator
                                .evaluate(
                                    client.user_id(),
                                    member.channel_id,
                                    &Capability::VIEW_CHANNEL,
                                )
                                .allowed
                            && (!state.presence_hidden(&member) || can_see_hidden)
                        {
                            found = true;
                            break;
                        }
                    }
                    (found, false)
                } else {
                    (false, true)
                }
            };
            if unavailable {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "state backend unavailable",
                    )
                    .await;
            }
            if !visible {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "no avatar for this user",
                    )
                    .await;
            }
        }

        let storage = self.asset_storage(server);
        let key = format!("{}\0{}", storage.root_dir_key(), msg.unique_id);
        let now = Instant::now();
        let cached = if msg.chunk.chunked && msg.chunk.offset > 0 {
            self.avatar_chunks.get(&key, now)
        } else {
            None
        };
        let (raw, content_type) = if let Some(entry) = cached {
            (entry.raw, entry.content_type)
        } else {
            let cache_gen = self.avatar_chunks.generation(&key);
            let uid = msg.unique_id.clone();
            let read_res = tokio::task::spawn_blocking(move || storage.read_avatar(&uid))
                .await
                .map_err(|e| AssetError::Io(e.to_string()))
                .and_then(|r| r);
            let (raw, ct) = match read_res {
                Ok((bytes, img)) => (bytes, img.content_type.to_string()),
                Err(AssetError::NotFound) => {
                    let Some(portrait) = noxa_defaultavatars::get(&msg.unique_id) else {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_NOT_FOUND,
                                "no avatar for this user",
                            )
                            .await;
                    };
                    (portrait.to_vec(), "image/webp".to_string())
                }
                Err(_) => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_NOT_FOUND,
                            "no avatar for this user",
                        )
                        .await;
                }
            };
            if msg.chunk.chunked && raw.len() > ASSET_CHUNK_SIZE {
                self.avatar_chunks.put_if_current(
                    key,
                    AvatarChunkEntry {
                        raw: raw.clone(),
                        content_type: ct.clone(),
                        at: now,
                    },
                    cache_gen,
                );
            }
            (raw, ct)
        };

        let Some((data_base64, chunk)) = asset_reply(&raw, msg.chunk) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "avatar offset out of range",
                )
                .await;
        };
        server
            .write_message(
                client,
                MSG_AVATAR_DATA,
                &AvatarData {
                    unique_id: msg.unique_id,
                    data_base64,
                    content_type,
                    chunk,
                },
            )
            .await
    }

    /// Handles `MsgChannelIconSet` (`handleChannelIconSet`).
    pub async fn handle_channel_icon_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelIconSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed channel_icon_set: {err}"),
                    )
                    .await;
            }
        };
        self.set_channel_icon(server, client, origin, msg, false)
            .await
    }

    /// Handles `MsgRoleChannelIconSet` (`handleRoleChannelIconSet`).
    pub async fn handle_role_channel_icon_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelIconSet>(Some(frame)) {
            Ok(m) => m,
            Err(_) => {
                return server
                    .send_role_error(client, origin, AuthzError::RoleInvalid(None))
                    .await;
            }
        };
        if msg.channel_id < 1
            || msg.copy_from_channel_id < 0
            || (msg.copy_from_channel_id != 0 && !msg.data_base64.is_empty())
        {
            return server
                .send_role_error(client, origin, AuthzError::RoleInvalid(None))
                .await;
        }
        if server.deps.authority.is_none() {
            return server
                .send_role_error(client, origin, AuthzError::RolesNotConfigured)
                .await;
        }
        self.set_channel_icon(server, client, origin, msg, true)
            .await
    }

    async fn set_channel_icon(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        msg: ChannelIconSet,
        acknowledge: bool,
    ) -> Result<(), DispatchError> {
        let (_role_guard, evaluator) = if server.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            let eval = match server.require_role_access(
                client,
                msg.channel_id,
                &Capability::MANAGE_CHANNELS,
            ) {
                Ok(e) => e,
                Err(err) => {
                    drop(guard);
                    return server.send_role_error(client, origin, err).await;
                }
            };
            (Some(guard), Some(eval))
        } else {
            (None, None)
        };
        let Some(state) = server.deps.state.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        if state.get_channel(msg.channel_id).is_none() {
            return server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                .await;
        }

        let storage = self.asset_storage(server);
        let (raw, ext) = if msg.copy_from_channel_id != 0 && msg.data_base64.is_empty() {
            if let Some(ref evaluator) = evaluator
                && !evaluator
                    .evaluate(
                        client.user_id(),
                        msg.copy_from_channel_id,
                        &Capability::VIEW_CHANNEL,
                    )
                    .allowed
            {
                return server
                    .send_role_error(client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            if state.get_channel(msg.copy_from_channel_id).is_none() {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "source channel not found",
                    )
                    .await;
            }
            let st = storage.clone();
            let src_name = msg.copy_from_channel_id.to_string();
            let read_res = tokio::task::spawn_blocking(move || st.read_image("icons", &src_name))
                .await
                .map_err(|e| AssetError::Io(e.to_string()))
                .and_then(|r| r);
            match read_res {
                Ok((bytes, src)) => (bytes, src.extension),
                Err(_) => {
                    return server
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
            match Self::decode_static_image_bounded(msg.data_base64).await {
                Ok(v) => v,
                Err(err) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                        .await;
                }
            }
        };

        let name = msg.channel_id.to_string();
        let handle = tokio::runtime::Handle::current();
        let outcome: Result<(), BackendError> = if let Some(cm) = self.channel_manager.as_ref() {
            let cm = Arc::clone(cm);
            let st_arc = Arc::clone(state);
            let ch_id = msg.channel_id;
            let name_op = name.clone();
            tokio::task::spawn_blocking(move || {
                handle.block_on(async move {
                    let mut inner_err: Option<BackendError> = None;
                    let res = cm
                        .with_channel_lifecycle(ch_id, || {
                            if st_arc.get_channel(ch_id).is_none() {
                                inner_err = Some(BackendError::NotFound);
                                return Err(noxa_channels::Error::ChannelNotFound);
                            }
                            if storage.write_image("icons", &name_op, ext, &raw).is_err() {
                                inner_err = Some(BackendError::Unavailable(
                                    "storing icon failed".to_string(),
                                ));
                                return Ok(());
                            }
                            if !st_arc.set_channel_has_icon(ch_id, true) {
                                let _ = storage.remove_image("icons", &name_op);
                                inner_err = Some(BackendError::NotFound);
                                return Err(noxa_channels::Error::ChannelNotFound);
                            }
                            Ok(())
                        })
                        .await;
                    if let Some(err) = inner_err {
                        Err(err)
                    } else {
                        match res {
                            Ok(()) => Ok(()),
                            Err(noxa_channels::Error::ChannelNotFound) => {
                                Err(BackendError::NotFound)
                            }
                            Err(err) => Err(BackendError::Unavailable(err.to_string())),
                        }
                    }
                })
            })
            .await
            .map_err(|e| BackendError::Unavailable(e.to_string()))
            .and_then(|r| r)
        } else if let Some(channels) = server.deps.channels.as_ref() {
            let channels = Arc::clone(channels);
            let st_arc = Arc::clone(state);
            let ch_id = msg.channel_id;
            let name_op = name.clone();
            tokio::task::spawn_blocking(move || {
                handle.block_on(channels.with_channel_lifecycle(
                    ch_id,
                    Box::new(move || {
                        if st_arc.get_channel(ch_id).is_none() {
                            return Err(BackendError::NotFound);
                        }
                        if storage.write_image("icons", &name_op, ext, &raw).is_err() {
                            return Err(BackendError::Unavailable(
                                "storing icon failed".to_string(),
                            ));
                        }
                        if !st_arc.set_channel_has_icon(ch_id, true) {
                            let _ = storage.remove_image("icons", &name_op);
                            return Err(BackendError::NotFound);
                        }
                        Ok(())
                    }),
                ))
            })
            .await
            .map_err(|e| BackendError::Unavailable(e.to_string()))
            .and_then(|r| r)
        } else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "channel manager unavailable",
                )
                .await;
        };

        if let Err(err) = outcome {
            return match err {
                BackendError::NotFound => {
                    server
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                        .await
                }
                _ => {
                    server
                        .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "storing icon failed")
                        .await
                }
            };
        }

        server.broadcast_event(
            EVENT_CHANNEL_ICON_CHANGED,
            &ChannelIconEvent {
                channel_id: msg.channel_id,
            },
        );
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                &client.unique_id(),
                "channel_icon_set",
                &name,
                "",
                &[msg.channel_id],
            )
            .await;
        }
        if acknowledge {
            return server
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

    /// Handles `MsgChannelIconGet` (`handleChannelIconGet` + `readChannelIcon`).
    pub async fn handle_channel_icon_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelIconGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed channel_icon_get: {err}"),
                    )
                    .await;
            }
        };
        let _role_guard = if server.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) =
                server.require_role_access(client, msg.channel_id, &Capability::VIEW_CHANNEL)
            {
                drop(guard);
                return server.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        let Some(state) = server.deps.state.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };

        let storage = self.asset_storage(server);
        let name = msg.channel_id.to_string();
        let handle = tokio::runtime::Handle::current();
        let read_res: Result<Option<(Vec<u8>, AssetImage)>, tokio::task::JoinError> =
            if let Some(cm) = self.channel_manager.as_ref() {
                let cm = Arc::clone(cm);
                let st_arc = Arc::clone(state);
                let ch_id = msg.channel_id;
                let name_op = name.clone();
                tokio::task::spawn_blocking(move || {
                    handle.block_on(async move {
                        let mut found = None;
                        let _ = cm
                            .with_channel_lifecycle(ch_id, || {
                                if st_arc.get_channel(ch_id).is_some_and(|ch| ch.has_icon)
                                    && let Ok(pair) = storage.read_image("icons", &name_op)
                                {
                                    found = Some(pair);
                                }
                                Ok(())
                            })
                            .await;
                        found
                    })
                })
                .await
            } else if let Some(channels) = server.deps.channels.as_ref() {
                let channels = Arc::clone(channels);
                let st_arc = Arc::clone(state);
                let ch_id = msg.channel_id;
                let name_op = name.clone();
                tokio::task::spawn_blocking(move || {
                    handle.block_on(async move {
                        let slot = Arc::new(Mutex::new(None));
                        let slot_op = Arc::clone(&slot);
                        let _ = channels
                            .with_channel_lifecycle(
                                ch_id,
                                Box::new(move || {
                                    if st_arc.get_channel(ch_id).is_some_and(|ch| ch.has_icon)
                                        && let Ok(pair) = storage.read_image("icons", &name_op)
                                    {
                                        *slot_op.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(pair);
                                    }
                                    Ok(())
                                }),
                            )
                            .await;
                        slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                    })
                })
                .await
            } else {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "channel manager unavailable",
                    )
                    .await;
            };
        let Ok(read_res) = read_res else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "reading icon failed")
                .await;
        };

        match read_res {
            Some((raw, img)) => {
                server
                    .write_message(
                        client,
                        MSG_CHANNEL_ICON_DATA,
                        &ChannelIconData {
                            channel_id: msg.channel_id,
                            data_base64: BASE64_STANDARD.encode(&raw),
                            content_type: img.content_type.to_string(),
                        },
                    )
                    .await
            }
            None => {
                server
                    .write_message(
                        client,
                        MSG_CHANNEL_ICON_DATA,
                        &ChannelIconData {
                            channel_id: msg.channel_id,
                            ..Default::default()
                        },
                    )
                    .await
            }
        }
    }

    async fn store_branding(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        target: BrandingTarget,
        data_base64: String,
        acknowledge: bool,
    ) -> Result<(), DispatchError> {
        let _role_guard = if server.deps.authority.is_some() {
            let guard = client.lock_role_request().await;
            if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_SERVER) {
                drop(guard);
                return server.send_role_error(client, origin, err).await;
            }
            Some(guard)
        } else {
            None
        };
        let (raw, ext) = match Self::decode_static_image_bounded(data_base64).await {
            Ok(v) => v,
            Err(err) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                    .await;
            }
        };
        let storage = self.asset_storage(server);
        let base = target.base;
        let write_res =
            tokio::task::spawn_blocking(move || storage.write_image("", base, ext, &raw))
                .await
                .map_err(|e| AssetError::Io(e.to_string()))
                .and_then(|r| r);
        if write_res.is_err() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "branding write failed",
                )
                .await;
        }
        let uid = client.unique_id();
        server.audit(&uid, target.action, "", ext).await;
        if target.base == "server_banner" {
            server.broadcast_event(
                EVENT_SERVER_BANNER_CHANGED,
                &BannerChangedEvent { by: &uid },
            );
        }
        acknowledge_asset(server, client, acknowledge, target.operation, "", "").await
    }

    /// Handles `MsgServerBannerSet` (`handleServerBannerSet`).
    pub async fn handle_server_banner_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerBannerSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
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
            server,
            client,
            origin,
            BrandingTarget {
                base: "server_banner",
                action: "server_banner_set",
                operation: MSG_SERVER_BANNER_SET,
            },
            msg.data_base64,
            msg.ack_requested,
        )
        .await
    }

    /// Handles `MsgServerBannerGet` (`handleServerBannerGet`).
    pub async fn handle_server_banner_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if let Err(err) = decode::<ServerBannerGet>(Some(frame)) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed server_banner_get: {err}"),
                )
                .await;
        }
        let storage = self.asset_storage(server);
        let read_res = tokio::task::spawn_blocking(move || storage.read_image("", "server_banner"))
            .await
            .map_err(|e| AssetError::Io(e.to_string()))
            .and_then(|r| r);
        match read_res {
            Ok((raw, img)) => {
                server
                    .write_message(
                        client,
                        MSG_SERVER_BANNER_DAT,
                        &ServerBannerData {
                            data_base64: BASE64_STANDARD.encode(&raw),
                            content_type: img.content_type.to_string(),
                        },
                    )
                    .await
            }
            Err(_) => {
                server
                    .write_message(client, MSG_SERVER_BANNER_DAT, &ServerBannerData::default())
                    .await
            }
        }
    }

    /// Handles `MsgServerIconSet` (`handleServerIconSet`).
    pub async fn handle_server_icon_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerIconSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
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
            server,
            client,
            origin,
            BrandingTarget {
                base: "server_icon",
                action: "server_icon_set",
                operation: MSG_SERVER_ICON_SET,
            },
            msg.data_base64,
            msg.ack_requested,
        )
        .await
    }

    /// Handles `MsgServerIconGet` (`handleServerIconGet`).
    pub async fn handle_server_icon_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerIconGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed server_icon_get: {err}"),
                    )
                    .await;
            }
        };
        let storage = self.asset_storage(server);
        let read_res = tokio::task::spawn_blocking(move || storage.read_image("", "server_icon"))
            .await
            .map_err(|e| AssetError::Io(e.to_string()))
            .and_then(|r| r);
        let (raw, img) = match read_res {
            Ok(v) => v,
            Err(_) => {
                return server
                    .write_message(client, MSG_SERVER_ICON_DATA, &ServerIconData::default())
                    .await;
            }
        };
        let Some((data_base64, chunk)) = asset_reply(&raw, msg.chunk) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "server icon offset out of range",
                )
                .await;
        };
        server
            .write_message(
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
}
