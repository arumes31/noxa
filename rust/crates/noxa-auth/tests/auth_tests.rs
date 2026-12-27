use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use noxa_auth::{
    ARGON_MAX_HASH_LENGTH, ARGON_MAX_SALT_LENGTH, ArgonParams, AuthService,
    DUMMY_CHALLENGE_PUBLIC_KEY, Error, INTEGRATION_SCOPES, IntegrationPrincipal,
    LOGIN_CHALLENGE_SIZE, LoginFailureLimiter, LoginFailureLimiterConfig, MAX_PASSWORD_BYTES,
    MIN_REGISTRATION_PASSWORD_BYTES, ReserveOutcome, SCOPE_MESSAGES_MANAGE, SCOPE_SERVER_MANAGE,
    SCOPE_SERVER_READ, account_password_scope, canonical_public_key, dummy_password_hash,
    generate_challenge, generate_identity_key_pair, generate_salt, hash_password,
    hash_password_with_params, host_only, load_private_key, load_public_key,
    login_challenge_message, login_failure_scope, normalize_integration_scopes, parse_encoded_hash,
    same_ban_ip, sign_challenge, sign_login_challenge, source_address_key,
    unique_id_from_public_key, validate_registration_password, verify_challenge,
    verify_login_challenge, verify_password,
};
use noxa_gocompat_time::Time;
use noxa_netproto::{device_approval_transcript, device_link_binding_transcript};
use noxa_store::Store;

const TEST_BINDING: &str =
    "tls-sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn fast_params() -> ArgonParams {
    ArgonParams {
        time: 1,
        memory: 64,
        threads: 1,
        key_len: 32,
        salt_len: 16,
    }
}

fn pem_block(kind: &str, data: &[u8]) -> String {
    format!(
        "-----BEGIN {kind}-----\n{}\n-----END {kind}-----\n",
        BASE64_STANDARD.encode(data)
    )
}

#[test]
fn password_hashing_verification_and_limits() {
    assert!(generate_salt(0).is_err());
    assert_eq!(generate_salt(16).unwrap().len(), 16);
    assert_eq!(hash_password(""), Err(Error::PasswordEmpty));

    let overlong = "x".repeat(MAX_PASSWORD_BYTES + 1);
    assert_eq!(hash_password(&overlong), Err(Error::PasswordTooLong));
    assert_eq!(
        verify_password(&overlong, "not-a-hash"),
        Err(Error::PasswordTooLong)
    );

    assert_eq!(
        validate_registration_password("short"),
        Err(Error::PasswordTooShort)
    );
    assert!(validate_registration_password(&"x".repeat(MIN_REGISTRATION_PASSWORD_BYTES)).is_ok());
    assert_eq!(
        validate_registration_password(&overlong),
        Err(Error::PasswordTooLong)
    );

    // Existing short passwords remain hashable/verifiable.
    let short_hash = hash_password_with_params("short", fast_params()).unwrap();
    verify_password("short", &short_hash).unwrap();
    assert_eq!(
        verify_password("wrong", &short_hash),
        Err(Error::PasswordMismatch)
    );

    // Default production parameters & dummy hash roundtrip.
    verify_password("noxa-dummy-password", dummy_password_hash()).unwrap();
    let prod_hash = hash_password("production-test-password").unwrap();
    assert!(prod_hash.starts_with("argon2id$v=19$m=65536,t=3,p=4$"));
    verify_password("production-test-password", &prod_hash).unwrap();
    assert!(verify_password("wrong-password", &prod_hash).is_err());
}

#[test]
fn parse_encoded_hash_rejects_hostile_fields() {
    let valid_salt = BASE64_STANDARD.encode(b"0123456789abcdef");
    let valid_hash = BASE64_STANDARD.encode(b"0123456789abcdef");
    let over_salt = BASE64_STANDARD.encode(vec![0u8; ARGON_MAX_SALT_LENGTH + 1]);
    let over_hash = BASE64_STANDARD.encode(vec![0u8; ARGON_MAX_HASH_LENGTH + 1]);

    for bad in [
        format!("argon2id$19$m=8,t=1,p=1${valid_salt}${valid_hash}"),
        format!("argon2id$v=nope$m=8,t=1,p=1${valid_salt}${valid_hash}"),
        format!("argon2id$v=19$m=8,t=1,x=1${valid_salt}${valid_hash}"),
        format!("argon2id$v=19$m=8,t=1,p${valid_salt}${valid_hash}"),
        format!("argon2id$v=19$m=-1,t=1,p=1${valid_salt}${valid_hash}"),
        format!("argon2id$v=19$m=+8,t=1,p=1${valid_salt}${valid_hash}"),
        format!("argon2id$v=19$m=8,t=1,p=1$!${valid_hash}"),
        format!("argon2id$v=19$m=8,t=1,p=1$${valid_hash}"),
        format!("argon2id$v=19$m=8,t=1,p=1${over_salt}${valid_hash}"),
        format!("argon2id$v=19$m=8,t=1,p=1${valid_salt}$!"),
        format!("argon2id$v=19$m=8,t=1,p=1${valid_salt}${over_hash}"),
    ] {
        let err = parse_encoded_hash(&bad).unwrap_err();
        assert!(err.is_malformed_hash(), "bad={bad} got {err:?}");
    }
}

#[test]
fn identity_pem_loading_domain_separation_and_server_binding() {
    let (pub_pem, priv_pem) = generate_identity_key_pair().unwrap();
    assert_eq!(canonical_public_key(&pub_pem).unwrap(), pub_pem);
    let uid1 = unique_id_from_public_key(&pub_pem).unwrap();
    let uid2 = unique_id_from_public_key(&format!("extra\n{pub_pem}\ntrailing")).unwrap();
    assert_eq!(uid1, uid2);

    // Malformed PEM checks.
    assert!(load_public_key("").is_err());
    assert!(load_public_key("not a pem").is_err());
    assert!(load_public_key(&priv_pem).is_err());
    assert!(load_public_key(&pem_block("PUBLIC KEY", &[0u8; 31])).is_err());
    assert!(load_public_key(&pem_block("PUBLIC KEY", &[0u8; 33])).is_err());

    assert!(load_private_key("").is_err());
    assert!(load_private_key(&pub_pem).is_err());
    assert!(load_private_key(&pem_block("PRIVATE KEY", &[0u8; 63])).is_err());
    assert!(load_private_key(&pem_block("PRIVATE KEY", &[0u8; 65])).is_err());

    // Domain separation: forged transcripts are refused.
    let approval = device_approval_transcript("alice", "desk", &pub_pem, "x");
    let link_bind = device_link_binding_transcript("alice", "desk", "pem", "x", TEST_BINDING);
    for forged in [
        approval.as_slice(),
        link_bind.as_slice(),
        b"noxa-device-approval-v1\nalice\n12",
        &[0u8; 31],
        &[0u8; 33],
    ] {
        assert_eq!(
            sign_login_challenge(&priv_pem, TEST_BINDING, forged),
            Err(Error::UnsafeChallenge)
        );
    }

    let challenge = generate_challenge().unwrap();
    assert_eq!(challenge.len(), LOGIN_CHALLENGE_SIZE);
    assert!(!challenge.starts_with(b"noxa-"));

    let sig = sign_login_challenge(&priv_pem, TEST_BINDING, &challenge).unwrap();
    // Raw signature verification must fail (domain-separated).
    assert!(verify_challenge(&pub_pem, &challenge, &sig).is_err());
    // Bound verification succeeds only for the exact server binding.
    verify_login_challenge(&pub_pem, TEST_BINDING, &challenge, &sig).unwrap();
    assert!(
        verify_login_challenge(&pub_pem, "origin:https://other.example", &challenge, &sig).is_err()
    );
    for bad_binding in ["", "a\nb", "a\rb", &"a".repeat(513)] {
        assert_eq!(
            sign_login_challenge(&priv_pem, bad_binding, &challenge),
            Err(Error::NoServerBinding)
        );
        assert_eq!(
            verify_login_challenge(&pub_pem, bad_binding, &challenge, &sig),
            Err(Error::NoServerBinding)
        );
    }

    // Legacy raw & v1 unbound signatures are rejected.
    let raw_sig = sign_challenge(&priv_pem, &challenge).unwrap();
    assert!(verify_login_challenge(&pub_pem, TEST_BINDING, &challenge, &raw_sig).is_err());
    let mut v1_msg = b"noxa-auth-challenge-v1\n".to_vec();
    v1_msg.extend_from_slice(&challenge);
    let v1_sig = sign_challenge(&priv_pem, &v1_msg).unwrap();
    assert!(verify_login_challenge(&pub_pem, TEST_BINDING, &challenge, &v1_sig).is_err());

    let msg = login_challenge_message(TEST_BINDING, &challenge);
    assert!(msg.starts_with(b"noxa-auth-challenge-v2\n"));
}

#[test]
fn integration_scopes_and_same_ban_ip() {
    assert_eq!(INTEGRATION_SCOPES.len(), 14);
    let norm = normalize_integration_scopes(&[SCOPE_MESSAGES_MANAGE, SCOPE_SERVER_READ]).unwrap();
    assert_eq!(norm, vec![SCOPE_SERVER_READ, SCOPE_MESSAGES_MANAGE]);
    assert!(
        normalize_integration_scopes::<&str>(&[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        normalize_integration_scopes(&[SCOPE_SERVER_READ, SCOPE_SERVER_READ]),
        Err(Error::IntegrationScopeInvalid)
    );
    assert_eq!(
        normalize_integration_scopes(&["bogus"]),
        Err(Error::IntegrationScopeInvalid)
    );

    assert!(same_ban_ip("::ffff:192.0.2.0/120", "192.0.2.42"));
    assert!(!same_ban_ip("::ffff:192.0.2.0/120", "198.51.100.1"));
    assert!(same_ban_ip("fe80::1", "fe80::1%eth0"));
    assert!(same_ban_ip("fe80::1%eth0", "fe80::1"));
    assert!(!same_ban_ip("fe80::1%eth0", "fe80::1%eth1"));
    assert!(same_ban_ip("2001:db8:1:2::/64", "2001:db8:1:2:abcd::9"));
    assert!(same_ban_ip("192.0.2.78", "::ffff:192.0.2.78"));
    assert!(same_ban_ip("legacy-host", "legacy-host"));
    assert!(!same_ban_ip("", "192.0.2.1"));

    assert_eq!(host_only("192.0.2.1:8080"), "192.0.2.1");
    assert_eq!(host_only("[2001:db8::1]:443"), "2001:db8::1");
    assert_eq!(source_address_key("::ffff:203.0.113.7"), "203.0.113.7");
    assert_eq!(
        source_address_key("2001:db8:1:2:ffff::1"),
        "2001:db8:1:2::/64"
    );
    assert_eq!(source_address_key("fe80::1%eth0"), "fe80::/64");
}

#[test]
fn limiter_monotonic_clamp_eviction_and_kdf_budget() {
    let clock = Arc::new(Mutex::new(Time::from_unix(1_800_000_000, 0)));
    let clock_fn = Arc::clone(&clock);
    let lim = LoginFailureLimiter::new(LoginFailureLimiterConfig {
        max_failures: 2,
        lockout_duration: Duration::from_secs(60),
        failure_ttl: Duration::from_secs(30),
        max_entries: 2,
        max_concurrent_kdf: 2,
        now: Some(Arc::new(move || *clock_fn.lock().unwrap())),
    });

    let p1 = login_failure_scope("tcp", "admin");
    lim.record_failure(&[&p1]);
    lim.record_failure(&[&p1]);
    assert!(!lim.allowed(&p1));

    // Backwards NTP jump must NOT bypass an active lockout.
    *clock.lock().unwrap() = Time::from_unix(1_799_999_000, 0);
    assert!(!lim.allowed(&p1));

    // Advance past real expiry -> unlocked and pruned.
    *clock.lock().unwrap() = Time::from_unix(1_800_000_061, 0);
    assert!(lim.allowed(&p1));
    assert_eq!(lim.entry_count(), 0);

    // Principal lockouts survive source-lockout pressure, and principal
    // lockouts themselves make room (soonest expiry first) so an attacker
    // cannot wedge the table.
    let acc = login_failure_scope("tcp", "victim");
    lim.record_failure(&[&acc]);
    lim.record_failure(&[&acc]);
    for i in 0..8 {
        *clock.lock().unwrap() = Time::from_unix(1_800_000_070 + i, 0);
        let src = login_failure_scope(&format!("ssh:2001:db8:{i:x}::/64"), "");
        lim.record_failure(&[&src]);
        lim.record_failure(&[&src]);
    }
    assert!(!lim.allowed(&acc));
    assert_eq!(lim.entry_count(), 2);

    // Alias failure tracking across nickname & unique ID.
    let lim2 = LoginFailureLimiter::new(LoginFailureLimiterConfig {
        max_failures: 2,
        lockout_duration: Duration::from_secs(60),
        failure_ttl: Duration::from_secs(60),
        max_entries: 8,
        max_concurrent_kdf: 2,
        now: None,
    });
    let uid_scope = account_password_scope("uid-1");
    let nick_scope = account_password_scope("alice");
    let attempt = match lim2.reserve_password(&[&uid_scope]) {
        ReserveOutcome::Allowed(a) => a,
        _ => panic!("expected allowed"),
    };
    lim2.record_alias_failure(&uid_scope, &[&uid_scope, &nick_scope]);
    attempt.fail();
    assert!(lim2.allowed(&nick_scope));
    lim2.record_failure(&[&nick_scope]);
    assert!(!lim2.allowed(&nick_scope));
}

async fn open_test_store() -> Option<Arc<Store>> {
    let url = std::env::var("NOXA_TEST_DATABASE_URL").ok()?;
    if url.is_empty() {
        return None;
    }
    let store = Store::new(&url, 5, 1, Duration::from_secs(60))
        .await
        .expect("connect test postgres");
    store.migrate().await.expect("migrate test postgres");
    Some(Arc::new(store))
}

fn unique_nick(prefix: &str) -> String {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).unwrap();
    let mut hex = String::with_capacity(12);
    for byte in b {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("{prefix}-{hex}")
}

#[tokio::test]
async fn live_pg_auth_service_full_lifecycle() {
    let Some(store) = open_test_store().await else {
        return;
    };
    let svc = AuthService::new(Arc::clone(&store));
    let verify_calls = Arc::new(AtomicUsize::new(0));
    let vc = Arc::clone(&verify_calls);
    svc.set_password_verifier(Some(Arc::new(move |pw, hash| {
        vc.fetch_add(1, Ordering::Relaxed);
        verify_password(pw, hash)
    })));

    // 1. Register user + duplicate detection + lookup + password auth.
    let nick = unique_nick("auth-user");
    let pw = "strong-test-password-123";
    let uid = svc.register_user(&nick, pw).await.unwrap();
    assert_eq!(svc.register_user(&nick, pw).await, Err(Error::UserExists));

    let user = svc.lookup_user(&uid).await.unwrap();
    assert_eq!(user.nickname, nick);
    assert_eq!(user.unique_id, uid);
    assert!(!user.is_bot);

    // Authenticate by nickname and unique ID.
    let u1 = svc
        .authenticate_identifier(&nick, pw)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(u1.id, user.id);
    let u2 = svc
        .authenticate_identifier(&uid, pw)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(u2.id, user.id);

    // Wrong password returns Ok(None) and triggers alias limiter failure.
    let lim = LoginFailureLimiter::new(LoginFailureLimiterConfig {
        max_failures: 2,
        ..LoginFailureLimiterConfig::default()
    });
    svc.set_login_limiter(Some(Arc::clone(&lim)));
    let nick_scope = account_password_scope(&nick);
    let uid_scope = account_password_scope(&uid);
    let attempt = lim.reserve(&[&nick_scope]).unwrap();
    assert!(
        svc.authenticate_identifier(&nick, "wrong-password-123")
            .await
            .unwrap()
            .is_none()
    );
    attempt.fail();
    // One more failure on UID locks it (because alias failure was mirrored!).
    lim.record_failure(&[&uid_scope]);
    assert!(!lim.allowed(&uid_scope));

    // Unknown user runs dummy verification and returns UserNotFound.
    let before = verify_calls.load(Ordering::Relaxed);
    assert_eq!(
        svc.authenticate_identifier("nonexistent-user-xyz", pw)
            .await,
        Err(Error::UserNotFound)
    );
    assert_eq!(verify_calls.load(Ordering::Relaxed) - before, 1);

    // 2. E2E key set/get.
    assert_eq!(svc.get_e2e_public_key(&uid).await.unwrap(), "");
    svc.set_e2e_public_key(user.id, "x25519-pub-key")
        .await
        .unwrap();
    assert_eq!(
        svc.get_e2e_public_key(&uid).await.unwrap(),
        "x25519-pub-key"
    );
    assert_eq!(
        svc.get_e2e_public_key("unknown-uid-xyz").await,
        Err(Error::UserNotFound)
    );

    // 3. Public key binding (unproven vs proven + conflict protection) & identity challenge auth.
    let attacker_uid = svc
        .register_user(&unique_nick("auth-attacker"), pw)
        .await
        .unwrap();
    let attacker = svc.lookup_user(&attacker_uid).await.unwrap();
    let (key_pub, key_priv) = generate_identity_key_pair().unwrap();

    // Unproven bind never routes key lookups or challenge logins.
    svc.bind_public_key(attacker.id, &key_pub, false)
        .await
        .unwrap();
    assert_eq!(
        svc.lookup_user_by_public_key(&key_pub).await,
        Err(Error::UserNotFound)
    );
    let ch = generate_challenge().unwrap();
    let sig = sign_login_challenge(&key_priv, TEST_BINDING, &ch).unwrap();
    let (_, ok) = svc
        .authenticate_identity_challenge(&attacker.unique_id, TEST_BINDING, &ch, &sig)
        .await
        .unwrap();
    assert!(!ok);

    // Proven bind by owner displaces attacker's unproven claim and authenticates.
    svc.bind_public_key(user.id, &key_pub, true).await.unwrap();
    assert_eq!(
        svc.lookup_user_by_public_key(&key_pub).await.unwrap().id,
        user.id
    );
    assert_eq!(
        svc.bind_public_key(attacker.id, &key_pub, true).await,
        Err(Error::PublicKeyInUse)
    );
    let (returned_key, ok) = svc
        .authenticate_identity_challenge(&uid, TEST_BINDING, &ch, &sig)
        .await
        .unwrap();
    assert!(ok);
    assert_eq!(returned_key, key_pub);

    // Unknown identity still calls verifier against dummy key.
    let challenge_calls = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&challenge_calls);
    svc.set_challenge_verifier(Some(Arc::new(move |k, b, c, s| {
        cc.fetch_add(1, Ordering::Relaxed);
        assert_eq!(k, DUMMY_CHALLENGE_PUBLIC_KEY);
        verify_login_challenge(k, b, c, s)
    })));
    assert_eq!(
        svc.authenticate_identity_challenge("missing-uid-999", TEST_BINDING, &ch, &sig)
            .await,
        Err(Error::UserNotFound)
    );
    assert_eq!(challenge_calls.load(Ordering::Relaxed), 1);
    svc.set_challenge_verifier(None);

    // 4. Active bans (unique ID & IPv4-mapped IPv6).
    let client = store.pool().get().await.unwrap();
    let ip = "192.0.2.78";
    client
        .execute(
            "INSERT INTO bans (ban_type, value, reason) VALUES (0, $1, 'test ip ban')",
            &[&format!("::ffff:{ip}")],
        )
        .await
        .unwrap();
    let ban = svc
        .lookup_active_ban(&uid, ip)
        .await
        .unwrap()
        .expect("active ban");
    assert_eq!(ban.ban_type, 0);
    assert_eq!(ban.reason, "test ip ban");
    client
        .execute(
            "DELETE FROM bans WHERE value = $1",
            &[&format!("::ffff:{ip}")],
        )
        .await
        .unwrap();

    // 5. Integration authentication, validation, issuer isolation, and scope ceilings.
    let int_nick = unique_nick("auth-int");
    let int_uid = svc
        .register_user_with_flags(
            &int_nick,
            pw,
            false,
            true,
            Some(&[
                SCOPE_MESSAGES_MANAGE.to_owned(),
                SCOPE_SERVER_READ.to_owned(),
            ]),
        )
        .await
        .unwrap();

    let scope_state = svc.get_integration_scopes(&int_uid).await.unwrap();
    assert!(!scope_state.full);
    assert_eq!(
        scope_state.scopes,
        vec![SCOPE_SERVER_READ, SCOPE_MESSAGES_MANAGE]
    );

    let principal = svc
        .authenticate_integration(&int_nick, pw, "::ffff:192.0.2.79")
        .await
        .unwrap();
    assert_eq!(principal.unique_id(), int_uid);
    assert!(principal.allows_scope(SCOPE_SERVER_READ));
    assert!(!principal.allows_scope(SCOPE_SERVER_MANAGE));
    svc.validate_integration(&principal).await.unwrap();

    // Zero principal & principal from another AuthService instance are denied.
    assert_eq!(
        svc.validate_integration(&IntegrationPrincipal::default())
            .await,
        Err(Error::IntegrationDenied)
    );
    let other_svc = AuthService::new(Arc::clone(&store));
    assert_eq!(
        other_svc.validate_integration(&principal).await,
        Err(Error::IntegrationDenied)
    );

    // Updating scopes increments revision and invalidates prior principal.
    let cleared = svc
        .set_integration_scopes(&int_uid, true, None)
        .await
        .unwrap();
    assert!(cleared.full);
    assert_eq!(
        svc.validate_integration(&principal).await,
        Err(Error::IntegrationDenied)
    );
    let full_principal = svc
        .authenticate_integration(&int_uid, pw, "192.0.2.79")
        .await
        .unwrap();
    assert!(full_principal.allows_scope(SCOPE_SERVER_MANAGE));
    svc.validate_integration(&full_principal).await.unwrap();

    // Cleanup test rows.
    for u in [&uid, &attacker_uid, &int_uid] {
        let _ = client
            .execute("DELETE FROM users WHERE unique_id = $1", &[u])
            .await;
    }
    store.close();
}

#[tokio::test]
async fn live_pg_cancelled_login_holds_kdf_slot_until_blocking_verifier_finishes() {
    let Some(store) = open_test_store().await else {
        return;
    };
    let svc = Arc::new(AuthService::new(Arc::clone(&store)));
    let lim = LoginFailureLimiter::new(LoginFailureLimiterConfig {
        max_concurrent_kdf: 1,
        ..LoginFailureLimiterConfig::default()
    });
    svc.set_login_limiter(Some(Arc::clone(&lim)));

    let nick = unique_nick("auth-kdf-cancel");
    let pw = "strong-test-password-123";
    let uid = svc.register_user(&nick, pw).await.unwrap();

    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let release = Arc::new(std::sync::Barrier::new(2));
    let release_bg = Arc::clone(&release);
    svc.set_password_verifier(Some(Arc::new(move |_p, _h| {
        if let Some(tx) = started_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        release_bg.wait();
        Ok(())
    })));

    let scope1 = account_password_scope(&nick);
    let scope2 = account_password_scope("other-account");
    let attempt = match lim.reserve_password(&[&scope1]) {
        ReserveOutcome::Allowed(a) => a,
        _ => panic!("expected allowed"),
    };

    let svc_bg = Arc::clone(&svc);
    let nick_bg = nick.clone();
    let login_task = tokio::spawn(async move {
        let _attempt = attempt;
        let _ = svc_bg.authenticate_identifier(&nick_bg, pw).await;
    });

    // Wait until the blocking password verifier has started, then cancel/drop the login task.
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("verifier started")
        .unwrap();
    login_task.abort();
    let _ = login_task.await;

    // LoginAttempt was dropped on cancellation, yet the KDF slot must stay Busy
    // while the unabortable blocking verifier is still blocked on the barrier.
    assert!(
        matches!(lim.reserve_password(&[&scope2]), ReserveOutcome::Busy),
        "KDF slot was released prematurely while blocking verifier was still running"
    );

    // Unblock the verifier and wait briefly for spawn_blocking to drop its KdfPermit.
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .unwrap();
    let mut freed = false;
    for _ in 0..50 {
        if let ReserveOutcome::Allowed(a) = lim.reserve_password(&[&scope2]) {
            a.cancel();
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        freed,
        "KDF slot did not free after blocking verifier exited"
    );

    let client = store.pool().get().await.unwrap();
    let _ = client
        .execute("DELETE FROM users WHERE unique_id = $1", &[&uid])
        .await;
    drop(client);
    store.close();
}

#[tokio::test]
async fn live_pg_get_integration_scopes_does_not_deadlock_single_connection_pool() {
    let Ok(url) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        return;
    };
    if url.is_empty() {
        return;
    }
    let store = Arc::new(
        Store::new(&url, 1, 1, Duration::from_secs(60))
            .await
            .expect("connect 1-conn postgres pool"),
    );
    store.migrate().await.expect("migrate");
    let svc = AuthService::new(Arc::clone(&store));

    let nick = unique_nick("auth-single-conn");
    let pw = "strong-test-password-123";
    let uid = svc
        .register_user_with_flags(
            &nick,
            pw,
            false,
            true,
            Some(&[SCOPE_SERVER_READ.to_owned()]),
        )
        .await
        .unwrap();

    // Must release the first pooled connection before calling load_integration_scopes.
    let state = tokio::time::timeout(Duration::from_secs(5), svc.get_integration_scopes(&uid))
        .await
        .expect("get_integration_scopes deadlocked on 1-connection pool")
        .unwrap();
    assert!(!state.full);
    assert_eq!(state.scopes, vec![SCOPE_SERVER_READ]);

    let principal = tokio::time::timeout(
        Duration::from_secs(5),
        svc.authenticate_integration(&nick, pw, "192.0.2.90"),
    )
    .await
    .expect("authenticate_integration deadlocked on 1-connection pool")
    .unwrap();
    assert_eq!(principal.unique_id(), uid);

    let client = store.pool().get().await.unwrap();
    let _ = client
        .execute("DELETE FROM users WHERE unique_id = $1", &[&uid])
        .await;
    drop(client);
    store.close();
}
