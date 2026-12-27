use std::fs;
use std::sync::Arc;
use std::thread;

use noxa_store::{
    PIICipher, SslMode, load_embedded_migrations, parse_dsn, parse_non_transactional_migration,
    pii_aad, verify_legacy_chat_consistency_descriptor,
};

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

    let _ = fs::remove_dir_all(&base);
}
