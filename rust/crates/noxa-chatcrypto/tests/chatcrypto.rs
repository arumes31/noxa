//! The tests of `internal/chatcrypto/chatcrypto_test.go` and the seeds of its
//! fuzz test. The ring is the single point where losing or mis-parsing key
//! material silently orphans every stored ciphertext, so every failure mode
//! here must be loud. The recorded cases in rust/chatcrypto-rs cover the
//! ring from the environment; the key file is covered here only.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_chatcrypto::{Error, KekRing, WRAPPED_LEN, deterministic, load_kek_ring};
use sha2::{Digest, Sha256};

/// Encodes 32 distinct raw bytes as one KEK value.
fn b64_key(fill: u8) -> String {
    STANDARD.encode(std::array::from_fn::<u8, 32, _>(|i| {
        fill.wrapping_add(i as u8)
    }))
}

/// A fresh directory that only this test uses.
fn temp_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "noxa-chatcrypto-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let _ = (path, mode);
}

/// Writes a ring file and returns its path.
fn write_ring(lines: &[&str]) -> PathBuf {
    let path = temp_dir().join("chat_master.key");
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    set_mode(&path, 0o600);
    path
}

fn load(lines: &[&str]) -> Result<KekRing, Error> {
    load_kek_ring(&write_ring(lines), "", false)
}

fn message(result: Result<KekRing, Error>) -> String {
    result.err().expect("the ring must not load").to_string()
}

/// The base guarantee: a scope key survives the wrap/unwrap cycle byte for
/// byte, and the wrapped form is exactly the layout the database column and
/// the store's length check assume.
#[test]
fn kek_wrap_unwrap_round_trip() {
    let ring = load(&[&format!("1:{}", b64_key(7))]).unwrap();
    let scope: [u8; 32] = std::array::from_fn(|i| 200 - i as u8);
    let (kek_id, wrapped) = ring.wrap(&scope).unwrap();
    assert_eq!((kek_id, ring.newest_id()), (1, 1));
    assert_eq!(wrapped.len(), WRAPPED_LEN);
    assert_eq!(ring.unwrap(kek_id, &wrapped).unwrap(), scope);

    // A second wrap of the same key must not repeat the nonce.
    let (_, wrapped2) = ring.wrap(&scope).unwrap();
    assert_ne!(wrapped2[..24], wrapped[..24], "wrap nonce repeated");

    // Tamper and truncation are both refused rather than returning garbage.
    let mut bad = wrapped.clone();
    *bad.last_mut().unwrap() ^= 0xff;
    assert!(matches!(ring.unwrap(kek_id, &bad), Err(Error::Unwrap)));
    assert!(matches!(
        ring.unwrap(kek_id, &wrapped[..WRAPPED_LEN - 1]),
        Err(Error::WrappedLength(71))
    ));
    assert!(matches!(
        ring.unwrap(2, &wrapped),
        Err(Error::UnknownKek(2))
    ));
}

/// The append-only rotation rule: adding a KEK must never make
/// already-stored generations unreadable.
#[test]
fn kek_rotation_unwraps_older_generations() {
    let old = load(&[&format!("1:{}", b64_key(1))]).unwrap();
    let mut scope = [0; 32];
    scope[0] = 0xab;
    let (kek_id, wrapped) = old.wrap(&scope).unwrap();

    let rotated = load(&[
        "# rotated",
        "",
        &format!("1:{}", b64_key(1)),
        &format!("2:{}", b64_key(9)),
    ])
    .unwrap();
    assert_eq!(rotated.newest_id(), 2);
    assert_eq!(rotated.ids(), [1, 2]);
    assert_eq!(
        rotated.unwrap(kek_id, &wrapped).unwrap(),
        scope,
        "old generation unreadable after rotation"
    );
    assert_eq!(rotated.wrap(&scope).unwrap().0, 2);
    // The retired ring must not be able to open the new generation's KEK id.
    assert!(
        old.unwrap(2, &wrapped).is_err(),
        "stale ring claimed to hold kek 2"
    );
    // A duplicate id is corruption, not a merge.
    let duplicate = message(load(&[
        &format!("1:{}", b64_key(1)),
        &format!("1:{}", b64_key(2)),
    ]));
    assert!(
        duplicate.ends_with("line 2: key id 1 appears twice"),
        "{duplicate}"
    );
}

/// The startup decision: with generations in the database and no ring,
/// booting would orphan them, so it must fail; with an empty database it may
/// mint one, private to the owner.
#[test]
fn missing_kek_fails_closed() {
    let missing = temp_dir().join("keys").join("chat_master.key");
    let err = message(load_kek_ring(&missing, "", false));
    assert_eq!(
        err,
        format!(
            "chat master key missing: stored scope key generations cannot be unwrapped; restore {} \
             (or set NOXA_CHAT_MASTER_KEY) — it is backed up with the database; to abandon all chat \
             history instead, run with --reset-chat-keys",
            missing.display()
        )
    );

    let ring = load_kek_ring(&missing, "", true).unwrap();
    assert_eq!(ring.newest_id(), 1);
    let info = fs::metadata(&missing).expect("minted ring not written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(info.permissions().mode() & 0o777, 0o600);
        let dir = fs::metadata(missing.parent().unwrap()).unwrap();
        assert_eq!(
            dir.permissions().mode() & 0o077,
            0,
            "key directory open to others"
        );
    }
    // The file is one line, "1:" and 32 bytes in base64, and nothing is left
    // of the staging file.
    assert_eq!(info.len(), 47);
    assert_eq!(fs::read_dir(missing.parent().unwrap()).unwrap().count(), 1);

    // Reloading returns the same material, and creation never clobbers.
    let again = load_kek_ring(&missing, "", true).unwrap();
    assert_eq!(again.fingerprint(), ring.fingerprint());
    let wrapped = ring.wrap(&[9; 32]).unwrap().1;
    assert_eq!(again.unwrap(1, &wrapped).unwrap(), [9; 32]);

    // The environment wins over the file and stays copy-pasteable without an id.
    let env = load_kek_ring(&missing, &b64_key(3), false).unwrap();
    assert_eq!(env.newest_id(), 1);
    assert_ne!(
        env.fingerprint(),
        ring.fingerprint(),
        "env ring did not override the file"
    );
    assert!(matches!(
        load_kek_ring(Path::new(""), "", true),
        Err(Error::NoSource)
    ));
    assert!(matches!(
        load_kek_ring(Path::new(""), " \n", true),
        Err(Error::NoSource)
    ));
}

/// The no-passphrase rule: an unsalted operator-chosen string is
/// dictionary-recoverable from exactly the dump this crate defends against,
/// so it is refused with the generation command.
#[test]
fn kek_rejects_non_32_byte_material() {
    let short = STANDARD.encode([0; 16]);
    let long = STANDARD.encode([0; 64]);
    for bad in ["hunter2", "correct horse battery staple", &short, &long, ""] {
        let err = message(load(&[&format!("1:{bad}")]));
        assert!(
            err.contains("openssl rand -base64 32"),
            "error for {bad:?} lacks the generation hint: {err}"
        );
    }
    // A file with only comments holds no keys and must not load as empty.
    assert!(matches!(load(&["# nothing here"]), Err(Error::NoKeys(_))));
    // A non-numeric or zero id is refused too: id 0 would collide with the
    // "unset" kek_id of a row that was never wrapped.
    for id in ["x", "0", "+1", "-1", "65536", ""] {
        let err = message(load(&[&format!("{id}:{}", b64_key(1))]));
        assert!(
            err.ends_with("line 1: key id must be a positive 16-bit integer"),
            "{id:?}: {err}"
        );
    }
}

/// Keeps the startup log line from doubling as a hash an attacker can
/// compare against any other digest of the same bytes.
#[test]
fn fingerprint_is_domain_separated() {
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let raw = b64_key(5);
    let key = STANDARD.decode(&raw).unwrap();
    let fp = load(&[&format!("1:{raw}")]).unwrap().fingerprint();
    assert_eq!(fp.len(), 16);
    assert_ne!(
        fp,
        hex(&Sha256::digest(&key))[..16],
        "fingerprint is a bare sha256 of the key"
    );
    assert_eq!(
        fp,
        hex(&Sha256::digest(
            [b"voicx-kek-fp-v1".as_slice(), &key].concat()
        ))[..16]
    );
    assert_eq!(load(&[&format!("1:{raw}")]).unwrap().fingerprint(), fp);
    // It tracks the newest key, so a rotation is visible in the boot log.
    let rotated = load(&[&format!("1:{raw}"), &format!("2:{}", b64_key(11))]).unwrap();
    assert_ne!(
        rotated.fingerprint(),
        fp,
        "fingerprint did not follow the newest kek"
    );
}

/// A ring readable by other local accounts, or a non-file path, is refused
/// rather than silently trusted.
#[test]
fn load_kek_ring_rejects_unsafe_key_file() {
    let dir = temp_dir();
    let err = message(load_kek_ring(&dir, "", false));
    assert_eq!(
        err,
        format!(
            "chat master key file is unsafe: {} is not a regular file",
            dir.display()
        )
    );
    // A directory is never taken for a missing ring.
    assert!(matches!(
        load_kek_ring(&dir, "", true),
        Err(Error::UnsafeFile(_))
    ));
    #[cfg(unix)]
    for (mode, shown) in [
        (0o644, "644"),
        (0o640, "640"),
        (0o604, "604"),
        (0o700 | 0o010, "710"),
    ] {
        let path = write_ring(&[&format!("1:{}", b64_key(3))]);
        set_mode(&path, mode);
        let err = message(load_kek_ring(&path, "", false));
        let want = format!(
            "{} permissions {shown} are too broad; want 0600",
            path.display()
        );
        assert_eq!(err, format!("chat master key file is unsafe: {want}"));
    }
}

/// A file that cannot be read is an error of its own, not a missing ring
/// that could be minted again.
#[cfg(unix)]
#[test]
fn unreadable_path_is_not_a_missing_ring() {
    let file = write_ring(&[&format!("1:{}", b64_key(3))]);
    let below = file.join("chat_master.key");
    let err = message(load_kek_ring(&below, "", true));
    assert!(
        err.starts_with(&format!("reading chat master key {}: ", below.display())),
        "{err}"
    );
}

/// The seeds of `FuzzParseRing` with the properties it checks, and the line
/// length limit of Go's `bufio.Scanner`, which is too long to record.
#[test]
fn parse_ring_seeds_and_line_limit() {
    let env = |input: &str| load_kek_ring(Path::new(""), input, false);
    let key1 = STANDARD.encode([0x11; 32]);
    let key2 = STANDARD.encode([0x22; 32]);
    assert!(matches!(env("# comments only\n\n"), Err(Error::NoKeys(_))));
    assert_eq!(env(&key1).unwrap().ids(), [1]);
    assert_eq!(env(&format!("1:{key1}\n2:{key2}\n")).unwrap().ids(), [1, 2]);
    let ring = env(&format!("65535:{key1}\r\n# rotated\r\n7:{key2}")).unwrap();
    assert_eq!((ring.ids(), ring.newest_id()), (vec![7, 65535], 65535));
    assert_eq!(ring.fingerprint().len(), 16);
    for bad in [
        format!("1:{key1}\n1:{key2}"),
        format!("0:{key1}"),
        format!("not-an-id:{key1}"),
        "1:not-base64".into(),
    ] {
        assert!(matches!(env(&bad), Err(Error::Line { .. })), "{bad}");
    }

    let long = |n: usize| "#".repeat(n);
    let too_long = "reading chat master key NOXA_CHAT_MASTER_KEY: bufio.Scanner: token too long";
    assert_eq!(message(env(&"A".repeat(64 * 1024 + 1))), too_long);
    assert_eq!(message(env(&long(64 * 1024))), too_long);
    assert_eq!(
        message(env(&format!("{}\n{key1}", long(64 * 1024)))),
        too_long
    );
    assert_eq!(
        message(env(&format!("{key1}\n{}\n", long(64 * 1024)))),
        too_long
    );
    assert_eq!(
        env(&format!("{}\n{key1}", long(64 * 1024 - 1)))
            .unwrap()
            .ids(),
        [1]
    );
    assert_eq!(
        env(&format!("{key1}\n{}", long(64 * 1024 - 1)))
            .unwrap()
            .ids(),
        [1]
    );
    // An earlier bad line is reported before the long one is reached.
    let err = message(env(&format!("1:x\n{}", long(64 * 1024))));
    assert!(
        err.starts_with("chat master key NOXA_CHAT_MASTER_KEY line 1: "),
        "{err}"
    );
}

/// Go's errors when the operating system gives no random numbers, and the
/// nonce where the caller gives it. The comparison with Go never reaches
/// the errors: its reader does not fail, because Go ends the program there.
#[test]
fn random_failure_is_an_error() {
    let ring = load(&[&format!("1:{}", b64_key(7))]).unwrap();
    let mut none = |_: &mut [u8]| Err(getrandom::Error::UNSUPPORTED);
    let err = deterministic::wrap(&ring, &[1; 32], &mut none).unwrap_err();
    assert!(matches!(err, Error::Random { .. }));
    let text = err.to_string();
    assert!(text.starts_with("generating wrap nonce: "), "{text}");

    let missing = temp_dir().join("keys").join("chat_master.key");
    let err = message(deterministic::load_kek_ring(&missing, "", true, &mut none));
    assert!(err.starts_with("generating chat master key: "), "{err}");
    assert!(!missing.exists());

    let mut fixed = |buf: &mut [u8]| {
        buf.fill(5);
        Ok(())
    };
    let (id, wrapped) = deterministic::wrap(&ring, &[1; 32], &mut fixed).unwrap();
    assert_eq!((id, &wrapped[..24]), (1, [5; 24].as_slice()));
    assert_eq!(ring.unwrap(1, &wrapped).unwrap(), [1; 32]);
}

/// Where Go puts the ring for a path that is not clean: `filepath.Dir`
/// cleans it by its text. The answers are those of Go 1.27.5 on Linux.
#[cfg(unix)]
#[test]
fn key_path_is_cleaned_like_go() {
    let root = temp_dir();
    let at = |rest: &str| PathBuf::from(format!("{}/{rest}", root.display()));
    let create = |rest: &str| load_kek_ring(&at(rest), "", true);

    // A trailing slash: the directory is made, the ring cannot be linked
    // onto it, and nothing is left of the staging file.
    let err = message(create("c/d/"));
    let want = format!("creating chat master key {}: ", at("c/d/").display());
    assert!(err.starts_with(&want), "{err}");
    assert_eq!(fs::read_dir(at("c/d")).unwrap().count(), 0);

    // ".." after a directory that is not there: Go makes "x" only.
    let err = message(create("x/missing/../k"));
    let want = format!(
        "creating chat master key {}: ",
        at("x/missing/../k").display()
    );
    assert!(err.starts_with(&want), "{err}");
    assert!(at("x").is_dir() && !at("x/missing").exists());
    assert_eq!(fs::read_dir(at("x")).unwrap().count(), 0);

    fs::create_dir_all(at("y/there")).unwrap();
    for (path, file) in [("y/there/../k", "y/k"), ("z//k", "z/k"), ("./q/./k", "q/k")] {
        create(path).unwrap();
        assert!(at(file).is_file(), "{path}");
    }

    fs::create_dir_all(at("a/b")).unwrap();
    assert_eq!(
        message(create("a/b/")),
        format!(
            "chat master key file is unsafe: {} is not a regular file",
            at("a/b/").display()
        )
    );
}

/// The ring is private to the owner whatever the umask: Go sets the mode
/// after creating the file, and so does the port. The umask belongs to the
/// process, so the ring is made by this test run again under `umask 377`.
#[cfg(unix)]
#[test]
fn created_ring_is_private_under_any_umask() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "NOXA_CHATCRYPTO_UMASK_TEST";
    if let Some(path) = std::env::var_os(CHILD) {
        load_kek_ring(Path::new(&path), "", true).unwrap();
        return;
    }
    let path = temp_dir().join("chat_master.key");
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg("umask 377 && exec \"$0\" --exact created_ring_is_private_under_any_umask")
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &path)
        .status()
        .unwrap();
    assert!(status.success());
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A directory that cannot be opened is an error of reading, as in Go
/// ("open <path>: permission denied"), not "not a regular file": the port
/// asks nothing about a path it could not open.
#[cfg(unix)]
#[test]
fn unreadable_directory_is_a_reading_error() {
    let dir = temp_dir();
    set_mode(&dir, 0o000);
    let opened = fs::File::open(&dir).is_ok();
    let err = message(load_kek_ring(&dir, "", true));
    set_mode(&dir, 0o700);
    if opened {
        // The superuser opens it all the same, and then it is a directory.
        assert!(err.ends_with("is not a regular file"), "{err}");
    } else {
        let want = format!("reading chat master key {}: ", dir.display());
        assert!(err.starts_with(&want), "{err}");
    }
}
