use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use ed25519_dalek::{Signature, SigningKey, Verifier};
use noxa_cmd_signrelease::{
    PUBLIC_KEYS_ENV, SIGNING_KEY_ENV, decode_private_key, generate_key_file, run_with_env,
    sign_file, verify_file,
};

fn unique_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "noxa-signrelease-test-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixed_key_pair() -> (SigningKey, String, String) {
    let seed = [7u8; 32];
    let sk = SigningKey::from_bytes(&seed);
    let mut key64 = [0u8; 64];
    key64[..32].copy_from_slice(&seed);
    key64[32..].copy_from_slice(sk.verifying_key().as_bytes());
    let priv_b64 = BASE64_STANDARD.encode(key64);
    let pub_b64 = BASE64_STANDARD.encode(sk.verifying_key().as_bytes());
    (sk, priv_b64, pub_b64)
}

#[test]
fn sign_file_creates_verifiable_0600_signature() {
    let (sk, priv_b64, _) = fixed_key_pair();
    let dir = unique_dir("sign");
    let manifest_path = dir.join("checksums.txt");
    let sig_path = dir.join("checksums.txt.sig");
    let manifest = b"# noxa-version: v1.2.3\nabc  client.exe\n";
    fs::write(&manifest_path, manifest).unwrap();

    sign_file(
        manifest_path.to_str().unwrap(),
        sig_path.to_str().unwrap(),
        &priv_b64,
        "v1.2.3",
    )
    .unwrap();

    let encoded_sig = fs::read_to_string(&sig_path).unwrap();
    let sig_bytes = BASE64_STANDARD.decode(encoded_sig.trim()).unwrap();
    let sig = Signature::from_slice(&sig_bytes).unwrap();
    sk.verifying_key().verify(manifest, &sig).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&sig_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sign_file_rejects_invalid_version_header_without_creating_output() {
    let (_, priv_b64, _) = fixed_key_pair();
    let cases = [
        (
            "missing",
            &b"abc  client.exe\n"[..],
            "v1.2.3",
            "no release version",
        ),
        (
            "not-first",
            &b"abc  client.exe\n# noxa-version: v1.2.3\n"[..],
            "v1.2.3",
            "must be the first line",
        ),
        (
            "empty-hdr",
            &b"# noxa-version: \nabc  client.exe\n"[..],
            "v1.2.3",
            "release version is empty",
        ),
        (
            "dup",
            &b"# noxa-version: v1.2.3\n# noxa-version: v1.2.3\n"[..],
            "v1.2.3",
            "multiple release versions",
        ),
        (
            "mismatch",
            &b"# noxa-version: v1.2.4\nabc  client.exe\n"[..],
            "v1.2.3",
            "does not match release",
        ),
        (
            "empty-expected",
            &b"# noxa-version: v1.2.3\nabc  client.exe\n"[..],
            "",
            "expected release version",
        ),
    ];

    for (name, manifest, version, want) in cases {
        let dir = unique_dir(name);
        let manifest_path = dir.join("checksums.txt");
        let sig_path = dir.join("checksums.txt.sig");
        fs::write(&manifest_path, manifest).unwrap();
        let err = sign_file(
            manifest_path.to_str().unwrap(),
            sig_path.to_str().unwrap(),
            &priv_b64,
            version,
        )
        .unwrap_err();
        assert!(err.contains(want), "{name}: got {err:?}, want {want:?}");
        assert!(
            !sig_path.exists(),
            "{name}: signature file should not exist"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn sign_file_does_not_overwrite_existing_file_or_symlink() {
    let (_, priv_b64, _) = fixed_key_pair();
    let dir = unique_dir("excl");
    let manifest_path = dir.join("checksums.txt");
    let sig_path = dir.join("checksums.txt.sig");
    fs::write(&manifest_path, b"# noxa-version: v1.2.3\nabc  client.exe\n").unwrap();
    fs::write(&sig_path, b"do-not-overwrite").unwrap();

    let err = sign_file(
        manifest_path.to_str().unwrap(),
        sig_path.to_str().unwrap(),
        &priv_b64,
        "v1.2.3",
    )
    .unwrap_err();
    assert!(err.contains("create signature file"));
    assert_eq!(fs::read(&sig_path).unwrap(), b"do-not-overwrite");

    #[cfg(unix)]
    {
        let target = dir.join("target.txt");
        let link = dir.join("link.sig");
        fs::write(&target, b"preserve-target").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = sign_file(
            manifest_path.to_str().unwrap(),
            link.to_str().unwrap(),
            &priv_b64,
            "v1.2.3",
        )
        .unwrap_err();
        assert!(err.contains("create signature file"));
        assert_eq!(fs::read(&target).unwrap(), b"preserve-target");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn decode_private_key_rejects_missing_and_malformed() {
    for bad in ["", "not-base64", &BASE64_STANDARD.encode(b"short")] {
        assert!(decode_private_key(bad).is_err(), "accepted {bad:?}");
    }
    // 64-byte keypair whose trailing public half does not match the seed is rejected.
    let mut corrupted = [7u8; 64];
    corrupted[63] ^= 0xff;
    let err = decode_private_key(&BASE64_STANDARD.encode(corrupted)).unwrap_err();
    assert!(err.contains("keypair"), "got {err:?}");

    // Flag parsing stops at first non-flag arg and validates bad flag syntax.
    let mut out = Vec::new();
    assert_eq!(
        run_with_env(&["extra".into(), "-unknown".into()], &mut out, |_| None).unwrap_err(),
        "unexpected argument \"extra\""
    );
    assert_eq!(
        run_with_env(&["---bad".into()], &mut out, |_| None).unwrap_err(),
        "bad flag syntax: ---bad"
    );
}

#[test]
fn verify_and_run_require_version_and_generate_key_round_trips() {
    let (_, priv_b64, pub_b64) = fixed_key_pair();
    let dir = unique_dir("verify");
    let manifest_path = dir.join("checksums.txt");
    let sig_path = dir.join("checksums.txt.sig");
    fs::write(&manifest_path, b"# noxa-version: v1.2.3\nabc  client.exe\n").unwrap();

    // Missing -version when signing fails without creating output.
    let mut out = Vec::new();
    let err = run_with_env(
        &[
            "-in".into(),
            manifest_path.to_string_lossy().into_owned(),
            "-out".into(),
            sig_path.to_string_lossy().into_owned(),
        ],
        &mut out,
        |k| (k == SIGNING_KEY_ENV).then(|| priv_b64.clone()),
    )
    .unwrap_err();
    assert!(err.contains("expected release version"));
    assert!(!sig_path.exists());

    // Sign with version, verify matching and mismatched versions.
    sign_file(
        manifest_path.to_str().unwrap(),
        sig_path.to_str().unwrap(),
        &priv_b64,
        "v1.2.3",
    )
    .unwrap();
    verify_file(
        manifest_path.to_str().unwrap(),
        sig_path.to_str().unwrap(),
        &pub_b64,
        "v1.2.3",
    )
    .unwrap();
    assert!(
        verify_file(
            manifest_path.to_str().unwrap(),
            sig_path.to_str().unwrap(),
            &pub_b64,
            "v1.2.4",
        )
        .is_err()
    );

    // Missing -version when verifying fails.
    let err = run_with_env(
        &[
            "-verify".into(),
            "-in".into(),
            manifest_path.to_string_lossy().into_owned(),
            "-out".into(),
            sig_path.to_string_lossy().into_owned(),
        ],
        &mut out,
        |k| (k == PUBLIC_KEYS_ENV).then(|| pub_b64.clone()),
    )
    .unwrap_err();
    assert!(err.contains("expected release version"));

    // Generate key file, decode it, match public key, refuse overwrite.
    let key_path = dir.join("update-signing-key.txt");
    let generated_pub = generate_key_file(key_path.to_str().unwrap()).unwrap();
    let raw_key = fs::read_to_string(&key_path).unwrap();
    let decoded = decode_private_key(&raw_key).unwrap();
    assert_eq!(
        BASE64_STANDARD.encode(decoded.verifying_key().as_bytes()),
        generated_pub
    );
    assert!(generate_key_file(key_path.to_str().unwrap()).is_err());

    let _ = fs::remove_dir_all(&dir);
}
