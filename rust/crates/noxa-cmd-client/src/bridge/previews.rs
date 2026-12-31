//! Link previews: asks the connected server for page, video, post and picture previews.
//!
//! Only links of messages in the open channel are looked up. Private messages never are:
//! their links would tell the server what the conversation is about.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use egui::ColorImage;
use noxa_client::app::PREVIEW_THUMBNAIL_PREFIX;
use noxa_netproto::LinkPreviewResult;
use noxa_ui::{
    LinkPreviews, PreviewContent, PreviewEntry, PreviewKey, PreviewProvider, PreviewState,
    ToastTone, message_wants_preview, sanitize_display_text, sanitize_multiline_text,
};
use url::Url;

use super::chat::current_view_scope;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::{ChatScope, ClientUiBridge};

/// A preview that failed is tried again after this time, then after twice and so on.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const MAX_AUTOMATIC_ATTEMPTS: u8 = 3;
/// Live states of video portals go out of date quickly (`preview-metadata.js`).
const PORTAL_LIFETIME: Duration = Duration::from_secs(60);
/// The server sends at most 640 × 640.
const MAX_IMAGE_SIDE: u32 = 1024;
/// Cards show pictures small; only linked pictures can be opened full size.
const CARD_IMAGE_SIDE: u32 = 480;

/// A preview as the worker task hands it back.
#[derive(Debug)]
pub struct LoadedPreview {
    content: PreviewContent,
    image: Option<Arc<ColorImage>>,
}

/// Requests of one server tab. The server answers one preview per user at a time.
#[derive(Default)]
pub(super) struct PreviewQueue {
    /// With the message that asks, which is checked again before the request leaves.
    waiting: VecDeque<(u64, PreviewKey)>,
    running: Option<PreviewKey>,
    /// The conversation the waiting requests belong to, and whether the tab was connected.
    view: Option<(ChatScope, bool)>,
}

impl ClientUiBridge {
    fn link_previews_enabled(&self) -> bool {
        self.settings_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .link_previews
            != Some(false)
    }

    fn tab_previews(&mut self, tab_id: &str) -> Option<&mut LinkPreviews> {
        self.ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            .map(|s| &mut s.link_previews)
    }

    /// Whether this message, in the open channel, may ask the server for `key`.
    fn may_request_preview(&self, tab_id: &str, message_id: u64, key: &PreviewKey) -> bool {
        let scope = self
            .ui_state
            .active_server()
            .filter(|s| s.tab_id == tab_id)
            .and_then(current_view_scope);
        self.link_previews_enabled()
            && matches!(scope, Some(ChatScope::Channel(_)))
            && scope
                .and_then(|scope| self.scoped_messages.get(&(tab_id.to_owned(), scope)))
                .and_then(|messages| messages.iter().find(|m| m.id == message_id))
                .is_some_and(|m| {
                    !m.is_system
                        && !self.is_blocked(&m.author_uid)
                        && message_wants_preview(&sanitize_multiline_text(&m.text), key)
                })
    }

    pub(super) fn action_load_link_preview(
        &mut self,
        tab_id: String,
        message_id: u64,
        key: PreviewKey,
    ) {
        self.sync_link_previews();
        let allowed = self.may_request_preview(&tab_id, message_id, &key);
        let Some(previews) = self.tab_previews(&tab_id) else {
            return;
        };
        if !allowed {
            // Without an expiry it is not asked for again while it stays on screen.
            if let Some(entry) = previews.entries.get_mut(&key) {
                entry.state = PreviewState::Failed;
            }
            return;
        }
        if !previews.begin_load(&key) {
            return;
        }
        let queue = self.preview_queues.entry(tab_id.clone()).or_default();
        if queue.running.as_ref() != Some(&key) && queue.waiting.iter().all(|(_, k)| *k != key) {
            queue.waiting.push_back((message_id, key));
        }
        self.start_next_preview(&tab_id);
    }

    fn start_next_preview(&mut self, tab_id: &str) {
        let Some(queue) = self.preview_queues.get_mut(tab_id) else {
            return;
        };
        if queue.running.is_some() {
            return;
        }
        let mut waiting = std::mem::take(&mut queue.waiting);
        let next = loop {
            let Some((message_id, key)) = waiting.pop_front() else {
                break None;
            };
            if self.may_request_preview(tab_id, message_id, &key) {
                break Some(key);
            }
            // Another message with this link can ask again.
            if let Some(previews) = self.tab_previews(tab_id) {
                previews.entries.remove(&key);
            }
        };
        let queue = self.preview_queues.entry(tab_id.to_owned()).or_default();
        queue.waiting = waiting;
        queue.running.clone_from(&next);
        let Some(key) = next else {
            return;
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let tab = tab_id.to_owned();
        let request = key.clone();
        let started = self.spawn_task(async move {
            let loaded = app
                .server_link_preview_with_source(&tab, request.provider.wire(), &request.resource)
                .await;
            let result = match loaded {
                Ok((result, blocked)) => {
                    let provider = request.provider;
                    tokio::task::spawn_blocking(move || {
                        loaded_preview(provider, &result, blocked.as_deref())
                    })
                    .await
                    .map_err(|e| e.to_string())
                }
                Err(e) => Err(e),
            };
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::LinkPreviewLoaded {
                        tab_id: tab,
                        key: request,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        });
        if !started {
            self.outcome_link_preview_loaded(
                tab_id.to_owned(),
                key,
                Err("async runtime is unavailable".to_owned()),
            );
        }
    }

    pub(super) fn outcome_link_preview_loaded(
        &mut self,
        tab_id: String,
        key: PreviewKey,
        result: Result<LoadedPreview, String>,
    ) {
        if let Some(queue) = self.preview_queues.get_mut(&tab_id) {
            queue.running = None;
        }
        // Gone when the previews were turned off or the conversation was left meanwhile.
        if let Some(entry) = self
            .tab_previews(&tab_id)
            .and_then(|p| p.entries.get_mut(&key))
        {
            apply_result(entry, &key, result);
        }
        self.start_next_preview(&tab_id);
    }

    /// The video cannot play here; the caller opens it in the browser.
    pub(crate) fn video_player_failed(&mut self, reason: &str) {
        tracing::warn!(reason, "inline video player");
        for srv in &mut self.ui_state.servers {
            srv.link_previews.player = None;
        }
        self.push_toast(
            "Video opened in the browser",
            &format!("It cannot play in the chat: {reason}."),
            ToastTone::Warn,
        );
    }

    /// Follows the privacy setting and the open conversation: requests that still wait for
    /// a conversation nobody looks at any more are dropped.
    pub(super) fn sync_link_previews(&mut self) {
        let enabled = self.link_previews_enabled();
        let active = self.ui_state.active_server_idx;
        let servers = &mut self.ui_state.servers;
        self.preview_queues
            .retain(|tab, _| servers.iter().any(|s| s.tab_id == *tab));
        for (idx, srv) in servers.iter_mut().enumerate() {
            // Nobody looks at the conversation of a tab in the background.
            let view = current_view_scope(srv)
                .filter(|_| idx == active)
                .map(|scope| (scope, srv.connected));
            let queue = self.preview_queues.entry(srv.tab_id.clone()).or_default();
            srv.link_previews.enabled = enabled;
            if queue.view != view {
                srv.pictures.forget_failures();
            }
            if !enabled {
                queue.waiting.clear();
                srv.link_previews = LinkPreviews::default();
            } else if queue.view != view {
                queue.waiting.clear();
                srv.link_previews.lightbox = None;
                srv.link_previews.player = None;
                srv.link_previews.drop_stale(Instant::now());
            }
            queue.view = view;
            // The video ends with its message, or when an edit removes its link.
            if let Some(player) = &srv.link_previews.player {
                let key = PreviewKey {
                    provider: PreviewProvider::YouTube,
                    resource: player.video_id.clone(),
                };
                let message = srv.messages.iter().find(|m| m.id == player.message_id);
                if !message
                    .is_some_and(|m| message_wants_preview(&sanitize_multiline_text(&m.text), &key))
                {
                    srv.link_previews.player = None;
                }
            }
        }
    }
}

fn apply_result(entry: &mut PreviewEntry, key: &PreviewKey, result: Result<LoadedPreview, String>) {
    let now = Instant::now();
    match result {
        // A linked picture is only a picture: without one there is nothing to show.
        Ok(loaded)
            if key.provider != PreviewProvider::Image
                || loaded.image.is_some()
                || loaded.content.image_blocked =>
        {
            entry.state = PreviewState::Ready(loaded.content);
            entry.image = loaded.image;
            entry.texture = None;
            entry.attempts = 0;
            entry.expires = key.provider.is_portal().then(|| now + PORTAL_LIFETIME);
        }
        failed => {
            if let Err(error) = failed {
                tracing::debug!(provider = key.provider.wire(), %error, "link preview failed");
            }
            entry.state = PreviewState::Failed;
            entry.attempts = entry.attempts.saturating_add(1);
            // Pictures are loaded by a click only, so they are never retried by themselves.
            entry.expires = (key.provider != PreviewProvider::Image
                && entry.attempts < MAX_AUTOMATIC_ATTEMPTS)
                .then(|| now + RETRY_AFTER * u32::from(entry.attempts));
        }
    }
}

/// Cleans up and decodes a server answer. Slow: runs on a worker thread.
fn loaded_preview(
    provider: PreviewProvider,
    result: &LinkPreviewResult,
    blocked: Option<&str>,
) -> LoadedPreview {
    let fit = if provider == PreviewProvider::Image {
        MAX_IMAGE_SIDE
    } else {
        CARD_IMAGE_SIDE
    };
    let image = result
        .thumbnail
        .strip_prefix(PREVIEW_THUMBNAIL_PREFIX)
        .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
        .and_then(|jpeg| noxa_client_win32::decode_bounded_image_rgba(&jpeg, MAX_IMAGE_SIDE, fit))
        .map(|(w, h, rgba)| {
            Arc::new(ColorImage::from_rgba_unmultiplied(
                [w as usize, h as usize],
                &rgba,
            ))
        });
    LoadedPreview {
        content: preview_content(provider, result, blocked),
        image,
    }
}

fn short(text: &str, max: usize) -> String {
    sanitize_display_text(text)
        .trim()
        .chars()
        .take(max)
        .collect()
}

fn preview_content(
    provider: PreviewProvider,
    result: &LinkPreviewResult,
    blocked: Option<&str>,
) -> PreviewContent {
    let text = if result.text.is_empty() {
        short(&result.description, 200)
    } else {
        sanitize_multiline_text(&result.text)
            .trim()
            .chars()
            .take(2000)
            .collect()
    };
    let mut details = Vec::new();
    match result.live_state.as_str() {
        "live" => details.push("Live".to_owned()),
        "offline" => details.push("Offline".to_owned()),
        "scheduled" => details.extend(start_time(&result.starts_at).map(|t| format!("Starts {t}"))),
        _ => {}
    }
    if provider == PreviewProvider::Whatnot && !result.author.is_empty() {
        details.push(format!("Seller: {}", short(&result.author, 120)));
    }
    if provider == PreviewProvider::Twitch && !result.category.is_empty() {
        details.push(format!("Category: {}", short(&result.category, 100)));
    }
    PreviewContent {
        title: short(&result.title, 200),
        author: short(&result.author, 120),
        text,
        broadcast: details.join(" · "),
        live: result.live_state == "live",
        image_blocked: blocked.is_some(),
        blocked_host: blocked
            .and_then(|url| Url::parse(url).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .and_then(|url| url.host_str().map(|host| short(host, 100)))
            .unwrap_or_default(),
    }
}

/// `2027-01-02T18:30:00Z`, as the server sends it, for people.
fn start_time(rfc3339: &str) -> Option<String> {
    let valid = rfc3339.len() >= 17
        && rfc3339.ends_with('Z')
        && rfc3339.bytes().zip(*b"0000-00-00T00:00").all(|(b, p)| {
            if p == b'0' {
                b.is_ascii_digit()
            } else {
                b == p
            }
        });
    valid.then(|| format!("{} {} UTC", &rfc3339[..10], &rfc3339[11..16]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_text_is_cleaned_and_shortened() {
        let result = LinkPreviewResult {
            title: format!("Evil\u{202e}{}", "x".repeat(500)),
            author: "Shop\nLtd".to_owned(),
            live_state: "scheduled".to_owned(),
            starts_at: "2027-01-02T18:30:00Z".to_owned(),
            category: "Chess".to_owned(),
            ..Default::default()
        };
        let whatnot = preview_content(
            PreviewProvider::Whatnot,
            &result,
            Some("http://cdn.evil.example/secret?token=1"),
        );
        assert_eq!(whatnot.title.chars().count(), 200);
        assert!(!whatnot.title.contains('\u{202e}'));
        assert!(!whatnot.author.contains('\n'));
        assert!(
            whatnot
                .broadcast
                .starts_with("Starts 2027-01-02 18:30 UTC · Seller: ")
        );
        assert!(whatnot.image_blocked);
        assert_eq!(whatnot.blocked_host, "cdn.evil.example");

        let twitch = preview_content(PreviewProvider::Twitch, &result, None);
        assert!(twitch.broadcast.ends_with("Category: Chess"));
        assert!(!twitch.image_blocked);
        for bad in [
            "",
            "soon",
            "2027-01-02",
            "2027-01-02T18:3€€Z",
            "2027-01-02T18-30:00Z",
        ] {
            assert_eq!(start_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn failures_are_retried_a_few_times_but_pictures_only_by_hand() {
        let mut previews = LinkPreviews::default();
        let key = |provider| PreviewKey {
            provider,
            resource: "x".to_owned(),
        };
        let (page, picture) = (key(PreviewProvider::Web), key(PreviewProvider::Image));
        for attempt in 1..=3 {
            assert!(previews.begin_load(&page));
            let entry = previews.entries.get_mut(&page).unwrap();
            apply_result(entry, &page, Err("busy".to_owned()));
            assert_eq!(entry.expires.is_some(), attempt < 3);
        }
        assert!(previews.begin_load(&picture));
        let empty = LoadedPreview {
            content: PreviewContent::default(),
            image: None,
        };
        let entry = previews.entries.get_mut(&picture).unwrap();
        apply_result(entry, &picture, Ok(empty));
        assert_eq!(entry.state, PreviewState::Failed);
        assert_eq!(entry.expires, None);
    }
}
