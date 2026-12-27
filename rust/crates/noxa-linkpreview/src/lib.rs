//! Server-side inert link preview fetcher and metadata extractor (port of
//! `internal/linkpreview`).
//!
//! Retrieves bounded metadata without a browser, script engine, subprocess
//! runner, cookie jar, proxy, or local file access. Outbound fetches enforce
//! public-IP SSRF checks both on URLs and at dial time (DNS resolved once
//! and verified through [`noxa_netguard`] before connecting), re-validate
//! every redirect hop, cap response headers and bodies, and transcode any
//! thumbnail into a bounded JPEG data URL.

pub mod html_extract;
pub mod providers;
pub mod raster;
pub mod service;
pub mod transport;
pub mod url_guard;

use std::fmt;
use std::time::Duration;

pub use html_extract::{
    apply_portal_structured_data, public_page_preview, public_page_preview_at, x_post_text,
};
pub use providers::{
    VideoPortalPreview, XPostPreview, YouTubePreview, fetch_video_portal_preview,
    fetch_x_post_preview, fetch_youtube_preview, portal_preview_endpoint, portal_preview_redirect,
    safe_portal_thumbnail,
};
pub use raster::{MAX_JPEG_SCANS, jpeg_scans_within, raster};
pub use service::Service;
pub use transport::{
    HttpRequest, HttpResponse, RedirectDecision, SafeHttpsTransport, Transport, TransportFuture,
    resolved_dial,
};
pub use url_guard::{limit_preview_text, page_url, parse_media_type, site_key, site_of};

/// Bounds one preview, thumbnail included.
pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum accepted length of a preview URL or resource string in bytes.
pub const MAX_URL_BYTES: usize = 2048;
/// Maximum accepted length of a provider identifier in bytes.
pub const MAX_PROVIDER_BYTES: usize = 20;
/// Maximum concurrent preview fetches across all sites.
pub const MAX_SLOTS: usize = 8;
/// Maximum cached preview entries.
pub const MAX_CACHE_ENTRIES: usize = 64;
/// Cache lifetime for a successful preview.
pub const CACHE_TTL: Duration = Duration::from_secs(60);
/// Maximum HTML response size in bytes (256 KiB).
pub const MAX_HTML_BYTES: usize = 256 * 1024;
/// Maximum oEmbed JSON response size in bytes (64 KiB).
pub const MAX_OEMBED_BYTES: usize = 64 * 1024;
/// Maximum raw image response size in bytes (2 MiB).
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum transcoded JPEG thumbnail size in bytes (200 KiB).
pub const MAX_THUMBNAIL_BYTES: usize = 200 * 1024;
/// Maximum HTTP response header block size in bytes (16 KiB).
pub const MAX_RESPONSE_HEADER_BYTES: usize = 16 << 10;
/// Maximum redirects followed for a single request.
pub const MAX_REDIRECTS: usize = 3;
/// User-Agent sent on metadata requests.
pub const USER_AGENT: &str = "noXaLinkPreview/1.0";

/// Errors returned by link preview validation, fetching, and decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Generic service-level unavailable error (`"link preview unavailable"`).
    Unavailable,
    /// Transcoded thumbnail exceeded [`MAX_THUMBNAIL_BYTES`].
    ThumbnailTooLarge,
    /// Provider-specific or detail error message matching Go's internal helpers.
    Detail(String),
}

impl Error {
    pub fn detail(msg: impl Into<String>) -> Self {
        Self::Detail(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("link preview unavailable"),
            Self::ThumbnailTooLarge => f.write_str("thumbnail too large"),
            Self::Detail(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {}
