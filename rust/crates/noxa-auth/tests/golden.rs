use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::SigningKey;
use noxa_auth::{
    DEFAULT_LOGIN_FAILURE_LOCKOUT, DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF,
    DEFAULT_LOGIN_FAILURE_MAX_ENTRIES, DEFAULT_LOGIN_FAILURE_MAX_FAILURES,
    DEFAULT_LOGIN_FAILURE_TTL, Error, INTEGRATION_SCOPES, LOGIN_CHALLENGE_DOMAIN,
    LOGIN_CHALLENGE_SIZE, LoginFailureLimiter, LoginFailureLimiterConfig, MAX_PASSWORD_BYTES,
    ReserveOutcome, SCOPE_AUDIT_READ, SCOPE_CHANNELS_MANAGE, SCOPE_COMPLAINTS,
    SCOPE_DEVICES_MANAGE, SCOPE_EVENTS_READ, SCOPE_MEMBERS_BAN, SCOPE_MEMBERS_KICK,
    SCOPE_MEMBERS_MOVE, SCOPE_MEMBERS_VOICE, SCOPE_MESSAGES_MANAGE, SCOPE_ROLES_MANAGE,
    SCOPE_ROLES_READ, SCOPE_SERVER_MANAGE, SCOPE_SERVER_READ, account_password_scope,
    canonical_public_key, generate_challenge, generate_identity_key_pair, hash_password, host_only,
    load_private_key, load_public_key, login_challenge_message, login_failure_scope,
    normalize_integration_scopes, sign_login_challenge, source_address_key,
    unique_id_from_public_key, verify_login_challenge, verify_password,
};
use noxa_gocompat_time::Time;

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

fn pem_block(kind: &str, raw: &[u8]) -> String {
    let enc = BASE64_STANDARD.encode(raw);
    let mut out = format!("-----BEGIN {kind}-----\n");
    for chunk in enc.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {kind}-----\n"));
    out
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/auth/golden.txt");

    // Precompute deterministic RFC 8032 keypair used in gen.go.
    let seed: [u8; 32] =
        hex_decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .try_into()
            .unwrap();
    let sk = SigningKey::from_bytes(&seed);
    let pub_raw = sk.verifying_key().to_bytes();
    let mut priv_raw = [0u8; 64];
    priv_raw[..32].copy_from_slice(&seed);
    priv_raw[32..].copy_from_slice(&pub_raw);
    let pub_pem = pem_block("PUBLIC KEY", &pub_raw);
    let priv_pem = pem_block("PRIVATE KEY", &priv_raw);
    let binding = "tls-sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut challenge = [0u8; 32];
    for (i, b) in challenge.iter_mut().enumerate() {
        *b = (i + 1) as u8;
    }
    let sig = sign_login_challenge(&priv_pem, binding, &challenge).unwrap();

    // Deterministic limiter matching gen.go.
    // 2026-08-21T12:00:00Z = Unix 1787313600
    let clock = Arc::new(Mutex::new(Time::from_unix(1_787_313_600, 0)));
    let clock_clone = Arc::clone(&clock);
    let lim = LoginFailureLimiter::new(LoginFailureLimiterConfig {
        max_failures: 2,
        lockout_duration: Duration::from_secs(60),
        failure_ttl: Duration::from_secs(30),
        max_entries: 2,
        max_concurrent_kdf: 1,
        now: Some(Arc::new(move || *clock_clone.lock().unwrap())),
    });
    let sc_a = login_failure_scope("tcp", "alice");
    let sc_b = login_failure_scope("tcp:192.0.2.1", "");
    let sc_c = login_failure_scope("tcp", "bob");
    let mut held_attempt = None;

    let valid_salt = BASE64_STANDARD.encode(b"0123456789abcdef");
    let valid_hash = BASE64_STANDARD.encode([0u8; 32]);

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => match fields[1] {
                "MaxPasswordBytes" => format!("const\tMaxPasswordBytes\t{MAX_PASSWORD_BYTES}"),
                "LoginChallengeSize" => {
                    format!("const\tLoginChallengeSize\t{LOGIN_CHALLENGE_SIZE}")
                }
                "LoginChallengeDomain" => format!(
                    "const\tLoginChallengeDomain\t{}",
                    hex_encode(LOGIN_CHALLENGE_DOMAIN.as_bytes())
                ),
                "DefaultLoginFailureMaxFailures" => format!(
                    "const\tDefaultLoginFailureMaxFailures\t{DEFAULT_LOGIN_FAILURE_MAX_FAILURES}"
                ),
                "DefaultLoginFailureLockoutSecs" => format!(
                    "const\tDefaultLoginFailureLockoutSecs\t{}",
                    DEFAULT_LOGIN_FAILURE_LOCKOUT.as_secs()
                ),
                "DefaultLoginFailureTTLSecs" => format!(
                    "const\tDefaultLoginFailureTTLSecs\t{}",
                    DEFAULT_LOGIN_FAILURE_TTL.as_secs()
                ),
                "DefaultLoginFailureMaxEntries" => format!(
                    "const\tDefaultLoginFailureMaxEntries\t{DEFAULT_LOGIN_FAILURE_MAX_ENTRIES}"
                ),
                "DefaultLoginFailureMaxConcurrentKDF" => format!(
                    "const\tDefaultLoginFailureMaxConcurrentKDF\t{DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF}"
                ),
                other => panic!("line {}: unknown const {other}", idx + 1),
            },
            "sentinel" => {
                let err = match fields[1] {
                    "ErrMalformedHash" => Error::MalformedHash(None),
                    "ErrPasswordTooLong" => Error::PasswordTooLong,
                    "ErrPasswordTooShort" => Error::PasswordTooShort,
                    "ErrUserExists" => Error::UserExists,
                    "ErrUserNotFound" => Error::UserNotFound,
                    "ErrPublicKeyInUse" => Error::PublicKeyInUse,
                    "ErrIntegrationDenied" => Error::IntegrationDenied,
                    "ErrIntegrationScopeInvalid" => Error::IntegrationScopeInvalid,
                    "ErrIntegrationNotFound" => Error::IntegrationNotFound,
                    "ErrUnsafeChallenge" => Error::UnsafeChallenge,
                    "ErrNoServerBinding" => Error::NoServerBinding,
                    other => panic!("line {}: unknown sentinel {other}", idx + 1),
                };
                format!("sentinel\t{}\t{err}", fields[1])
            }
            "scopes_all" => format!("scopes_all\t{}", INTEGRATION_SCOPES.join(",")),
            "norm_scopes" => {
                let input: Vec<&str> = match fields[1] {
                    "empty" => vec![],
                    "single" => vec![SCOPE_SERVER_READ],
                    "reordered" => vec![SCOPE_MESSAGES_MANAGE, SCOPE_SERVER_READ, SCOPE_AUDIT_READ],
                    "all_reversed" => vec![
                        SCOPE_MESSAGES_MANAGE,
                        SCOPE_EVENTS_READ,
                        SCOPE_COMPLAINTS,
                        SCOPE_AUDIT_READ,
                        SCOPE_DEVICES_MANAGE,
                        SCOPE_MEMBERS_BAN,
                        SCOPE_MEMBERS_KICK,
                        SCOPE_MEMBERS_MOVE,
                        SCOPE_MEMBERS_VOICE,
                        SCOPE_CHANNELS_MANAGE,
                        SCOPE_ROLES_MANAGE,
                        SCOPE_ROLES_READ,
                        SCOPE_SERVER_MANAGE,
                        SCOPE_SERVER_READ,
                    ],
                    "unknown" => vec!["server:*"],
                    "duplicate" => vec![SCOPE_SERVER_READ, SCOPE_SERVER_READ],
                    "empty_elem" => vec![""],
                    other => panic!("line {}: unknown norm_scopes {other}", idx + 1),
                };
                match normalize_integration_scopes(&input) {
                    Ok(v) => format!("norm_scopes\t{}\tok\t{}", fields[1], v.join(",")),
                    Err(e) => format!("norm_scopes\t{}\terr\t{e}", fields[1]),
                }
            }
            "host_only" => {
                let addr = hex_decode_str(fields[1]);
                let out = host_only(&addr);
                format!("host_only\t{}\t{}", fields[1], hex_encode(out.as_bytes()))
            }
            "source_key" => {
                let host = hex_decode_str(fields[1]);
                let out = source_address_key(&host);
                format!("source_key\t{}\t{}", fields[1], hex_encode(out.as_bytes()))
            }
            "login_scope" => {
                let src = hex_decode_str(fields[1]);
                let principal = hex_decode_str(fields[2]);
                let out = login_failure_scope(&src, &principal);
                format!("login_scope\t{}\t{}\t{out}", fields[1], fields[2])
            }
            "account_scope" => {
                let out = account_password_scope(fields[1]);
                format!("account_scope\t{}\t{out}", fields[1])
            }
            "identity_uid" => {
                let uid = unique_id_from_public_key(&pub_pem).unwrap();
                format!("identity_uid\t{}\t{uid}", fields[1])
            }
            "login_msg" => {
                let msg = login_challenge_message(binding, &challenge);
                format!(
                    "login_msg\t{}\t{}\t{}",
                    fields[1],
                    fields[2],
                    hex_encode(&msg)
                )
            }
            "login_sig" => {
                format!(
                    "login_sig\t{}\t{}\t{}",
                    fields[1],
                    fields[2],
                    hex_encode(&sig)
                )
            }
            "login_verify_ok" => format!(
                "login_verify_ok\t{}",
                verify_login_challenge(&pub_pem, binding, &challenge, &sig).is_ok()
            ),
            "login_verify_wrong_binding" => format!(
                "login_verify_wrong_binding\t{}",
                verify_login_challenge(&pub_pem, "origin:https://other", &challenge, &sig).is_ok()
            ),
            "login_verify_empty_binding" => format!(
                "login_verify_empty_binding\t{}",
                matches!(
                    verify_login_challenge(&pub_pem, "", &challenge, &sig),
                    Err(Error::NoServerBinding)
                )
            ),
            "unsafe_challenge" => {
                let ch: Vec<u8> = match fields[1] {
                    "short_31" => vec![0u8; 31],
                    "long_33" => vec![0u8; 33],
                    "noxa_prefix" => b"noxa-device-approval-v1\nalice\n12".to_vec(),
                    other => panic!("line {}: unknown unsafe_challenge {other}", idx + 1),
                };
                let is_unsafe = matches!(
                    sign_login_challenge(&priv_pem, binding, &ch),
                    Err(Error::UnsafeChallenge)
                );
                format!("unsafe_challenge\t{}\t{is_unsafe}", fields[1])
            }
            "small_order_err" => {
                let mut small = [0u8; 32];
                small[0] = 1;
                let small_pem = pem_block("PUBLIC KEY", &small);
                let err = load_public_key(&small_pem).unwrap_err();
                format!("small_order_err\t{err}")
            }
            "pw_verify_err" => {
                let overlong_pw = "x".repeat(MAX_PASSWORD_BYTES + 1);
                let over_enc = "a".repeat(1025);
                let (pw, hash): (&str, String) = match fields[1] {
                    "overlong_pw" => (&overlong_pw, "not-a-hash".to_owned()),
                    "bad_parts" => ("pass", "argon2id$v=19$m=8,t=1,p=1$onlyfour".to_owned()),
                    "wrong_algo" => (
                        "pass",
                        format!("argon2i$v=19$m=8,t=1,p=1${valid_salt}${valid_hash}"),
                    ),
                    "missing_v" => (
                        "pass",
                        format!("argon2id$19$m=8,t=1,p=1${valid_salt}${valid_hash}"),
                    ),
                    "wrong_v" => (
                        "pass",
                        format!("argon2id$v=18$m=8,t=1,p=1${valid_salt}${valid_hash}"),
                    ),
                    "dup_param" => (
                        "pass",
                        format!("argon2id$v=19$m=8,m=8,t=1,p=1${valid_salt}${valid_hash}"),
                    ),
                    "unknown_param" => (
                        "pass",
                        format!("argon2id$v=19$m=8,t=1,x=1${valid_salt}${valid_hash}"),
                    ),
                    "over_memory" => (
                        "pass",
                        format!("argon2id$v=19$m=300000,t=1,p=1${valid_salt}${valid_hash}"),
                    ),
                    "over_time" => (
                        "pass",
                        format!("argon2id$v=19$m=8,t=11,p=1${valid_salt}${valid_hash}"),
                    ),
                    "over_threads" => (
                        "pass",
                        format!("argon2id$v=19$m=8,t=1,p=17${valid_salt}${valid_hash}"),
                    ),
                    "empty_salt" => ("pass", format!("argon2id$v=19$m=8,t=1,p=1$${valid_hash}")),
                    "empty_hash" => ("pass", format!("argon2id$v=19$m=8,t=1,p=1${valid_salt}$")),
                    "bad_salt_b64" => ("pass", format!("argon2id$v=19$m=8,t=1,p=1$!${valid_hash}")),
                    "bad_hash_b64" => ("pass", format!("argon2id$v=19$m=8,t=1,p=1${valid_salt}$!")),
                    "over_encoded" => ("pass", over_enc),
                    other => panic!("line {}: unknown pw_verify_err {other}", idx + 1),
                };
                let kind = match verify_password(pw, &hash) {
                    Err(Error::PasswordTooLong) => "too_long",
                    Err(Error::MalformedHash(_)) => "malformed",
                    _ => "other",
                };
                format!("pw_verify_err\t{}\t{kind}", fields[1])
            }
            "lim_step" => match fields[1] {
                "a_after_1" => {
                    lim.record_failure(&[&sc_a]);
                    format!("lim_step\ta_after_1\t{}", lim.allowed(&sc_a))
                }
                "a_after_2_locked" => {
                    lim.record_failure(&[&sc_a]);
                    format!("lim_step\ta_after_2_locked\t{}", lim.allowed(&sc_a))
                }
                "b_source_locked" => {
                    lim.record_failure(&[&sc_b]);
                    lim.record_failure(&[&sc_b]);
                    format!("lim_step\tb_source_locked\t{}", lim.allowed(&sc_b))
                }
                "pressure_a_still_locked" => {
                    lim.record_failure(&[&sc_c]);
                    format!("lim_step\tpressure_a_still_locked\t{}", lim.allowed(&sc_a))
                }
                "pressure_b_evicted" => {
                    format!("lim_step\tpressure_b_evicted\t{}", lim.allowed(&sc_b))
                }
                "a_after_expiry" => {
                    {
                        let mut t = clock.lock().unwrap();
                        *t = t.add(61_000_000_000);
                    }
                    format!("lim_step\ta_after_expiry\t{}", lim.allowed(&sc_a))
                }
                "reserve_a" => {
                    let (ok, busy) = match lim.reserve_password(&[&sc_a]) {
                        ReserveOutcome::Allowed(a) => {
                            held_attempt = Some(a);
                            (true, false)
                        }
                        ReserveOutcome::Locked => (false, false),
                        ReserveOutcome::Busy => (false, true),
                    };
                    format!("lim_step\treserve_a\t{ok}\t{busy}")
                }
                "reserve_c_busy" => {
                    let (ok, busy) = match lim.reserve_password(&[&sc_c]) {
                        ReserveOutcome::Allowed(_) => (true, false),
                        ReserveOutcome::Locked => (false, false),
                        ReserveOutcome::Busy => (false, true),
                    };
                    format!("lim_step\treserve_c_busy\t{ok}\t{busy}")
                }
                "reserve_sig_while_kdf_busy" => {
                    let sig_a = lim.reserve_signature(&[&sc_b]);
                    let ok = sig_a.is_some();
                    if let Some(a) = sig_a {
                        a.cancel();
                    }
                    format!("lim_step\treserve_sig_while_kdf_busy\t{ok}")
                }
                "a_after_succeed" => {
                    if let Some(a) = held_attempt.take() {
                        a.succeed(&[&sc_a]);
                    }
                    format!("lim_step\ta_after_succeed\t{}", lim.allowed(&sc_a))
                }
                other => panic!("line {}: unknown lim_step {other}", idx + 1),
            },
            other => panic!("line {}: unknown kind {other}", idx + 1),
        };
        assert_eq!(got, line, "line {}", idx + 1);
        count += 1;
    }

    // Verify Go-generated dynamic Argon2id hash & Ed25519 identity/signature when NOXA_GOLDEN_IN is set.
    if let Some(in_dir) = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from) {
        let p = in_dir.join("go_auth_interop.txt");
        if p.exists() {
            let content = fs::read_to_string(&p).unwrap();
            let lines: Vec<&str> = content.lines().collect();
            assert_eq!(lines.len(), 6);
            let pw = hex_decode_str(lines[0]);
            let go_hash = lines[1];
            verify_password(&pw, go_hash).expect("Rust verify_password rejected Go hash");
            assert!(verify_password(&format!("{pw}wrong"), go_hash).is_err());

            let go_pub = hex_decode_str(lines[2]);
            let go_priv = hex_decode_str(lines[3]);
            let go_uid = lines[4];
            let ch_parts: Vec<&str> = lines[5].split('\t').collect();
            let go_binding = hex_decode_str(ch_parts[0]);
            let go_ch = hex_decode(ch_parts[1]);
            let go_sig = hex_decode(ch_parts[2]);

            assert_eq!(unique_id_from_public_key(&go_pub).unwrap(), go_uid);
            assert_eq!(canonical_public_key(&go_pub).unwrap(), go_pub);
            load_private_key(&go_priv).expect("Rust load_private_key rejected Go priv PEM");
            verify_login_challenge(&go_pub, &go_binding, &go_ch, &go_sig)
                .expect("Rust verify_login_challenge rejected Go signature");
        }
    }

    // Export Rust-generated Argon2id hash & Ed25519 identity/signature for Go -verify.
    if let Some(out_dir) = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from) {
        let pw = "rust-generated-secret-password!";
        let hash = hash_password(pw).expect("hash_password");
        let (r_pub, r_priv) = generate_identity_key_pair().expect("generate_identity_key_pair");
        let r_uid = unique_id_from_public_key(&r_pub).expect("unique_id");
        let r_ch = generate_challenge().expect("generate_challenge");
        let r_sig = sign_login_challenge(&r_priv, binding, &r_ch).expect("sign_login_challenge");
        let payload = format!(
            "{}\n{hash}\n{}\n{}\n{r_uid}\n{}\t{}\t{}\n",
            hex_encode(pw.as_bytes()),
            hex_encode(r_pub.as_bytes()),
            hex_encode(r_priv.as_bytes()),
            hex_encode(binding.as_bytes()),
            hex_encode(&r_ch),
            hex_encode(&r_sig),
        );
        fs::write(out_dir.join("auth_interop.txt"), payload).expect("write auth_interop.txt");
    }

    println!("golden auth: {count} lines");
}
