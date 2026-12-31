//! Bounded JPEG screen-share preview cache with rate limiting and strict
//! dimension/decode validation (`video_preview.go`).

use std::collections::HashMap;
use std::fmt;
use std::io::Cursor;
use std::sync::Mutex;

use image::ImageReader;
use noxa_gocompat_time::Time;

use crate::rtp::{SECOND, SLOT_SCREEN, unix_milli};
use crate::video_watch::PublicationKey;

/// Maximum JPEG preview size in bytes (`video_preview.go:MaxPreviewBytes`).
pub const MAX_PREVIEW_BYTES: usize = 48 * 1024;
/// Maximum allowed preview width in pixels.
pub const MAX_PREVIEW_WIDTH: u32 = 640;
/// Maximum allowed preview height in pixels.
pub const MAX_PREVIEW_HEIGHT: u32 = 360;
/// Minimum interval between upload attempts per publisher.
pub const PREVIEW_ATTEMPT_INTERVAL: i64 = 2 * SECOND;
/// Minimum interval between committed preview updates per publication.
pub const PREVIEW_CAPTURE_INTERVAL: i64 = 110 * SECOND;

/// Errors returned by [`VideoPreviewCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPreviewError {
    InvalidPreview,
    PublicationUnavailable,
    TooFrequent,
    InvalidDimensions,
    InvalidJpeg,
}

impl fmt::Display for VideoPreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPreview => write!(f, "invalid video preview"),
            Self::PublicationUnavailable => write!(f, "video publication is no longer available"),
            Self::TooFrequent => write!(f, "video preview update too frequent"),
            Self::InvalidDimensions => write!(f, "invalid video preview dimensions"),
            Self::InvalidJpeg => write!(f, "invalid video preview JPEG"),
        }
    }
}

impl std::error::Error for VideoPreviewError {}

#[derive(Debug, Clone, Default)]
struct StoredPreview {
    generation: u64,
    jpeg: Vec<u8>,
    captured: Time,
}

fn preview_image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PREVIEW_WIDTH);
    limits.max_image_height = Some(MAX_PREVIEW_HEIGHT);
    limits.max_alloc = Some(4 * 1024 * 1024);
    limits
}

#[derive(Debug, Default)]
struct PreviewState {
    previews: HashMap<PublicationKey, StoredPreview>,
    budgets: HashMap<String, Time>,
}

/// Validates and caches bounded screen-share preview JPEGs (`video_preview.go`).
#[derive(Debug, Default)]
pub struct VideoPreviewCache {
    state: Mutex<PreviewState>,
}

impl VideoPreviewCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates, decodes, and stores a screen-share JPEG preview at `now`
    /// (`SetVideoPreview`). `is_active_publication` is invoked both before and
    /// after JPEG decoding (without holding internal locks during decoding).
    pub fn set_video_preview<F>(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        data: &[u8],
        now: Time,
        mut is_active_publication: F,
    ) -> Result<(), VideoPreviewError>
    where
        F: FnMut(&str, &str, u64) -> bool,
    {
        if slot != SLOT_SCREEN || data.is_empty() || data.len() > MAX_PREVIEW_BYTES {
            return Err(VideoPreviewError::InvalidPreview);
        }
        if generation == 0 || !is_active_publication(publisher, slot, generation) {
            return Err(VideoPreviewError::PublicationUnavailable);
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&last_attempt) = state.budgets.get(publisher)
                && !last_attempt.is_zero()
                && now >= last_attempt
                && now.sub(last_attempt) < PREVIEW_ATTEMPT_INTERVAL
            {
                return Err(VideoPreviewError::TooFrequent);
            }
            state.budgets.insert(publisher.to_owned(), now);
        }

        // Validate JPEG header dimensions and perform full decode outside locks.
        let mut reader = ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg);
        reader.limits(preview_image_limits());
        let (width, height) = reader
            .into_dimensions()
            .map_err(|_| VideoPreviewError::InvalidDimensions)?;
        if !(1..=MAX_PREVIEW_WIDTH).contains(&width) || !(1..=MAX_PREVIEW_HEIGHT).contains(&height)
        {
            return Err(VideoPreviewError::InvalidDimensions);
        }
        let mut decoder = ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg);
        decoder.limits(preview_image_limits());
        decoder
            .decode()
            .map_err(|_| VideoPreviewError::InvalidJpeg)?;

        if generation == 0 || !is_active_publication(publisher, slot, generation) {
            return Err(VideoPreviewError::PublicationUnavailable);
        }
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .previews
            .get(&key)
            .is_some_and(|prev| prev.generation > generation)
        {
            // The next share has already stored its own.
            return Err(VideoPreviewError::PublicationUnavailable);
        }
        if let Some(prev) = state.previews.get(&key)
            && prev.generation == generation
            && !prev.captured.is_zero()
            && now >= prev.captured
            && now.sub(prev.captured) < PREVIEW_CAPTURE_INTERVAL
        {
            return Err(VideoPreviewError::TooFrequent);
        }
        state.previews.insert(
            key,
            StoredPreview {
                generation,
                jpeg: data.to_vec(),
                captured: now,
            },
        );
        Ok(())
    }

    /// Reads the cached preview for `(publisher, slot, generation)` if authorized
    /// (`VideoPreview`). Returns `Ok(None)` when no preview has been stored yet
    /// for this generation.
    pub fn video_preview(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        authorized: bool,
    ) -> Result<Option<(Vec<u8>, i64)>, VideoPreviewError> {
        if !authorized || generation == 0 {
            return Err(VideoPreviewError::PublicationUnavailable);
        }
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.previews.get(&key) {
            Some(prev) if prev.generation == generation && !prev.captured.is_zero() => {
                Ok(Some((prev.jpeg.clone(), unix_milli(prev.captured))))
            }
            _ => Ok(None),
        }
    }

    /// Removes any cached preview for `(publisher, slot)`.
    pub fn remove(&self, publisher: &str, slot: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.previews.remove(&PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        });
    }

    /// Removes the cached preview of an ended publication, but not that of a
    /// newer one.
    pub fn remove_generation(&self, publisher: &str, slot: &str, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.previews.retain(|key, preview| {
            key.publisher != publisher || key.slot != slot || preview.generation > generation
        });
    }

    /// Removes all cached previews and upload-rate budgets for `publisher` on peer disconnect.
    pub fn remove_publisher(&self, publisher: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.budgets.remove(publisher);
        state.previews.retain(|k, _| k.publisher != publisher);
    }
}
