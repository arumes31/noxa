use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, Frame, ImageEncoder as _, ImageFormat, ImageReader, Rgba, RgbaImage};
use noxa_linkpreview::{
    HttpRequest, HttpResponse, Service, Transport, TransportFuture, VideoPortalPreview,
    XPostPreview, YouTubePreview,
};
use noxa_netproto::LinkPreviewRequest;
use serde::Serialize;

#[derive(Clone)]
struct RouteResp {
    status: u16,
    mime: &'static str,
    location: &'static str,
    body: Vec<u8>,
}

struct RouteTransport {
    routes: Arc<HashMap<String, RouteResp>>,
    calls: Arc<AtomicUsize>,
}

impl Transport for RouteTransport {
    fn round_trip<'a>(&'a self, req: HttpRequest) -> TransportFuture<'a> {
        let routes = Arc::clone(&self.routes);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let Some(r) = routes.get(req.url.as_str()) else {
                return Ok(HttpResponse {
                    status: 404,
                    content_type: Some("text/plain".to_owned()),
                    location: None,
                    body: Vec::new(),
                    final_url: req.url,
                });
            };
            Ok(HttpResponse {
                status: r.status,
                content_type: (!r.mime.is_empty()).then(|| r.mime.to_owned()),
                location: (!r.location.is_empty()).then(|| r.location.to_owned()),
                body: r.body.clone(),
                final_url: req.url,
            })
        })
    }
}

fn make_png(w: u32, h: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, ColorType::Rgba8.into())
        .expect("encode png");
    out
}

fn make_jpeg(w: u32, h: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    img.put_pixel(0, 0, Rgba([0, 128, 255, 255]));
    let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&rgb)
        .expect("encode jpeg");
    out
}

fn make_gif(w: u32, h: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    img.put_pixel(0, 0, Rgba([255, 255, 255, 255]));
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out);
        enc.encode_frame(Frame::new(img)).expect("encode gif");
    }
    out
}

fn make_excessive_scans_jpeg() -> Vec<u8> {
    let valid = make_jpeg(32, 32);
    let sos = valid
        .windows(2)
        .position(|w| w == [0xFF, 0xDA])
        .expect("SOS");
    let eoi = valid
        .windows(2)
        .rposition(|w| w == [0xFF, 0xD9])
        .expect("EOI");
    let scan = &valid[sos..eoi];
    let mut out = valid[..sos].to_vec();
    for _ in 0..65 {
        out.extend_from_slice(scan);
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

fn summarize_thumb(thumb: &str) -> String {
    if thumb.is_empty() {
        return String::new();
    }
    let Some(raw_b64) = thumb.strip_prefix("data:image/jpeg;base64,") else {
        return "bad_prefix".to_owned();
    };
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(raw_b64) else {
        return "bad_b64".to_owned();
    };
    assert!(
        !raw.windows(b"script".len()).any(|w| w == b"script"),
        "trailing script survived rasterization"
    );
    let Ok((w, h)) =
        ImageReader::with_format(Cursor::new(&raw), ImageFormat::Jpeg).into_dimensions()
    else {
        return "bad_jpeg".to_owned();
    };
    if ImageReader::with_format(Cursor::new(&raw), ImageFormat::Jpeg)
        .decode()
        .is_err()
    {
        return "bad_jpeg_decode".to_owned();
    }
    format!("jpeg:{w}x{h}")
}

/// Formats JSON with Go's `encoding/json` HTML escaping (`<`, `>`, `&`).
fn go_marshal_json<T: Serialize>(val: &T) -> String {
    let raw = serde_json::to_string(val).expect("serialize");
    raw.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

#[derive(Serialize)]
struct ResultSummary {
    title: String,
    author: String,
    text: String,
    description: String,
    thumbnail: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    live_state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    category: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    starts_at: String,
}

fn build_routes() -> Arc<HashMap<String, RouteResp>> {
    let png4 = make_png(4, 4);
    let png_wide = make_png(1280, 640);
    let png_tall = make_png(320, 1280);
    let png_thin = make_png(1000, 1);
    let png_huge_dim = make_png(4097, 1);
    let mut png_trailing = png4.clone();
    png_trailing.extend_from_slice(b"<script>execute()</script>");
    let jpg8 = make_jpeg(8, 6);
    let jpg_too_many_scans = make_excessive_scans_jpeg();
    let gif6 = make_gif(6, 4);

    let mut m = HashMap::new();
    let mut add =
        |url: &str, status: u16, mime: &'static str, location: &'static str, body: Vec<u8>| {
            m.insert(
                url.to_owned(),
                RouteResp {
                    status,
                    mime,
                    location,
                    body,
                },
            );
        };

    // Web pages
    add("https://example.com/basic", 200, "text/html; charset=utf-8", "", br#"<html><head><title>Fallback title</title><meta property="og:title" content="Example &amp; Co"><meta property="og:image" content="/img/png4.png"><meta name="description" content="Safe text"><meta property="og:profile:username" content="WebAuthor"></head><meta property="og:title" content="Ignored body title"><script>evil()</script></html>"#.to_vec());
    add("https://example.com/title-only", 200, "text/html", "", br#"<head><title>  Only &lt;Title&gt;  </title><meta name="description" content="First"><meta property="og:description" content="Second"></head>"#.to_vec());
    add("https://example.com/unsafe-thumb", 200, "text/html", "", br#"<head><title>Safe Page</title><meta property="og:image" content="https://169.254.169.254/latest/meta-data"></head>"#.to_vec());
    add(
        "https://example.com/bad-mime",
        200,
        "application/javascript",
        "",
        b"alert(1)".to_vec(),
    );
    add(
        "https://example.com/svg-mime",
        200,
        "image/svg+xml",
        "",
        b"<svg/>".to_vec(),
    );
    add(
        "https://example.com/oversize",
        200,
        "text/html",
        "",
        vec![b'x'; 256 * 1024 + 1],
    );
    add(
        "https://example.com/status-404",
        404,
        "text/html",
        "",
        b"<title>Not Found</title>".to_vec(),
    );
    add("https://example.com/long-fields", 200, "text/html", "", format!(r#"<head><meta property="og:title" content="{}"><meta property="og:profile:username" content="{}"><meta property="og:description" content="{}"></head>"#, "ö".repeat(205), "ä".repeat(130), "ü".repeat(210)).into_bytes());
    add("https://example.com/jsonld-depth", 200, "text/html", "", br#"<head><title>Depth Safe</title><script type="application/ld+json">{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@graph":{"@type":"Event","name":"Too Deep"}}}}}}}}}}</script></head>"#.to_vec());
    add("https://example.com/jsonld-array", 200, "text/html", "", br#"<head><script type="application/ld+json">[{"@type":"Event","name":"Array Event","organizer":{"name":"ArrOrg"},"description":"ArrDesc"}]</script></head>"#.to_vec());
    add("https://example.com/jsonld-over32k", 200, "text/html", "", format!(r#"<head><script type="application/ld+json">{{"@type":"Event","name":"IgnoredHuge","pad":"{}"}}</script><meta property="og:title" content="Still Parsed"></head>"#, "a".repeat(40 * 1024)).into_bytes());
    // Web redirects
    add(
        "https://example.com/redir-1",
        302,
        "text/html",
        "https://example.org/redir-2",
        vec![],
    );
    add(
        "https://example.org/redir-2",
        301,
        "text/html",
        "/final-page",
        vec![],
    );
    add(
        "https://example.org/final-page",
        200,
        "text/html",
        "",
        br#"<head><title>After 2 Hops</title><meta property="og:image" content="/rel.png"></head>"#
            .to_vec(),
    );
    add(
        "https://example.org/rel.png",
        200,
        "image/png",
        "",
        png4.clone(),
    );
    add(
        "https://example.com/redir-too-many",
        302,
        "",
        "https://example.com/r1",
        vec![],
    );
    add(
        "https://example.com/r1",
        302,
        "",
        "https://example.com/r2",
        vec![],
    );
    add(
        "https://example.com/r2",
        302,
        "",
        "https://example.com/r3",
        vec![],
    );
    add(
        "https://example.com/r3",
        200,
        "text/html",
        "",
        b"<title>Too Far</title>".to_vec(),
    );
    add(
        "https://example.com/redir-loopback",
        302,
        "",
        "https://127.0.0.1/",
        vec![],
    );
    add(
        "https://example.com/redir-http",
        302,
        "",
        "http://example.com/",
        vec![],
    );
    // Images
    add(
        "https://example.com/img/png4.png",
        200,
        "image/png",
        "",
        png4.clone(),
    );
    add(
        "https://example.com/img/trailing.png",
        200,
        "image/png",
        "",
        png_trailing,
    );
    add(
        "https://example.com/img/wide.png",
        200,
        "image/png",
        "",
        png_wide,
    );
    add(
        "https://example.com/img/tall.png",
        200,
        "image/png",
        "",
        png_tall,
    );
    add(
        "https://example.com/img/thin.png",
        200,
        "image/png",
        "",
        png_thin,
    );
    add(
        "https://example.com/img/huge.png",
        200,
        "image/png",
        "",
        png_huge_dim,
    );
    add(
        "https://example.com/img/jpg8.jpg",
        200,
        "image/jpeg; charset=binary",
        "",
        jpg8.clone(),
    );
    add(
        "https://example.com/img/scans.jpg",
        200,
        "image/jpeg",
        "",
        jpg_too_many_scans,
    );
    add(
        "https://example.com/img/gif6.gif",
        200,
        "image/gif",
        "",
        gif6,
    );
    add(
        "https://example.com/img/svg.png",
        200,
        "image/svg+xml",
        "",
        png4,
    );
    add(
        "https://example.com/img/not-image.png",
        200,
        "image/png",
        "",
        br#"<svg onload="alert(1)"/>"#.to_vec(),
    );
    add(
        "https://example.com/img/oversize.png",
        200,
        "image/png",
        "",
        vec![b'a'; 2 * 1024 * 1024 + 1],
    );
    // YouTube
    add("https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DFvr-SJPAh7o", 200, "application/json", "", br#"{"title":"  A real title  ","author_name":"Creator","html":"<script>untrusted</script>","thumbnail_url":"http://127.0.0.1/private"}"#.to_vec());
    add(
        "https://i.ytimg.com/vi/Fvr-SJPAh7o/hqdefault.jpg",
        200,
        "image/jpeg",
        "",
        jpg8.clone(),
    );
    add(
        "https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DNoThumb0001",
        200,
        "application/json",
        "",
        br#"{"title":"No Thumb Video","author_name":"Author"}"#.to_vec(),
    );
    add(
        "https://i.ytimg.com/vi/NoThumb0001/hqdefault.jpg",
        404,
        "text/plain",
        "",
        vec![],
    );
    add(
        "https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DRedirVid001",
        302,
        "application/json",
        "https://www.youtube.com/other",
        vec![],
    );
    add(
        "https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DOversize001",
        200,
        "application/json",
        "",
        vec![b'x'; 64 * 1024 + 1],
    );
    // X
    add("https://publish.x.com/oembed?dnt=true&hide_thread=true&omit_script=true&url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F20", 200, "application/json", "", br#"{"author_name":"Author","html":"<blockquote><p>Hello &amp; goodbye<br>second <a href='javascript:bad()'>line</a><script>bad()</script><style>.x{}</style><iframe src='x'></iframe><object>obj</object><img src='http://127.0.0.1/private'></p>footer</blockquote><script src='https://platform.x.com/widgets.js'></script>","thumbnail_url":"http://127.0.0.1/private"}"#.to_vec());
    add(
        "https://publish.x.com/oembed?dnt=true&hide_thread=true&omit_script=true&url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F21",
        200,
        "application/json",
        "",
        br#"{"author_name":"Empty","html":"<script>only</script>"}"#.to_vec(),
    );
    add(
        "https://publish.x.com/oembed?dnt=true&hide_thread=true&omit_script=true&url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F22",
        200,
        "application/json",
        "",
        format!(
            r#"{{"author_name":"Long","html":"<p>{}</p>"}}"#,
            "ö".repeat(2005)
        )
        .into_bytes(),
    );
    // Vimeo
    add("https://vimeo.com/api/oembed.json?maxwidth=480&url=https%3A%2F%2Fvimeo.com%2F22439234", 200, "application/json", "", format!(r#"{{"title":"The Mountain","author_name":"Creator","description":"{}","thumbnail_url":"https://i.vimeocdn.com/video/demo.jpg"}}"#, "d".repeat(170)).into_bytes());
    add(
        "https://i.vimeocdn.com/video/demo.jpg",
        200,
        "image/jpeg",
        "",
        jpg8.clone(),
    );
    add("https://vimeo.com/api/oembed.json?maxwidth=480&url=https%3A%2F%2Fvimeo.com%2F22439235", 200, "application/json", "", br#"{"title":"Bad Thumb","author_name":"Creator","thumbnail_url":"https://i.vimeocdn.com.evil.test/video/demo.jpg"}"#.to_vec());
    // Dailymotion
    add("https://www.dailymotion.com/services/oembed?format=json&maxwidth=480&url=https%3A%2F%2Fwww.dailymotion.com%2Fvideo%2Fx84sh87", 200, "application/json", "", br#"{"title":"Daily Clip","author_name":"DMHost","thumbnail_url":"https://s2.dmcdn.net/v/demo/x720"}"#.to_vec());
    add(
        "https://s2.dmcdn.net/v/demo/x720",
        200,
        "image/jpeg",
        "",
        jpg8.clone(),
    );
    // Twitch
    add("https://www.twitch.tv/livechan", 200, "text/html", "", br#"<head><meta property="og:title" content="Fallback"><meta property="og:image" content="https://static-cdn.jtvnw.net/live.jpg"><meta name="video:tag" content="FirstTag"><meta name="video:tag" content="SecondTag"></head><script type="application/ld+json">{"@graph":[{"@type":"VideoObject","name":"Live Adventure","description":"Streaming now","genre":"Minecraft","author":{"name":"Streamer"},"publication":{"@type":"BroadcastEvent","startDate":"2020-01-01T00:00:00Z","isLiveBroadcast":true}}]}</script>"#.to_vec());
    add(
        "https://static-cdn.jtvnw.net/live.jpg",
        200,
        "image/jpeg",
        "",
        jpg8.clone(),
    );
    add("https://www.twitch.tv/schedchan", 200, "text/html", "", br#"<head><script type="application/ld+json">{"@type":"Event","name":"Future Show","organizer":{"name":"Org"},"startDate":"2099-05-06T12:34:56+02:00"}</script></head>"#.to_vec());
    add("https://www.twitch.tv/offchan", 200, "text/html", "", br#"<head><script type="application/ld+json">{"@type":"BroadcastEvent","name":"Ended Show","creator":{"name":"Maker"},"startDate":"2020-01-01T00:00:00Z","endDate":"2020-01-02T00:00:00Z","isLiveBroadcast":true}</script></head>"#.to_vec());
    add("https://clips.twitch.tv/PublicClip_123", 200, "text/html", "", br#"<head><meta property="og:title" content="Clip Title"><meta property="og:profile:username" content="Clipper"><meta property="og:image" content="https://clips-media-assets2.twitch.tv/clip.jpg"><script type="application/ld+json">{"@type":"BroadcastEvent","name":"Clip Title","startDate":"2020-01-01T00:00:00Z","isLiveBroadcast":true}</script></head>"#.to_vec());
    add(
        "https://clips-media-assets2.twitch.tv/clip.jpg",
        200,
        "image/jpeg",
        "",
        jpg8.clone(),
    );
    add(
        "https://www.twitch.tv/generic",
        200,
        "text/html",
        "",
        br#"<head><meta property="og:title" content="Twitch"></head>"#.to_vec(),
    );
    // Whatnot
    add("https://www.whatnot.com/", 200, "text/html", "", br#"<head><meta property="og:title" content="Whatnot Live"><meta property="og:image" content="https://images.whatnot.com/home.jpg"></head>"#.to_vec());
    add(
        "https://images.whatnot.com/home.jpg",
        200,
        "image/jpeg",
        "",
        jpg8,
    );
    add(
        "https://www.whatnot.com/user/alice",
        200,
        "text/html",
        "",
        br#"<head><meta property="og:title" content="Alice Shop"></head>"#.to_vec(),
    );
    add(
        "https://www.whatnot.com/user/emptytitle",
        200,
        "text/html",
        "",
        "<head><meta property=\"og:title\" content=\"\u{00b7} Whatnot marketplace\"></head>"
            .as_bytes()
            .to_vec(),
    );
    add(
        "https://www.whatnot.com/s/share1",
        302,
        "text/html",
        "https://www.whatnot.com/live/59f6f43b-0b3f-4181-b873-2c7b4d31f77f?invitedBy=test",
        vec![],
    );
    add(
        "https://www.whatnot.com/live/59f6f43b-0b3f-4181-b873-2c7b4d31f77f",
        200,
        "text/html",
        "",
        br#"<head><meta property="og:title" content="Redirected Show"></head>"#.to_vec(),
    );
    add(
        "https://www.whatnot.com/s/badredir",
        302,
        "text/html",
        "https://www.whatnot.com/api/private",
        vec![],
    );
    add(
        "https://www.whatnot.com/s/evilredir",
        302,
        "text/html",
        "https://evil.test/live/123",
        vec![],
    );

    Arc::new(m)
}

fn preview_request_for_id(id: &str) -> LinkPreviewRequest {
    let (provider, resource): (String, String) = match id {
        "err_long_provider" => ("p".repeat(21), "https://example.com/basic".to_owned()),
        "err_long_resource" => (
            "web".to_owned(),
            format!("https://example.com/{}", "a".repeat(2030)),
        ),
        "err_http" => ("web".to_owned(), "http://example.com/".to_owned()),
        "err_file" => ("web".to_owned(), "file:///etc/passwd".to_owned()),
        "err_js" => ("web".to_owned(), "javascript:alert(1)".to_owned()),
        "err_userinfo" => (
            "web".to_owned(),
            "https://user:pass@example.com/".to_owned(),
        ),
        "err_empty_userinfo" => ("web".to_owned(), "https://@example.com/".to_owned()),
        "err_port_444" => ("web".to_owned(), "https://example.com:444/".to_owned()),
        "err_localhost" => ("web".to_owned(), "https://localhost/".to_owned()),
        "err_sub_localhost" => ("web".to_owned(), "https://a.localhost/".to_owned()),
        "err_dot_local" => ("web".to_owned(), "https://printer.local/".to_owned()),
        "err_single_label" => ("web".to_owned(), "https://intranet/".to_owned()),
        "err_loopback_v4" => ("web".to_owned(), "https://127.0.0.1/".to_owned()),
        "err_private_10" => ("web".to_owned(), "https://10.1.2.3/".to_owned()),
        "err_linklocal" => ("web".to_owned(), "https://169.254.169.254/".to_owned()),
        "err_cgnat" => ("web".to_owned(), "https://100.100.100.200/".to_owned()),
        "err_loopback_v6" => ("web".to_owned(), "https://[::1]/".to_owned()),
        "err_v4mapped_v6" => ("web".to_owned(), "https://[::ffff:127.0.0.1]/".to_owned()),
        "err_nat64_v6" => ("web".to_owned(), "https://[64:ff9b::7f00:1]/".to_owned()),
        "err_opaque" => ("web".to_owned(), "https:example.com".to_owned()),
        "web_basic" => (
            "web".to_owned(),
            "https://example.com/basic#ignored-frag".to_owned(),
        ),
        "web_title_only" => (
            "web".to_owned(),
            "https://example.com/title-only".to_owned(),
        ),
        "web_unsafe_thumb" => (
            "web".to_owned(),
            "https://example.com/unsafe-thumb".to_owned(),
        ),
        "web_bad_mime" => ("web".to_owned(), "https://example.com/bad-mime".to_owned()),
        "web_svg_mime" => ("web".to_owned(), "https://example.com/svg-mime".to_owned()),
        "web_oversize" => ("web".to_owned(), "https://example.com/oversize".to_owned()),
        "web_404" => (
            "web".to_owned(),
            "https://example.com/status-404".to_owned(),
        ),
        "web_long_fields" => (
            "web".to_owned(),
            "https://example.com/long-fields".to_owned(),
        ),
        "web_jsonld_depth" => (
            "web".to_owned(),
            "https://example.com/jsonld-depth".to_owned(),
        ),
        "web_jsonld_array" => (
            "web".to_owned(),
            "https://example.com/jsonld-array".to_owned(),
        ),
        "web_jsonld_over32k" => (
            "web".to_owned(),
            "https://example.com/jsonld-over32k".to_owned(),
        ),
        "web_redir_2hops" => ("web".to_owned(), "https://example.com/redir-1".to_owned()),
        "web_redir_too_many" => (
            "web".to_owned(),
            "https://example.com/redir-too-many".to_owned(),
        ),
        "web_redir_loopback" => (
            "web".to_owned(),
            "https://example.com/redir-loopback".to_owned(),
        ),
        "web_redir_http" => (
            "web".to_owned(),
            "https://example.com/redir-http".to_owned(),
        ),
        "img_png4" => (
            "image".to_owned(),
            "https://example.com/img/png4.png".to_owned(),
        ),
        "img_trailing" => (
            "image".to_owned(),
            "https://example.com/img/trailing.png".to_owned(),
        ),
        "img_wide" => (
            "image".to_owned(),
            "https://example.com/img/wide.png".to_owned(),
        ),
        "img_tall" => (
            "image".to_owned(),
            "https://example.com/img/tall.png".to_owned(),
        ),
        "img_thin" => (
            "image".to_owned(),
            "https://example.com/img/thin.png".to_owned(),
        ),
        "img_huge_dim" => (
            "image".to_owned(),
            "https://example.com/img/huge.png".to_owned(),
        ),
        "img_jpg8" => (
            "image".to_owned(),
            "https://example.com/img/jpg8.jpg".to_owned(),
        ),
        "img_too_many_scans" => (
            "image".to_owned(),
            "https://example.com/img/scans.jpg".to_owned(),
        ),
        "img_gif6" => (
            "image".to_owned(),
            "https://example.com/img/gif6.gif".to_owned(),
        ),
        "img_svg_mime" => (
            "image".to_owned(),
            "https://example.com/img/svg.png".to_owned(),
        ),
        "img_not_image" => (
            "image".to_owned(),
            "https://example.com/img/not-image.png".to_owned(),
        ),
        "img_oversize" => (
            "image".to_owned(),
            "https://example.com/img/oversize.png".to_owned(),
        ),
        "yt_ok" => ("youtube".to_owned(), "Fvr-SJPAh7o".to_owned()),
        "yt_no_thumb" => ("youtube".to_owned(), "NoThumb0001".to_owned()),
        "yt_redir" => ("youtube".to_owned(), "RedirVid001".to_owned()),
        "yt_oversize" => ("youtube".to_owned(), "Oversize001".to_owned()),
        "yt_bad_id" => ("youtube".to_owned(), "short".to_owned()),
        "yt_traversal" => ("youtube".to_owned(), "../private".to_owned()),
        "x_ok" => ("x".to_owned(), "20".to_owned()),
        "x_empty_p" => ("x".to_owned(), "21".to_owned()),
        "x_long_text" => ("x".to_owned(), "22".to_owned()),
        "x_zero_id" => ("x".to_owned(), "0".to_owned()),
        "x_too_long_id" => ("x".to_owned(), "123456789012345678901".to_owned()),
        "vimeo_ok" => ("vimeo".to_owned(), "22439234".to_owned()),
        "vimeo_bad_thumb" => ("vimeo".to_owned(), "22439235".to_owned()),
        "vimeo_bad_id" => ("vimeo".to_owned(), "0".to_owned()),
        "daily_ok" => ("dailymotion".to_owned(), "x84sh87".to_owned()),
        "daily_bad_id" => ("dailymotion".to_owned(), "x?redirect=evil".to_owned()),
        "twitch_live" => ("twitch".to_owned(), "channel:livechan".to_owned()),
        "twitch_sched" => ("twitch".to_owned(), "channel:schedchan".to_owned()),
        "twitch_offline" => ("twitch".to_owned(), "channel:offchan".to_owned()),
        "twitch_clip" => ("twitch".to_owned(), "clip:PublicClip_123".to_owned()),
        "twitch_generic" => ("twitch".to_owned(), "channel:generic".to_owned()),
        "twitch_bad_chan" => ("twitch".to_owned(), "channel:evil.test".to_owned()),
        "whatnot_home" => ("whatnot".to_owned(), "home".to_owned()),
        "whatnot_user_fallback" => ("whatnot".to_owned(), "user:alice".to_owned()),
        "whatnot_generic_prefix" => ("whatnot".to_owned(), "user:emptytitle".to_owned()),
        "whatnot_redir_ok" => ("whatnot".to_owned(), "s:share1".to_owned()),
        "whatnot_redir_bad_path" => ("whatnot".to_owned(), "s:badredir".to_owned()),
        "whatnot_redir_evil_host" => ("whatnot".to_owned(), "s:evilredir".to_owned()),
        "whatnot_bad_user" => ("whatnot".to_owned(), "user:..".to_owned()),
        "whatnot_bad_uuid" => ("whatnot".to_owned(), "live:not-a-uuid".to_owned()),
        "unknown_provider" => ("evil".to_owned(), "123".to_owned()),
        other => panic!("unknown preview golden id: {other}"),
    };
    LinkPreviewRequest { provider, resource }
}

#[tokio::test]
async fn golden() {
    let text = include_str!("../../../golden/linkpreview/golden.txt");
    let routes = build_routes();
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "json" => {
                let raw = match fields[1] {
                    "yt_json" => go_marshal_json(&YouTubePreview {
                        title: "Song".to_owned(),
                        author: "Band".to_owned(),
                    }),
                    "x_json" => go_marshal_json(&XPostPreview {
                        author: "Alice".to_owned(),
                        text: "Line 1\nLine 2".to_owned(),
                    }),
                    "portal_json_min" => go_marshal_json(&VideoPortalPreview {
                        title: "Clip".to_owned(),
                        author: "Host".to_owned(),
                        description: "Desc".to_owned(),
                        thumbnail: "https://i.vimeocdn.com/a.jpg".to_owned(),
                        ..VideoPortalPreview::default()
                    }),
                    "portal_json_full" => go_marshal_json(&VideoPortalPreview {
                        title: "Stream".to_owned(),
                        author: "Host".to_owned(),
                        description: "Live now".to_owned(),
                        thumbnail: "https://static-cdn.jtvnw.net/a.jpg".to_owned(),
                        live_state: "live".to_owned(),
                        category: "Gaming".to_owned(),
                        starts_at: "2026-10-22T11:00:00Z".to_owned(),
                    }),
                    other => panic!("line {}: unknown json kind {other}", index + 1),
                };
                format!("json\t{}\t{raw}", fields[1])
            }
            "preview" => {
                let id = fields[1];
                let req = preview_request_for_id(id);
                let calls = Arc::new(AtomicUsize::new(0));
                let svc = Service::with_transport(Arc::new(RouteTransport {
                    routes: Arc::clone(&routes),
                    calls: Arc::clone(&calls),
                }));
                let out = match svc.preview(req.clone()).await {
                    Err(err) => {
                        format!("preview\t{id}\terr:{err}\t{}", calls.load(Ordering::SeqCst))
                    }
                    Ok(res) => {
                        let summary = ResultSummary {
                            title: res.title.clone(),
                            author: res.author.clone(),
                            text: res.text.clone(),
                            description: res.description.clone(),
                            thumbnail: summarize_thumb(&res.thumbnail),
                            live_state: res.live_state.clone(),
                            category: res.category.clone(),
                            starts_at: res.starts_at.clone(),
                        };
                        let raw = go_marshal_json(&summary);
                        let res2 = svc.preview(req).await.expect("cache hit");
                        assert_eq!(res2, res, "cache mismatch for {id}");
                        format!("preview\t{id}\tok:{raw}\t{}", calls.load(Ordering::SeqCst))
                    }
                };
                assert_eq!(svc.held_sites_count(), 0, "leaked site hold on {id}");
                out
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    println!("golden linkpreview: {count} lines");
}
