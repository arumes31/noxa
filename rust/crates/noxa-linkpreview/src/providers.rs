//! Provider-specific preview fetchers: YouTube, X, and video portals
//! (Vimeo, Dailymotion, Twitch, Whatnot).

use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

use crate::html_extract::public_page_preview;
use crate::html_extract::x_post_text;
use crate::transport::{HttpRequest, HttpResponse, RedirectDecision, TransportFuture};
use crate::url_guard::{
    encode_query_sorted, has_explicit_port, limit_preview_text, raw_https_host, strip_https_prefix,
};
use crate::{Error, MAX_HTML_BYTES, MAX_OEMBED_BYTES, MAX_REDIRECTS, MAX_URL_BYTES, USER_AGENT};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct YouTubePreview {
    pub title: String,
    pub author: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct XPostPreview {
    pub author: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPortalPreview {
    pub title: String,
    pub author: String,
    pub description: String,
    pub thumbnail: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub live_state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub starts_at: String,
}

fn deserialize_null_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

// --- Character-class validators matching Go's compiled regexes ---

fn is_youtube_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_numeric_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=20).contains(&bytes.len())
        && (b'1'..=b'9').contains(&bytes[0])
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

fn is_whatnot_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_whatnot_slug(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_whatnot_user(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
}

fn is_daily_id(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_twitch_clip(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_twitch_channel(s: &str) -> bool {
    (1..=25).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_daily_cdn(host: &str) -> bool {
    let Some(rest) = host.strip_prefix('s') else {
        return false;
    };
    rest == ".dmcdn.net"
        || (rest.len() == 11 && rest.as_bytes()[0].is_ascii_digit() && &rest[1..] == ".dmcdn.net")
}

fn is_twitch_clip_cdn(host: &str) -> bool {
    let Some(rest) = host.strip_prefix("clips-media-assets") else {
        return false;
    };
    rest == ".twitch.tv"
        || (rest.len() == 11 && rest.as_bytes()[0].is_ascii_digit() && &rest[1..] == ".twitch.tv")
}

// --- YouTube ---

/// Fetches YouTube oEmbed metadata for a validated 11-character video ID.
pub async fn fetch_youtube_preview<F>(
    video_id: &str,
    mut do_req: F,
) -> Result<YouTubePreview, Error>
where
    F: FnMut(HttpRequest) -> TransportFuture<'static>,
{
    if !is_youtube_video_id(video_id) {
        return Err(Error::detail("invalid YouTube video ID"));
    }
    let watch = format!("https://www.youtube.com/watch?v={video_id}");
    let query = encode_query_sorted(&[("format", "json"), ("url", &watch)]);
    let url = Url::parse(&format!("https://www.youtube.com/oembed?{query}"))
        .map_err(|_| Error::Unavailable)?;
    let mut req = HttpRequest::get(url);
    req.accept = Some("application/json".to_owned());
    req.max_body_bytes = MAX_OEMBED_BYTES;

    let resp: HttpResponse = do_req(req).await?;
    if resp.status != 200 {
        return Err(Error::detail(format!(
            "YouTube preview unavailable ({})",
            resp.status
        )));
    }
    if resp.body.len() > MAX_OEMBED_BYTES {
        return Err(Error::detail("YouTube preview too large"));
    }
    #[derive(Deserialize)]
    struct OEmbed {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        title: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        author_name: String,
    }
    let data: OEmbed =
        serde_json::from_slice(&resp.body).map_err(|e| Error::detail(e.to_string()))?;
    Ok(YouTubePreview {
        title: limit_preview_text(&data.title, 200),
        author: limit_preview_text(&data.author_name, 120),
    })
}

// --- X ---

/// Fetches X (Twitter) oEmbed metadata for a validated numeric post ID and
/// extracts inert plain text from its first `<p>` element.
pub async fn fetch_x_post_preview<F>(post_id: &str, mut do_req: F) -> Result<XPostPreview, Error>
where
    F: FnMut(HttpRequest) -> TransportFuture<'static>,
{
    if !is_numeric_id(post_id) {
        return Err(Error::detail("invalid X post ID"));
    }
    let status_url = format!("https://x.com/i/status/{post_id}");
    let query = encode_query_sorted(&[
        ("url", &status_url),
        ("omit_script", "true"),
        ("dnt", "true"),
        ("hide_thread", "true"),
    ]);
    let url = Url::parse(&format!("https://publish.x.com/oembed?{query}"))
        .map_err(|_| Error::Unavailable)?;
    let mut req = HttpRequest::get(url);
    req.accept = Some("application/json".to_owned());
    req.max_body_bytes = MAX_OEMBED_BYTES;

    let resp: HttpResponse = do_req(req).await?;
    if resp.status != 200 {
        return Err(Error::detail(format!(
            "x post preview unavailable ({})",
            resp.status
        )));
    }
    if resp.body.len() > MAX_OEMBED_BYTES {
        return Err(Error::detail("x post preview too large"));
    }
    #[derive(Deserialize)]
    struct OEmbed {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        author_name: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        html: String,
    }
    let data: OEmbed =
        serde_json::from_slice(&resp.body).map_err(|e| Error::detail(e.to_string()))?;
    let text = x_post_text(&data.html);
    if text.is_empty() {
        return Err(Error::detail("x post text unavailable"));
    }
    Ok(XPostPreview {
        author: limit_preview_text(&data.author_name, 120),
        text,
    })
}

// --- Video portals ---

/// Builds the fixed canonical HTTPS endpoint for a supported video portal
/// resource (`whatnot`, `vimeo`, `dailymotion`, `twitch`).
pub fn portal_preview_endpoint(provider: &str, resource: &str) -> Result<String, Error> {
    match provider {
        "whatnot" => {
            if resource == "home" {
                return Ok("https://www.whatnot.com/".to_owned());
            }
            if let Some((kind, id)) = resource.split_once(':') {
                let valid = (matches!(kind, "live" | "clip" | "listing") && is_whatnot_uuid(id))
                    || (kind == "s" && is_whatnot_slug(id))
                    || (kind == "user" && is_whatnot_user(id));
                if valid {
                    return Ok(format!("https://www.whatnot.com/{kind}/{id}"));
                }
            }
        }
        "vimeo" => {
            if is_numeric_id(resource) {
                let page = format!("https://vimeo.com/{resource}");
                let query = encode_query_sorted(&[("url", &page), ("maxwidth", "480")]);
                return Ok(format!("https://vimeo.com/api/oembed.json?{query}"));
            }
        }
        "dailymotion" => {
            if is_daily_id(resource) {
                let page = format!("https://www.dailymotion.com/video/{resource}");
                let query =
                    encode_query_sorted(&[("url", &page), ("format", "json"), ("maxwidth", "480")]);
                return Ok(format!(
                    "https://www.dailymotion.com/services/oembed?{query}"
                ));
            }
        }
        "twitch" => {
            if let Some((kind, id)) = resource.split_once(':') {
                match kind {
                    "clip" if is_twitch_clip(id) => {
                        return Ok(format!("https://clips.twitch.tv/{id}"));
                    }
                    "video" if is_numeric_id(id) => {
                        return Ok(format!("https://www.twitch.tv/videos/{id}"));
                    }
                    "channel" if is_twitch_channel(id) => {
                        return Ok(format!("https://www.twitch.tv/{id}"));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Err(Error::detail("invalid video portal resource"))
}

/// Validates that `value` is an allowlisted HTTPS thumbnail URL for `provider`
/// with no userinfo and no explicit port. Returns `""` when disallowed.
pub fn safe_portal_thumbnail(provider: &str, value: &str) -> String {
    if value.len() > MAX_URL_BYTES {
        return String::new();
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return String::new();
    }
    if strip_https_prefix(value).is_none() {
        return String::new();
    }
    if has_explicit_port(value).unwrap_or(true) {
        return String::new();
    }
    let Some(raw_host) = raw_https_host(value) else {
        return String::new();
    };
    if raw_host.is_empty() {
        return String::new();
    }
    let Ok(u) = Url::parse(value) else {
        return String::new();
    };
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
    {
        return String::new();
    }
    let host = raw_host.to_ascii_lowercase();
    let allowed = match provider {
        "whatnot" => {
            host == "images.whatnot.com"
                || host == "assets.whatnot.com"
                || host == "www.whatnot.com"
        }
        "twitch" => host == "static-cdn.jtvnw.net" || is_twitch_clip_cdn(&host),
        "vimeo" => host == "i.vimeocdn.com" || host == "secure-b.vimeocdn.com",
        "dailymotion" => is_daily_cdn(&host),
        _ => false,
    };
    if !allowed {
        return String::new();
    }
    u.into()
}

/// Enforces the portal redirect policy: only `whatnot` share links may
/// redirect, up to 2 hops (`via_len < 3`), and only to another recognized
/// public Whatnot HTTPS path (stripping query parameters). All other redirects
/// return [`RedirectDecision::Stop`] (Go's `http.ErrUseLastResponse`).
pub fn portal_preview_redirect(
    provider: &str,
    raw_target: &str,
    via_len: usize,
) -> RedirectDecision {
    if provider != "whatnot" || via_len >= MAX_REDIRECTS {
        return RedirectDecision::Stop;
    }
    if strip_https_prefix(raw_target).is_none() {
        return RedirectDecision::Stop;
    }
    if has_explicit_port(raw_target).unwrap_or(true) {
        return RedirectDecision::Stop;
    }
    let Some(raw_host) = raw_https_host(raw_target) else {
        return RedirectDecision::Stop;
    };
    if raw_host != "www.whatnot.com" && raw_host != "whatnot.com" {
        return RedirectDecision::Stop;
    }
    let Ok(mut u) = Url::parse(raw_target) else {
        return RedirectDecision::Stop;
    };
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
    {
        return RedirectDecision::Stop;
    }
    let resource = if u.path() == "/" {
        "home".to_owned()
    } else {
        let trimmed = u.path().trim_matches('/');
        let mut parts = trimmed.split('/');
        let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else {
            return RedirectDecision::Stop;
        };
        format!("{a}:{b}")
    };
    if portal_preview_endpoint("whatnot", &resource).is_err() {
        return RedirectDecision::Stop;
    }
    u.set_query(None);
    RedirectDecision::Follow(u)
}

/// Fetches and validates metadata for a supported video portal (`vimeo`,
/// `dailymotion`, `twitch`, `whatnot`).
pub async fn fetch_video_portal_preview<F>(
    provider: &str,
    resource: &str,
    mut do_req: F,
) -> Result<VideoPortalPreview, Error>
where
    F: FnMut(HttpRequest) -> TransportFuture<'static>,
{
    let endpoint = portal_preview_endpoint(provider, resource)?;
    let url = Url::parse(&endpoint).map_err(|_| Error::Unavailable)?;
    let page = provider == "twitch" || provider == "whatnot";

    let mut req = HttpRequest::get(url);
    req.user_agent = Some(USER_AGENT.to_owned());
    req.accept = Some(if page {
        "text/html".to_owned()
    } else {
        "application/json".to_owned()
    });
    req.max_body_bytes = if page {
        MAX_HTML_BYTES
    } else {
        MAX_OEMBED_BYTES
    };

    let resp: HttpResponse = do_req(req).await?;
    if resp.status != 200 {
        return Err(Error::detail(format!(
            "video preview unavailable ({})",
            resp.status
        )));
    }
    let mut result = if page {
        if resp.body.len() > MAX_HTML_BYTES {
            return Err(Error::detail("video preview too large"));
        }
        public_page_preview(&resp.body)
    } else {
        if resp.body.len() > MAX_OEMBED_BYTES {
            return Err(Error::detail("video preview too large"));
        }
        #[derive(Deserialize)]
        struct OEmbed {
            #[serde(default, deserialize_with = "deserialize_null_default")]
            title: String,
            #[serde(default, deserialize_with = "deserialize_null_default")]
            author_name: String,
            #[serde(default, deserialize_with = "deserialize_null_default")]
            description: String,
            #[serde(default, deserialize_with = "deserialize_null_default")]
            thumbnail_url: String,
        }
        let data: OEmbed =
            serde_json::from_slice(&resp.body).map_err(|e| Error::detail(e.to_string()))?;
        VideoPortalPreview {
            title: data.title,
            author: data.author_name,
            description: data.description,
            thumbnail: data.thumbnail_url,
            ..VideoPortalPreview::default()
        }
    };

    result.title = limit_preview_text(&result.title, 200);
    if result.author.is_empty()
        && provider == "whatnot"
        && let Some(user) = resource.strip_prefix("user:")
    {
        result.author = user.to_owned();
    }
    result.author = limit_preview_text(&result.author, 120);
    result.description = limit_preview_text(&result.description, 160);
    result.thumbnail = safe_portal_thumbnail(provider, &result.thumbnail);
    result.category = limit_preview_text(&result.category, 100);
    if provider != "twitch" && provider != "whatnot" {
        result.live_state.clear();
        result.category.clear();
        result.starts_at.clear();
    }
    if provider == "twitch" && !resource.starts_with("channel:") {
        result.live_state.clear();
        result.starts_at.clear();
    }
    if result.title.is_empty()
        || (provider == "twitch" && result.title == "Twitch")
        || (provider == "whatnot" && result.title.starts_with("· Whatnot"))
    {
        return Err(Error::detail("video preview metadata unavailable"));
    }
    Ok(result)
}
