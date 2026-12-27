//! Repeats every line of `rust/golden/webpush/golden.txt`, which the Go
//! original printed (see `rust/golden/webpush/gen.go` for the format).
//!
//! Bidirectional crypto verification:
//! - When `NOXA_GOLDEN_IN` is set, Rust decrypts Go's RFC 8291 ciphertexts,
//!   loads Go's VAPID PEM key, verifies Go's VAPID JWTs, and checks Go's
//!   invalid-key fixtures.
//! - When `NOXA_GOLDEN_OUT` is set, Rust writes its own RFC 8291 ciphertexts,
//!   fresh VAPID PEM key (`0600`), and VAPID JWTs for `gen.go -verify` to
//!   decrypt and verify in Go.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::agreement::{ECDH_P256, PrivateKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Request, StatusCode};
use noxa_webpush::{
    Error, HttpResponse, HttpTransport, MAX_PAYLOAD, Message, Sender, StatusError, Subscription,
    TransportFuture, Urgency, Vapid, decrypt_with_raw_key, encrypt, load_or_create_vapid,
    parse_retry_after,
};
use time::OffsetDateTime;

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/webpush/golden.txt"
);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "noxa-webpush-golden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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

fn payload_for(spec: &str) -> Vec<u8> {
    if spec == "empty" {
        return Vec::new();
    }
    if let Some(hex_body) = spec.strip_prefix("hex:") {
        return unhex(hex_body);
    }
    if let Some(rest) = spec.strip_prefix("repeat:") {
        let (byte_hex, count_str) = rest.split_once(':').expect("repeat spec");
        let byte = u8::from_str_radix(byte_hex, 16).expect("byte");
        let count: usize = count_str.parse().expect("count");
        return vec![byte; count];
    }
    panic!("unknown payload spec: {spec}");
}

fn key_for(kind: &str, valid_pub: &[u8]) -> Vec<u8> {
    match kind {
        "valid" => valid_pub.to_vec(),
        "empty" => Vec::new(),
        "short" => vec![4, 1, 2],
        "compressed" => {
            let mut out = vec![0x02];
            out.extend_from_slice(&valid_pub[1..33]);
            out
        }
        "off-curve" => {
            let mut out = vec![0u8; 65];
            out[0] = 0x04;
            out[32] = 1;
            out[64] = 1;
            out
        }
        "coord-ge-p" => {
            let mut out = vec![0xffu8; 65];
            out[0] = 0x04;
            out
        }
        "zeros" => vec![0u8; 65],
        other => panic!("unknown key kind: {other}"),
    }
}

struct MockTransport {
    status: StatusCode,
    retry_after: String,
    captured: Arc<Mutex<HeaderMap>>,
}

impl HttpTransport for MockTransport {
    fn send(&self, req: Request<Bytes>) -> TransportFuture<'_> {
        *self.captured.lock().unwrap() = req.headers().clone();
        let status = self.status;
        let retry_after = self.retry_after.clone();
        Box::pin(async move {
            let mut headers = HeaderMap::new();
            if !retry_after.is_empty() {
                headers.insert(
                    "retry-after",
                    HeaderValue::from_str(&retry_after).expect("retry-after"),
                );
            }
            Ok(HttpResponse {
                status,
                headers,
                body: Bytes::new(),
            })
        })
    }
}

fn parse_rfc3339_utc(s: &str) -> OffsetDateTime {
    // Format: YYYY-MM-DDTHH:MM:SSZ
    let y: i32 = s[0..4].parse().unwrap();
    let m: u8 = s[5..7].parse().unwrap();
    let d: u8 = s[8..10].parse().unwrap();
    let hh: u8 = s[11..13].parse().unwrap();
    let mm: u8 = s[14..16].parse().unwrap();
    let ss: u8 = s[17..19].parse().unwrap();
    let date = time::Date::from_calendar_date(y, time::Month::try_from(m).unwrap(), d).unwrap();
    let t = time::Time::from_hms(hh, mm, ss).unwrap();
    time::PrimitiveDateTime::new(date, t).assume_utc()
}

#[tokio::test]
async fn every_line_of_the_golden_file() {
    let text = fs::read_to_string(GOLDEN).expect("golden file");
    let input = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from);
    let output = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    assert!(
        output.is_none() || input.is_some(),
        "NOXA_GOLDEN_OUT without NOXA_GOLDEN_IN: Go's fixture files are missing"
    );

    let scratch = Scratch::new();

    // Generate Rust's own UA keypair + auth (written to NOXA_GOLDEN_OUT for Go -verify).
    let rng = SystemRandom::new();
    let mut rust_ua_raw = [0u8; 32];
    let rust_ua_priv = loop {
        rng.fill(&mut rust_ua_raw).expect("rng");
        if let Ok(k) = PrivateKey::from_private_key(&ECDH_P256, &rust_ua_raw) {
            break k;
        }
    };
    let rust_ua_pub = rust_ua_priv
        .compute_public_key()
        .expect("pub")
        .as_ref()
        .to_vec();
    let mut rust_auth = [0u8; 16];
    rng.fill(&mut rust_auth).expect("auth");

    // Create Rust's own VAPID keypair (written to NOXA_GOLDEN_OUT for Go -verify).
    let out_dir = output.as_ref().unwrap_or(&scratch.0);
    fs::write(out_dir.join("ua.key"), rust_ua_raw).expect("write ua.key");
    fs::write(out_dir.join("auth.bin"), rust_auth).expect("write auth.bin");
    let rust_vapid_path = out_dir.join("vapid.pem");
    let rust_vapid = Arc::new(
        load_or_create_vapid(&rust_vapid_path, "mailto:ops@example.com").expect("create vapid"),
    );
    fs::write(
        out_dir.join("vapid.pub"),
        format!("{}\n", rust_vapid.public_key()),
    )
    .expect("write vapid.pub");

    // If NOXA_GOLDEN_IN is present, load Go's UA keypair and Go's VAPID keypair.
    let go_fixtures = input.as_ref().map(|in_dir| {
        let go_ua_raw = fs::read(in_dir.join("ua.key")).expect("go ua.key");
        let go_ua_pub = fs::read(in_dir.join("ua.pub")).expect("go ua.pub");
        let go_auth = fs::read(in_dir.join("auth.bin")).expect("go auth.bin");
        let go_vapid = load_or_create_vapid(&in_dir.join("vapid.pem"), "mailto:ops@example.com")
            .expect("load go vapid.pem");
        let go_vapid_pub = fs::read_to_string(in_dir.join("vapid.pub"))
            .expect("go vapid.pub")
            .trim()
            .to_owned();
        assert_eq!(
            go_vapid.public_key(),
            go_vapid_pub,
            "Rust public_key() mismatch on Go's vapid.pem"
        );
        (in_dir.clone(), go_ua_raw, go_ua_pub, go_auth, go_vapid)
    });

    let mut read = 0usize;
    let mut left_out = 0usize;

    for (at, line) in text.lines().enumerate() {
        let line_no = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("separator");
        let fields: Vec<&str> = call.split('\t').collect();
        match fields[..] {
            ["const", "max_payload"] => {
                assert_eq!(MAX_PAYLOAD.to_string(), want, "line {line_no}");
            }
            ["const", "err_gone"] => {
                assert_eq!(Error::Gone.to_string(), want, "line {line_no}");
            }
            ["const", "urgency_normal"] => {
                assert_eq!(Urgency::Normal.as_str(), want, "line {line_no}");
            }
            ["const", "urgency_high"] => {
                assert_eq!(Urgency::High.as_str(), want, "line {line_no}");
            }
            ["status_error", status_str] => {
                let status: u16 = status_str.parse().expect("status");
                let se = StatusError {
                    status,
                    retry_after: Duration::ZERO,
                };
                let got = format!("{}\t{se}", se.retryable());
                assert_eq!(got, want, "line {line_no}");
            }
            ["retry_after", now_str, raw_hex] => {
                let now = parse_rfc3339_utc(now_str);
                let raw = unhex_str(raw_hex);
                let got = parse_retry_after(&raw, now).as_nanos().to_string();
                assert_eq!(got, want, "line {line_no}: {raw:?}");
            }
            ["validate", ep_hex, key_kind, auth_len_str] => {
                let auth_len: usize = auth_len_str.parse().expect("auth_len");
                let sub = Subscription {
                    endpoint: unhex_str(ep_hex),
                    p256dh: key_for(key_kind, &rust_ua_pub),
                    auth: vec![0u8; auth_len],
                };
                let got = match sub.validate() {
                    Ok(()) => "ok".to_owned(),
                    Err(e) => format!("error\t{e}"),
                };
                assert_eq!(got, want, "line {line_no}");
            }
            ["encrypt_err", payload_len_str, key_kind, auth_len_str] => {
                let payload_len: usize = payload_len_str.parse().expect("payload_len");
                let auth_len: usize = auth_len_str.parse().expect("auth_len");
                let sub = Subscription {
                    endpoint: "https://push.example/x".into(),
                    p256dh: key_for(key_kind, &rust_ua_pub),
                    auth: vec![0u8; auth_len],
                };
                let err = encrypt(&sub, &vec![0u8; payload_len]).expect_err("expected error");
                assert_eq!(err.to_string(), want, "line {line_no}");
            }
            ["encrypt", case_id, payload_spec] => {
                let plain = payload_for(payload_spec);
                let sub = Subscription {
                    endpoint: "https://push.example/x".into(),
                    p256dh: rust_ua_pub.clone(),
                    auth: rust_auth.to_vec(),
                };
                let body = encrypt(&sub, &plain).expect("encrypt");
                let got = format!("ok\t{}", body.len());
                assert_eq!(got, want, "line {line_no}");

                // Self round-trip
                let dec = decrypt_with_raw_key(&rust_ua_raw, &rust_ua_pub, &rust_auth, &body)
                    .expect("rust self-decrypt");
                assert_eq!(dec, plain, "line {line_no}: self decrypt");

                // Write Rust ciphertext for Go -verify
                fs::write(out_dir.join(format!("encrypt-{case_id}.bin")), &body)
                    .expect("write rust ciphertext");

                // Decrypt Go's ciphertext from NOXA_GOLDEN_IN
                if let Some((ref in_dir, ref go_ua_raw, ref go_ua_pub, ref go_auth, _)) =
                    go_fixtures
                {
                    let go_body = fs::read(in_dir.join(format!("encrypt-{case_id}.bin")))
                        .expect("go ciphertext");
                    let go_plain = decrypt_with_raw_key(go_ua_raw, go_ua_pub, go_auth, &go_body)
                        .expect("rust decrypt of go ciphertext");
                    assert_eq!(go_plain, plain, "line {line_no}: go->rust decrypt");
                } else {
                    left_out += 1;
                    continue;
                }
            }
            ["vapid_err", case_id, subj_hex] => {
                let subject = unhex_str(subj_hex);
                let (want_mode, want_text) = want.split_once('\t').expect("vapid_err want");
                let path = match case_id {
                    "empty-subject" | "blank-subject" => scratch.0.join("unused.pem"),
                    other => {
                        let Some((ref in_dir, _, _, _, _)) = go_fixtures else {
                            left_out += 1;
                            continue;
                        };
                        in_dir.join("vapid-err").join(format!("{other}.pem"))
                    }
                };
                let err = load_or_create_vapid(&path, &subject)
                    .expect_err("expected vapid error")
                    .to_string()
                    .replace(&path.to_string_lossy().into_owned(), "<path>");
                match want_mode {
                    "exact" => assert_eq!(err, want_text, "line {line_no}"),
                    "prefix" => assert!(
                        err.starts_with(want_text),
                        "line {line_no}: {err:?} does not start with {want_text:?}"
                    ),
                    other => panic!("line {line_no}: unknown mode {other}"),
                }
            }
            ["vapid_token", case_id, ep_hex, now_sec_str] => {
                let endpoint = unhex_str(ep_hex);
                let now_sec: i64 = now_sec_str.parse().expect("now_sec");
                let now = OffsetDateTime::from_unix_timestamp(now_sec).expect("ts");
                let token = rust_vapid.token(&endpoint, now).expect("token");
                assert!(
                    Vapid::verify_token(&token, rust_vapid.public_key_bytes()),
                    "line {line_no}: self verify"
                );
                let parts: Vec<&str> = token.split('.').collect();
                assert_eq!(parts.len(), 3);
                let hdr_json =
                    String::from_utf8(URL_SAFE_NO_PAD.decode(parts[0]).expect("hdr")).unwrap();
                let claims_json =
                    String::from_utf8(URL_SAFE_NO_PAD.decode(parts[1]).expect("claims")).unwrap();
                assert_eq!(
                    format!("ok\t{hdr_json}\t{claims_json}"),
                    want,
                    "line {line_no}"
                );

                // Write Rust JWT for Go -verify
                fs::write(
                    out_dir.join(format!("jwt-{case_id}.txt")),
                    format!("{token}\n"),
                )
                .expect("write rust jwt");

                // Verify Go's JWT from NOXA_GOLDEN_IN using Rust
                if let Some((ref in_dir, _, _, _, ref go_vapid)) = go_fixtures {
                    let go_tok = fs::read_to_string(in_dir.join(format!("jwt-{case_id}.txt")))
                        .expect("go jwt")
                        .trim()
                        .to_owned();
                    assert!(
                        Vapid::verify_token(&go_tok, go_vapid.public_key_bytes()),
                        "line {line_no}: rust failed to verify Go JWT"
                    );
                } else {
                    left_out += 1;
                    continue;
                }
            }
            ["send", status_str, ra_hex, urgency_str, topic, ttl_str] => {
                let status = StatusCode::from_u16(status_str.parse().unwrap()).unwrap();
                let retry_after = unhex_str(ra_hex);
                let urgency = match urgency_str {
                    "" => None,
                    "normal" => Some(Urgency::Normal),
                    "high" => Some(Urgency::High),
                    other => panic!("unknown urgency {other}"),
                };
                let ttl_sec: i64 = ttl_str.parse().unwrap();
                let ttl = if ttl_sec <= 0 {
                    Duration::ZERO
                } else {
                    Duration::from_secs(ttl_sec as u64)
                };
                let captured = Arc::new(Mutex::new(HeaderMap::new()));
                let transport = Arc::new(MockTransport {
                    status,
                    retry_after,
                    captured: captured.clone(),
                });
                let fixed_now = parse_rfc3339_utc("2026-11-06T12:00:00Z");
                let sender = Sender {
                    vapid: rust_vapid.clone(),
                    client: Some(transport),
                    now: Some(Arc::new(move || fixed_now)),
                };
                let sub = Subscription {
                    endpoint: "https://push.example/send".into(),
                    p256dh: rust_ua_pub.clone(),
                    auth: rust_auth.to_vec(),
                };
                let msg = Message {
                    payload: b"hello".to_vec(),
                    ttl,
                    urgency,
                    topic: topic.to_owned(),
                };
                let res = sender.send(&sub, &msg).await;
                let hdrs = captured.lock().unwrap();
                let get_h = |name: &str| {
                    hdrs.get(name)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned()
                };
                let outcome = match res {
                    Ok(()) => "ok".to_owned(),
                    Err(Error::Gone) => "gone".to_owned(),
                    Err(Error::Status(se)) => format!(
                        "status\t{}\t{}\t{}",
                        se.status,
                        se.retry_after.as_nanos(),
                        se.retryable()
                    ),
                    Err(other) => panic!("line {line_no}: unexpected send error {other}"),
                };
                let got = format!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    get_h("content-type"),
                    get_h("content-encoding"),
                    get_h("ttl"),
                    get_h("urgency"),
                    get_h("topic"),
                    outcome
                );
                assert_eq!(got, want, "line {line_no}");
            }
            _ => panic!("line {line_no}: not a line this test knows"),
        }
        read += 1;
    }

    let lines = text.bytes().filter(|&b| b == b'\n').count();
    assert_eq!(read + left_out, lines);
    if left_out == 0 {
        println!("golden webpush: {read} lines");
    } else {
        println!(
            "golden webpush: {read} of {lines} lines; the others need NOXA_GOLDEN_IN (rust/tools/golden.sh)"
        );
    }
}
