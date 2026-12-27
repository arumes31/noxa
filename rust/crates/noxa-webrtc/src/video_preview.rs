//! Bounded JPEG screen-share preview cache with rate limiting and strict
//! dimension/decode validation (`video_preview.go`).

use std::collections::HashMap;
use std::fmt;
use std::io::Cursor;
use std::sync::Mutex;

use image::ImageReader;
use noxa_gocompat_time::Time;

use crate::rtp::{MILLISECOND, SECOND, SLOT_SCREEN};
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
    jpeg: Vec<u8>,
    captured: Time,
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
                && now.sub(last_attempt) < PREVIEW_ATTEMPT_INTERVAL
            {
                return Err(VideoPreviewError::TooFrequent);
            }
            state.budgets.insert(publisher.to_owned(), now);
        }

        // Validate JPEG header dimensions and perform full decode outside locks.
        let reader = ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg);
        let (width, height) = reader
            .into_dimensions()
            .map_err(|_| VideoPreviewError::InvalidDimensions)?;
        if !(1..=MAX_PREVIEW_WIDTH).contains(&width) || !(1..=MAX_PREVIEW_HEIGHT).contains(&height)
        {
            return Err(VideoPreviewError::InvalidDimensions);
        }
        ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg)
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
        if let Some(prev) = state.previews.get(&key)
            && !prev.captured.is_zero()
            && now.sub(prev.captured) < PREVIEW_CAPTURE_INTERVAL
        {
            return Err(VideoPreviewError::TooFrequent);
        }
        state.previews.insert(
            key,
            StoredPreview {
                jpeg: data.to_vec(),
                captured: now,
            },
        );
        Ok(())
    }

    /// Reads the cached preview for `(publisher, slot)` if authorized
    /// (`VideoPreview`). Returns `Ok(None)` when no preview has been stored yet.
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
            Some(prev) if !prev.captured.is_zero() => Ok(Some((
                prev.jpeg.clone(),
                prev.captured.unix_nano() / MILLISECOND,
            ))),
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
}
