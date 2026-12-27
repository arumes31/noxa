//! Repeats every line of `rust/golden/health/golden.txt`, which the Go
//! original printed (see `rust/golden/health/gen.go` for the format).

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::HeaderName;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use ipnet::IpNet;
use noxa_health::{
    PeerInfo, Server, direct_loopback, handler_fn, peer_info, require_secure_credentials,
    schema_version_handler, set_peer_info,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/health/golden.txt"
);

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex {text}");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn unhex_str(text: &str) -> String {
    String::from_utf8(unhex(text)).expect("utf8")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hdr_str(res: &Response<Bytes>, name: &str) -> String {
    res.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

fn make_req(
    method: &str,
    path: &str,
    remote: &str,
    is_tls: bool,
    encoded_headers: &str,
) -> Request<Bytes> {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("method"))
        .uri(path)
        .body(Bytes::new())
        .expect("req");
    set_peer_info(
        &mut req,
        PeerInfo {
            remote_addr: remote.to_owned(),
            is_tls,
        },
    );
    if encoded_headers != "-" {
        for pair in encoded_headers.split(',') {
            let (name, val_hex) = pair.split_once('=').expect("header pair");
            let val = unhex(val_hex);
            req.headers_mut().append(
                HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()).expect("hdr name"),
                HeaderValue::from_bytes(&val).expect("hdr val"),
            );
        }
    }
    req
}

#[tokio::test]
async fn every_line_of_the_golden_file() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let srv_healthz = Server::new("127.0.0.1:0", None);
    srv_healthz.set_version("<version>");
    let healthz_handler = srv_healthz.handler();

    let routed = Server::new("127.0.0.1:0", None);
    let ok_204 = handler_fn(|_| async {
        let mut r = Response::new(Bytes::new());
        *r.status_mut() = StatusCode::NO_CONTENT;
        r
    });
    routed.handle_local_get("/metrics", ok_204.clone());
    routed.handle_get("/open", ok_204.clone());
    routed.handle("/any", ok_204);
    let routed_handler = routed.handler();

    let mut read = 0usize;
    for (at, line) in text.lines().enumerate() {
        let line_no = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("separator");
        let fields: Vec<&str> = call.split('\t').collect();
        let got = match fields[..] {
            ["direct_loopback", remote_hex, headers] => {
                let req = make_req("GET", "/healthz", &unhex_str(remote_hex), false, headers);
                direct_loopback(&req).to_string()
            }
            ["healthz", method, remote_hex, headers] => {
                let req = make_req(method, "/healthz", &unhex_str(remote_hex), false, headers);
                let res = healthz_handler(req).await;
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    res.status().as_u16(),
                    hdr_str(&res, "content-type"),
                    hdr_str(&res, "cache-control"),
                    hdr_str(&res, "x-content-type-options"),
                    hdr_str(&res, "allow"),
                    hex(res.body()),
                )
            }
            ["readyz", probe_kind, method, remote_hex] => {
                let probe: Option<noxa_health::ReadyProbe> = match probe_kind {
                    "nil" => None,
                    "ok" => Some(Arc::new(|| Box::pin(async { Ok(()) }))),
                    "fail" => Some(Arc::new(|| {
                        Box::pin(async { Err("database unreachable".to_owned()) })
                    })),
                    other => panic!("line {line_no}: unknown probe {other}"),
                };
                let srv = Server::new("127.0.0.1:0", probe);
                let req = make_req(method, "/readyz", &unhex_str(remote_hex), false, "-");
                let res = srv.handler()(req).await;
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    res.status().as_u16(),
                    hdr_str(&res, "content-type"),
                    hdr_str(&res, "cache-control"),
                    hdr_str(&res, "x-content-type-options"),
                    hdr_str(&res, "allow"),
                    hex(res.body()),
                )
            }
            ["schema", probe_hex, method, remote_hex, headers] => {
                let probe_spec = unhex_str(probe_hex);
                let probe: Option<noxa_health::SchemaProbe> = match probe_spec.as_str() {
                    "nil" => None,
                    "fail" => Some(Arc::new(|| {
                        Box::pin(async { Err("postgres password=top-secret".to_owned()) })
                    })),
                    s if s.starts_with("ok:") => {
                        let v = s.strip_prefix("ok:").unwrap().to_owned();
                        Some(Arc::new(move || {
                            let v = v.clone();
                            Box::pin(async move { Ok(v) })
                        }))
                    }
                    other => panic!("line {line_no}: unknown schema probe {other}"),
                };
                let handler = schema_version_handler(probe);
                let req = make_req(
                    method,
                    "/api/v1/schema/version",
                    &unhex_str(remote_hex),
                    false,
                    headers,
                );
                let res = handler(req).await;
                format!(
                    "{}\t{}\t{}\t{}\t{}",
                    res.status().as_u16(),
                    hdr_str(&res, "content-type"),
                    hdr_str(&res, "x-content-type-options"),
                    hdr_str(&res, "allow"),
                    hex(res.body()),
                )
            }
            ["route", path, method, remote_hex, headers] => {
                let req = make_req(method, path, &unhex_str(remote_hex), false, headers);
                let res = routed_handler(req).await;
                format!(
                    "{}\t{}\t{}\t{}\t{}",
                    res.status().as_u16(),
                    hdr_str(&res, "cache-control"),
                    hdr_str(&res, "x-content-type-options"),
                    hdr_str(&res, "allow"),
                    hex(res.body()),
                )
            }
            ["secure", trusted_str, remote_hex, is_tls_str, headers] => {
                let trusted: Vec<IpNet> = if trusted_str == "-" {
                    Vec::new()
                } else {
                    trusted_str
                        .split(',')
                        .map(|s| s.parse::<IpNet>().expect("prefix"))
                        .collect()
                };
                let is_tls: bool = is_tls_str.parse().expect("bool");
                let seen = Arc::new(Mutex::new(String::new()));
                let seen_h = seen.clone();
                let handler = require_secure_credentials(
                    handler_fn(move |req| {
                        let seen_h = seen_h.clone();
                        async move {
                            *seen_h.lock().unwrap() = peer_info(&req).remote_addr;
                            let mut r = Response::new(Bytes::new());
                            *r.status_mut() = StatusCode::NO_CONTENT;
                            r
                        }
                    }),
                    trusted,
                );
                let req = make_req("GET", "/events", &unhex_str(remote_hex), is_tls, headers);
                let res = handler(req).await;
                let seen_remote = seen.lock().unwrap().clone();
                format!(
                    "{}\t{}\t{}\t{}\t{}",
                    res.status().as_u16(),
                    hdr_str(&res, "cache-control"),
                    hdr_str(&res, "content-type"),
                    hex(res.body()),
                    hex(seen_remote.as_bytes()),
                )
            }
            _ => panic!("line {line_no}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_no}: {call}");
        read += 1;
    }

    let lines = text.bytes().filter(|&b| b == b'\n').count();
    assert_eq!(read, lines);
    println!("golden health: {read} lines");
}
