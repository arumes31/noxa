//! Server-side link preview control handler with per-user single-in-flight
//! admission and delegation to `noxa-linkpreview` (port of
//! `internal/server/link_preview.go`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use noxa_linkpreview::{MAX_PROVIDER_BYTES, MAX_URL_BYTES, Service as LinkPreviewService};
use noxa_netproto::{Frame, LinkPreviewRequest, MSG_LINK_PREVIEW_RESULT, MessageType, decode};

use crate::files_assets_ext::FilesAssetsExtension;
use crate::hub::{Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_UNAVAILABLE, TcpServer};

/// Upper bound on concurrent unique users tracked in [`PreviewInFlightTracker`].
pub const MAX_INFLIGHT_PREVIEW_USERS: usize = 4096;

/// Tracks one active link-preview fetch per user unique ID so a single account
/// cannot monopolize all global `noxa-linkpreview` slots.
#[derive(Default)]
pub struct PreviewInFlightTracker {
    active: Arc<Mutex<HashSet<String>>>,
}

/// RAII guard releasing a user's in-flight preview slot on drop.
pub struct PreviewInFlightGuard {
    active: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for PreviewInFlightGuard {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl PreviewInFlightTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves the single in-flight slot for `unique_id`, returning `None` if
    /// that user already has a fetch running or the global tracker cap is hit.
    #[must_use]
    pub fn try_acquire(&self, unique_id: &str) -> Option<PreviewInFlightGuard> {
        let mut set = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if set.contains(unique_id) || set.len() >= MAX_INFLIGHT_PREVIEW_USERS {
            return None;
        }
        let key = unique_id.to_string();
        set.insert(key.clone());
        Some(PreviewInFlightGuard {
            active: Arc::clone(&self.active),
            key,
        })
    }

    /// Manually marks `unique_id` busy (useful for deterministic concurrency tests).
    pub fn mark_busy(&self, unique_id: &str) {
        let mut set = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if set.len() < MAX_INFLIGHT_PREVIEW_USERS {
            set.insert(unique_id.to_string());
        }
    }

    /// Releases a manually marked `unique_id`.
    pub fn release(&self, unique_id: &str) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(unique_id);
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl FilesAssetsExtension {
    /// Returns the underlying link preview service.
    #[must_use]
    pub fn link_preview_service(&self) -> &LinkPreviewService {
        &self.preview_service
    }

    /// Returns the per-user in-flight preview tracker.
    #[must_use]
    pub fn preview_in_flight(&self) -> &PreviewInFlightTracker {
        &self.preview_in_flight
    }

    /// Handles `MsgLinkPreviewRequest` (`handleLinkPreview` in `link_preview.go`).
    pub async fn handle_link_preview(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let req = match decode::<LinkPreviewRequest>(Some(frame)) {
            Ok(r)
                if r.resource.len() <= MAX_URL_BYTES && r.provider.len() <= MAX_PROVIDER_BYTES =>
            {
                r
            }
            _ => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid link preview")
                    .await;
            }
        };
        if !client.is_authed() || client.rules_blocked() || client.session_revoked() {
            return Ok(());
        }

        // One in-flight fetch per user keeps a session from holding every global slot.
        let key = client.unique_id();
        let Some(_inflight_guard) = self.preview_in_flight.try_acquire(&key) else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "link preview busy")
                .await;
        };

        let result = match self.preview_service.preview(req).await {
            Ok(res) => res,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "link preview unavailable",
                    )
                    .await;
            }
        };
        if !client.is_authed() || client.rules_blocked() || client.session_revoked() {
            return Ok(());
        }
        server
            .write_message(client, MSG_LINK_PREVIEW_RESULT, &result)
            .await
    }
}
