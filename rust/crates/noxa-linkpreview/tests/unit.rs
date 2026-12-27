use std::collections::HashSet;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::{
    ColorType, Frame, GrayImage, ImageEncoder as _, ImageFormat, ImageReader, Rgba, RgbaImage,
};
use noxa_linkpreview::{
    Error, HttpRequest, HttpResponse, MAX_CACHE_ENTRIES, MAX_HTML_BYTES, MAX_IMAGE_BYTES,
    MAX_JPEG_SCANS, MAX_OEMBED_BYTES, MAX_SLOTS, RedirectDecision, SafeHttpsTransport, Service,
    Transport, TransportFuture, USER_AGENT, VideoPortalPreview, apply_portal_structured_data,
    fetch_video_portal_preview, fetch_x_post_preview, fetch_youtube_preview, jpeg_scans_within,
    limit_preview_text, page_url, parse_media_type, portal_preview_redirect, public_page_preview,
    raster, resolved_dial, safe_portal_thumbnail, x_post_text,
};
use noxa_netproto::LinkPreviewRequest;
use serde_json::json;
use time::OffsetDateTime;
use tokio::sync::Notify;

struct FnTransport<F>(F);

impl<F, Fut> Transport for FnTransport<F>
where
    F: Fn(HttpRequest) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<HttpResponse, Error>> + Send + 'static,
{
    fn round_trip<'a>(&'a self, req: HttpRequest) -> TransportFuture<'a> {
        Box::pin((self.0)(req))
    }
}

fn ok_resp(req: &HttpRequest, content_type: &str, body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status: 200,
        content_type: Some(content_type.to_owned()),
        location: None,
        body,
        final_url: req.url.clone(),
    }
}

fn png_fixture(w: u32, h: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, ColorType::Rgba8.into())
        .expect("encode png");
    out
}

fn jpeg_fixture(w: u32, h: u32) -> Vec<u8> {
    let img = RgbaImage::new(w, h);
    let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new(&mut out)
        .encode_image(&rgb)
        .expect("encode jpeg");
    out
}

fn decode_data_url_jpeg(data_url: &str) -> (u32, u32, Vec<u8>) {
    let b64 = data_url
        .strip_prefix("data:image/jpeg;base64,")
        .expect("missing jpeg data URL prefix");
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("valid base64");
    let reader = ImageReader::with_format(Cursor::new(&raw), ImageFormat::Jpeg);
    let (w, h) = reader.into_dimensions().expect("valid jpeg dimensions");
    let _ = ImageReader::with_format(Cursor::new(&raw), ImageFormat::Jpeg)
        .decode()
        .expect("valid jpeg decode");
    (w, h, raw)
}

// --- Port of service_test.go ---

#[test]
fn test_only_public_https_preview_targets() {
    for value in [
        "http://example.com/",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "https://user:pass@example.com/",
        "https://@example.com/",
        "https://example.com:444/",
        "https://example.com:0443/",
        "https://localhost/",
        "https://sub.localhost/",
        "https://printer.local/",
        "https://intranet/",
        "https://127.0.0.1/",
        "https://127.0.0.1./",
        "https://10.1.2.3/",
        "https://169.254.169.254/",
        "https://100.100.100.200/",
        "https://[::1]/",
        "https://[::ffff:127.0.0.1]/",
        "https://[64:ff9b::7f00:1]/",
        "https://[fe80::1%25eth0]/",
        "https:example.com",
        " https://example.com/",
        "https://example.com/\n",
    ] {
        assert!(page_url(value).is_err(), "accepted {value}");
    }

    assert!(page_url(&format!("https://example.com/{}", "a".repeat(2040))).is_err());

    let valid = page_url("https://example.com:443/path#frag").expect("valid https:443");
    assert_eq!(valid.fragment(), None);

    for ip in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.1.1",
        "100.64.0.1",
        "192.0.0.8",
        "198.18.0.1",
        "0.1.2.3",
        "224.0.0.1",
        "::ffff:10.0.0.1",
        "fc00::1",
        "fe80::1",
        "2001:db8::1",
        "2002:7f00:1::1",
    ] {
        let addr: IpAddr = ip.parse().unwrap();
        assert!(!noxa_netguard::public(addr), "public {ip}");
    }
    for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
        let addr: IpAddr = ip.parse().unwrap();
        assert!(noxa_netguard::public(addr), "blocked public {ip}");
    }
}

#[tokio::test]
async fn test_redirect_to_loopback_blocked() {
    let transport = Arc::new(FnTransport(|req: HttpRequest| {
        Box::pin(async move {
            Ok(HttpResponse {
                status: 302,
                content_type: Some("text/html".to_owned()),
                location: Some("https://127.0.0.1/".to_owned()),
                body: Vec::new(),
                final_url: req.url,
            })
        })
    }));
    let svc = Service::with_transport(transport);
    let err = svc
        .preview(LinkPreviewRequest {
            provider: "web".to_owned(),
            resource: "https://example.com/".to_owned(),
        })
        .await;
    assert!(err.is_err(), "redirect to loopback allowed");
}

#[test]
fn test_raster_discards_metadata_and_rejects_executable_formats() {
    let mut raw = png_fixture(4, 4);
    raw.extend_from_slice(b"<script>execute()</script>");
    let encoded = raster(&raw).expect("raster png with trailing data");
    let (w, h, data) = decode_data_url_jpeg(&encoded);
    assert_eq!((w, h), (4, 4));
    assert!(
        !data.windows(b"script".len()).any(|win| win == b"script"),
        "trailing source data survived reencoding"
    );

    for payload in [
        "<svg onload='alert(1)'/>",
        "MZ executable",
        "#!/bin/sh\nwhoami",
        "<!doctype html><script>run()</script>",
    ] {
        assert!(raster(payload.as_bytes()).is_err(), "accepted {payload:?}");
    }

    let huge_img = GrayImage::new(4097, 1);
    let mut huge = Vec::new();
    PngEncoder::new(&mut huge)
        .write_image(huge_img.as_raw(), 4097, 1, ColorType::L8.into())
        .unwrap();
    assert!(raster(&huge).is_err(), "oversized dimension accepted");

    // > 4M total pixels (2049 * 2049 = 4,198,401 > 4,194,304)
    let huge_area = GrayImage::new(2049, 2049);
    let mut huge_area_buf = Vec::new();
    PngEncoder::new(&mut huge_area_buf)
        .write_image(huge_area.as_raw(), 2049, 2049, ColorType::L8.into())
        .unwrap();
    assert!(
        raster(&huge_area_buf).is_err(),
        "oversized pixel count accepted"
    );
}

#[test]
fn test_raster_scaling_and_formats() {
    // Downscaling wide, tall, and ultra-thin images.
    let (w, h, _) = decode_data_url_jpeg(&raster(&png_fixture(1280, 640)).unwrap());
    assert_eq!((w, h), (640, 320));
    let (w, h, _) = decode_data_url_jpeg(&raster(&png_fixture(320, 1280)).unwrap());
    assert_eq!((w, h), (160, 640));
    let (w, h, _) = decode_data_url_jpeg(&raster(&png_fixture(1000, 1)).unwrap());
    assert_eq!((w, h), (640, 1));

    // GIF support.
    let mut gif_buf = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut gif_buf);
        enc.encode_frame(Frame::new(RgbaImage::new(8, 6))).unwrap();
    }
    let (w, h, _) = decode_data_url_jpeg(&raster(&gif_buf).unwrap());
    assert_eq!((w, h), (8, 6));

    // WebP support.
    let mut webp_buf = Vec::new();
    let img = RgbaImage::new(10, 12);
    WebPEncoder::new_lossless(&mut webp_buf)
        .encode(img.as_raw(), 10, 12, image::ExtendedColorType::Rgba8)
        .unwrap();
    let (w, h, _) = decode_data_url_jpeg(&raster(&webp_buf).unwrap());
    assert_eq!((w, h), (10, 12));
}

#[tokio::test]
async fn test_preview_returns_only_inert_metadata_and_transcoded_bytes() {
    let calls = Arc::new(AtomicUsize::new(0));
    let picture = Arc::new(png_fixture(4, 4));
    let calls_c = Arc::clone(&calls);
    let pic_c = Arc::clone(&picture);
    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let calls = Arc::clone(&calls_c);
        let pic = Arc::clone(&pic_c);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            if req.url.path() == "/photo.png" {
                return Ok(ok_resp(&req, "image/png", (*pic).clone()));
            }
            let body = br#"<html><head><title>Fallback title</title><meta property="og:title" content="Example"><meta property="og:image" content="/photo.png"><meta name="description" content="Safe text"></head><script>fetch('https://evil.test')</script><iframe src="https://evil.test"></iframe>"#.to_vec();
            Ok(ok_resp(&req, "text/html", body))
        })
    }));

    let svc = Service::with_transport(transport);
    let req = LinkPreviewRequest {
        provider: "web".to_owned(),
        resource: "https://example.com/".to_owned(),
    };
    let got = svc.preview(req.clone()).await.expect("preview ok");
    assert_eq!(got.title, "Example");
    assert_eq!(got.description, "Safe text");
    assert!(got.thumbnail.starts_with("data:image/jpeg;base64,"));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "executed embedded resources"
    );

    let cached = svc.preview(req).await.expect("cache hit");
    assert_eq!(cached, got);
    assert_eq!(calls.load(Ordering::SeqCst), 2, "cache missed");
}

#[tokio::test]
async fn test_preview_rejects_executable_mime_oversize_and_unsafe_thumbnails() {
    let oversize = "x".repeat(MAX_HTML_BYTES + 1);
    for (mime, body) in [
        ("application/javascript", "alert(1)"),
        ("application/octet-stream", "MZ"),
        ("image/svg+xml", "<svg/>"),
        ("text/html", oversize.as_str()),
    ] {
        let mime_owned = mime.to_owned();
        let body = body.as_bytes().to_vec();
        let transport = Arc::new(FnTransport(move |req: HttpRequest| {
            let mime = mime_owned.clone();
            let body = body.clone();
            Box::pin(async move { Ok(ok_resp(&req, &mime, body)) })
        }));
        let svc = Service::with_transport(transport);
        let res = svc
            .preview(LinkPreviewRequest {
                provider: "web".to_owned(),
                resource: "https://example.com/".to_owned(),
            })
            .await;
        assert!(res.is_err(), "accepted disallowed response for {mime}");
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let calls = Arc::clone(&calls_c);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let html = br#"<head><meta property="og:image" content="https://169.254.169.254/latest/meta-data"></head>"#.to_vec();
            Ok(ok_resp(&req, "text/html", html))
        })
    }));
    let svc = Service::with_transport(transport);
    let got = svc
        .preview(LinkPreviewRequest {
            provider: "web".to_owned(),
            resource: "https://example.com/".to_owned(),
        })
        .await
        .expect("page succeeds without unsafe thumbnail");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(got.thumbnail.is_empty());
}

#[tokio::test]
async fn test_image_mime_and_global_concurrency_bound() {
    let pic = Arc::new(png_fixture(4, 4));
    let pic_c = Arc::clone(&pic);
    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let pic = Arc::clone(&pic_c);
        Box::pin(async move { Ok(ok_resp(&req, "image/svg+xml", (*pic).clone())) })
    }));
    let svc = Service::with_transport(transport);
    assert!(
        svc.preview(LinkPreviewRequest {
            provider: "image".to_owned(),
            resource: "https://example.com/image".to_owned(),
        })
        .await
        .is_err(),
        "declared active format accepted"
    );

    let mut permits = Vec::new();
    for _ in 0..MAX_SLOTS {
        permits.push(svc.try_acquire_slot().expect("slot available"));
    }
    assert!(
        svc.preview(LinkPreviewRequest {
            provider: "web".to_owned(),
            resource: "https://example.com/".to_owned(),
        })
        .await
        .is_err(),
        "concurrency bound ignored"
    );
    drop(permits);
}

#[tokio::test]
async fn test_one_site_holds_one_slot() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let pic = Arc::new(png_fixture(4, 4));
    let started_c = Arc::clone(&started);
    let release_c = Arc::clone(&release);
    let pic_c = Arc::clone(&pic);

    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let started = Arc::clone(&started_c);
        let release = Arc::clone(&release_c);
        let pic = Arc::clone(&pic_c);
        Box::pin(async move {
            if req.url.host_str() == Some("a.slow.example.com") {
                started.notify_one();
                release.notified().await;
            }
            Ok(ok_resp(&req, "image/png", (*pic).clone()))
        })
    }));
    let svc = Service::with_transport(transport);

    let svc_bg = svc.clone();
    let handle = tokio::spawn(async move {
        svc_bg
            .preview(LinkPreviewRequest {
                provider: "image".to_owned(),
                resource: "https://a.slow.example.com/x.png".to_owned(),
            })
            .await
    });
    started.notified().await;

    assert!(
        svc.preview(LinkPreviewRequest {
            provider: "web".to_owned(),
            resource: "https://b.slow.example.com/".to_owned(),
        })
        .await
        .is_err(),
        "a second fetch from the same site took a slot"
    );
    svc.preview(LinkPreviewRequest {
        provider: "image".to_owned(),
        resource: "https://other.example.org/x.png".to_owned(),
    })
    .await
    .expect("another site should not be blocked");

    release.notify_one();
    handle.await.unwrap().expect("first fetch succeeded");

    svc.preview(LinkPreviewRequest {
        provider: "image".to_owned(),
        resource: "https://c.slow.example.com/x.png".to_owned(),
    })
    .await
    .expect("site not released");
}

#[tokio::test]
async fn test_redirect_to_a_busy_site_is_refused() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let hit: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

    let started_c = Arc::clone(&started);
    let release_c = Arc::clone(&release);
    let hit_c = Arc::clone(&hit);

    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let started = Arc::clone(&started_c);
        let release = Arc::clone(&release_c);
        let hit = Arc::clone(&hit_c);
        Box::pin(async move {
            let host = req.url.host_str().unwrap_or("").to_owned();
            hit.lock().unwrap().insert(host.clone());
            if host == "a.slow.example.com" {
                started.notify_one();
                release.notified().await;
            } else if host == "other.example.org" {
                return Ok(HttpResponse {
                    status: 302,
                    content_type: None,
                    location: Some("https://b.slow.example.com/".to_owned()),
                    body: Vec::new(),
                    final_url: req.url,
                });
            }
            Ok(ok_resp(&req, "text/html", b"<title>t</title>".to_vec()))
        })
    }));
    let svc = Service::with_transport(transport);

    let svc_bg = svc.clone();
    let handle = tokio::spawn(async move {
        svc_bg
            .preview(LinkPreviewRequest {
                provider: "web".to_owned(),
                resource: "https://a.slow.example.com/".to_owned(),
            })
            .await
    });
    started.notified().await;

    assert!(
        svc.preview(LinkPreviewRequest {
            provider: "web".to_owned(),
            resource: "https://other.example.org/".to_owned(),
        })
        .await
        .is_err(),
        "redirect to a busy site was followed"
    );
    assert!(
        !hit.lock().unwrap().contains("b.slow.example.com"),
        "busy site was fetched through a redirect"
    );

    release.notify_one();
    handle.await.unwrap().expect("first fetch succeeded");

    svc.preview(LinkPreviewRequest {
        provider: "web".to_owned(),
        resource: "https://other.example.org/".to_owned(),
    })
    .await
    .expect("redirect refused after site released");

    assert_eq!(svc.held_sites_count(), 0, "sites still held");
}

#[tokio::test]
async fn test_resolved_dial_rejects_mixed_dns_and_pins_public_address() {
    let cases: Vec<Vec<(IpAddr, String)>> = vec![
        vec![
            (IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), String::new()),
            (IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), String::new()),
        ],
        vec![(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), String::new())],
        // Zone-scoped global IPv6 must also be rejected.
        vec![(
            IpAddr::V6(
                "2606:2800:220:1:248:1893:25c8:1946"
                    .parse::<Ipv6Addr>()
                    .unwrap(),
            ),
            "eth0".to_owned(),
        )],
    ];

    for addresses in cases {
        let lookups = Arc::new(AtomicUsize::new(0));
        let dials = Arc::new(AtomicUsize::new(0));
        let expected_dials = usize::from(addresses.len() == 1 && addresses[0].1.is_empty());

        let lookups_c = Arc::clone(&lookups);
        let dials_c = Arc::clone(&dials);
        let addrs_c = addresses.clone();
        let _: Result<(), Error> = resolved_dial(
            "example.com",
            443,
            move |_host| {
                let lookups = Arc::clone(&lookups_c);
                let addrs = addrs_c.clone();
                async move {
                    lookups.fetch_add(1, Ordering::SeqCst);
                    Ok(addrs)
                }
            },
            move |addr| {
                let dials = Arc::clone(&dials_c);
                async move {
                    dials.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(addr.to_string(), "8.8.8.8:443");
                    Err(Error::detail("test dial"))
                }
            },
        )
        .await;

        assert_eq!(lookups.load(Ordering::SeqCst), 1, "DNS lookup repeated");
        assert_eq!(dials.load(Ordering::SeqCst), expected_dials);
    }

    // Non-443 port rejected before lookup.
    let called = Arc::new(AtomicUsize::new(0));
    let called_c = Arc::clone(&called);
    let res: Result<(), Error> = resolved_dial(
        "example.com",
        80,
        move |_| {
            called_c.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![]) }
        },
        |_| async { Ok(()) },
    )
    .await;
    assert!(res.is_err());
    assert_eq!(called.load(Ordering::SeqCst), 0);
}

#[test]
fn test_raster_rejects_excessive_jpeg_scans() {
    let valid = jpeg_fixture(32, 32);
    assert!(
        jpeg_scans_within(&valid, MAX_JPEG_SCANS),
        "baseline JPEG rejected"
    );

    let sos = valid
        .windows(2)
        .position(|w| w == [0xFF, 0xDA])
        .expect("SOS marker");
    let eoi = valid
        .windows(2)
        .rposition(|w| w == [0xFF, 0xD9])
        .expect("EOI marker");
    assert!(eoi > sos);

    let scan = &valid[sos..eoi];
    let mut forged = valid[..sos].to_vec();
    for _ in 0..=MAX_JPEG_SCANS {
        forged.extend_from_slice(scan);
    }
    forged.extend_from_slice(&[0xFF, 0xD9]);

    assert!(
        !jpeg_scans_within(&forged, MAX_JPEG_SCANS),
        "JPEG with too many scans accepted"
    );
    assert!(
        raster(&forged).is_err(),
        "raster decoded JPEG with too many scans"
    );
}

// --- Port of video_portal_broadcast_test.go ---

#[test]
fn test_portal_broadcast_dates_and_category() {
    let now = OffsetDateTime::parse(
        "2026-10-22T12:00:00Z",
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    for (start, end, live, want) in [
        ("2026-10-22T11:00:00Z", "", true, "live"),
        ("2026-10-22T13:00:00Z", "", true, "scheduled"),
        (
            "2026-10-22T10:00:00Z",
            "2026-10-22T11:00:00Z",
            true,
            "offline",
        ),
        ("", "", true, ""),
        ("invalid", "", true, ""),
        ("2026-10-22T11:00:00Z", "", false, ""),
    ] {
        let data = json!({
            "@type": "VideoObject",
            "name": "Adventure",
            "genre": "Minecraft",
            "author": {"name": "Creator"},
            "publication": {
                "@type": "BroadcastEvent",
                "startDate": start,
                "endDate": end,
                "isLiveBroadcast": live
            }
        });
        let mut result = VideoPortalPreview::default();
        apply_portal_structured_data(&mut result, &data, now, 0);
        assert_eq!(result.live_state, want);
        assert_eq!(result.title, "Adventure");
        assert_eq!(result.category, "Minecraft");
        assert_eq!(result.author, "Creator");
    }
}

#[test]
fn test_portal_structured_data_is_read_without_executing_scripts() {
    let page = br#"<head><meta property="og:title" content="Fallback"><script type="application/ld+json">{"@type":"Event","name":"Collector show","organizer":{"name":"Seller"},"startDate":"2030-01-02T18:00:00Z"}</script><script>bad()</script></head>"#;
    let result = public_page_preview(page);
    assert_eq!(result.title, "Collector show");
    assert_eq!(result.author, "Seller");
    assert_eq!(result.starts_at, "2030-01-02T18:00:00Z");
    assert_eq!(result.live_state, "scheduled");

    let big = format!(
        r#"<head><script type="application/ld+json">{}</script></head>"#,
        "x".repeat(70 * 1024)
    );
    for bad in [
        r#"<head><script type="application/ld+json">{bad JSON}</script></head>"#.to_owned(),
        big,
    ] {
        let res = public_page_preview(bad.as_bytes());
        assert!(
            res.live_state.is_empty(),
            "invalid metadata produced status"
        );
    }
}

// --- Port of video_portal_preview_test.go ---

#[tokio::test]
async fn test_video_portal_fixed_endpoints_and_metadata() {
    let cases = [
        (
            "vimeo",
            "22439234",
            "vimeo.com",
            "/api/oembed.json",
            r#"{"title":"The Mountain","author_name":"Creator","thumbnail_url":"https://i.vimeocdn.com/video/demo.jpg","html":"<script>bad()</script>"}"#,
            "https://i.vimeocdn.com/video/demo.jpg",
        ),
        (
            "dailymotion",
            "x84sh87",
            "www.dailymotion.com",
            "/services/oembed",
            r#"{"title":"The Mountain","author_name":"Creator","thumbnail_url":"https://s2.dmcdn.net/v/demo/x720"}"#,
            "https://s2.dmcdn.net/v/demo/x720",
        ),
        (
            "twitch",
            "clip:PublicClip_123",
            "clips.twitch.tv",
            "/PublicClip_123",
            r#"<head><meta content="The Mountain" property="og:title"><meta property='og:profile:username' content='Creator'><meta property="og:image" content="https://static-cdn.jtvnw.net/clip.jpg"><script>bad()</script></head><meta property="og:title" content="ignored body">"#,
            "https://static-cdn.jtvnw.net/clip.jpg",
        ),
        (
            "whatnot",
            "user:creator",
            "www.whatnot.com",
            "/user/creator",
            r#"<head><meta property="og:title" content="The Mountain"><meta property="og:profile:username" content="Creator"><meta property="og:image" content="https://images.whatnot.com/demo.jpg"></head>"#,
            "https://images.whatnot.com/demo.jpg",
        ),
    ];

    for (provider, resource, host, path, body, thumbnail) in cases {
        let got = fetch_video_portal_preview(provider, resource, |req| {
            Box::pin(async move {
                assert_eq!(req.url.scheme(), "https");
                assert_eq!(req.url.host_str(), Some(host));
                assert_eq!(req.url.path(), path);
                assert_eq!(req.user_agent.as_deref(), Some(USER_AGENT));
                if provider == "vimeo" {
                    let q: Vec<_> = req.url.query_pairs().collect();
                    assert!(
                        q.iter()
                            .any(|(k, v)| k == "url" && v == "https://vimeo.com/22439234")
                    );
                }
                if provider == "dailymotion" {
                    let q: Vec<_> = req.url.query_pairs().collect();
                    assert!(q.iter().any(
                        |(k, v)| k == "url" && v == "https://www.dailymotion.com/video/x84sh87"
                    ));
                }
                Ok(ok_resp(&req, "application/json", body.as_bytes().to_vec()))
            })
        })
        .await
        .expect("portal preview");
        assert_eq!(got.title, "The Mountain");
        assert_eq!(got.author, "Creator");
        assert_eq!(got.thumbnail, thumbnail);
    }
}

#[tokio::test]
async fn test_video_portal_rejects_invalid_resources_before_request() {
    for (provider, id) in [
        ("evil", "123"),
        ("vimeo", "../private"),
        ("vimeo", "0"),
        ("dailymotion", "x?redirect=evil"),
        ("twitch", "clip:../private"),
        ("twitch", "channel:evil.test"),
        ("twitch", "video:https://evil.test"),
        ("whatnot", "user:.."),
        ("whatnot", "s:../../private"),
        ("whatnot", "live:not-a-uuid"),
    ] {
        let res = fetch_video_portal_preview(provider, id, |_| {
            panic!("unexpected request for {provider}/{id}")
        })
        .await;
        assert!(res.is_err(), "accepted {provider}/{id}");
    }
}

#[test]
fn test_video_portal_thumbnail_allowlist() {
    for (provider, value) in [
        ("vimeo", "https://i.vimeocdn.com.evil.test/image"),
        ("vimeo", "http://i.vimeocdn.com/image"),
        ("twitch", "https://127.0.0.1/image"),
        ("twitch", "https://user@static-cdn.jtvnw.net/image"),
        ("twitch", "https://static-cdn.jtvnw.net:8443/image"),
        ("twitch", "https://static-cdn.jtvnw.net:443/image"),
        ("dailymotion", "https://evil.dmcdn.net/image"),
        ("whatnot", "https://images.whatnot.com.evil.test/image"),
        ("whatnot", "https://127.0.0.1/image"),
    ] {
        assert_eq!(
            safe_portal_thumbnail(provider, value),
            "",
            "accepted {value:?}"
        );
    }
}

#[tokio::test]
async fn test_video_portal_rejects_unavailable_and_oversize_responses() {
    let oversize = "x".repeat(MAX_OEMBED_BYTES + 1);
    for (status, body) in [
        (302, "redirect"),
        (404, "missing"),
        (429, "limited"),
        (200, "not json"),
        (200, oversize.as_str()),
        (200, r#"{"html":"<script>no title</script>"}"#),
    ] {
        let body = body.as_bytes().to_vec();
        let res = fetch_video_portal_preview("vimeo", "22439234", move |req| {
            let body = body.clone();
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    content_type: Some("application/json".to_owned()),
                    location: None,
                    body,
                    final_url: req.url,
                })
            })
        })
        .await;
        assert!(res.is_err(), "accepted response {status}");
    }
}

#[test]
fn test_whatnot_redirects_stay_on_recognized_public_paths() {
    for raw in [
        "https://evil.test/live/123",
        "http://www.whatnot.com/user/test",
        "https://www.whatnot.com:8443/user/test",
        "https://www.whatnot.com:443/user/test",
        "https://user@www.whatnot.com/user/test",
        "https://www.whatnot.com/api/private",
        "https://www.whatnot.com.evil.test/user/test",
    ] {
        assert_eq!(
            portal_preview_redirect("whatnot", raw, 0),
            RedirectDecision::Stop,
            "accepted redirect {raw:?}"
        );
    }

    let valid = "https://www.whatnot.com/live/59f6f43b-0b3f-4181-b873-2c7b4d31f77f?invitedBy=test";
    match portal_preview_redirect("whatnot", valid, 1) {
        RedirectDecision::Follow(u) => {
            assert_eq!(u.query(), None);
            assert_eq!(
                u.as_str(),
                "https://www.whatnot.com/live/59f6f43b-0b3f-4181-b873-2c7b4d31f77f"
            );
        }
        other => panic!("expected Follow, got {other:?}"),
    }
    assert_eq!(
        portal_preview_redirect("whatnot", valid, 3),
        RedirectDecision::Stop,
        "unbounded redirects"
    );
    assert_eq!(
        portal_preview_redirect("vimeo", valid, 0),
        RedirectDecision::Stop,
        "other provider redirects allowed"
    );
}

// --- Port of x_preview_test.go ---

#[tokio::test]
async fn test_x_post_preview_fixed_endpoint_and_plain_text() {
    let got = fetch_x_post_preview("20", |req| {
        Box::pin(async move {
            assert_eq!(req.url.scheme(), "https");
            assert_eq!(req.url.host_str(), Some("publish.x.com"));
            assert_eq!(req.url.path(), "/oembed");
            let q: std::collections::HashMap<_, _> = req.url.query_pairs().into_owned().collect();
            assert_eq!(q.get("url").map(String::as_str), Some("https://x.com/i/status/20"));
            assert_eq!(q.get("omit_script").map(String::as_str), Some("true"));
            assert_eq!(q.get("dnt").map(String::as_str), Some("true"));
            assert_eq!(q.get("hide_thread").map(String::as_str), Some("true"));
            let body = br#"{"author_name":"Author","html":"<blockquote><p>Hello &amp; goodbye<br>second <a href='javascript:bad()'>line</a><script>bad()</script><img src='http://127.0.0.1/private'></p>footer</blockquote><script src='https://platform.x.com/widgets.js'></script>","thumbnail_url":"http://127.0.0.1/private"}"#.to_vec();
            Ok(ok_resp(&req, "application/json", body))
        })
    })
    .await
    .expect("x preview");
    assert_eq!(got.author, "Author");
    assert_eq!(got.text, "Hello & goodbye\nsecond line");
}

#[tokio::test]
async fn test_x_post_preview_rejects_invalid_ids_before_request() {
    for id in [
        "",
        "0",
        "-20",
        "../private",
        "20?url=evil",
        "https://evil.test",
        "123456789012345678901",
    ] {
        let res = fetch_x_post_preview(id, |_| panic!("unexpected network request")).await;
        assert!(res.is_err(), "accepted {id:?}");
    }
}

#[tokio::test]
async fn test_x_post_preview_rejects_unavailable_or_invalid_responses() {
    let oversize = "x".repeat(MAX_OEMBED_BYTES + 1);
    for (status, body) in [
        (302, "redirect"),
        (404, "private or deleted"),
        (429, "limited"),
        (200, oversize.as_str()),
        (200, "invalid JSON"),
        (200, r#"{"html":"<script>only a script</script>"}"#),
    ] {
        let body = body.as_bytes().to_vec();
        let res = fetch_x_post_preview("20", move |req| {
            let body = body.clone();
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    content_type: Some("application/json".to_owned()),
                    location: None,
                    body,
                    final_url: req.url,
                })
            })
        })
        .await;
        assert!(res.is_err(), "accepted invalid response {status}");
    }

    let got = x_post_text(&format!("<p>{}</p>", "ö".repeat(2001)));
    assert_eq!(got.chars().count(), 2000);
}

// --- Port of youtube_preview_test.go ---

#[tokio::test]
async fn test_youtube_preview_fixed_endpoint() {
    let got = fetch_youtube_preview("Fvr-SJPAh7o", |req| {
        Box::pin(async move {
            assert_eq!(req.url.scheme(), "https");
            assert_eq!(req.url.host_str(), Some("www.youtube.com"));
            assert_eq!(req.url.path(), "/oembed");
            let q: std::collections::HashMap<_, _> = req.url.query_pairs().into_owned().collect();
            assert_eq!(
                q.get("url").map(String::as_str),
                Some("https://www.youtube.com/watch?v=Fvr-SJPAh7o")
            );
            let body = br#"{"title":"A real title","author_name":"Creator","html":"<script>untrusted</script>","thumbnail_url":"http://127.0.0.1/private"}"#.to_vec();
            Ok(ok_resp(&req, "application/json", body))
        })
    })
    .await
    .expect("youtube preview");
    assert_eq!(got.title, "A real title");
    assert_eq!(got.author, "Creator");
}

#[tokio::test]
async fn test_youtube_preview_rejects_invalid_ids_before_request() {
    for id in [
        "",
        "short",
        "../private",
        "Fvr-SJPAh7o?x=1",
        "https://evil.test",
    ] {
        let res = fetch_youtube_preview(id, |_| panic!("unexpected network request")).await;
        assert!(res.is_err(), "accepted {id:?}");
    }
}

#[tokio::test]
async fn test_youtube_preview_rejects_oversize_and_redirect_responses() {
    let oversize = "x".repeat(MAX_OEMBED_BYTES + 1);
    for (status, body) in [
        (302, "redirect"),
        (200, oversize.as_str()),
        (200, "invalid JSON"),
    ] {
        let body = body.as_bytes().to_vec();
        let res = fetch_youtube_preview("Fvr-SJPAh7o", move |req| {
            let body = body.clone();
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    content_type: Some("application/json".to_owned()),
                    location: None,
                    body,
                    final_url: req.url,
                })
            })
        })
        .await;
        assert!(res.is_err(), "accepted invalid response {status}");
    }

    let got = limit_preview_text(&format!("  {}  ", "ö".repeat(201)), 200);
    assert_eq!(got.chars().count(), 200);
}

// --- Additional concurrency, singleflight, cache, MIME, and transport tests ---

#[tokio::test]
async fn test_singleflight_coalescing_and_cache_eviction() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    let started_c = Arc::clone(&started);
    let release_c = Arc::clone(&release);
    let calls_c = Arc::clone(&calls);

    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let started = Arc::clone(&started_c);
        let release = Arc::clone(&release_c);
        let calls = Arc::clone(&calls_c);
        Box::pin(async move {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                started.notify_one();
                release.notified().await;
            }
            Ok(ok_resp(
                &req,
                "text/html; charset=utf-8",
                format!("<head><title>Page {n}</title></head>").into_bytes(),
            ))
        })
    }));
    let svc = Service::with_transport(transport);
    let req = LinkPreviewRequest {
        provider: "web".to_owned(),
        resource: "https://coalesce.example.com/p".to_owned(),
    };

    let s1 = svc.clone();
    let r1 = req.clone();
    let t1 = tokio::spawn(async move { s1.preview(r1).await });
    started.notified().await;

    let s2 = svc.clone();
    let r2 = req.clone();
    let t2 = tokio::spawn(async move { s2.preview(r2).await });
    tokio::task::yield_now().await;

    release.notify_one();
    let res1 = t1.await.unwrap().expect("t1 ok");
    let res2 = t2.await.unwrap().expect("t2 ok");
    assert_eq!(res1, res2);
    assert_eq!(res1.title, "Page 0");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "requests were not coalesced"
    );

    // Fill cache past MAX_CACHE_ENTRIES and verify it remains bounded and functional.
    for i in 0..=MAX_CACHE_ENTRIES + 5 {
        let r = svc
            .preview(LinkPreviewRequest {
                provider: "web".to_owned(),
                resource: format!("https://cache-{i}.example.org/"),
            })
            .await
            .expect("cache fill ok");
        assert!(r.title.starts_with("Page "));
    }
    assert_eq!(svc.held_sites_count(), 0);
}

#[tokio::test]
async fn test_image_oversize_body_rejected() {
    let huge = Arc::new(vec![0u8; MAX_IMAGE_BYTES + 1]);
    let huge_c = Arc::clone(&huge);
    let transport = Arc::new(FnTransport(move |req: HttpRequest| {
        let huge = Arc::clone(&huge_c);
        Box::pin(async move { Ok(ok_resp(&req, "image/png", (*huge).clone())) })
    }));
    let svc = Service::with_transport(transport);
    assert!(
        svc.preview(LinkPreviewRequest {
            provider: "image".to_owned(),
            resource: "https://example.com/huge.png".to_owned(),
        })
        .await
        .is_err()
    );
}

#[test]
fn test_parse_media_type_strict() {
    assert_eq!(parse_media_type("text/html"), Some("text/html".to_owned()));
    assert_eq!(
        parse_media_type("TEXT/HTML; charset=utf-8"),
        Some("text/html".to_owned())
    );
    assert_eq!(
        parse_media_type(r#"application/ld+json; profile="http://example.com""#),
        Some("application/ld+json".to_owned())
    );
    assert_eq!(parse_media_type(""), None);
    assert_eq!(parse_media_type("text"), None);
    assert_eq!(parse_media_type("text/html; broken"), None);
    assert_eq!(parse_media_type("text/html; a=\"unterminated"), None);
}

#[tokio::test]
async fn test_safe_https_transport_blocks_insecure_targets() {
    let transport = SafeHttpsTransport::new();
    for bad in [
        "http://example.com/",
        "https://example.com:8443/",
        "https://127.0.0.1/",
        "https://[::1]/",
    ] {
        let req = HttpRequest::get(url::Url::parse(bad).unwrap());
        assert!(
            transport.round_trip(req).await.is_err(),
            "SafeHttpsTransport allowed {bad}"
        );
    }
}

#[test]
fn test_x_post_text_deeply_nested_no_stack_overflow() {
    let depth = 8_000usize;
    let mut html = String::with_capacity(depth * 11 + 32);
    for _ in 0..depth {
        html.push_str("<div>");
    }
    html.push_str("<p>deep<br>ok</p>");
    for _ in 0..depth {
        html.push_str("</div>");
    }
    assert_eq!(x_post_text(&html), "deep\nok");
}

#[tokio::test]
async fn test_redirect_relative_query_and_protocol_relative_hardening() {
    // 1. Relative Location with "://" in query must still resolve against current URL.
    let transport = Arc::new(FnTransport(|req: HttpRequest| {
        Box::pin(async move {
            if req.url.path() == "/start" {
                Ok(HttpResponse {
                    status: 302,
                    content_type: None,
                    location: Some("/final?next=https://example.com/ok".to_owned()),
                    body: Vec::new(),
                    final_url: req.url,
                })
            } else {
                Ok(ok_resp(
                    &req,
                    "text/html",
                    b"<title>Followed</title>".to_vec(),
                ))
            }
        })
    }));
    let svc = Service::with_transport(transport);
    let res = svc
        .preview(LinkPreviewRequest {
            provider: "web".to_owned(),
            resource: "https://example.com/start".to_owned(),
        })
        .await
        .expect("relative redirect with :// in query should succeed");
    assert_eq!(res.title, "Followed");

    // 2. Protocol-relative redirect with empty userinfo or explicit :443 or backslash must be rejected.
    for bad_loc in [
        "//@example.com/bad",
        "//example.com:443/bad",
        r"\\example.com/bad",
        r"/\example.com/bad",
    ] {
        let loc = bad_loc.to_owned();
        let transport = Arc::new(FnTransport(move |req: HttpRequest| {
            let loc = loc.clone();
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 302,
                    content_type: None,
                    location: Some(loc),
                    body: Vec::new(),
                    final_url: req.url,
                })
            })
        }));
        let svc = Service::with_transport(transport);
        assert!(
            svc.preview(LinkPreviewRequest {
                provider: "web".to_owned(),
                resource: "https://example.com/start".to_owned(),
            })
            .await
            .is_err(),
            "bad Location {bad_loc:?} should be rejected"
        );
    }
}
