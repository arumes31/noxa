//! Loaded link previews and the inline video player of one server tab.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use egui::{ColorImage, LayerId, Rect, TextureHandle};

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

/// The one playing video. It exists only after the user pressed play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPlayer {
    pub message_id: u64,
    /// Exact 11-character YouTube ID.
    pub video_id: String,
    /// Opened by "Open in browser".
    pub url: String,
}

/// Where the video was drawn in this frame, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerArea {
    pub rect: Rect,
    /// Part of `rect` inside the scroll area.
    pub clip: Rect,
    pub layer: LayerId,
}

/// Previews of one server tab. Disabled until the host confirms the privacy setting.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LinkPreviews {
    pub enabled: bool,
    pub entries: HashMap<PreviewKey, PreviewEntry>,
    pub player: Option<VideoPlayer>,
    /// Set while the video is on screen; the host takes it after every frame.
    pub player_area: Option<PlayerArea>,
    /// Scrolls the chat to the video once.
    pub reveal_player: bool,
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

    /// Marks `key` as being loaded. `false`: too much is loading already, try again later.
    #[must_use]
    pub fn begin_load(&mut self, key: &PreviewKey) -> bool {
        if !self.entries.contains_key(key) && self.entries.len() >= MAX_PREVIEW_ENTRIES {
            // shortcut: evicts any finished entry, not the oldest; matters only beyond 128 links.
            let victim = self
                .entries
                .iter()
                .find(|(_, e)| e.state != PreviewState::Loading)
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else {
                return false;
            };
            self.entries.remove(&victim);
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
        true
    }

    /// Forgets everything that is not a current, successful preview, so that it is loaded
    /// again when it is shown the next time.
    pub fn drop_stale(&mut self, now: Instant) {
        self.entries.retain(|_, entry| {
            matches!(entry.state, PreviewState::Ready(_)) && entry.expires.is_none_or(|at| at > now)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PreviewProvider;

    #[test]
    fn the_limit_also_holds_while_everything_is_loading() {
        let key = |i: usize| PreviewKey {
            provider: PreviewProvider::Web,
            resource: i.to_string(),
        };
        let mut previews = LinkPreviews::default();
        for i in 0..MAX_PREVIEW_ENTRIES {
            assert!(previews.begin_load(&key(i)));
        }
        assert!(!previews.begin_load(&key(MAX_PREVIEW_ENTRIES)));
        assert!(previews.begin_load(&key(0)), "known entries may reload");
        previews.entries.get_mut(&key(7)).unwrap().state = PreviewState::Failed;
        assert!(previews.begin_load(&key(MAX_PREVIEW_ENTRIES)));
        assert_eq!(previews.entries.len(), MAX_PREVIEW_ENTRIES);
        assert!(!previews.entries.contains_key(&key(7)));
    }
}
