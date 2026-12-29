use std::fs;
use std::sync::Arc;
use std::thread;

use noxa_store::{
    PIICipher, SslMode, checked_add_months, load_embedded_migrations,
    parse_concurrent_index_statement, parse_dsn, parse_non_transactional_migration, pii_aad,
    split_postgresql_statements, verify_legacy_chat_consistency_descriptor,
};
use time::{Date, Month, Time};

#[test]
fn legacy_chat_consistency_descriptor_is_pinned() {
    verify_legacy_chat_consistency_descriptor().expect("pinned legacy 016 descriptor");
}

#[test]
fn every_marked_migration_is_one_supported_public_statement() {
    let migrations = load_embedded_migrations();
    assert!(!migrations.is_empty());
    let mut marked = 0usize;
    for migration in &migrations {
        if !migration.non_transactional {
            continue;
        }
        marked += 1;
        let sql = std::str::from_utf8(&migration.content).expect("utf8 migration");
        let spec = parse_non_transactional_migration(sql).unwrap_or_else(|e| {
            panic!(
                "marked migration {} must contain one supported concurrent index: {e}",
                migration.filename
            )
        });
        assert_eq!(
            spec.table.schema, "public",
            "marked migration {} target schema = {:?}, want public",
            migration.filename, spec.table.schema
        );
    }
    assert!(marked > 0, "expected at least one marked migration");
}

#[test]
fn dsn_parsing_supports_uri_and_kv_sslmodes_without_leaking_secrets() {
    let cases = [
        (
            "postgres://app:s3cr3t@db.example:5432/noxa?sslmode=disable",
            SslMode::Disable,
            None,
        ),
        (
            "postgres://app:s3cr3t@db.example:5432/noxa",
            SslMode::Prefer,
            None,
        ),
        (
            "postgresql://app:s3cr3t@db.example:5432/noxa?sslmode=require",
            SslMode::Require,
            None,
        ),
        (
            "postgres://app:s3cr3t@db.example:5432/noxa?sslmode=verify-ca&sslrootcert=/etc/pg/ca.pem",
            SslMode::VerifyCa,
            Some("/etc/pg/ca.pem"),
        ),
        (
            "postgres://app:s3cr3t@db.example:5432/noxa?sslmode=verify-full&sslrootcert=/etc/pg/ca.pem&connect_timeout=10",
            SslMode::VerifyFull,
            Some("/etc/pg/ca.pem"),
        ),
        (
            "host=db.example port=5432 user=app password='my secret' dbname=noxa sslmode=verify-full sslrootcert='/etc/pg/my ca.pem'",
            SslMode::VerifyFull,
            Some("/etc/pg/my ca.pem"),
        ),
        (
            "host=localhost dbname=noxa sslmode=disable",
            SslMode::Disable,
            None,
        ),
    ];

    for (raw, want_mode, want_ca) in cases {
        let parsed = parse_dsn(raw).unwrap_or_else(|e| panic!("parse_dsn({raw}): {e}"));
        assert_eq!(parsed.ssl_mode, want_mode, "dsn={raw}");
        assert_eq!(parsed.ssl_root_cert.as_deref(), want_ca, "dsn={raw}");
    }

    // Invalid sslmode is rejected.
    let err = parse_dsn("postgres://app:s3cr3t@db:5432/noxa?sslmode=allow").unwrap_err();
    assert!(err.to_string().contains("unsupported sslmode"));
    assert!(!err.to_string().contains("s3cr3t"));

    // Malformed URL must not echo password.
    let err = parse_dsn("postgres://app:sup3r-s3cr3t@db:badport/noxa").unwrap_err();
    assert!(!err.to_string().contains("sup3r-s3cr3t"));

    // Empty DSN is rejected.
    assert!(parse_dsn("   ").is_err());
}

#[test]
fn pii_cipher_binds_ciphertext_to_user_and_field_and_rejects_tampering() {
    let mut key = [0u8; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = (i + 1) as u8;
    }
    let cipher = PIICipher::new(&key).unwrap();
    let aad = pii_aad(7, "email");
    let blob = cipher.seal("person@example.test", &aad).unwrap();

    assert_eq!(cipher.open(&blob, &aad).unwrap(), "person@example.test");
    assert!(cipher.open(&blob, &pii_aad(8, "email")).is_err());
    assert!(cipher.open(&blob, &pii_aad(7, "last_ip")).is_err());

    // Truncated / empty blobs return "invalid encrypted PII".
    assert_eq!(
        cipher.open(&[], &aad).unwrap_err().to_string(),
        "invalid encrypted PII"
    );
    assert_eq!(
        cipher.open(&blob[..27], &aad).unwrap_err().to_string(),
        "invalid encrypted PII"
    );

    // Tampered nonce / ciphertext return "PII authentication failed".
    let mut tampered_nonce = blob.clone();
    tampered_nonce[0] ^= 0xff;
    assert_eq!(
        cipher.open(&tampered_nonce, &aad).unwrap_err().to_string(),
        "PII authentication failed"
    );
    let mut tampered_ct = blob.clone();
    *tampered_ct.last_mut().unwrap() ^= 0xff;
    assert_eq!(
        cipher.open(&tampered_ct, &aad).unwrap_err().to_string(),
        "PII authentication failed"
    );

    // Fresh nonces produce distinct ciphertexts.
    let second = cipher.seal("person@example.test", &aad).unwrap();
    assert_ne!(blob, second);
}

#[test]
fn pii_load_or_create_durable_replaces_empty_and_concurrent_first_start_agrees() {
    let base = std::env::temp_dir().join(format!("noxa-store-pii-unit-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 1. Creates 32-byte 0600 key and reloads identically.
    let key_path = base.join("keys").join("pii.key");
    let first = PIICipher::load_or_create(&key_path).unwrap();
    let meta = fs::metadata(&key_path).unwrap();
    assert_eq!(meta.len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
    let second = PIICipher::load_or_create(&key_path).unwrap();
    let blob = first
        .seal("hello@example.test", &pii_aad(9, "email"))
        .unwrap();
    assert_eq!(
        second.open(&blob, &pii_aad(9, "email")).unwrap(),
        "hello@example.test"
    );

    // 2. Replaces empty key file left by a prior crash.
    let empty_path = base.join("empty.key");
    fs::write(&empty_path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&empty_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _ = PIICipher::load_or_create(&empty_path).unwrap();
    assert_eq!(fs::read(&empty_path).unwrap().len(), 32);

    // 3. Concurrent first-start workers all agree on one key.
    let race_path = Arc::new(base.join("race").join("pii.key"));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let p = Arc::clone(&race_path);
            thread::spawn(move || PIICipher::load_or_create(&*p).unwrap())
        })
        .collect();
    let ciphers: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let probe = ciphers[0].seal("ok", b"aad").unwrap();
    for c in &ciphers[1..] {
        assert_eq!(c.open(&probe, b"aad").unwrap(), "ok");
    }

    // 4. Concurrent workers racing on a pre-existing EMPTY key file all agree on one key.
    let empty_race_path = Arc::new(base.join("empty_race").join("pii.key"));
    fs::create_dir_all(empty_race_path.parent().unwrap()).unwrap();
    fs::write(&*empty_race_path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&*empty_race_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let p = Arc::clone(&empty_race_path);
            thread::spawn(move || PIICipher::load_or_create(&*p).unwrap())
        })
        .collect();
    let ciphers: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let probe = ciphers[0].seal("empty-race-ok", b"aad").unwrap();
    for c in &ciphers[1..] {
        assert_eq!(c.open(&probe, b"aad").unwrap(), "empty-race-ok");
    }

    // 5. Oversized key file is rejected without reading unbounded bytes.
    let huge_path = base.join("huge.key");
    fs::write(&huge_path, vec![0xABu8; 64 * 1024]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&huge_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let err = PIICipher::load_or_create(&huge_path).unwrap_err();
    assert_eq!(err.to_string(), "PII key must be exactly 32 bytes");

    // 6. Symlink at key path is rejected on Unix.
    #[cfg(unix)]
    {
        let link_path = base.join("link.key");
        std::os::unix::fs::symlink(&key_path, &link_path).unwrap();
        let err = PIICipher::load_or_create(&link_path).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink error, got: {err}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sql_splitter_and_parser_handle_multibyte_utf8_comments_and_identifiers() {
    let sql = "/* 016 — chat consistency /* nested — 日本語 */ */\nSELECT naïve, café FROM täble;\nSELECT 1;";
    let stmts = split_postgresql_statements(sql).expect("split UTF-8 SQL");
    assert_eq!(stmts.len(), 2);
    assert!(stmts[0].contains("SELECT naïve, café FROM täble"));
    assert_eq!(stmts[1], "SELECT 1");

    let idx_sql =
        "/* 016 — chat consistency */\nCREATE INDEX CONCURRENTLY idx_café ON public.täble (naïve);";
    let spec = parse_non_transactional_migration(idx_sql).expect("parse UTF-8 concurrent index");
    assert_eq!(spec.index.name, "idx_café");
    assert_eq!(spec.table.schema, "public");
    assert_eq!(spec.table.name, "täble");

    let spec_direct = parse_concurrent_index_statement(idx_sql.trim_end_matches(';'))
        .expect("direct parse UTF-8 concurrent index");
    assert_eq!(spec_direct, spec);
}

#[test]
fn dsn_uri_multihost_socket_plus_and_kv_utf8_escapes() {
    let multi = parse_dsn(
        "postgres://u:p%20word@host1:5432,host2:5432/noxa?application_name=my%20app&options=-c%20search_path%3Dpublic&sslmode=verify-full&sslrootcert=/etc/pg/ca+bundle.pem",
    )
    .expect("multi-host URI");
    assert_eq!(multi.ssl_mode, SslMode::VerifyFull);
    assert_eq!(
        multi.ssl_root_cert.as_deref(),
        Some("/etc/pg/ca+bundle.pem")
    );

    let sock = parse_dsn("postgres://%2Fvar%2Frun%2Fpostgresql/noxa").expect("unix socket URI");
    assert_eq!(sock.ssl_mode, SslMode::Prefer);

    let cleared = parse_dsn(
        "POSTGRES://u:p@db:5432/noxa?sslmode=verify-full&sslrootcert=/a.pem&sslrootcert=",
    )
    .expect("case-insensitive scheme and cleared sslrootcert");
    assert_eq!(cleared.ssl_mode, SslMode::VerifyFull);
    assert_eq!(cleared.ssl_root_cert, None);

    let kv_quoted = parse_dsn(
        "host=localhost dbname=noxa password='a\\—b' sslmode=verify-ca sslrootcert='/etc/pg/ca\\é.pem'",
    )
    .expect("kv quoted escaped UTF-8");
    assert_eq!(kv_quoted.ssl_root_cert.as_deref(), Some("/etc/pg/caé.pem"));

    let kv_unquoted =
        parse_dsn("host=localhost dbname=noxa sslmode=verify-ca sslrootcert=/etc/pg/ca\\é.pem")
            .expect("kv unquoted escaped UTF-8");
    assert_eq!(
        kv_unquoted.ssl_root_cert.as_deref(),
        Some("/etc/pg/caé.pem")
    );
}

#[test]
fn checked_add_months_rejects_out_of_range_years_without_panicking() {
    let max_month = Date::from_calendar_date(9999, Month::December, 1)
        .unwrap()
        .with_time(Time::MIDNIGHT)
        .assume_utc();
    assert!(checked_add_months(max_month, 1).is_err());

    let min_month = Date::from_calendar_date(-9999, Month::January, 1)
        .unwrap()
        .with_time(Time::MIDNIGHT)
        .assume_utc();
    assert!(checked_add_months(min_month, -1).is_err());

    let now_ish = Date::from_calendar_date(2026, Month::June, 1)
        .unwrap()
        .with_time(Time::MIDNIGHT)
        .assume_utc();
    assert!(checked_add_months(now_ish, -i32::MAX).is_err());
    assert!(checked_add_months(now_ish, i32::MAX).is_err());

    let nov_9999 = Date::from_calendar_date(9999, Month::November, 1)
        .unwrap()
        .with_time(Time::MIDNIGHT)
        .assume_utc();
    assert_eq!(checked_add_months(nov_9999, 1).unwrap(), max_month);
}

#[test]
fn store_implements_noxa_rules_traits() {
    fn assert_rules_store<T: noxa_rules::Settings + noxa_rules::Acceptance>() {}
    assert_rules_store::<noxa_store::Store>();
}
