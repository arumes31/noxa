//! Tests for URL policy/SSRF, redirect pre-validation, GitHub release check,
//! signed manifest authentication, SHA-256 verification, bounded downloads,
//! progress sampling, and delta patch application with automatic full-client fallback.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use ed25519_dalek::{Signer, SigningKey};
use http::{Response, StatusCode, header};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use noxa_client_updater::{
    CHECKSUMS_NAME, CHECKSUMS_SIGNATURE_NAME, CLIENT_ASSET_NAME, CLIENT_PATCH_PREFIX, CancelToken,
    DEFAULT_UPDATE_API_BASE, Error, ReleaseChannel, ResponseBody, RoundTripFuture, TargetPlatform,
    UpdateHttpClient, UpdateInfo, UpdateProgress, UpdateProgressSampler, UpdateRequest,
    UpdateResponse, UpdateTransport, UpdateUrlPolicy, UpdaterConfig, UpdaterEngine,
    is_permitted_update_host, normalized_update_host, verify_checksum, verify_signed_manifest,
};

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random");
        let path =
            std::env::temp_dir().join(format!("noxa-updater-test-{label}-{}", hex::encode(rnd)));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn start_test_http_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(http::Request<Incoming>) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req| {
                    let handler = Arc::clone(&handler);
                    async move { Ok::<_, std::convert::Infallible>(handler(req)) }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), task)
}

#[test]
fn url_policy_ssrf_mitigation() {
    let policy = UpdateUrlPolicy::with_api_base(DEFAULT_UPDATE_API_BASE);
    for raw in [
        "https://github.com/owner/repo/releases/download/v1.0.0/app.exe",
        "https://api.github.com/repos/owner/repo/releases/latest",
        "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123",
        "https://raw.githubusercontent.com/owner/repo/main/file",
    ] {
        assert!(policy.parse_url(raw).is_ok(), "expected {raw} to be valid");
    }

    let invalid = [
        ("https://localhost:8443/update", "not permitted"),
        ("https://127.0.0.1:8443/update", "not permitted"),
        ("https://[::1]:8443/update", "not permitted"),
        ("http://localhost:8080/update", "not permitted"),
        ("http://127.0.0.1:8080/update", "not permitted"),
        ("http://[::1]:8080/update", "not permitted"),
        ("https://169.254.169.254/latest/meta-data", "not permitted"),
        ("https://10.0.0.1/internal/binary", "not permitted"),
        ("https://192.168.1.1/secret", "not permitted"),
        ("https://172.16.0.1/secret", "not permitted"),
        ("https://example.com/update", "not permitted"),
        ("https://evilgithub.com/releases", "not permitted"),
        ("https://notgithub.com/releases", "not permitted"),
        ("http://github.com/insecure", "must use HTTPS"),
        ("http://169.254.169.254/metadata", "not permitted"),
        ("http://10.0.0.1/internal", "not permitted"),
        ("ftp://github.com/file", "must use HTTPS"),
        ("", "invalid update URL"),
        ("https://user:pass@github.com/file", "invalid update URL"),
        ("https://@github.com/file", "invalid update URL"),
    ];
    for (raw, want) in invalid {
        let err = policy
            .parse_url(raw)
            .expect_err(&format!("expected {raw} to be rejected"));
        assert!(
            err.to_string().contains(want),
            "for {raw}, expected error containing {want:?}, got {err}"
        );
    }
}

#[test]
fn url_local_trust_requires_exact_configured_origin() {
    let cases = [
        (
            "production localhost",
            "https://api.github.com",
            "https://localhost:8443/update",
            false,
        ),
        (
            "production IPv4",
            "https://api.github.com",
            "http://127.0.0.1:8080/update",
            false,
        ),
        (
            "production IPv6",
            "https://api.github.com",
            "https://[::1]/update",
            false,
        ),
        (
            "production mapped IPv4",
            "https://api.github.com",
            "https://[::ffff:127.0.0.1]/update",
            false,
        ),
        (
            "same owned origin",
            "http://127.0.0.1:8080/api",
            "http://127.0.0.1:8080/asset",
            true,
        ),
        (
            "same default port normalized",
            "http://LOCALHOST.:80/api",
            "http://localhost/asset",
            true,
        ),
        (
            "same HTTPS default port",
            "https://localhost/api",
            "https://LOCALHOST.:443/asset",
            true,
        ),
        (
            "same canonical IPv6",
            "http://[0:0:0:0:0:0:0:1]:8080/api",
            "http://[::1]:8080/asset",
            true,
        ),
        (
            "other local port",
            "http://localhost:8080",
            "http://localhost:8081/asset",
            false,
        ),
        (
            "HTTPS origin downgrade",
            "https://localhost:8443",
            "http://localhost:8443/asset",
            false,
        ),
        (
            "HTTP origin other scheme",
            "http://localhost:8080",
            "https://localhost:8080/asset",
            false,
        ),
        (
            "other loopback host",
            "http://127.0.0.1:8080",
            "http://127.0.0.2:8080/asset",
            false,
        ),
        (
            "DNS alias is another origin",
            "http://127.0.0.1:8080",
            "http://localhost:8080/asset",
            false,
        ),
        (
            "arbitrary configured host",
            "https://updates.example.com",
            "https://updates.example.com/asset",
            false,
        ),
        (
            "private configured host",
            "https://10.0.0.1",
            "https://10.0.0.1/asset",
            false,
        ),
        (
            "credentialed API origin",
            "http://user@localhost:8080",
            "http://localhost:8080/asset",
            false,
        ),
        (
            "wrong API scheme",
            "ftp://localhost:8080",
            "http://localhost:8080/asset",
            false,
        ),
    ];
    for (name, base, target, allowed) in cases {
        let policy = UpdateUrlPolicy::with_api_base(base);
        let ok = policy.parse_url(target).is_ok();
        assert_eq!(ok, allowed, "case {name}: base={base} target={target}");
    }
}

struct RedirectMockTransport {
    target: String,
    seen: std::sync::Mutex<Vec<String>>,
}

impl UpdateTransport for RedirectMockTransport {
    fn round_trip<'a>(&'a self, req: UpdateRequest) -> RoundTripFuture<'a> {
        let target = self.target.clone();
        Box::pin(async move {
            let count = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(req.url.to_string());
                seen.len()
            };
            if count == 1 {
                Ok(UpdateResponse {
                    status: StatusCode::FOUND,
                    content_length: None,
                    location: Some(target),
                    body: ResponseBody::from_bytes(Bytes::new()),
                })
            } else {
                Ok(UpdateResponse {
                    status: StatusCode::OK,
                    content_length: Some(7),
                    location: None,
                    body: ResponseBody::from_bytes(Bytes::from_static(b"fixture")),
                })
            }
        })
    }
}

#[tokio::test]
async fn redirect_checks_destination_before_request() {
    let cases = [
        ("localhost", "https://localhost:8443/private", false),
        ("loopback", "http://127.0.0.1:8080/private", false),
        ("IPv6 loopback", "https://[::1]/private", false),
        ("private address", "https://10.0.0.1/private", false),
        (
            "link local metadata",
            "https://169.254.169.254/latest/meta-data",
            false,
        ),
        (
            "untrusted public host",
            "https://updates.example.com/asset",
            false,
        ),
        (
            "GitHub CDN",
            "https://release-assets.githubusercontent.com/github-production-release-asset/asset.exe",
            true,
        ),
    ];
    for (name, target, allowed) in cases {
        let transport = Arc::new(RedirectMockTransport {
            target: target.to_owned(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let client =
            UpdateHttpClient::with_transport(UpdateUrlPolicy::production(), transport.clone());
        let res = client
            .get(
                "https://github.com/o/r/releases/download/v1/app.exe",
                None,
                None,
                &CancelToken::new(),
            )
            .await;
        let seen = transport.seen.lock().unwrap().clone();
        if allowed {
            assert!(res.is_ok(), "{name}: trusted redirect failed: {res:?}");
            assert_eq!(seen.len(), 2, "{name}: {seen:?}");
            assert_eq!(seen[1], target);
        } else {
            assert!(res.is_err(), "{name}: forbidden redirect succeeded");
            assert_eq!(
                seen.len(),
                1,
                "{name}: redirect contacted forbidden destination: {seen:?}"
            );
        }
    }
}

#[tokio::test]
async fn check_for_update_available_up_to_date_and_rejections() {
    let release_json = r#"{
        "tag_name": "v99.0.0+999",
        "assets": [
            {"name": "noxa-client-windows-amd64.exe", "browser_download_url": "https://github.com/o/r/releases/download/v99.0.0/noxa-client-windows-amd64.exe", "size": 12345},
            {"name": "checksums.txt", "browser_download_url": "https://github.com/o/r/releases/download/v99.0.0/checksums.txt"},
            {"name": "checksums.txt.sig", "browser_download_url": "https://github.com/o/r/releases/download/v99.0.0/checksums.txt.sig"}
        ]
    }"#;
    let (base, server) = start_test_http_server(move |req| {
        assert_eq!(
            req.headers()
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("application/vnd.github+json")
        );
        Response::builder()
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from(release_json)))
            .unwrap()
    })
    .await;

    let engine = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: base.clone(),
        current_version: "0.4.0".into(),
        ..Default::default()
    });
    let info = engine
        .check_for_update(&CancelToken::new())
        .await
        .expect("check available");
    assert!(info.available);
    assert_eq!(info.version, "v99.0.0+999");
    assert_eq!(info.size, 12345);
    assert!(info.sha256_url.ends_with("checksums.txt"));
    assert!(info.signature_url.ends_with("checksums.txt.sig"));

    // Same version / downgrade must not offer an update.
    let same = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: base.clone(),
        current_version: "99.0.0+other-build".into(),
        ..Default::default()
    });
    let info_same = same
        .check_for_update(&CancelToken::new())
        .await
        .expect("up to date");
    assert!(!info_same.available);

    let newer_installed = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: base,
        current_version: "100.0.0".into(),
        ..Default::default()
    });
    assert!(
        !newer_installed
            .check_for_update(&CancelToken::new())
            .await
            .unwrap()
            .available
    );
    server.abort();

    // Missing signature asset rejected.
    let (unsigned_base, unsigned_srv) = start_test_http_server(|_| {
        Response::builder()
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from_static(
                br#"{"tag_name":"v99.0.0","assets":[
                    {"name":"noxa-client-windows-amd64.exe","browser_download_url":"https://github.com/o/r/a.exe","size":10},
                    {"name":"checksums.txt","browser_download_url":"https://github.com/o/r/checksums.txt"}
                ]}"#,
            )))
            .unwrap()
    })
    .await;
    let unsigned = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: unsigned_base,
        current_version: "0.4.0".into(),
        ..Default::default()
    });
    assert!(
        unsigned
            .check_for_update(&CancelToken::new())
            .await
            .is_err()
    );
    unsigned_srv.abort();

    // Placeholder / invalid repo rejected.
    for repo in ["noxa/noxa", "owner/repo/extra", ""] {
        let bad = UpdaterEngine::new(UpdaterConfig {
            repo: repo.into(),
            ..Default::default()
        });
        assert!(bad.check_for_update(&CancelToken::new()).await.is_err());
    }
}

#[test]
fn channel_and_version_downgrade_checks() {
    assert!(ReleaseChannel::Stable.is_upgrade("v1.2.0", "1.1.0"));
    assert!(!ReleaseChannel::Stable.is_upgrade("v1.1.0", "1.2.0"));
    assert!(!ReleaseChannel::Stable.is_upgrade("v1.2.0+build2", "1.2.0+build1"));
    assert!(!ReleaseChannel::Stable.is_upgrade("v2.0.0-rc.1", "1.9.0"));
    assert!(ReleaseChannel::Prerelease.is_upgrade("v2.0.0-rc.1", "1.9.0"));
    assert_eq!(
        ReleaseChannel::parse("stable").unwrap(),
        ReleaseChannel::Stable
    );
    assert_eq!(
        ReleaseChannel::parse("beta").unwrap(),
        ReleaseChannel::Prerelease
    );
    assert!(ReleaseChannel::parse("invalid").is_err());
    assert_eq!(
        TargetPlatform::WINDOWS_AMD64.client_asset_name(),
        CLIENT_ASSET_NAME
    );
    assert_eq!(
        TargetPlatform::WINDOWS_AMD64.client_patch_name("1.0.0"),
        format!("{CLIENT_PATCH_PREFIX}1.0.0.patch")
    );
}

#[test]
fn signed_manifest_and_checksum_verification() {
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let pub_b64 = STANDARD.encode(signing_key.verifying_key().as_bytes());
    let content = b"fake client binary contents";
    let digest = hex::encode(Sha256::digest(content));

    let manifest = format!(
        "{}v1.2.3\n{digest}  {CLIENT_ASSET_NAME}\ndeadbeef  other-file\n",
        noxa_update::manifest::VERSION_PREFIX
    );
    let sig_b64 = STANDARD.encode(signing_key.sign(manifest.as_bytes()).to_bytes());

    verify_signed_manifest(manifest.as_bytes(), sig_b64.as_bytes(), &pub_b64, "v1.2.3")
        .expect("valid manifest");
    assert!(
        verify_signed_manifest(manifest.as_bytes(), sig_b64.as_bytes(), &pub_b64, "v1.2.4")
            .is_err(),
        "wrong version accepted"
    );
    let mut tampered = manifest.as_bytes().to_vec();
    let idx = tampered.len() - 2;
    tampered[idx] ^= 1;
    assert!(
        verify_signed_manifest(&tampered, sig_b64.as_bytes(), &pub_b64, "v1.2.3").is_err(),
        "tampered manifest accepted"
    );
    // Fails closed without configured key.
    assert!(verify_signed_manifest(b"manifest", b"signature", "", "v1").is_err());

    // File checksum checks.
    let tmp = TempTestDir::new("checksum");
    let root = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    root.write(CLIENT_ASSET_NAME, content).unwrap();
    verify_checksum(&root, CLIENT_ASSET_NAME, &manifest, CLIENT_ASSET_NAME).expect("match");
    assert!(
        verify_checksum(
            &root,
            CLIENT_ASSET_NAME,
            &format!("0000  {CLIENT_ASSET_NAME}\n"),
            CLIENT_ASSET_NAME
        )
        .is_err()
    );
    assert!(verify_checksum(&root, CLIENT_ASSET_NAME, &manifest, "missing.exe").is_err());
}

#[test]
fn progress_sampler_throttles_and_handles_unknown_and_empty() {
    let start = Instant::now();
    let mut sampler = UpdateProgressSampler::new(start);
    assert!(
        sampler
            .sample(100, 10240, start + Duration::from_millis(100), false)
            .is_none()
    );
    let p = sampler
        .sample(1024, 10240, start + Duration::from_millis(500), false)
        .expect("first sample");
    assert_eq!(p.percent, 10);
    assert_eq!(p.downloaded_bytes, 1024);
    assert_eq!(p.total_bytes, 10240);
    assert!((p.bytes_per_second - 2048.0).abs() < 1e-6);

    let p2 = sampler
        .sample(1536, -1, start + Duration::from_millis(1500), false)
        .expect("unknown total");
    assert_eq!(p2.percent, -1);
    assert!((p2.bytes_per_second - 512.0).abs() < 1e-6);

    let p3 = sampler
        .sample(1600, 1600, start + Duration::from_millis(1510), true)
        .expect("final");
    assert_eq!(p3.percent, 100);
    assert!((p3.bytes_per_second - 6400.0).abs() < 1e-3);

    assert!(
        sampler
            .sample(1600, 1600, start + Duration::from_millis(1520), true)
            .is_none(),
        "duplicate completion must not overwrite speed with zero"
    );

    let mut empty = UpdateProgressSampler::new(start);
    let ep = empty.sample(0, -1, start, true).expect("empty");
    assert_eq!(ep.bytes_per_second, 0.0);
    assert_eq!(ep.percent, -1);
}

#[tokio::test]
async fn download_to_enforces_size_limit_and_removes_partial_file() {
    let (base, server) = start_test_http_server(|_| {
        Response::builder()
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from_static(b"too large")))
            .unwrap()
    })
    .await;

    let tmp = TempTestDir::new("limit");
    let root = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    let client = UpdateHttpClient::new(UpdateUrlPolicy::with_api_base(base.clone()));
    let err = client
        .download_to::<fn(UpdateProgress)>(&CancelToken::new(), &base, &root, "download", 4, None)
        .await
        .expect_err("expected size rejection");
    assert!(
        err.to_string().contains("exceeds 4-byte limit"),
        "got: {err}"
    );
    assert!(root.metadata("download").is_err(), "partial file remained");

    // Insecure remote URL rejected before network.
    assert!(
        client
            .download_to::<fn(UpdateProgress)>(
                &CancelToken::new(),
                "http://example.com/update",
                &root,
                "download",
                1024,
                None
            )
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn delta_patch_applies_and_falls_back_on_every_patch_failure() {
    // Deterministic pseudo-random 256 KiB base executable + appended new release data.
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let mut old_file = vec![0u8; 256 << 10];
    for b in &mut old_file {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (state >> 56) as u8;
    }
    let mut new_file = old_file.clone();
    new_file.extend_from_slice(b"new release");
    let valid_patch = noxa_updatepatch::create(&old_file, &new_file).expect("create patch");

    let exe_dir = TempTestDir::new("patch-exe");
    let exe_path = exe_dir.path().join("noxa.exe");
    fs::write(&exe_path, &old_file).unwrap();

    let new_digest = hex::encode(Sha256::digest(&new_file));
    let patch_name = format!("{CLIENT_PATCH_PREFIX}1.0.0.patch");

    // Helper transport serving /full and /patch with request counters.
    struct PatchTransport {
        full_bytes: Vec<u8>,
        patch_bytes: Vec<u8>,
        full_hits: AtomicU32,
        patch_hits: AtomicU32,
    }
    impl UpdateTransport for PatchTransport {
        fn round_trip<'a>(&'a self, req: UpdateRequest) -> RoundTripFuture<'a> {
            Box::pin(async move {
                match req.url.path() {
                    "/full" => {
                        self.full_hits.fetch_add(1, Ordering::Relaxed);
                        Ok(UpdateResponse {
                            status: StatusCode::OK,
                            content_length: Some(self.full_bytes.len() as u64),
                            location: None,
                            body: ResponseBody::from_bytes(Bytes::from(self.full_bytes.clone())),
                        })
                    }
                    "/patch" => {
                        self.patch_hits.fetch_add(1, Ordering::Relaxed);
                        Ok(UpdateResponse {
                            status: StatusCode::OK,
                            content_length: Some(self.patch_bytes.len() as u64),
                            location: None,
                            body: ResponseBody::from_bytes(Bytes::from(self.patch_bytes.clone())),
                        })
                    }
                    _ => Ok(UpdateResponse {
                        status: StatusCode::NOT_FOUND,
                        content_length: None,
                        location: None,
                        body: ResponseBody::from_bytes(Bytes::new()),
                    }),
                }
            })
        }
    }

    let make_sums = |patch_hash: &str| {
        format!(
            "# noxa-version: v2.0.0\n{new_digest}  {CLIENT_ASSET_NAME}\n{patch_hash}  {patch_name}\n"
        )
    };

    // 1. Happy path: uses signed delta patch ONLY (zero full requests).
    let transport = Arc::new(PatchTransport {
        full_bytes: new_file.clone(),
        patch_bytes: valid_patch.clone(),
        full_hits: AtomicU32::new(0),
        patch_hits: AtomicU32::new(0),
    });
    let engine = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: "http://127.0.0.1:9999".into(),
        current_version: "1.0.0".into(),
        current_executable: exe_path.clone(),
        ..Default::default()
    })
    .with_transport(transport.clone());

    let out_dir = TempTestDir::new("patch-ok");
    let root = Dir::open_ambient_dir(out_dir.path(), ambient_authority()).unwrap();
    let info = UpdateInfo {
        available: true,
        version: "v2.0.0".into(),
        url: "http://127.0.0.1:9999/full".into(),
        patch_url: "http://127.0.0.1:9999/patch".into(),
        size: new_file.len() as i64,
        ..Default::default()
    };
    let mut progress = Vec::new();
    engine
        .download_client_asset(
            &CancelToken::new(),
            &root,
            &info,
            &make_sums(&hex::encode(Sha256::digest(&valid_patch))),
            |p| progress.push(p),
        )
        .await
        .expect("patch apply");
    assert_eq!(root.read(CLIENT_ASSET_NAME).unwrap(), new_file);
    assert_eq!(transport.patch_hits.load(Ordering::Relaxed), 1);
    assert_eq!(transport.full_hits.load(Ordering::Relaxed), 0);
    assert!(!progress.is_empty());
    assert!(progress.iter().all(|p| p.patch));

    // 2. All 7 automatic full-client fallback cases from updater_patch_test.go.
    let mut corrupt_patch = valid_patch.clone();
    let mid = corrupt_patch.len() / 2;
    corrupt_patch[mid] ^= 0xff;

    let mut wrong_output = old_file.clone();
    wrong_output.extend_from_slice(b"unsigned build");
    let wrong_output_patch = noxa_updatepatch::create(&old_file, &wrong_output).unwrap();

    #[allow(clippy::type_complexity)]
    let fallback_cases: Vec<(&str, UpdateInfo, Vec<u8>, String, PathBuf, bool)> = vec![
        (
            "no patch asset",
            UpdateInfo {
                patch_url: String::new(),
                ..info.clone()
            },
            valid_patch.clone(),
            make_sums(&hex::encode(Sha256::digest(&valid_patch))),
            exe_path.clone(),
            false,
        ),
        (
            "patch not in signed manifest",
            info.clone(),
            valid_patch.clone(),
            format!("# noxa-version: v2.0.0\n{new_digest}  {CLIENT_ASSET_NAME}\n"),
            exe_path.clone(),
            false,
        ),
        (
            "patch checksum mismatch",
            info.clone(),
            valid_patch.clone(),
            make_sums(&hex::encode(Sha256::digest(b"other"))),
            exe_path.clone(),
            true,
        ),
        (
            "corrupt patch",
            info.clone(),
            corrupt_patch.clone(),
            make_sums(&hex::encode(Sha256::digest(&corrupt_patch))),
            exe_path.clone(),
            true,
        ),
        (
            "patch output does not match signed client",
            info.clone(),
            wrong_output_patch.clone(),
            make_sums(&hex::encode(Sha256::digest(&wrong_output_patch))),
            exe_path.clone(),
            true,
        ),
        (
            "patch larger than full client",
            UpdateInfo {
                size: (valid_patch.len() as i64) - 1,
                ..info.clone()
            },
            valid_patch.clone(),
            make_sums(&hex::encode(Sha256::digest(&valid_patch))),
            exe_path.clone(),
            true,
        ),
        (
            "running executable unreadable",
            info.clone(),
            valid_patch.clone(),
            make_sums(&hex::encode(Sha256::digest(&valid_patch))),
            exe_dir.path().join("missing-noxa.exe"),
            true,
        ),
    ];

    for (name, case_info, patch_bytes, sums, current_exe, want_patch_hit) in fallback_cases {
        let tr = Arc::new(PatchTransport {
            full_bytes: new_file.clone(),
            patch_bytes,
            full_hits: AtomicU32::new(0),
            patch_hits: AtomicU32::new(0),
        });
        let eng = UpdaterEngine::new(UpdaterConfig {
            repo: "o/r".into(),
            api_base: "http://127.0.0.1:9999".into(),
            current_version: "1.0.0".into(),
            current_executable: current_exe,
            ..Default::default()
        })
        .with_transport(tr.clone());
        let dir = TempTestDir::new("patch-fb");
        let root = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
        let mut prog = Vec::new();
        eng.download_client_asset(&CancelToken::new(), &root, &case_info, &sums, |p| {
            prog.push(p)
        })
        .await
        .unwrap_or_else(|e| panic!("fallback case {name} failed: {e}"));
        assert_eq!(root.read(CLIENT_ASSET_NAME).unwrap(), new_file, "{name}");
        assert!(
            !prog.last().unwrap().patch,
            "{name}: final progress must clear patch flag"
        );
        assert_eq!(tr.full_hits.load(Ordering::Relaxed), 1, "{name}");
        assert_eq!(
            tr.patch_hits.load(Ordering::Relaxed) == 1,
            want_patch_hit,
            "{name}"
        );
    }

    // CheckForUpdate selects patch for running version and clears unsafe patch URLs.
    let mut url_cases = HashMap::new();
    url_cases.insert(
        "https://github.com/o/r/mine.patch",
        "https://github.com/o/r/mine.patch",
    );
    url_cases.insert("http://example.com/mine.patch", "");
    for (patch_url, want) in url_cases {
        let json = format!(
            r#"{{"tag_name":"v2.0.0","assets":[
                {{"name":"{CLIENT_ASSET_NAME}","browser_download_url":"https://github.com/o/r/full.exe","size":10}},
                {{"name":"{CHECKSUMS_NAME}","browser_download_url":"https://github.com/o/r/checksums.txt"}},
                {{"name":"{CHECKSUMS_SIGNATURE_NAME}","browser_download_url":"https://github.com/o/r/checksums.txt.sig"}},
                {{"name":"{CLIENT_PATCH_PREFIX}0.9.0.patch","browser_download_url":"https://github.com/o/r/other.patch"}},
                {{"name":"{CLIENT_PATCH_PREFIX}1.0.0.patch","browser_download_url":"{patch_url}"}}
            ]}}"#
        );
        let (srv_base, srv) = start_test_http_server(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(json.clone())))
                .unwrap()
        })
        .await;
        let eng = UpdaterEngine::new(UpdaterConfig {
            repo: "o/r".into(),
            api_base: srv_base,
            current_version: "1.0.0".into(),
            ..Default::default()
        });
        let got = eng.check_for_update(&CancelToken::new()).await.unwrap();
        assert!(got.available);
        assert_eq!(got.patch_url, want);
        srv.abort();
    }
}

#[tokio::test]
async fn cancelled_download_removes_partial_asset() {
    struct HangingTransport {
        started: Arc<tokio::sync::Notify>,
    }
    impl UpdateTransport for HangingTransport {
        fn round_trip<'a>(&'a self, _req: UpdateRequest) -> RoundTripFuture<'a> {
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                let (tx, rx) = tokio::sync::mpsc::channel(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(Bytes::from_static(b"partial executable"))).await;
                    started.notify_one();
                    // Hold sender open without closing so client stays blocked until cancelled.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
                Ok(UpdateResponse {
                    status: StatusCode::OK,
                    content_length: None,
                    location: None,
                    body: ResponseBody::from_receiver(rx),
                })
            })
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let client = UpdateHttpClient::with_transport(
        UpdateUrlPolicy::with_api_base("http://127.0.0.1:9999"),
        Arc::new(HangingTransport {
            started: Arc::clone(&started),
        }),
    );
    let tmp = TempTestDir::new("cancel-partial");
    let root = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    let cancel = CancelToken::new();
    let cancel_clone = cancel.clone();
    let dl = tokio::spawn(async move {
        client
            .download_to::<fn(UpdateProgress)>(
                &cancel_clone,
                "http://127.0.0.1:9999/asset",
                &root,
                "partial.exe",
                1024,
                None,
            )
            .await
    });
    started.notified().await;
    // Wait briefly so the first chunk is written to disk before cancellation.
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    let err = dl.await.unwrap().expect_err("expected cancellation");
    assert!(matches!(err, Error::Cancelled), "got: {err}");
    let entries: Vec<_> = fs::read_dir(tmp.path()).unwrap().collect();
    assert!(entries.is_empty(), "partial file retained: {entries:?}");
}

#[tokio::test]
async fn https_transport_downloads_over_real_tls13_using_noxa_tlscert() {
    use noxa_client_updater::HttpsUpdateTransport;
    use rustls::RootCertStore;
    use std::sync::Arc;
    use tokio_rustls::TlsAcceptor;

    let cert_dir = TempTestDir::new("tls-cert");
    let (cert_key, _fp) = noxa_tlscert::ensure(cert_dir.path(), None, None, &["127.0.0.1"])
        .expect("ensure self-signed cert");
    let leaf_der = cert_key.chain[0].clone();

    let server_cfg =
        rustls::ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert_key.chain.clone(), cert_key.key.clone_key())
            .expect("server config");
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tls");
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await
            && let Ok(tls) = acceptor.accept(stream).await
        {
            let io = TokioIo::new(tls);
            let svc = service_fn(|_req| async {
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_LENGTH, "14")
                        .body(Full::new(Bytes::from_static(b"signed-payload")))
                        .unwrap(),
                )
            });
            let _ = server_http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let mut roots = RootCertStore::empty();
    roots.add(leaf_der).expect("add root");
    let transport = Arc::new(HttpsUpdateTransport::with_root_store(roots));
    let base = format!("https://{addr}");
    let client =
        UpdateHttpClient::with_transport(UpdateUrlPolicy::with_api_base(base.clone()), transport);

    let dl_dir = TempTestDir::new("tls-dl");
    let root = Dir::open_ambient_dir(dl_dir.path(), ambient_authority()).unwrap();
    client
        .download_to::<fn(UpdateProgress)>(
            &CancelToken::new(),
            &format!("{base}/asset"),
            &root,
            "asset.bin",
            1024,
            None,
        )
        .await
        .expect("TLS 1.3 download");
    assert_eq!(root.read("asset.bin").unwrap(), b"signed-payload");
    srv.abort();
}

trait Tunnel: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Tunnel for T {}

/// A company network: only the proxy reaches GitHub, and it wants a login.
/// `serve` answers one request for a tunnel and says whether it opened it.
async fn download_through_proxy<F, T>(scheme: &str, answers: usize, serve: F) -> Vec<String>
where
    F: Fn(usize, Box<dyn Tunnel>) -> T + Send + 'static,
    T: Future<Output = Option<Box<dyn Tunnel>>> + Send,
{
    use noxa_client_updater::HttpsUpdateTransport;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let cert_dir = TempTestDir::new("proxy-cert");
    let names = ["github.com", "127.0.0.1"];
    let (cert_key, _) = noxa_tlscert::ensure(cert_dir.path(), None, None, &names).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_key.chain[0].clone()).unwrap();
    let server_cfg =
        rustls::ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert_key.chain.clone(), cert_key.key.clone_key())
            .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let encrypted = scheme == "https";
    let proxy = tokio::spawn(async move {
        for number in 0..answers {
            let (stream, _) = listener.accept().await.unwrap();
            let stream: Box<dyn Tunnel> = if encrypted {
                Box::new(acceptor.accept(stream).await.unwrap())
            } else {
                Box::new(stream)
            };
            let Some(tunnel) = serve(number, stream).await else {
                continue;
            };
            let mut tls = acceptor.accept(tunnel).await.unwrap();
            let _ = tls.read(&mut [0u8; 1024]).await.unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            let _ = tls.shutdown().await;
        }
    });

    let transport = HttpsUpdateTransport::with_root_store(roots)
        .with_proxy(&format!("{scheme}://u:p@127.0.0.1:{port}"));
    let client =
        UpdateHttpClient::with_transport(UpdateUrlPolicy::production(), Arc::new(transport));
    let cancel = CancelToken::new();
    let mut results = Vec::new();
    for _ in 0..answers {
        let request = client.get("https://github.com/x", None, None, &cancel);
        let answer = tokio::time::timeout(Duration::from_secs(10), request);
        results.push(
            match answer.await.expect("the proxy got what it waits for") {
                Ok(answer) => {
                    let body = UpdateHttpClient::read_limited(answer.body, 16, &cancel).await;
                    String::from_utf8(body.unwrap()).unwrap()
                }
                Err(error) => error.to_string(),
            },
        );
    }
    proxy.await.unwrap();
    results
}

#[tokio::test]
async fn https_goes_through_an_http_proxy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // An https:// proxy gets the request and the password encrypted.
    for scheme in ["http", "https"] {
        let results = download_through_proxy(scheme, 2, |number, mut stream| async move {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap();
            assert!(
                head.starts_with("CONNECT github.com:443 HTTP/1.1\r\n"),
                "{head}"
            );
            assert!(
                head.contains("\r\nProxy-Authorization: Basic dTpw\r\n"),
                "{head}"
            );
            let answer = ["407 Proxy Authentication Required", "200 OK"][number];
            let answer = format!("HTTP/1.1 {answer}\r\nX: y\r\n\r\n");
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            (number == 1).then_some(stream)
        })
        .await;
        assert!(results[0].contains("407"), "{results:?}");
        assert_eq!(results[1], "ok");
    }
}

#[tokio::test]
async fn https_goes_through_a_socks5_proxy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for scheme in ["socks5", "socks5h"] {
        let results = download_through_proxy(scheme, 4, |number, mut stream| async move {
            let mut hello = [0; 4];
            stream.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 2, 0, 2]);
            if number == 0 {
                stream.write_all(&[5, 0xff]).await.unwrap();
                return None;
            }
            stream.write_all(&[5, 2]).await.unwrap();
            let mut login = [0; 5];
            stream.read_exact(&mut login).await.unwrap();
            assert_eq!(login, [1, 1, b'u', 1, b'p']);
            if number == 1 {
                stream.write_all(&[1, 1]).await.unwrap();
                return None;
            }
            stream.write_all(&[1, 0]).await.unwrap();
            // The proxy gets the name, not an address.
            let mut request = [0; 17];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"\x05\x01\x00\x03\x0agithub.com\x01\xbb");
            if number == 2 {
                stream.write_all(&[5, 2, 0, 1]).await.unwrap();
                stream.write_all(&[0; 6]).await.unwrap();
                return None;
            }
            stream
                .write_all(b"\x05\x00\x00\x03\x03abc\x00\x50")
                .await
                .unwrap();
            Some(stream)
        })
        .await;
        assert!(results[0].contains("login"), "{results:?}");
        assert!(results[1].contains("password"), "{results:?}");
        assert!(results[2].contains("not allowed"), "{results:?}");
        assert_eq!(results[3], "ok");
    }
}

#[tokio::test]
async fn an_unknown_proxy_is_refused_and_never_passed_by() {
    for (proxy, expected) in [
        ("socks4://127.0.0.1:1", "SOCKS5 proxies are supported"),
        ("unsupported://127.0.0.1:1", "invalid update proxy"),
    ] {
        let transport = noxa_client_updater::HttpsUpdateTransport::new().with_proxy(proxy);
        let client =
            UpdateHttpClient::with_transport(UpdateUrlPolicy::production(), Arc::new(transport));
        let cancel = CancelToken::new();
        let request = client.get("https://github.com/x", None, None, &cancel);
        let err = request.await.unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
}

#[tokio::test]
async fn cancel_update_interrupts_metadata_and_allows_retry() {
    struct HangingMeta {
        started: Arc<tokio::sync::Notify>,
    }
    impl UpdateTransport for HangingMeta {
        fn round_trip<'a>(&'a self, _req: UpdateRequest) -> RoundTripFuture<'a> {
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                started.notify_one();
                tokio::time::sleep(Duration::from_secs(30)).await;
                Err(Error::Http("unreachable".into()))
            })
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let engine = Arc::new(
        UpdaterEngine::new(UpdaterConfig {
            repo: "o/r".into(),
            api_base: "http://127.0.0.1:9999".into(),
            current_version: "0.5.0".into(),
            ..Default::default()
        })
        .with_transport(Arc::new(HangingMeta {
            started: Arc::clone(&started),
        })),
    );

    let eng1 = Arc::clone(&engine);
    let task = tokio::spawn(async move {
        eng1.download_and_apply(&UpdateInfo::default(), |_| {})
            .await
    });
    started.notified().await;

    // Duplicate update rejected while first is in flight.
    let dup = engine
        .download_and_apply(&UpdateInfo::default(), |_| {})
        .await
        .expect_err("duplicate accepted");
    assert!(dup.to_string().contains("already"), "got: {dup}");

    assert!(engine.cancel_update());
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("did not cancel promptly")
        .unwrap()
        .expect_err("cancelled update succeeded");
    assert!(err.is_cancelled());
    assert!(!engine.cancel_update(), "idle cancellation accepted");
}

#[test]
fn url_host_normalization_and_dot_validation() {
    assert_eq!(normalized_update_host("GITHUB.COM."), "github.com");
    assert_eq!(normalized_update_host("GITHUB.COM.."), "github.com.");
    assert!(is_permitted_update_host("github.com."));
    assert!(is_permitted_update_host("api.github.com."));
    assert!(!is_permitted_update_host("github.com.."));
    assert!(!is_permitted_update_host(".github.com"));
    assert!(!is_permitted_update_host("api..github.com"));
    assert!(!is_permitted_update_host("."));
    assert!(!is_permitted_update_host(".."));

    let policy = UpdateUrlPolicy::production();
    for bad in [
        "https://github.com../owner/repo",
        "https://.github.com/owner/repo",
        "https://api..github.com/owner/repo",
    ] {
        assert!(
            policy.parse_url(bad).is_err(),
            "malformed dot host was accepted: {bad}"
        );
    }
}

#[tokio::test]
async fn redirect_rejects_raw_userinfo_in_scheme_and_scheme_relative_locations() {
    for loc in [
        "https://@github.com/o/r/asset.exe",
        "https:////@github.com/o/r/asset.exe",
        "https://user:pass@github.com/o/r/asset.exe",
        "//@github.com/o/r/asset.exe",
        "////@github.com/o/r/asset.exe",
        "//user@github.com/o/r/asset.exe",
    ] {
        let transport = Arc::new(RedirectMockTransport {
            target: loc.to_owned(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let client =
            UpdateHttpClient::with_transport(UpdateUrlPolicy::production(), transport.clone());
        let err = client
            .get(
                "https://github.com/o/r/releases/download/v1/app.exe",
                None,
                None,
                &CancelToken::new(),
            )
            .await
            .expect_err(&format!("redirect with raw userinfo accepted: {loc}"));
        assert!(matches!(err, Error::UrlPolicy(_)), "got: {err}");
        assert_eq!(
            transport.seen.lock().unwrap().len(),
            1,
            "redirect contacted destination for {loc}"
        );
    }
}

#[tokio::test]
async fn ipv6_loopback_url_dials_and_sends_bracketed_host_header() {
    let Ok(listener) = TcpListener::bind("[::1]:0").await else {
        // Host without IPv6 loopback enabled.
        return;
    };
    let addr = listener.local_addr().unwrap();
    let expected_host = format!("[::1]:{}", addr.port());
    let seen_host = Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_host_srv = Arc::clone(&seen_host);

    let srv = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: http::Request<Incoming>| {
                let seen_host_srv = Arc::clone(&seen_host_srv);
                async move {
                    *seen_host_srv.lock().unwrap() = req
                        .headers()
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    let json = format!(
                        r#"{{"tag_name":"v2.0.0","assets":[
                            {{"name":"{CLIENT_ASSET_NAME}","browser_download_url":"https://github.com/o/r/a.exe","size":10}},
                            {{"name":"{CHECKSUMS_NAME}","browser_download_url":"https://github.com/o/r/checksums.txt"}},
                            {{"name":"{CHECKSUMS_SIGNATURE_NAME}","browser_download_url":"https://github.com/o/r/checksums.txt.sig"}}
                        ]}}"#
                    );
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Full::new(Bytes::from(json)))
                            .unwrap(),
                    )
                }
            });
            let _ = server_http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let base = format!("http://[::1]:{}", addr.port());
    let engine = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: base,
        current_version: "1.0.0".into(),
        ..Default::default()
    });
    let info = engine
        .check_for_update(&CancelToken::new())
        .await
        .expect("IPv6 loopback check_for_update");
    assert!(info.available);
    assert_eq!(
        seen_host.lock().unwrap().as_deref(),
        Some(expected_host.as_str())
    );
    srv.abort();
}

#[tokio::test]
async fn metadata_timeout_bounds_stalled_response_body_and_closes_socket_on_drop() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();

    let srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req = Vec::new();
            let mut chunk = [0u8; 512];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            // Send 200 OK headers with Content-Length: 1000, then stall the body.
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{\"tag_name\":")
                .await;
            // Wait for actual EOF or socket close error when metadata_timeout drops ResponseBody.
            let mut eof_buf = [0u8; 16];
            loop {
                match stream.read(&mut eof_buf).await {
                    Ok(0) | Err(_) => {
                        let _ = closed_tx.send(());
                        break;
                    }
                    Ok(_) => continue,
                }
            }
        }
    });

    let engine = UpdaterEngine::new(UpdaterConfig {
        repo: "o/r".into(),
        api_base: format!("http://{addr}"),
        current_version: "1.0.0".into(),
        metadata_timeout: Duration::from_millis(120),
        ..Default::default()
    });
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        engine.check_for_update(&CancelToken::new()),
    )
    .await
    .expect("metadata check hung past timeout")
    .expect_err("stalled metadata body must time out");
    assert!(
        err.to_string().contains("timed out"),
        "expected timeout error, got: {err}"
    );
    tokio::time::timeout(Duration::from_secs(1), closed_rx)
        .await
        .expect("socket was not closed promptly after ResponseBody drop")
        .expect("server observed close");
    srv.abort();
}
