//! Animated GIF/WebP avatar container preflight & full-frame validation,
//! previous-avatar 30-day storage & daily pruning, and bounded TTL avatar
//! chunk cache (port of `internal/server/avatar_animation.go` and
//! `internal/server/avatar_cache.go`).

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, DynamicImage, ImageDecoder};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::asset_handlers::{
    AssetError, AssetImageFormat, AssetStorage, MAX_ASSET_IMAGE_BYTES, MAX_ASSET_IMAGE_DIMENSION,
    MAX_ASSET_IMAGE_PIXELS, asset_format_for_decoder, inspect_asset_image, skip_gif_sub_blocks,
    validate_asset_image, with_asset_image_decode_slot,
};

/// Maximum frames permitted in an animated GIF or WebP avatar.
pub const MAX_AVATAR_FRAMES: usize = 300;

/// Maximum cumulative decoded pixels (`width * height * frames`) for an
/// animated avatar (16 megapixels).
pub const MAX_AVATAR_ANIMATION_PIXELS: u64 = 16 * 1024 * 1024;

/// Directory under `FileRoot` holding each user's previous avatar for fast
/// reconnect/revert re-selection.
pub const AVATAR_PREVIOUS_DIR: &str = "avatars-previous";

/// Retention window for replaced avatars (30 days).
pub const AVATAR_PREVIOUS_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Lifetime of an in-memory chunked avatar download cache entry (1 minute).
pub const AVATAR_CHUNK_CACHE_TTL: Duration = Duration::from_secs(60);

/// Maximum concurrent entries retained in [`AvatarChunkCache`].
pub const AVATAR_CHUNK_CACHE_SIZE: usize = 64;

/// Reports whether `(w, h)` fits within avatar dimension and pixel caps.
#[must_use]
pub fn avatar_dimensions(w: u32, h: u32) -> bool {
    w > 0
        && h > 0
        && w <= MAX_ASSET_IMAGE_DIMENSION
        && h <= MAX_ASSET_IMAGE_DIMENSION
        && u64::from(w).saturating_mul(u64::from(h)) <= MAX_ASSET_IMAGE_PIXELS
}

/// Computes the lowercase hex SHA-256 digest of avatar bytes (`avatarSum`).
#[must_use]
pub fn avatar_sum(raw: &[u8]) -> String {
    let sum = Sha256::digest(raw);
    hex::encode(sum)
}

/// One validated animated WebP frame extracted during container preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarWebPFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub alpha: bool,
}

fn uint24(b: &[u8]) -> u32 {
    u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16)
}

fn put24(b: &mut [u8], n: u32) {
    b[0] = (n & 0xff) as u8;
    b[1] = ((n >> 8) & 0xff) as u8;
    b[2] = ((n >> 16) & 0xff) as u8;
}

/// Parses a WebP `VP8 ` keyframe or `VP8L` lossless bitstream header and
/// validates its encoded pixel dimensions against [`MAX_ASSET_IMAGE_DIMENSION`]
/// and [`MAX_ASSET_IMAGE_PIXELS`] before any full pixel decoder allocates memory.
pub(crate) fn webp_bitstream_dimensions(
    chunk_type: &[u8; 4],
    data: &[u8],
) -> Result<(u32, u32), AssetError> {
    match chunk_type {
        b"VP8 " => {
            if data.len() < 10 || (data[0] & 0x01) != 0 || data[3..6] != [0x9d, 0x01, 0x2a] {
                return Err(AssetError::Invalid(
                    "malformed WebP VP8 bitstream header".to_string(),
                ));
            }
            let w = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
            let h = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
            if !avatar_dimensions(w, h) {
                return Err(AssetError::Invalid(
                    "WebP VP8 bitstream dimensions exceed limit".to_string(),
                ));
            }
            Ok((w, h))
        }
        b"VP8L" => {
            if data.len() < 5 || data[0] != 0x2f {
                return Err(AssetError::Invalid(
                    "malformed WebP VP8L bitstream header".to_string(),
                ));
            }
            let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
            if (bits >> 29) != 0 {
                return Err(AssetError::Invalid(
                    "unsupported WebP VP8L bitstream version".to_string(),
                ));
            }
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            if !avatar_dimensions(w, h) {
                return Err(AssetError::Invalid(
                    "WebP VP8L bitstream dimensions exceed limit".to_string(),
                ));
            }
            Ok((w, h))
        }
        _ => Err(AssetError::Invalid(
            "unexpected WebP image chunk".to_string(),
        )),
    }
}

/// Parses one WebP RIFF chunk at `pos`, returning `(fourcc, payload, next_pos)`.
pub fn webp_chunk(raw: &[u8], pos: usize) -> Result<([u8; 4], &[u8], usize), AssetError> {
    if pos > raw.len() || raw.len() - pos < 8 {
        return Err(AssetError::Invalid("truncated WebP chunk".to_string()));
    }
    let n = u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
    let end = pos
        .checked_add(8)
        .and_then(|v| v.checked_add(n))
        .ok_or_else(|| AssetError::Invalid("invalid WebP chunk length/padding".to_string()))?;
    let pad = n % 2;
    let next = end
        .checked_add(pad)
        .ok_or_else(|| AssetError::Invalid("invalid WebP chunk length/padding".to_string()))?;
    if next > raw.len() || (pad != 0 && raw[end] != 0) {
        return Err(AssetError::Invalid(
            "invalid WebP chunk length/padding".to_string(),
        ));
    }
    let name = [raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]];
    Ok((name, &raw[pos + 8..end], next))
}

/// Structural preflight for animated (or single-frame) GIF avatars enforcing
/// frame count, canvas/frame bounds, reserved bits, and cumulative pixel cap
/// (`preflightAvatarGIF` in `avatar_animation.go`).
pub fn preflight_avatar_gif(raw: &[u8]) -> Result<(), AssetError> {
    let bad = || {
        AssetError::Invalid(
            "invalid or excessive GIF animation (max 300 frames / 16 megapixels)".to_string(),
        )
    };
    if raw.len() < 13 {
        return Err(bad());
    }
    let w = u32::from(u16::from_le_bytes([raw[6], raw[7]]));
    let h = u32::from(u16::from_le_bytes([raw[8], raw[9]]));
    if !avatar_dimensions(w, h) {
        return Err(bad());
    }
    let mut pos: usize = 13;
    if raw[10] & 0x80 != 0 {
        let gct = 3usize << ((raw[10] & 0x07) + 1);
        pos = pos.checked_add(gct).ok_or_else(bad)?;
        if pos > raw.len() {
            return Err(bad());
        }
    }
    let mut frames: usize = 0;
    while pos < raw.len() {
        match raw[pos] {
            0x3b => {
                if pos != raw.len() - 1 || frames == 0 {
                    return Err(bad());
                }
                return Ok(());
            }
            0x21 => {
                if raw.len() - pos < 2 {
                    return Err(bad());
                }
                if raw[pos + 1] == 0xf9
                    && (raw.len() - pos < 8
                        || raw[pos + 2] != 4
                        || raw[pos + 7] != 0
                        || (raw[pos + 3] & 0xe0) != 0
                        || ((raw[pos + 3] >> 2) & 7) > 3)
                {
                    return Err(bad());
                }
                pos = skip_gif_sub_blocks(raw, pos + 2).map_err(|_| bad())?;
            }
            0x2c => {
                if raw.len() - pos < 10 {
                    return Err(bad());
                }
                frames += 1;
                let total_pixels = u64::from(w)
                    .checked_mul(u64::from(h))
                    .and_then(|p| p.checked_mul(frames as u64))
                    .ok_or_else(bad)?;
                if frames > MAX_AVATAR_FRAMES || total_pixels > MAX_AVATAR_ANIMATION_PIXELS {
                    return Err(bad());
                }
                let x = u32::from(u16::from_le_bytes([raw[pos + 1], raw[pos + 2]]));
                let y = u32::from(u16::from_le_bytes([raw[pos + 3], raw[pos + 4]]));
                let fw = u32::from(u16::from_le_bytes([raw[pos + 5], raw[pos + 6]]));
                let fh = u32::from(u16::from_le_bytes([raw[pos + 7], raw[pos + 8]]));
                let packed = raw[pos + 9];
                if !avatar_dimensions(fw, fh)
                    || x.checked_add(fw).is_none_or(|end| end > w)
                    || y.checked_add(fh).is_none_or(|end| end > h)
                    || (packed & 0x18) != 0
                {
                    return Err(bad());
                }
                pos += 10;
                if packed & 0x80 != 0 {
                    let lct = 3usize << ((packed & 0x07) + 1);
                    pos = pos.checked_add(lct).ok_or_else(bad)?;
                }
                if pos >= raw.len() {
                    return Err(bad());
                }
                pos += 1; // LZW minimum code size
                pos = skip_gif_sub_blocks(raw, pos).map_err(|_| bad())?;
            }
            _ => return Err(bad()),
        }
    }
    Err(bad())
}

/// Structural preflight for animated WebP avatars (`preflightAvatarWebP` in
/// `avatar_animation.go`), extracting every `ANMF` frame bitstream for full
/// validation.
pub fn preflight_avatar_webp(raw: &[u8]) -> Result<Vec<AvatarWebPFrame>, AssetError> {
    let bad = || {
        AssetError::Invalid(
            "invalid or excessive WebP animation (max 300 frames / 16 megapixels)".to_string(),
        )
    };
    if raw.len() < 30 {
        return Err(bad());
    }
    let riff_declared = u64::from(u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]))
        .checked_add(8)
        .ok_or_else(bad)?;
    if riff_declared != raw.len() as u64 {
        return Err(bad());
    }
    let (name, header, mut pos) = webp_chunk(raw, 12).map_err(|_| bad())?;
    if &name != b"VP8X"
        || header.len() != 10
        || (header[0] & 0x02) == 0
        || (header[0] & 0xc1) != 0
        || header[1] != 0
        || header[2] != 0
        || header[3] != 0
    {
        return Err(bad());
    }
    let w = uint24(&header[4..7]).saturating_add(1);
    let h = uint24(&header[7..10]).saturating_add(1);
    if !avatar_dimensions(w, h) {
        return Err(bad());
    }

    let mut frames = Vec::new();
    let mut anim = false;
    let mut icc = false;
    while pos < raw.len() {
        let (chunk_name, data, next) = webp_chunk(raw, pos)?;
        pos = next;
        match &chunk_name {
            b"VP8X" | b"VP8 " | b"VP8L" | b"ALPH" => return Err(bad()),
            b"ICCP" => {
                if icc || anim || !frames.is_empty() {
                    return Err(bad());
                }
                icc = true;
            }
            b"ANIM" => {
                if anim || !frames.is_empty() || data.len() != 6 {
                    return Err(bad());
                }
                anim = true;
            }
            b"ANMF" => {
                if !anim
                    || data.len() < 16
                    || (data[15] & 0xfc) != 0
                    || frames.len() >= MAX_AVATAR_FRAMES
                {
                    return Err(bad());
                }
                let x = uint24(&data[0..3]).checked_mul(2).ok_or_else(bad)?;
                let y = uint24(&data[3..6]).checked_mul(2).ok_or_else(bad)?;
                let fw = uint24(&data[6..9]).saturating_add(1);
                let fh = uint24(&data[9..12]).saturating_add(1);
                let total_pixels = u64::from(w)
                    .checked_mul(u64::from(h))
                    .and_then(|p| p.checked_mul((frames.len() + 1) as u64))
                    .ok_or_else(bad)?;
                if !avatar_dimensions(fw, fh)
                    || x.checked_add(fw).is_none_or(|end| end > w)
                    || y.checked_add(fh).is_none_or(|end| end > h)
                    || total_pixels > MAX_AVATAR_ANIMATION_PIXELS
                {
                    return Err(bad());
                }
                let sub = &data[16..];
                let mut at = 0usize;
                let mut alpha = false;
                let mut image_seen = false;
                while at < sub.len() {
                    let (typ, sub_data, after) = webp_chunk(sub, at)?;
                    at = after;
                    match &typ {
                        b"ALPH" => {
                            if alpha || image_seen {
                                return Err(bad());
                            }
                            alpha = true;
                        }
                        b"VP8 " => {
                            if image_seen {
                                return Err(bad());
                            }
                            let (bw, bh) =
                                webp_bitstream_dimensions(&typ, sub_data).map_err(|_| bad())?;
                            if bw != fw || bh != fh {
                                return Err(AssetError::Invalid(
                                    "WebP frame bitstream dimensions disagree".to_string(),
                                ));
                            }
                            image_seen = true;
                        }
                        b"VP8L" => {
                            if image_seen || alpha {
                                return Err(bad());
                            }
                            let (bw, bh) =
                                webp_bitstream_dimensions(&typ, sub_data).map_err(|_| bad())?;
                            if bw != fw || bh != fh {
                                return Err(AssetError::Invalid(
                                    "WebP frame bitstream dimensions disagree".to_string(),
                                ));
                            }
                            image_seen = true;
                        }
                        _ => return Err(bad()),
                    }
                }
                if !image_seen {
                    return Err(bad());
                }
                frames.push(AvatarWebPFrame {
                    data: sub.to_vec(),
                    width: fw,
                    height: fh,
                    alpha,
                });
            }
            _ => {}
        }
    }
    if !anim || frames.is_empty() {
        return Err(bad());
    }
    Ok(frames)
}

/// Validates an uploaded avatar image: static PNG/JPEG/WebP, or animated
/// GIF/WebP within strict frame and megapixel bounds (`inspectAvatarImage`).
pub fn inspect_avatar_image(raw: &[u8]) -> Result<AssetImageFormat, AssetError> {
    if raw.is_empty() || raw.len() > MAX_ASSET_IMAGE_BYTES {
        return Err(AssetError::Invalid(
            "avatar must be at most 256 KiB".to_string(),
        ));
    }
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        preflight_avatar_gif(raw)?;
        return with_asset_image_decode_slot(|| {
            let decoder = GifDecoder::new(Cursor::new(raw))
                .map_err(|e| AssetError::Invalid(format!("invalid GIF frame: {e}")))?;
            let frames = decoder
                .into_frames()
                .collect_frames()
                .map_err(|e| AssetError::Invalid(format!("invalid GIF frame: {e}")))?;
            if frames.is_empty() || frames.len() > MAX_AVATAR_FRAMES {
                return Err(AssetError::Invalid(
                    "invalid or excessive GIF animation".to_string(),
                ));
            }
            asset_format_for_decoder("gif")
                .ok_or_else(|| AssetError::Invalid("unsupported gif format".to_string()))
        });
    }
    if raw.len() >= 30
        && &raw[..4] == b"RIFF"
        && &raw[8..16] == b"WEBPVP8X"
        && (raw[20] & 0x02) != 0
    {
        let frames = preflight_avatar_webp(raw)?;
        return with_asset_image_decode_slot(|| {
            for f in &frames {
                let total_len = 30usize
                    .checked_add(f.data.len())
                    .ok_or_else(|| AssetError::Invalid("WebP frame size overflow".to_string()))?;
                let riff_payload = u32::try_from(total_len - 8)
                    .map_err(|_| AssetError::Invalid("WebP frame size overflow".to_string()))?;
                let mut body = vec![0u8; total_len];
                body[0..4].copy_from_slice(b"RIFF");
                body[4..8].copy_from_slice(&riff_payload.to_le_bytes());
                body[8..16].copy_from_slice(b"WEBPVP8X");
                body[16..20].copy_from_slice(&10u32.to_le_bytes());
                if f.alpha {
                    body[20] = 16;
                }
                put24(&mut body[24..27], f.width - 1);
                put24(&mut body[27..30], f.height - 1);
                body[30..].copy_from_slice(&f.data);

                let mut decoder = WebPDecoder::new(Cursor::new(&body)).map_err(|_| {
                    AssetError::Invalid("WebP frame bitstream dimensions disagree".to_string())
                })?;
                let mut limits = image::Limits::default();
                limits.max_image_width = Some(MAX_ASSET_IMAGE_DIMENSION);
                limits.max_image_height = Some(MAX_ASSET_IMAGE_DIMENSION);
                limits.max_alloc = Some(64 * 1024 * 1024);
                decoder
                    .set_limits(limits)
                    .map_err(|_| AssetError::Invalid("WebP frame exceeds decode limits".into()))?;
                if decoder.dimensions() != (f.width, f.height) {
                    return Err(AssetError::Invalid(
                        "WebP frame bitstream dimensions disagree".to_string(),
                    ));
                }
                let img = DynamicImage::from_decoder(decoder)
                    .map_err(|_| AssetError::Invalid("invalid WebP frame bitstream".to_string()))?;
                if img.width() != f.width || img.height() != f.height {
                    return Err(AssetError::Invalid(
                        "invalid WebP frame bitstream".to_string(),
                    ));
                }
            }
            asset_format_for_decoder("webp")
                .ok_or_else(|| AssetError::Invalid("unsupported webp format".to_string()))
        });
    }
    inspect_asset_image(raw)
}

/// Decodes and validates a base64-encoded avatar (`decodeAvatarImage`).
pub fn decode_avatar_image(encoded: &str) -> Result<(Vec<u8>, &'static str), AssetError> {
    let max_b64 = MAX_ASSET_IMAGE_BYTES.div_ceil(3) * 4;
    if encoded.len() > max_b64 {
        return Err(AssetError::Invalid(
            "avatar too large (max 256 KiB)".to_string(),
        ));
    }
    let raw = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| AssetError::Invalid("invalid base64 avatar".to_string()))?;
    let format = inspect_avatar_image(&raw)
        .map_err(|e| AssetError::Invalid(format!("invalid avatar: {e}")))?;
    Ok((raw, format.extension))
}

/// Validates stored image bytes according to the directory's policy:
/// `"avatars"` and `"avatars-previous"` permit bounded animated GIF/WebP,
/// whereas icons/emojis/banners remain strictly static
/// (`validateImageForDirectory`).
pub fn validate_image_for_directory(
    raw: &[u8],
    extension: &str,
    dir: &str,
) -> Result<(), AssetError> {
    if dir != "avatars" && dir != AVATAR_PREVIOUS_DIR {
        return validate_asset_image(raw, extension);
    }
    let fmt = inspect_avatar_image(raw)?;
    if fmt.extension != extension {
        return Err(AssetError::Invalid(
            "avatar content does not match extension".to_string(),
        ));
    }
    Ok(())
}

/// Cached validated avatar bytes for chunked download continuation.
#[derive(Debug, Clone)]
pub struct AvatarChunkEntry {
    pub raw: Vec<u8>,
    pub content_type: String,
    pub at: Instant,
}

/// Bounded TTL cache for chunked avatar downloads (`avatarChunkCache`),
/// tracking a monotonic invalidation generation per key so an in-flight disk
/// read cannot repopulate stale bytes after a concurrent avatar update.
#[derive(Default)]
pub struct AvatarChunkCache {
    state: Mutex<AvatarChunkCacheState>,
}

#[derive(Default)]
struct AvatarChunkCacheState {
    entries: HashMap<String, AvatarChunkEntry>,
    generations: HashMap<String, u64>,
    epoch_floor: u64,
}

impl AvatarChunkCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Captures the current invalidation generation for `key` before reading
    /// avatar bytes from disk.
    #[must_use]
    pub fn generation(&self, key: &str) -> u64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.generations.get(key).copied().unwrap_or(st.epoch_floor)
    }

    /// Returns a fresh cached entry, evicting it if older than [`AVATAR_CHUNK_CACHE_TTL`].
    #[must_use]
    pub fn get(&self, key: &str, now: Instant) -> Option<AvatarChunkEntry> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = st.entries.get(key)?;
        if now.saturating_duration_since(entry.at) > AVATAR_CHUNK_CACHE_TTL {
            st.entries.remove(key);
            return None;
        }
        Some(entry.clone())
    }

    /// Invalidates any cached entry for `key` and advances its monotonic
    /// generation so concurrent stale readers cannot reinsert old bytes.
    pub fn delete(&self, key: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.entries.remove(key);
        let next = st
            .generations
            .get(key)
            .copied()
            .unwrap_or(st.epoch_floor)
            .saturating_add(1);
        if st.generations.len() >= AVATAR_CHUNK_CACHE_SIZE * 16 && !st.generations.contains_key(key)
        {
            let max_gen = st
                .generations
                .values()
                .copied()
                .max()
                .unwrap_or(st.epoch_floor)
                .max(next);
            st.generations.clear();
            st.epoch_floor = max_gen;
        } else {
            st.generations.insert(key.to_string(), next);
        }
    }

    fn insert_locked(
        map: &mut HashMap<String, AvatarChunkEntry>,
        key: String,
        entry: AvatarChunkEntry,
    ) {
        let now = entry.at;
        map.retain(|_, old| now.saturating_duration_since(old.at) <= AVATAR_CHUNK_CACHE_TTL);
        while !map.contains_key(&key) && map.len() >= AVATAR_CHUNK_CACHE_SIZE {
            let Some(oldest) = map.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) else {
                break;
            };
            map.remove(&oldest);
        }
        map.insert(key, entry);
    }

    /// Inserts `entry` only if `key`'s invalidation generation still matches
    /// `expected_gen`. Returns `true` if inserted, `false` if rejected as stale.
    pub fn put_if_current(&self, key: String, entry: AvatarChunkEntry, expected_gen: u64) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let current_gen = st.generations.get(&key).copied().unwrap_or(st.epoch_floor);
        if current_gen != expected_gen {
            return false;
        }
        Self::insert_locked(&mut st.entries, key, entry);
        true
    }

    /// Inserts `entry`, sweeping expired entries first and evicting the oldest
    /// entry if still at [`AVATAR_CHUNK_CACHE_SIZE`].
    pub fn put(&self, key: String, entry: AvatarChunkEntry) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::insert_locked(&mut st.entries, key, entry);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Spawns a daily background task that prunes expired entries from
/// `avatars-previous` until `stop_rx` signals `true` (`pruneAvatarsDaily`).
pub fn spawn_avatar_pruner(
    storage: AssetStorage,
    mut stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if *stop_rx.borrow() {
            return;
        }
        let period = Duration::from_secs(24 * 60 * 60);
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            let st = storage.clone();
            match tokio::task::spawn_blocking(move || st.prune_avatar_previous(SystemTime::now()))
                .await
            {
                Ok(Ok(n)) if n > 0 => {
                    tracing::info!(removed = n, "pruned previous avatars");
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "pruning previous avatars failed");
                }
                Err(err) => {
                    tracing::warn!(error = %err, "pruning previous avatars task failed");
                }
            }
            tokio::select! {
                _ = stop_rx.wait_for(|&stopped| stopped) => return,
                _ = interval.tick() => {}
            }
        }
    })
}
