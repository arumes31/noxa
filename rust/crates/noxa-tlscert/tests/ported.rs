//! The tests of the Go package (tlscert_test.go, tlscert_edgecases_test.go,
//! curves_test.go), with their names.

use std::fs;
use std::net::IpAddr;
use std::path::Path;

use noxa_tlscert::{Certificate, Error, PairError, ensure};
use rustls::pki_types::CertificateDer;
use x509_parser::prelude::GeneralName;

mod common;
use common::{Scratch, handshake_in_memory};

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("file").permissions().mode() & 0o777
}

/// The first call makes and writes a certificate, and the second loads
/// the same one: the fingerprint clients pin stays.
#[test]
fn ensure_generates_and_reloads() {
    let dir = Scratch::new();
    let (cert1, fp1) = ensure(&dir.0, None, None, &["noxa"]).expect("ensure (generate)");
    assert!(!fp1.is_empty(), "empty fingerprint");
    assert!(dir.0.join("cert.pem").exists(), "cert.pem not written");
    assert!(dir.0.join("key.pem").exists(), "key.pem not written");
    // Windows has no POSIX modes; elsewhere the key must be 0600.
    #[cfg(unix)]
    assert_eq!(mode(&dir.0.join("key.pem")), 0o600);

    let (cert2, fp2) = ensure(&dir.0, None, None, &["noxa"]).expect("ensure (reload)");
    assert_eq!(fp1, fp2, "fingerprint changed across restart");
    assert!(!cert1.chain.is_empty() && !cert2.chain.is_empty());
}

#[test]
fn ensure_explicit_paths() {
    let dir = Scratch::new();
    let cert_file = dir.0.join("custom.crt");
    let key_file = dir.0.join("custom.key");
    ensure(Path::new(""), Some(&cert_file), Some(&key_file), &[]).expect("ensure");
    assert!(cert_file.exists() && key_file.exists());
}

#[test]
fn generated_cert_usable() {
    let dir = Scratch::new();
    let (cert, fingerprint) = ensure(&dir.0, None, None, &[]).expect("ensure");
    assert_eq!(fingerprint.len(), 32 * 3 - 1);
    // More than Go's test: the certificate does end a handshake.
    assert_eq!(
        handshake_in_memory("4588,29,23", &cert, &fingerprint),
        "4588"
    );
}

#[cfg(unix)]
#[test]
fn ensure_rejects_permissive_existing_key_without_changing_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new();
    ensure(&dir.0, None, None, &[]).expect("generate certificate");
    let key_file = dir.0.join("key.pem");
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).expect("chmod key");
    let error = ensure(&dir.0, None, None, &[]).expect_err("permissive key accepted");
    assert!(matches!(error, Error::ReadKey(_)), "{error}");
    assert_eq!(mode(&key_file), 0o644, "key mode changed");
}

#[test]
fn ensure_fails_closed_for_corrupt_existing_key() {
    let dir = Scratch::new();
    ensure(&dir.0, None, None, &[]).expect("generate certificate");
    let key_file = dir.0.join("key.pem");
    fs::write(&key_file, "not a key").expect("corrupt key");
    #[cfg(unix)]
    assert_eq!(mode(&key_file), 0o600);
    let error = ensure(&dir.0, None, None, &[]).expect_err("made a new pair");
    assert!(matches!(error, Error::Pair(PairError::NoKeyPem)), "{error}");
    assert_eq!(fs::read(&key_file).expect("key"), b"not a key");
}

#[test]
fn ensure_rejects_partial_existing_pair_without_changing_survivor() {
    for (missing, surviving, label) in [
        ("cert.pem", "key.pem", "certificate"),
        ("key.pem", "cert.pem", "private key"),
    ] {
        let dir = Scratch::new();
        ensure(&dir.0, None, None, &[]).expect("generate certificate pair");
        let surviving_path = dir.0.join(surviving);
        let before = fs::read(&surviving_path).expect("read survivor");
        #[cfg(unix)]
        let before_mode = mode(&surviving_path);
        let missing_path = dir.0.join(missing);
        fs::remove_file(&missing_path).expect("remove");

        let error = ensure(&dir.0, None, None, &[]).expect_err("made a new pair");
        let cause = match &error {
            Error::CertificateMissing(cause) | Error::KeyMissing(cause) => cause,
            other => panic!("{missing} missing: {other}"),
        };
        assert_eq!(cause.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains(label), "{error}");
        assert_eq!(fs::read(&surviving_path).expect("read survivor"), before);
        #[cfg(unix)]
        assert_eq!(mode(&surviving_path), before_mode);
        assert!(!missing_path.exists(), "{missing} was made again");
    }
}

#[test]
fn not_after_and_leaf_reject_invalid_certificate() {
    let dir = Scratch::new();
    let (cert, _) = ensure(&dir.0, None, None, &[]).expect("ensure");
    // Go's Leaf(nil) is the empty chain here.
    let empty = Certificate {
        chain: Vec::new(),
        key: cert.key.clone_key(),
    };
    assert!(matches!(empty.leaf(), Err(Error::NoChain)));
    let bad = Certificate {
        chain: vec![CertificateDer::from(vec![1, 2, 3])],
        key: cert.key.clone_key(),
    };
    assert!(matches!(bad.not_after(), Err(Error::ParseLeaf(_))));

    let leaf = cert.leaf().expect("leaf");
    let not_after = cert.not_after().expect("not after");
    assert_eq!(not_after, leaf.validity().not_after.to_datetime());
    for (name, nanoseconds, want) in [
        ("before expiry", -1, false),
        ("exact expiry boundary", 0, true),
        ("after expiry", 1, true),
    ] {
        let deadline = not_after + time::Duration::nanoseconds(nanoseconds);
        assert_eq!(
            cert.expires_by(deadline).expect("expires by"),
            want,
            "{name}"
        );
    }
}

/// A key file in a folder of its own that is not there yet is made with
/// the certificate, so the first run never leaves a certificate without
/// its key.
#[test]
fn ensure_creates_separate_key_directory() {
    let root = Scratch::new();
    let cert_file = root.0.join("certs/cert.pem");
    let key_file = root.0.join("private/nested/key.pem");
    let files = (Some(&*cert_file), Some(&*key_file));
    let (_, fp1) = ensure(Path::new(""), files.0, files.1, &["noxa"]).expect("first ensure");
    let (_, fp2) = ensure(Path::new(""), files.0, files.1, &["noxa"]).expect("second ensure");
    assert_eq!(fp1, fp2, "the second call did not load the pair");
    for dir in [cert_file.parent(), key_file.parent()] {
        let names: Vec<_> = fs::read_dir(dir.expect("parent"))
            .expect("folder")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names.len(), 1, "staging files left behind: {names:?}");
    }
}

#[test]
fn ensure_generates_server_only_certificate_with_expected_sans() {
    let dir = Scratch::new();
    let hosts = ["voice.example.test", "voice.example.test", ""];
    let (cert, _) = ensure(&dir.0, None, None, &hosts).expect("ensure");
    let leaf = cert.leaf().expect("leaf");

    let public = leaf.public_key().algorithm.algorithm.to_id_string();
    assert_eq!(public, "1.2.840.10045.2.1", "the public key is not ECDSA");
    let usage = leaf.key_usage().expect("key usage").expect("key usage");
    assert!(usage.value.digital_signature());
    let extended = leaf
        .extended_key_usage()
        .expect("extended key usage")
        .expect("extended key usage")
        .value;
    assert!(extended.server_auth && !extended.client_auth && !extended.any);
    assert!(extended.other.is_empty());
    let validity = leaf.validity();
    let lifetime = validity.not_after.timestamp() - validity.not_before.timestamp();
    assert!(lifetime >= 10 * 365 * 24 * 3600, "lifetime {lifetime} s");

    let names = leaf.subject_alternative_name().expect("names");
    let names = &names.expect("names").value.general_names;
    let mut dns: Vec<&str> = Vec::new();
    let mut addresses: Vec<IpAddr> = Vec::new();
    for name in names {
        match name {
            GeneralName::DNSName(name) => dns.push(name),
            GeneralName::IPAddress(bytes) => addresses.push(match bytes.len() {
                4 => IpAddr::from(<[u8; 4]>::try_from(*bytes).expect("4 bytes")),
                _ => IpAddr::from(<[u8; 16]>::try_from(*bytes).expect("16 bytes")),
            }),
            other => panic!("name {other:?}"),
        }
    }
    dns.sort_unstable();
    assert_eq!(dns, ["localhost", "voice.example.test"]);
    for want in ["127.0.0.1", "::1"] {
        let want: IpAddr = want.parse().expect("address");
        assert!(addresses.contains(&want), "{addresses:?} lacks {want}");
    }
}

#[test]
fn ensure_rejects_corrupt_existing_certificate() {
    let dir = Scratch::new();
    let cert_file = dir.0.join("cert.pem");
    let key_file = dir.0.join("key.pem");
    ensure(&dir.0, Some(&cert_file), Some(&key_file), &[]).expect("initial ensure");
    fs::write(&cert_file, "not a certificate").expect("corrupting certificate");

    let error = ensure(&dir.0, Some(&cert_file), Some(&key_file), &[]).expect_err("loaded");
    assert!(
        error.to_string().contains("loading TLS certificate"),
        "{error}"
    );
    let contents = fs::read(&cert_file).expect("read");
    assert_eq!(contents, b"not a certificate", "the file was replaced");
}

#[test]
fn fingerprint_rejects_missing_or_malformed_leaf() {
    let dir = Scratch::new();
    let (cert, _) = ensure(&dir.0, None, None, &[]).expect("ensure");
    for chain in [Vec::new(), vec![CertificateDer::from(b"not DER".to_vec())]] {
        let cert = Certificate {
            chain,
            key: cert.key.clone_key(),
        };
        assert!(cert.fingerprint().is_err());
    }
}

/// Two endpoints with the pinned groups negotiate the hybrid one; a peer
/// with X25519 alone falls back to it. Go's test also switches the hybrid
/// group off in the environment (GODEBUG=tlsmlkem=0) to show that the
/// pinned list does not depend on defaults; rustls has no such switch.
#[test]
fn curve_preferences_negotiate_hybrid_post_quantum() {
    let dir = Scratch::new();
    let (cert, fingerprint) =
        ensure(&dir.0.join("tls"), None, None, &["noxa.test"]).expect("ensure");
    let ids: Vec<u16> = noxa_tlscert::curve_preferences()
        .iter()
        .map(|group| u16::from(group.name()))
        .collect();
    assert_eq!(ids, [4588, 29, 23]);
    assert_eq!(
        handshake_in_memory("4588,29,23", &cert, &fingerprint),
        "4588"
    );
    assert_eq!(handshake_in_memory("29", &cert, &fingerprint), "29");
}
