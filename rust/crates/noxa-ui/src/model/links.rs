//! Links in chat text (`markdown.js`, `external-url.js`): where they are, whether they
//! may be opened, and which preview card they get (`youtube-previews.js`, `x-previews.js`,
//! `video-portal-previews.js`).

use super::markdown::{Block, Kind, Look, parse_blocks, parse_spans};
use url::Url;

use super::text::is_safe_http_url;

/// Longest link the server accepts for a preview; longer ones are never real links.
const MAX_LINK_BYTES: usize = 2048;
/// Cards per provider and message, as in the original renderers.
pub const MAX_PREVIEWS_PER_PROVIDER: usize = 3;

/// Whether `raw` may be shown as a clickable link: http(s) with a host, no credentials,
/// no control, bidirectional or white-space characters, and no backslash (browsers read it
/// as `/`, so `https://good.example\.evil.example` would not open what it shows).
#[must_use]
pub fn is_clickable_url(raw: &str) -> bool {
    raw.len() <= MAX_LINK_BYTES
        && !raw.contains('\\')
        && is_safe_http_url(raw)
        && Url::parse(raw).is_ok_and(|url| url.host_str().is_some_and(|host| !host.is_empty()))
}

/// The host a browser will really contact, in its ASCII form, so that look-alike letters
/// show up as `xn--…`.
#[must_use]
pub fn link_host(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Length of the URL at the start of `text`, or `None` when there is no clickable one.
/// Closing punctuation belongs to the sentence, not to the link.
#[must_use]
pub fn autolink_len(text: &str) -> Option<usize> {
    let has_scheme = |scheme: &str| {
        text.get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    };
    if !has_scheme("https://") && !has_scheme("http://") {
        return None;
    }
    let mut end = text
        .find(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '`'))
        .unwrap_or(text.len());
    if end > 2 * MAX_LINK_BYTES {
        return None;
    }
    // How many closing brackets of each kind have no opening one.
    let surplus = |open, close| {
        let link = &text[..end];
        link.matches(close)
            .count()
            .saturating_sub(link.matches(open).count())
    };
    let mut surplus = [surplus('(', ')'), surplus('[', ']'), surplus('{', '}')];
    let mut unbalanced = |kind: usize| {
        let cut = surplus[kind] > 0;
        surplus[kind] = surplus[kind].saturating_sub(1);
        cut
    };
    while let Some(last) = text[..end].chars().next_back() {
        let trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '~' | '|' | '…' | '。' | '，' => {
                true
            }
            ')' => unbalanced(0),
            ']' => unbalanced(1),
            '}' => unbalanced(2),
            _ => false,
        };
        if !trim {
            break;
        }
        end -= last.len_utf8();
    }
    is_clickable_url(&text[..end]).then_some(end)
}

/// A markdown link or image at the start of the text: `[label](url)` or `![label](url)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownLink<'a> {
    pub label: &'a str,
    pub url: &'a str,
    pub image: bool,
    /// Bytes the whole construct takes.
    pub len: usize,
}

/// Parses a markdown link at the start of `text`. Unsafe targets stay literal text.
#[must_use]
pub fn markdown_link(text: &str) -> Option<MarkdownLink<'_>> {
    let image = text.starts_with('!');
    let rest = text.strip_prefix('!').unwrap_or(text).strip_prefix('[')?;
    let close = rest
        .char_indices()
        .take_while(|(_, c)| !matches!(c, '\n' | '['))
        .find(|(i, c)| *c == ']' && rest[i + 1..].starts_with('('))?
        .0;
    let label = &rest[..close];
    let target = &rest[close + 2..];
    // The target ends at the closing bracket that is not part of the URL itself.
    let mut depth = 0usize;
    let end = target.char_indices().find_map(|(i, c)| match c {
        '(' => {
            depth += 1;
            // CommonMark's limit; without one, many open brackets take for ever.
            (depth > 32).then_some(usize::MAX)
        }
        ')' if depth == 0 => Some(i),
        ')' => {
            depth -= 1;
            None
        }
        '\n' => Some(usize::MAX),
        _ => None,
    })?;
    let inner = target.get(..end)?;
    // An optional title is dropped: the tooltip always shows the real target.
    let url = inner
        .trim()
        .split_once(char::is_whitespace)
        .map_or(inner.trim(), |(url, _title)| url);
    if !is_clickable_url(url) {
        return None;
    }
    Some(MarkdownLink {
        label,
        url,
        image,
        len: usize::from(image) + 1 + close + 2 + end + 1,
    })
}

/// Whether an autolink may start at `index`: not inside a word.
#[must_use]
pub fn is_link_boundary(text: &str, index: usize) -> bool {
    text[..index]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_')
}

/// Metadata provider of a preview, named as on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreviewProvider {
    Web,
    Image,
    YouTube,
    XPost,
    Twitch,
    Vimeo,
    Dailymotion,
    Whatnot,
}

impl PreviewProvider {
    /// Provider name in `LinkPreviewRequest`.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Image => "image",
            Self::YouTube => "youtube",
            Self::XPost => "x",
            Self::Twitch => "twitch",
            Self::Vimeo => "vimeo",
            Self::Dailymotion => "dailymotion",
            Self::Whatnot => "whatnot",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Web => "Web",
            Self::Image => "Image",
            Self::YouTube => "YouTube",
            Self::XPost => "X",
            Self::Twitch => "Twitch",
            Self::Vimeo => "Vimeo",
            Self::Dailymotion => "Dailymotion",
            Self::Whatnot => "Whatnot",
        }
    }

    #[must_use]
    pub const fn is_portal(self) -> bool {
        matches!(
            self,
            Self::Twitch | Self::Vimeo | Self::Dailymotion | Self::Whatnot
        )
    }
}

/// What a preview is about: the provider and its own ID (or the URL for web and images).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PreviewKey {
    pub provider: PreviewProvider,
    pub resource: String,
}

/// A card below a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewTarget {
    pub key: PreviewKey,
    /// Opened in the browser.
    pub url: String,
    /// Text the sender gave an image, else empty.
    pub alt: String,
}

fn target(provider: PreviewProvider, resource: impl Into<String>, url: String) -> PreviewTarget {
    PreviewTarget {
        key: PreviewKey {
            provider,
            resource: resource.into(),
        },
        url,
        alt: String::new(),
    }
}

/// Whether `id` is an exact 11-character YouTube video ID.
#[must_use]
pub fn is_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn within(id: &str, max: usize, allowed: impl Fn(u8) -> bool) -> bool {
    (1..=max).contains(&id.len()) && id.bytes().all(allowed)
}

fn is_numeric_id(id: &str) -> bool {
    within(id, 20, |b| b.is_ascii_digit()) && !id.starts_with('0')
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Path segments; one trailing slash is allowed, an empty segment inside never matches.
fn segments(url: &Url) -> Vec<&str> {
    let path = url.path().trim_start_matches('/');
    path.strip_suffix('/').unwrap_or(path).split('/').collect()
}

fn query(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// The provider card for `raw`, matching the exact hosts and path forms of the original.
#[must_use]
pub fn provider_preview(raw: &str) -> Option<PreviewTarget> {
    if !is_clickable_url(raw) {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if url.port().is_some() {
        return None;
    }
    let _ = url.set_scheme("https");
    match url.host_str()? {
        "youtu.be"
        | "youtube.com"
        | "www.youtube.com"
        | "m.youtube.com"
        | "music.youtube.com"
        | "www.youtube-nocookie.com" => youtube(&url),
        "x.com" | "www.x.com" | "mobile.x.com" | "twitter.com" | "www.twitter.com"
        | "mobile.twitter.com" => x_post(&url),
        "whatnot.com" | "www.whatnot.com" => whatnot(&url),
        "twitch.tv" | "www.twitch.tv" | "m.twitch.tv" | "clips.twitch.tv" | "player.twitch.tv" => {
            twitch(&url)
        }
        "vimeo.com" | "www.vimeo.com" | "player.vimeo.com" => vimeo(&url),
        "dailymotion.com" | "www.dailymotion.com" | "dai.ly" => dailymotion(&url),
        _ => None,
    }
}

fn youtube(url: &Url) -> Option<PreviewTarget> {
    let path = segments(url);
    let id = if url.host_str() == Some("youtu.be") {
        path.first()?.to_string()
    } else if url.path() == "/watch" {
        query(url, "v")?
    } else {
        match path[..] {
            ["shorts" | "embed" | "live", id] => id.to_owned(),
            _ => return None,
        }
    };
    is_youtube_id(&id).then(|| target(PreviewProvider::YouTube, id, url.to_string()))
}

fn x_post(url: &Url) -> Option<PreviewTarget> {
    let path = segments(url);
    let (id, tail) = match path[..] {
        ["i", "status", id, ref tail @ ..] | ["i", "web", "status", id, ref tail @ ..] => {
            (id, tail)
        }
        [user, "status", id, ref tail @ ..]
            if within(user, 15, |b| b.is_ascii_alphanumeric() || b == b'_') =>
        {
            (id, tail)
        }
        _ => return None,
    };
    let tail_ok = matches!(tail, [] | ["photo" | "video", "1" | "2" | "3" | "4"]);
    (tail_ok && is_numeric_id(id)).then(|| {
        target(
            PreviewProvider::XPost,
            id,
            format!("https://x.com/i/status/{id}"),
        )
    })
}

fn whatnot(url: &Url) -> Option<PreviewTarget> {
    let make = |resource: String, tail: &str| {
        target(
            PreviewProvider::Whatnot,
            resource,
            format!("https://www.whatnot.com/{tail}"),
        )
    };
    match segments(url)[..] {
        [""] => Some(make("home".to_owned(), "")),
        [kind, id] => {
            let valid = match kind {
                "live" | "clip" | "listing" => is_uuid(id),
                "s" => within(id, 64, |b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
                }),
                "user" => {
                    within(id, 64, |b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
                    }) && !matches!(id, "." | "..")
                }
                _ => false,
            };
            valid.then(|| make(format!("{kind}:{id}"), &format!("{kind}/{id}")))
        }
        _ => None,
    }
}

fn twitch(url: &Url) -> Option<PreviewTarget> {
    const RESERVED: [&str; 12] = [
        "directory",
        "downloads",
        "settings",
        "videos",
        "clip",
        "search",
        "subscriptions",
        "inventory",
        "wallet",
        "jobs",
        "p",
        "turbo",
    ];
    let path = segments(url);
    let (mut clip, mut video, mut channel) = (None, None, None);
    match url.host_str()? {
        "clips.twitch.tv" if url.path() == "/embed" => clip = query(url, "clip"),
        "clips.twitch.tv" => {
            if let [id] = path[..] {
                clip = Some(id.to_owned());
            }
        }
        "player.twitch.tv" => {
            channel = query(url, "channel");
            video = query(url, "video").map(|v| v.strip_prefix('v').unwrap_or(&v).to_owned());
        }
        _ => match path[..] {
            [_, "clip", id] => clip = Some(id.to_owned()),
            ["videos", id] => video = Some(id.to_owned()),
            [name] => channel = Some(name.to_owned()),
            _ => {}
        },
    }
    if let Some(name) = channel.map(|c| c.to_lowercase())
        && within(&name, 25, |b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'
        })
        && !RESERVED.contains(&name.as_str())
    {
        return Some(target(
            PreviewProvider::Twitch,
            format!("channel:{name}"),
            format!("https://www.twitch.tv/{name}"),
        ));
    }
    if let Some(id) = clip
        && within(&id, 128, |b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
        })
    {
        return Some(target(
            PreviewProvider::Twitch,
            format!("clip:{id}"),
            format!("https://clips.twitch.tv/{id}"),
        ));
    }
    let id = video.filter(|id| is_numeric_id(id))?;
    Some(target(
        PreviewProvider::Twitch,
        format!("video:{id}"),
        format!("https://www.twitch.tv/videos/{id}"),
    ))
}

fn vimeo(url: &Url) -> Option<PreviewTarget> {
    let path = segments(url);
    let id = match (url.host_str()?, &path[..]) {
        ("player.vimeo.com", ["video", id]) => *id,
        ("player.vimeo.com", _) => return None,
        (_, [id] | ["channels", _, id] | ["groups", _, "videos", id]) => *id,
        _ => return None,
    };
    is_numeric_id(id).then(|| {
        target(
            PreviewProvider::Vimeo,
            id,
            format!("https://vimeo.com/{id}"),
        )
    })
}

fn dailymotion(url: &Url) -> Option<PreviewTarget> {
    let path = segments(url);
    let slug = match (url.host_str()?, &path[..]) {
        ("dai.ly", [id]) => *id,
        ("dai.ly", _) => return None,
        (_, ["video", id] | ["embed", "video", id]) => *id,
        _ => return None,
    };
    let id = slug.split('_').next().unwrap_or_default();
    within(id, 20, |b| b.is_ascii_alphanumeric()).then(|| {
        target(
            PreviewProvider::Dailymotion,
            id,
            format!("https://www.dailymotion.com/video/{id}"),
        )
    })
}

/// A direct link to a picture. The server only fetches https.
fn direct_image(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| {
        let path = url.path().to_ascii_lowercase();
        url.scheme() == "https"
            && [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .any(|ext| path.ends_with(ext))
    })
}

/// A link as the message view shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLink {
    pub label: String,
    pub url: String,
    pub image: bool,
}

/// Links in `text` outside code, in order.
#[must_use]
pub fn message_links(text: &str) -> Vec<MessageLink> {
    let mut links = Vec::new();
    if !text.contains("://") {
        return links;
    }
    // Code blocks come first and end inline code, as in the message view.
    let mut parts = text.split("```").peekable();
    while let Some(part) = parts.next() {
        links_in(part, 0, &mut links);
        // The part after a closed fence is code; an unclosed fence is text.
        let code = parts.next();
        if let (Some(rest), None) = (code, parts.peek()) {
            links_in(rest, 0, &mut links);
        }
    }
    links
}

fn links_in(text: &str, depth: usize, links: &mut Vec<MessageLink>) {
    let add = |run: &str, links: &mut Vec<MessageLink>| {
        for span in parse_spans(run, Look::default()) {
            if let Kind::Link { url, image } = span.kind {
                links.push(MessageLink {
                    label: span.text.to_owned(),
                    url: url.to_owned(),
                    image,
                });
            }
        }
    };
    for block in parse_blocks(text, depth) {
        match block {
            Block::Text(run) | Block::Heading(_, run) => add(run, links),
            Block::Table(rows) => rows.iter().flatten().for_each(|cell| add(cell, links)),
            Block::Quote(inside) | Block::Item(_, inside) => links_in(&inside, depth + 1, links),
            Block::Rule => {}
        }
    }
}

/// Cards and pictures below a channel message: YouTube, X, video portals, then images.
#[must_use]
pub fn message_previews(text: &str) -> Vec<PreviewTarget> {
    let mut groups: [Vec<PreviewTarget>; 4] = Default::default();
    for link in message_links(text) {
        let card = if (link.image
            && link
                .url
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://")))
            || direct_image(&link.url)
        {
            let mut image = target(PreviewProvider::Image, link.url.as_str(), link.url.clone());
            if link.image {
                image.alt = link.label;
            }
            Some(image)
        } else {
            provider_preview(&link.url)
        };
        let Some(card) = card else { continue };
        let group = match card.key.provider {
            PreviewProvider::YouTube => 0,
            PreviewProvider::XPost => 1,
            PreviewProvider::Image => 3,
            _ => 2,
        };
        let group = &mut groups[group];
        if group.len() < MAX_PREVIEWS_PER_PROVIDER && group.iter().all(|c| c.key != card.key) {
            group.push(card);
        }
    }
    groups.into_iter().flatten().collect()
}

/// Whether a message with this text may ask the server for `key`. The host checks this
/// again before every request.
#[must_use]
pub fn message_wants_preview(text: &str, key: &PreviewKey) -> bool {
    if key.provider == PreviewProvider::Web {
        // A picture is only loaded by a click, never as a page.
        has_hover_card(&key.resource)
            && message_links(text)
                .iter()
                .any(|l| !l.image && l.url == key.resource)
    } else {
        message_previews(text).iter().any(|card| card.key == *key)
    }
}

/// Whether resting on this link shows a card of the page: https pages without a card of
/// their own.
#[must_use]
pub fn has_hover_card(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        && provider_preview(url).is_none()
        && !direct_image(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_links_are_not_clickable() {
        for bad in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/calc.exe",
            "noxa://host/invite/1#token",
            "https://",
            "https:///path",
            "https://user@evil.example/",
            "https://good.example:443@evil.example/",
            r"https://good.example\@evil.example/",
            r"https://good.example\.evil.example/",
            "https://good.example/\u{202e}gpj.exe",
            "https://a b.example",
            "https://exa mple.org",
            "https://x.example:99999/",
            "https://x.example:12ab/",
            "https://.example/",
            "http://@é",
            "https:/é/",
            "http:/",
        ] {
            assert!(!is_clickable_url(bad), "{bad}");
        }
        assert!(!is_clickable_url(&format!(
            "https://x.example/{}",
            "a".repeat(2048)
        )));
        for good in [
            "https://example.org",
            "HTTP://example.org:8080/a?b=c#d",
            "https://[::1]/",
            "http://é.example",
            "http://🎉.example/x",
        ] {
            assert!(is_clickable_url(good), "{good}");
        }
        assert_eq!(link_host("https://аpple.com/"), "xn--pple-43d.com");
    }

    #[test]
    fn links_end_where_the_sentence_goes_on() {
        let urls = |text| {
            message_links(text)
                .iter()
                .map(|l| l.url.to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            urls("See https://a.example/x, (https://b.example/y) and https://c.example/w_(z)."),
            [
                "https://a.example/x",
                "https://b.example/y",
                "https://c.example/w_(z)"
            ]
        );
        assert!(
            urls("xhttps://a.example `https://b.example` ```\nhttps://c.example\n```").is_empty()
        );
        assert_eq!(urls("`open https://a.example"), ["https://a.example"]);
        assert!(urls("`first``https://a.example/x`").is_empty(), "two spans");
        assert!(urls("``https://a.example/x``").is_empty());
        assert_eq!(
            urls("`a ```https://a.example``` ` https://b.example"),
            ["https://b.example"]
        );
        assert_eq!(urls("```x``` ```https://a.example"), ["https://a.example"]);
        assert_eq!(urls("(https://a.example/(x)))"), ["https://a.example/(x)"]);
        assert_eq!(urls("**https://a.example/b**"), ["https://a.example/b"]);
        assert_eq!(
            urls("__https://youtu.be/ab__cdefghi__"),
            ["https://youtu.be/ab__cdefghi"]
        );
        assert_eq!(
            urls("|a|b|\n|---|---|\n|https://youtu.be/dQw4w9WgXcQ|text|"),
            ["https://youtu.be/dQw4w9WgXcQ"]
        );
        assert_eq!(
            urls("überall https://ä.example/ü 🎉"),
            ["https://ä.example/ü"]
        );
        assert!(urls("[x](javascript:alert(1))").is_empty());
        let links = message_links(
            "[the docs](https://a.example/b_(c) \"title\") ![cat](https://b.example/c)",
        );
        assert_eq!(
            (&*links[0].label, &*links[0].url, links[0].image),
            ("the docs", "https://a.example/b_(c)", false)
        );
        assert_eq!(
            (&*links[1].label, &*links[1].url, links[1].image),
            ("cat", "https://b.example/c", true)
        );
    }

    #[test]
    fn provider_urls_match_the_original_rules() {
        let id = |raw: &str| {
            provider_preview(raw)
                .map(|t| format!("{}|{}|{}", t.key.provider.wire(), t.key.resource, t.url))
        };
        for (raw, want) in [
            (
                "https://youtu.be/dQw4w9WgXcQ?t=5",
                "youtube|dQw4w9WgXcQ|https://youtu.be/dQw4w9WgXcQ?t=5",
            ),
            (
                "http://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "youtube|dQw4w9WgXcQ|https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ),
            (
                "https://m.youtube.com/shorts/dQw4w9WgXcQ/",
                "youtube|dQw4w9WgXcQ|https://m.youtube.com/shorts/dQw4w9WgXcQ/",
            ),
            (
                "https://twitter.com/a_b/status/123/photo/1",
                "x|123|https://x.com/i/status/123",
            ),
            (
                "https://x.com/i/web/status/9",
                "x|9|https://x.com/i/status/9",
            ),
            (
                "https://www.twitch.tv/SomeOne",
                "twitch|channel:someone|https://www.twitch.tv/someone",
            ),
            (
                "https://www.twitch.tv/a/clip/Abc-d_1",
                "twitch|clip:Abc-d_1|https://clips.twitch.tv/Abc-d_1",
            ),
            (
                "https://player.twitch.tv/?video=v77&parent=x",
                "twitch|video:77|https://www.twitch.tv/videos/77",
            ),
            (
                "https://clips.twitch.tv/embed?clip=Abc",
                "twitch|clip:Abc|https://clips.twitch.tv/Abc",
            ),
            (
                "https://vimeo.com/channels/staff/76979871",
                "vimeo|76979871|https://vimeo.com/76979871",
            ),
            (
                "https://player.vimeo.com/video/76979871",
                "vimeo|76979871|https://vimeo.com/76979871",
            ),
            (
                "https://dai.ly/x5kesuj",
                "dailymotion|x5kesuj|https://www.dailymotion.com/video/x5kesuj",
            ),
            (
                "https://www.dailymotion.com/video/x5kesuj_some-title",
                "dailymotion|x5kesuj|https://www.dailymotion.com/video/x5kesuj",
            ),
            (
                "https://whatnot.com/",
                "whatnot|home|https://www.whatnot.com/",
            ),
            (
                "https://www.whatnot.com/user/a.b-c",
                "whatnot|user:a.b-c|https://www.whatnot.com/user/a.b-c",
            ),
        ] {
            assert_eq!(id(raw).as_deref(), Some(want), "{raw}");
        }
        for bad in [
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            "https://evil-youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com:8443/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ%22",
            "https://www.youtube.com/watch?v=dQw4w9WgXc%2F",
            "https://youtu.be/dQw4w9WgXcQ\"onload",
            "https://www.youtube.com/playlist?list=PL1",
            "https://x.com/user/status/0123",
            "https://x.com/user/status/1/photo/9",
            "https://x.com/way_too_long_user_name/status/1",
            "https://www.twitch.tv/directory",
            "https://www.whatnot.com/live/not-a-uuid",
            "https://vimeo.com/about",
            "https://user:pw@youtu.be/dQw4w9WgXcQ",
        ] {
            assert_eq!(id(bad), None, "{bad}");
        }
    }

    #[test]
    fn at_most_three_cards_per_provider_without_repeats() {
        let mut text = String::from(
            "https://x.com/i/status/5 https://a.example/cat.GIF?x=1 http://a.example/b.png ",
        );
        for n in 0..5 {
            text.push_str(&format!(
                "https://youtu.be/dQw4w9WgXc{n} https://youtu.be/dQw4w9WgXc{n} "
            ));
        }
        let cards = message_previews(&text);
        let of = |p| cards.iter().filter(|c| c.key.provider == p).count();
        assert_eq!(of(PreviewProvider::YouTube), 3);
        assert_eq!(of(PreviewProvider::XPost), 1);
        assert_eq!(of(PreviewProvider::Image), 1);
        assert_eq!(cards.len(), 5);
        assert!(message_previews("plain https://example.org/page").is_empty());
    }

    #[test]
    fn only_links_of_the_message_may_be_requested() {
        let text =
            "see https://example.org/a and https://youtu.be/dQw4w9WgXcQ `https://example.org/code`";
        let key = |provider, resource: &str| PreviewKey {
            provider,
            resource: resource.to_owned(),
        };
        use PreviewProvider::{Image, Web, YouTube};
        assert!(message_wants_preview(
            text,
            &key(Web, "https://example.org/a")
        ));
        assert!(message_wants_preview(text, &key(YouTube, "dQw4w9WgXcQ")));
        for other in [
            key(Web, "https://example.org/b"),
            key(Web, "https://example.org/code"),
            key(Web, "https://youtu.be/dQw4w9WgXcQ"),
            key(Image, "https://example.org/a"),
            key(YouTube, "aaaaaaaaaaa"),
        ] {
            assert!(!message_wants_preview(text, &other), "{other:?}");
        }
        assert!(!message_wants_preview(
            "http://example.org/",
            &key(Web, "http://example.org/")
        ));
    }

    #[test]
    fn pictures_are_never_looked_up_as_pages() {
        let page = PreviewKey {
            provider: PreviewProvider::Web,
            resource: "https://a.example/media?id=42".to_owned(),
        };
        let wants = |text: &str| message_wants_preview(text, &page);
        assert!(!wants("![photo](https://a.example/media?id=42)"));
        assert!(wants("[page](https://a.example/media?id=42)"));
    }

    #[test]
    fn endless_links_are_cheap() {
        let started = std::time::Instant::now();
        // Below the length limit, so every bracket is looked at.
        for bracket in [")", "]", "}"] {
            let text = format!("https://a.example/{}", bracket.repeat(4_000));
            for _ in 0..20 {
                assert_eq!(message_links(&text)[0].url, "https://a.example/");
            }
        }
        for open in ["[", "[a](x", "[a](", "[a", "`["] {
            assert!(message_links(&format!("{}://", open.repeat(20_000))).is_empty());
        }
        let endless = format!("https://a.example/{}", ")".repeat(200_000));
        assert!(message_links(&endless).is_empty());
        assert!(started.elapsed().as_secs() < 2);
    }
}
