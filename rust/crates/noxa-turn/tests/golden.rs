use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use noxa_turn::{
    ATTR_NONCE, ATTR_REALM, ATTR_USERNAME, AUTHORIZATION_LEASE, CREDENTIAL_LIFETIME, Error,
    Generator, METHOD_ALLOCATE_REQUEST, Manager, PortRangeConfig, StunMessage, credentials,
    credentials_at_unix, destination_policy, generate_auth_key, parse_proxy_header_bytes,
    verify_credentials, verify_message_integrity,
};

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length: {s}");
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).expect("hex lo") as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_decode_str(s: &str) -> String {
    String::from_utf8(hex_decode(s)).expect("valid utf8")
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/turn/golden.txt");

    let check_public = destination_policy(
        &["10.1.2.3:9999".to_owned(), "9.9.9.9:1234".to_owned()],
        true,
        &[IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))],
    );
    let check_private_only = destination_policy(
        &["10.1.2.3:9999".to_owned()],
        false,
        &[IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))],
    );

    let mgr = Manager::new("test", 16, 1 << 20);
    let mut issued_lease = None;

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => match fields[1] {
                "CredentialLifetimeSecs" => format!(
                    "const\tCredentialLifetimeSecs\t{}",
                    CREDENTIAL_LIFETIME.as_secs()
                ),
                "AuthorizationLeaseSecs" => format!(
                    "const\tAuthorizationLeaseSecs\t{}",
                    AUTHORIZATION_LEASE.as_secs()
                ),
                other => panic!("line {}: unknown const {other}", idx + 1),
            },
            "sentinel" => match fields[1] {
                "ErrDenied" => format!("sentinel\tErrDenied\t{}", Error::Denied),
                other => panic!("line {}: unknown sentinel {other}", idx + 1),
            },
            "cred" => {
                let secret = hex_decode_str(fields[1]);
                let label = hex_decode_str(fields[2]);
                let ttl_sec: u64 = fields[3].parse().unwrap();
                let now_sec: u64 = fields[4].parse().unwrap();
                let (u, c) = credentials(
                    &secret,
                    &label,
                    Duration::from_secs(ttl_sec),
                    UNIX_EPOCH + Duration::from_secs(now_sec),
                );
                assert!(verify_credentials(
                    &secret,
                    &u,
                    &c,
                    (now_sec + ttl_sec) as i64
                ));
                assert!(!verify_credentials(
                    &secret,
                    &u,
                    &c,
                    (now_sec + ttl_sec + 1) as i64
                ));
                format!(
                    "cred\t{}\t{}\t{ttl_sec}\t{now_sec}\t{u}\t{c}",
                    fields[1], fields[2]
                )
            }
            "auth_key" => {
                let user = hex_decode_str(fields[1]);
                let realm = hex_decode_str(fields[2]);
                let pass = hex_decode_str(fields[3]);
                let key = generate_auth_key(&user, &realm, &pass);
                format!(
                    "auth_key\t{}\t{}\t{}\t{}",
                    fields[1],
                    fields[2],
                    fields[3],
                    hex_encode(&key)
                )
            }
            "dest_policy" => {
                let addr: SocketAddr = fields[1].parse().unwrap();
                format!(
                    "dest_policy\t{}\t{}\t{}",
                    fields[1],
                    check_public(addr),
                    check_private_only(addr)
                )
            }
            "gen_validate" => {
                let min_p: u16 = fields[2].parse().unwrap();
                let max_p: u16 = fields[3].parse().unwrap();
                let generator = Generator {
                    traffic: None,
                    manager: Arc::clone(&mgr),
                    port_range: PortRangeConfig {
                        relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        min_port: min_p,
                        max_port: max_p,
                    },
                    allowed_peer: Arc::clone(&check_private_only),
                };
                format!(
                    "gen_validate\t{}\t{min_p}\t{max_p}\t{}",
                    fields[1],
                    generator.validate().is_ok()
                )
            }
            "mgr" => match fields[1] {
                "issue_unauth" => {
                    mgr.register("s1", "acct1");
                    let denied = matches!(mgr.issue("s1"), Err(Error::Denied));
                    format!("mgr\tissue_unauth\t{denied}")
                }
                "idempotent" => {
                    mgr.authorize("s1", true);
                    let l1 = mgr.issue("s1").unwrap();
                    let l2 = mgr.issue("s1").unwrap();
                    let eq = l1 == l2;
                    let generation = l1.generation;
                    issued_lease = Some(l1);
                    format!("mgr\tidempotent\t{eq}\t{generation}")
                }
                "lifetime_ms" => {
                    let l = issued_lease.as_ref().unwrap();
                    format!("mgr\tlifetime_ms\t{}", l.expires_at - l.issued_at)
                }
                "auth" => {
                    let l = issued_lease.as_ref().unwrap();
                    let ok_valid = mgr.authenticate(&l.username, "test").is_some();
                    let ok_bad = mgr.authenticate(&l.username, "other").is_some();
                    format!("mgr\tauth\t{ok_valid}\t{ok_bad}")
                }
                "revoke" => {
                    let l = issued_lease.as_ref().unwrap();
                    let r1 = mgr.revoke("s1");
                    let r2 = mgr.revoke("s1");
                    mgr.authorize("s1", true);
                    let ok_after = mgr.authenticate(&l.username, "test").is_some();
                    let err_after = matches!(mgr.issue("s1"), Err(Error::Denied));
                    format!("mgr\trevoke\t{r1}\t{r2}\t{ok_after}\t{err_after}")
                }
                other => panic!("line {}: unknown mgr {other}", idx + 1),
            },
            other => panic!("line {}: unknown kind {other}", idx + 1),
        };
        assert_eq!(got, line, "line {}", idx + 1);
        count += 1;
    }

    mgr.close();

    // Verify Go-generated PROXY v1/v2 binary headers and pion/stun signed Allocate message.
    if let Some(in_dir) = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from) {
        let p1 = in_dir.join("proxy_v1.bin");
        if p1.exists() {
            let b1 = fs::read(&p1).unwrap();
            let (h1, consumed1) = parse_proxy_header_bytes(&b1).expect("parse Go PROXY v1");
            assert_eq!(consumed1, b1.len());
            assert_eq!(h1.version, 1);
            assert_eq!(h1.source, "192.0.2.7:54321".parse::<SocketAddr>().unwrap());

            let b2 = fs::read(in_dir.join("proxy_v2.bin")).unwrap();
            let (h2, consumed2) = parse_proxy_header_bytes(&b2).expect("parse Go PROXY v2");
            assert_eq!(consumed2, b2.len());
            assert_eq!(h2.version, 2);
            assert_eq!(h2.source, "192.0.2.7:54321".parse::<SocketAddr>().unwrap());

            let b2v6 = fs::read(in_dir.join("proxy_v2_v6.bin")).unwrap();
            let (h2v6, consumed6) =
                parse_proxy_header_bytes(&b2v6).expect("parse Go PROXY v2 IPv6");
            assert_eq!(consumed6, b2v6.len());
            assert_eq!(h2v6.version, 2);
            assert_eq!(
                h2v6.source,
                "[2001:db8::42]:60000".parse::<SocketAddr>().unwrap()
            );

            let stun_raw = fs::read(in_dir.join("go_stun_signed.bin")).unwrap();
            let key = generate_auth_key("go-user", "noxa", "go-pass");
            assert!(
                verify_message_integrity(&stun_raw, &key),
                "Rust verify_message_integrity rejected Go pion/stun packet"
            );
            let bad_key = generate_auth_key("go-user", "noxa", "wrong-pass");
            assert!(!verify_message_integrity(&stun_raw, &bad_key));
        }
    }

    // Export Rust-minted TURN credentials and Rust-signed STUN Allocate packet for Go -verify.
    if let Some(out_dir) = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from) {
        let mut creds_out = String::new();
        for &(secret, label, expiry) in &[
            ("rust-secret-1", "alice", 1_750_000_000i64),
            ("s3cr3t", "user1", 1_704_070_800i64),
            ("k", "uid:with:colons", 1_800_000_000i64),
        ] {
            let (u, c) = credentials_at_unix(secret, label, expiry);
            use std::fmt::Write as _;
            let _ = writeln!(
                creds_out,
                "{}\t{}\t{expiry}\t{u}\t{c}",
                hex_encode(secret.as_bytes()),
                hex_encode(label.as_bytes()),
            );
        }
        fs::write(out_dir.join("turn_creds.txt"), creds_out).expect("write turn_creds.txt");

        let mut msg = StunMessage::new(
            METHOD_ALLOCATE_REQUEST,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
        );
        msg.push_attr(ATTR_USERNAME, b"rust-user".to_vec());
        msg.push_attr(ATTR_REALM, b"noxa".to_vec());
        msg.push_attr(ATTR_NONCE, b"rust-nonce-456".to_vec());
        let key = generate_auth_key("rust-user", "noxa", "rust-pass");
        let signed = msg.encode_signed(Some(&key), true).unwrap();
        fs::write(out_dir.join("rust_stun_signed.bin"), signed)
            .expect("write rust_stun_signed.bin");
    }

    println!("golden turn: {count} lines");
}
