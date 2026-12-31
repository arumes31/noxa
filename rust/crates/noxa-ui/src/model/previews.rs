//! Loaded link previews of one server tab.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use egui::{ColorImage, TextureHandle};

use super::links::PreviewKey;

/// Cached previews per server tab (`preview-metadata.js`).
pub const MAX_PREVIEW_ENTRIES: usize = 128;

/// Text of a loaded preview, already cleaned and shortened for display.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PreviewContent {
    pub title: String,
    pub author: String,
    /// Post text (X) or page description.
    pub text: String,
    /// Live state, category, seller and start time, joined for one line.
    pub broadcast: String,
    pub live: bool,
    /// The image did not come from the server and was therefore not loaded.
    pub image_blocked: bool,
    /// Host of a blocked image, when it has one worth showing.
    pub blocked_host: String,
}

/// Load state of one preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewState {
    Loading,
    Ready(PreviewContent),
    Failed,
}

/// One cached preview.
#[derive(Clone, PartialEq)]
pub struct PreviewEntry {
    pub state: PreviewState,
    /// Decoded picture waiting for its upload to the GPU.
    pub image: Option<Arc<ColorImage>>,
    pub texture: Option<TextureHandle>,
    /// Out of date after this moment. Failures are then tried again, everything else when
    /// the conversation is opened the next time.
    pub expires: Option<Instant>,
    /// Failed attempts so far.
    pub attempts: u8,
}

impl PreviewEntry {
    /// The picture, uploaded to the GPU on first use.
    pub fn texture(&mut self, ctx: &egui::Context) -> Option<TextureHandle> {
        if let Some(image) = self.image.take() {
            self.texture =
                Some(ctx.load_texture("link-preview", image, egui::TextureOptions::LINEAR));
        }
        self.texture.clone()
    }
}

impl std::fmt::Debug for PreviewEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewEntry")
            .field("state", &self.state)
            .field(
                "has_image",
                &(self.image.is_some() || self.texture.is_some()),
            )
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

/// Previews of one server tab. Disabled until the host confirms the privacy setting.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LinkPreviews {
    pub enabled: bool,
    pub entries: HashMap<PreviewKey, PreviewEntry>,
    /// Picture shown full size.
    pub lightbox: Option<PreviewKey>,
}

impl LinkPreviews {
    /// Whether `key` must be requested now: never loaded, or failed some time ago.
    #[must_use]
    pub fn needs_load(&self, key: &PreviewKey, now: Instant) -> bool {
        self.entries.get(key).is_none_or(|entry| {
            entry.state == PreviewState::Failed && entry.expires.is_some_and(|at| at <= now)
        })
    }

    /// Marks `key` as being loaded.
    pub fn begin_load(&mut self, key: &PreviewKey) {
        if !self.entries.contains_key(key) && self.entries.len() >= MAX_PREVIEW_ENTRIES {
            // shortcut: evicts any finished entry, not the oldest; matters only beyond 128 links.
            let victim = self
                .entries
                .iter()
                .find(|(_, e)| e.state != PreviewState::Loading)
                .map(|(k, _)| k.clone());
            if let Some(victim) = victim {
                self.entries.remove(&victim);
            }
        }
        let entry = self.entries.entry(key.clone()).or_insert(PreviewEntry {
            state: PreviewState::Loading,
            image: None,
            texture: None,
            expires: None,
            attempts: 0,
        });
        entry.state = PreviewState::Loading;
        entry.expires = None;
    }

    /// Forgets everything that is not a current, successful preview, so that it is loaded
    /// again when it is shown the next time.
    pub fn drop_stale(&mut self, now: Instant) {
        self.entries.retain(|_, entry| {
            matches!(entry.state, PreviewState::Ready(_)) && entry.expires.is_none_or(|at| at > now)
        });
    }
}
