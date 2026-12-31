//! Server-proxied link, image, video-portal, X, and YouTube previews
//! (port of `client/link_preview.go`, `client/video_portal_preview.go`,
//! `client/x_preview.go`, and `client/youtube_preview.go`).

use std::time::Duration;

use noxa_netproto::{
    LinkPreviewRequest, LinkPreviewResult, MSG_LINK_PREVIEW_REQUEST, MSG_LINK_PREVIEW_RESULT,
    decode,
};

use super::App;

/// Video-portal preview payload (`VideoPortalPreview` in `client/video_portal_preview.go`).
pub type VideoPortalPreview = LinkPreviewResult;

/// X (Twitter) post preview payload (`XPostPreview` in `client/x_preview.go`).
pub type XPostPreview = LinkPreviewResult;

/// YouTube video/stream preview payload (`YouTubePreview` in `client/youtube_preview.go`).
pub type YouTubePreview = LinkPreviewResult;

/// Maximum thumbnail data-URI size accepted from a server (`link_preview.go`).
pub const MAX_PREVIEW_THUMBNAIL_BYTES: usize = 280_000;

/// Required data-URI prefix for server-returned thumbnails so a legacy or
/// hostile server cannot trigger a client-side HTTP fetch (`link_preview.go`).
pub const PREVIEW_THUMBNAIL_PREFIX: &str = "data:image/jpeg;base64,";

/// Timeout for server link-preview requests (`link_preview.go`).
pub const LINK_PREVIEW_TIMEOUT: Duration = Duration::from_secs(12);

/// Sanitizes a server-returned thumbnail data URI in place: rejects anything
/// larger than [`MAX_PREVIEW_THUMBNAIL_BYTES`] or without
/// [`PREVIEW_THUMBNAIL_PREFIX`].
pub fn sanitize_preview_thumbnail(result: &mut LinkPreviewResult) {
    if result.thumbnail.len() > MAX_PREVIEW_THUMBNAIL_BYTES
        || !result.thumbnail.starts_with(PREVIEW_THUMBNAIL_PREFIX)
    {
        result.thumbnail.clear();
    }
}

impl App {
    /// Requests a server-proxied image preview for `tab_id` (`ImagePreviewForTab`).
    pub async fn image_preview_for_tab(
        &self,
        tab_id: &str,
        resource: &str,
    ) -> Result<LinkPreviewResult, String> {
        self.server_link_preview(tab_id, "image", resource).await
    }

    /// Requests a server-proxied web link preview for `tab_id` (`LinkPreviewForTab`).
    pub async fn link_preview_for_tab(
        &self,
        tab_id: &str,
        resource: &str,
    ) -> Result<LinkPreviewResult, String> {
        self.server_link_preview(tab_id, "web", resource).await
    }

    /// Requests a server-proxied video-portal preview for `tab_id`
    /// (`VideoPortalPreviewForTab`).
    pub async fn video_portal_preview_for_tab(
        &self,
        tab_id: &str,
        provider: &str,
        resource: &str,
    ) -> Result<VideoPortalPreview, String> {
        self.server_link_preview(tab_id, provider, resource).await
    }

    /// Requests a server-proxied X post preview for `tab_id` (`XPostPreviewForTab`).
    pub async fn x_post_preview_for_tab(
        &self,
        tab_id: &str,
        resource: &str,
    ) -> Result<XPostPreview, String> {
        self.server_link_preview(tab_id, "x", resource).await
    }

    /// Requests a server-proxied YouTube preview for `tab_id` (`YouTubePreviewForTab`).
    pub async fn youtube_preview_for_tab(
        &self,
        tab_id: &str,
        resource: &str,
    ) -> Result<YouTubePreview, String> {
        self.server_link_preview(tab_id, "youtube", resource).await
    }

    /// Shared server-proxied preview implementation (`serverLinkPreview`).
    pub async fn server_link_preview(
        &self,
        tab_id: &str,
        provider: &str,
        resource: &str,
    ) -> Result<LinkPreviewResult, String> {
        self.server_link_preview_with_source(tab_id, provider, resource)
            .await
            .map(|(result, _)| result)
    }

    /// Like [`Self::server_link_preview`], plus the thumbnail reference that was removed
    /// because it was not picture data from the server. Never fetch it: it only serves to
    /// tell the user which host was blocked.
    pub async fn server_link_preview_with_source(
        &self,
        tab_id: &str,
        provider: &str,
        resource: &str,
    ) -> Result<(LinkPreviewResult, Option<String>), String> {
        let cm = self.require_tab_cm(tab_id)?;
        let settings = self.get_settings();
        if settings.link_previews == Some(false) {
            return Err("link previews disabled".to_owned());
        }
        let snap = cm.session_snapshot();
        if !snap.caps.link_preview {
            return Err("server link previews unavailable".to_owned());
        }
        if !snap.connected {
            return Err("not connected".to_owned());
        }
        let req = LinkPreviewRequest {
            provider: provider.to_owned(),
            resource: resource.to_owned(),
        };
        let frame = cm
            .request_on(
                snap.epoch,
                MSG_LINK_PREVIEW_REQUEST,
                MSG_LINK_PREVIEW_RESULT,
                &req,
                LINK_PREVIEW_TIMEOUT,
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut result = decode::<LinkPreviewResult>(Some(&frame)).map_err(|e| e.to_string())?;
        let blocked = (!result.thumbnail.is_empty() && !result.thumbnail.starts_with("data:"))
            .then(|| result.thumbnail.clone());
        sanitize_preview_thumbnail(&mut result);
        Ok((result, blocked))
    }
}
