//! The tests of internal/version: version_test.go, client_minimum_test.go,
//! detect_test.go, detect_integration_test.go, release_test.go, and
//! main_release_test.go.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use noxa_version::{
    ClientMinimum, DECLARED_RELEASE, Metadata, client_recommended, compare, current, current_with,
    detect, development_version, development_version_for_base, is_prerelease, is_release,
    next_release, next_release_for_tags, parse, read_base_version, reader_fingerprint,
    release_module_version, short, source_fingerprint, string,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_test_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, content).expect("write");
}

fn run_test_git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn metadata_versions() {
    let fallback = format!("{DECLARED_RELEASE}-dev+unknown");
    for (version, expected) in [
        ("v0.4.0", "0.4.0"),
        ("0.4.0-dev+gabc1234", "0.4.0-dev+gabc1234"),
        (
            "0.4.0-dev+gabc1234.dirty.hdef5678",
            "0.4.0-dev+gabc1234.dirty.hdef5678",
        ),
        ("0.0.0-dev", fallback.as_str()),
    ] {
        let metadata = Metadata {
            version: version.into(),
            ..Metadata::default()
        };
        assert_eq!(metadata.to_string(), expected);
        assert_eq!(metadata.short(), expected);
    }
}

#[test]
fn current_never_reports_zero_version() {
    let cur = current();
    assert!(
        cur.version.starts_with(&format!("{DECLARED_RELEASE}-dev+")),
        "current().version = {:?}",
        cur.version
    );
    assert_eq!(string(), cur.to_string());
    assert_eq!(short(), cur.short());

    let stamped = Metadata {
        version: "0.0.0".into(),
        ..Metadata::default()
    };
    let fallback = Metadata {
        version: format!("{DECLARED_RELEASE}-dev+bin.habcdef012345"),
        commit: "abc123456789".into(),
        build_date: "2026-01-01T00:00:00Z".into(),
        dirty: true,
        ..Metadata::default()
    };
    let merged = current_with(&stamped, false, &fallback);
    assert_eq!(merged.version, fallback.version);
    assert_eq!(merged.commit, fallback.commit);
    assert_eq!(merged.build_date, fallback.build_date);
    assert!(merged.dirty);
}

#[test]
fn parse_versions() {
    assert_eq!(parse("v0.4.0+87"), ("0.4.0", 87));
    assert_eq!(parse("0.4.0-dev+gabc1234"), ("0.4.0", 0));
    assert_eq!(parse("v1.2.3"), ("1.2.3", 0));
}

#[test]
fn compare_versions() {
    for (candidate, current, expected) in [
        ("v0.4.1", "0.4.0", true),
        ("v0.4.0", "0.5.0", false),
        ("v0.4.0", "0.4.0-dev+gabc", true),
        ("v0.4.0-dev.2", "0.4.0", false),
        ("v0.4.0-rc.10", "0.4.0-rc.2", true),
        ("v0.4.0+new", "0.4.0+old", false),
        ("v1.0.0", "0.9.9", true),
        ("latest", "0.4.0", false),
    ] {
        assert_eq!(
            compare(candidate, current),
            expected,
            "{candidate} {current}"
        );
    }
}

#[test]
fn prerelease_and_release() {
    for (version, expected) in [
        ("v0.4.0-rc.1", true),
        ("0.4.0-dev+gabc", true),
        ("0.4.0", false),
        ("not-semver", false),
    ] {
        assert_eq!(is_prerelease(version), expected, "{version}");
    }
    for (version, expected) in [
        ("0.6.1", true),
        ("v0.6.1+abc", true),
        ("0.6.1-dev+gabc", false),
        ("0.6.1-rc.1", false),
        ("dev", false),
        ("", false),
    ] {
        assert_eq!(is_release(version), expected, "{version}");
    }
}

#[test]
fn development_version_formatting() {
    assert_eq!(
        development_version_for_base("0.4.0", "abc123456789ffff", false, ""),
        "0.4.0-dev+gabc123456789"
    );
    assert_eq!(
        development_version_for_base("0.4.0", "abc123456789ffff", true, "def987654321aaaa"),
        "0.4.0-dev+gabc123456789.dirty.hdef987654321"
    );
    assert_eq!(
        development_version("", false, "abc123456789ffff"),
        format!("{DECLARED_RELEASE}-dev+bin.habc123456789")
    );
}

#[test]
fn release_module_version_rejects_go_pseudo_version() {
    for (value, want) in [
        ("v0.4.0", Some("0.4.0")),
        ("v0.4.0-rc.1", Some("0.4.0-rc.1")),
        ("v0.0.0-20260808015137-996a4344dcd6+dirty", None),
        ("(devel)", None),
        ("latest", None),
    ] {
        assert_eq!(
            release_module_version(value).as_deref(),
            want,
            "release_module_version({value:?})"
        );
    }
}

#[test]
fn reader_fingerprint_deterministic() {
    let first = reader_fingerprint(Cursor::new(b"first"));
    let again = reader_fingerprint(Cursor::new(b"first"));
    let second = reader_fingerprint(Cursor::new(b"second"));
    assert!(!first.is_empty());
    assert_eq!(first, again);
    assert_ne!(first, second);
}

#[test]
fn read_base_version_cases() {
    for (value, want) in [
        ("1.2.3\n", Some("1.2.3")),
        ("v1.2.3", None),
        ("1.2.3-rc.1", None),
        ("1.2", None),
        ("01.2.3", None),
    ] {
        let root = TempDir::new("noxa-version-base");
        write_test_file(&root.0.join("VERSION"), value);
        assert_eq!(
            read_base_version(&root.0).ok().as_deref(),
            want,
            "VERSION={value:?}"
        );
    }
}

#[test]
fn source_fingerprint_tracks_content_and_ignores_outputs() {
    let root = TempDir::new("noxa-version-fp");
    write_test_file(&root.0.join("main.go"), "package main\n");
    let first = source_fingerprint(&root.0).expect("first");

    write_test_file(&root.0.join("main.go"), "package changed\n");
    let second = source_fingerprint(&root.0).expect("second");
    assert_ne!(first, second);

    write_test_file(&root.0.join("dist/generated.js"), "ignored");
    let third = source_fingerprint(&root.0).expect("third");
    assert_eq!(second, third);

    write_test_file(&root.0.join("client/build/info.json"), "first");
    let fourth = source_fingerprint(&root.0).expect("fourth");
    assert_ne!(third, fourth);

    write_test_file(&root.0.join("main.go"), "package main\n");
    fs::remove_dir_all(root.0.join("client")).expect("remove client");
    let reverted = source_fingerprint(&root.0).expect("reverted");
    assert_eq!(first, reverted);
}

#[cfg(unix)]
#[test]
fn source_fingerprint_handles_unix_backslash_filename() {
    let root = TempDir::new("noxa-version-backslash");
    write_test_file(&root.0.join("VERSION"), "0.4.0\n");
    write_test_file(&root.0.join(r"literal\backslash.txt"), "hello\n");
    let first = source_fingerprint(&root.0).expect("hash file with literal backslash");
    write_test_file(&root.0.join(r"literal\backslash.txt"), "changed\n");
    let second = source_fingerprint(&root.0).expect("hash changed backslash file");
    assert_ne!(first, second);
}

#[test]
fn detect_git_states() {
    let root = TempDir::new("noxa-version-git");
    write_test_file(&root.0.join("VERSION"), "0.4.0\n");
    write_test_file(&root.0.join("main.go"), "package main\n");
    write_test_file(&root.0.join(".gitignore"), "ignored/\n");
    run_test_git(&root.0, &["init"]);
    run_test_git(&root.0, &["config", "user.name", "Version Test"]);
    run_test_git(
        &root.0,
        &["config", "user.email", "version-test@example.invalid"],
    );
    run_test_git(&root.0, &["add", "."]);
    run_test_git(&root.0, &["commit", "-m", "initial"]);

    let clean = detect(&root.0).expect("clean");
    assert!(!clean.dirty && clean.version.starts_with("0.4.0-dev+g"));

    let archive_root = root.0.join("ignored/source-archive");
    write_test_file(&archive_root.join("VERSION"), "0.4.0\n");
    write_test_file(&archive_root.join("go.mod"), "module archive\n");
    write_test_file(&archive_root.join("main.go"), "package main\n");
    let archive = detect(&archive_root).expect("archive");
    assert!(archive.version.starts_with("0.4.0-dev+src.h"));

    write_test_file(&root.0.join("ignored/output.bin"), "ignored");
    let ignored = detect(&root.0).expect("ignored");
    assert_eq!(ignored.version, clean.version);
    assert!(!ignored.dirty);

    write_test_file(&root.0.join("main.go"), "package changed\n");
    let dirty = detect(&root.0).expect("dirty");
    assert!(dirty.dirty && dirty.version != clean.version && dirty.version.contains(".dirty.h"));

    run_test_git(&root.0, &["add", "main.go"]);
    let staged = detect(&root.0).expect("staged");
    assert_eq!(staged.version, dirty.version);

    write_test_file(&root.0.join("new.go"), "package main\n");
    let untracked = detect(&root.0).expect("untracked");
    assert_ne!(untracked.version, dirty.version);

    run_test_git(&root.0, &["add", "new.go"]);
    let staged_untracked = detect(&root.0).expect("staged untracked");
    assert_eq!(staged_untracked.version, untracked.version);

    run_test_git(
        &root.0,
        &[
            "restore",
            "--source=HEAD",
            "--staged",
            "--worktree",
            "main.go",
        ],
    );
    run_test_git(&root.0, &["restore", "--staged", "new.go"]);
    fs::remove_file(root.0.join("new.go")).expect("rm new.go");
    let reverted = detect(&root.0).expect("reverted");
    assert_eq!(reverted.version, clean.version);

    fs::remove_file(root.0.join("main.go")).expect("rm main.go");
    let deleted = detect(&root.0).expect("deleted");
    assert!(deleted.dirty && deleted.version != clean.version);

    run_test_git(&root.0, &["add", "-A"]);
    let staged_deletion = detect(&root.0).expect("staged deletion");
    assert_eq!(staged_deletion.version, deleted.version);

    run_test_git(
        &root.0,
        &[
            "restore",
            "--source=HEAD",
            "--staged",
            "--worktree",
            "main.go",
        ],
    );
    fs::rename(root.0.join("main.go"), root.0.join("renamed.go")).expect("rename");
    let renamed = detect(&root.0).expect("renamed");
    run_test_git(&root.0, &["add", "-A"]);
    let staged_rename = detect(&root.0).expect("staged rename");
    assert_eq!(staged_rename.version, renamed.version);

    run_test_git(
        &root.0,
        &["restore", "--source=HEAD", "--staged", "--worktree", "."],
    );
    write_test_file(
        &root.0.join("main.go"),
        "package main\n\n// second commit\n",
    );
    run_test_git(&root.0, &["add", "main.go"]);
    run_test_git(&root.0, &["commit", "-m", "second"]);
    let next_commit = detect(&root.0).expect("next commit");
    assert!(!next_commit.dirty && next_commit.version != clean.version);

    run_test_git(&root.0, &["tag", "-a", "v0.4.0", "-m", "release"]);
    let release = detect(&root.0).expect("release");
    assert_eq!(release.version, "0.4.0");
    assert!(!release.dirty);

    run_test_git(&root.0, &["tag", "v0.4.0-rc.1"]);
    assert!(detect(&root.0).is_err());
    run_test_git(&root.0, &["tag", "-d", "v0.4.0-rc.1"]);

    run_test_git(&root.0, &["tag", "v0.5.0"]);
    assert!(detect(&root.0).is_err());
    run_test_git(&root.0, &["tag", "-d", "v0.5.0"]);

    run_test_git(&root.0, &["tag", "vnot-semver"]);
    assert!(detect(&root.0).is_err());
}

#[test]
fn main_release_tags_and_stable_patch() {
    let root = TempDir::new("noxa-version-main-tags");
    write_test_file(&root.0.join("VERSION"), "0.4.0\n");
    run_test_git(&root.0, &["init"]);
    run_test_git(&root.0, &["config", "user.name", "Version Test"]);
    run_test_git(
        &root.0,
        &["config", "user.email", "version-test@example.invalid"],
    );
    run_test_git(&root.0, &["add", "."]);
    run_test_git(&root.0, &["commit", "-m", "initial"]);

    for (tag, want) in [
        ("v0.4.0-main.9", "0.4.0-main.9"),
        ("v0.4.0-main.10", "0.4.0-main.10"),
        ("v0.4.0", "0.4.0"),
    ] {
        run_test_git(&root.0, &["tag", tag]);
        let metadata = detect(&root.0).expect("detect");
        assert!(!metadata.dirty);
        assert_eq!(metadata.version, want);
    }
    run_test_git(&root.0, &["tag", "v0.4.0-rc.1"]);
    assert!(detect(&root.0).is_err());

    let root2 = TempDir::new("noxa-version-patch");
    write_test_file(&root2.0.join("VERSION"), "0.4.3\n");
    run_test_git(&root2.0, &["init"]);
    run_test_git(&root2.0, &["config", "user.name", "Version Test"]);
    run_test_git(
        &root2.0,
        &["config", "user.email", "version-test@example.invalid"],
    );
    run_test_git(&root2.0, &["add", "."]);
    run_test_git(&root2.0, &["commit", "-m", "initial"]);
    run_test_git(&root2.0, &["tag", "v0.4.2", "HEAD"]);
    assert!(detect(&root2.0).is_err());
    run_test_git(&root2.0, &["tag", "-d", "v0.4.2"]);
    run_test_git(&root2.0, &["tag", "v0.4.4"]);
    let meta = detect(&root2.0).expect("detect 0.4.4");
    assert_eq!(meta.version, "0.4.4");
    assert!(!meta.dirty);
    assert_eq!(next_release(&root2.0).expect("next"), "0.4.5");
}

#[test]
fn next_release_cases() {
    for (name, base, tags, want) in [
        ("initial", "0.4.3", &[][..], Some("0.4.3")),
        (
            "existing stable",
            "0.4.3",
            &["v0.4.1", "v0.4.2", "v0.4.0-main.102"][..],
            Some("0.4.3"),
        ),
        ("next patch", "0.4.3", &["v0.4.3"][..], Some("0.4.4")),
        (
            "numeric ordering",
            "0.4.3",
            &["v0.4.10", "v0.4.9", "v0.4.2"][..],
            Some("0.4.11"),
        ),
        (
            "ignore previews",
            "0.4.3",
            &["v0.4.99-rc.1", "v0.4.3-main.200", "unrelated", "vbad"][..],
            Some("0.4.3"),
        ),
        ("new minor", "0.5.0", &["v0.4.20"][..], Some("0.5.0")),
        ("newer release line", "0.4.3", &["v0.5.0"][..], None),
    ] {
        let got = next_release_for_tags(base, tags);
        assert_eq!(got.ok().as_deref(), want, "{name}");
    }
}

#[test]
fn client_minimum() {
    // configured, server, client, allow; None for a configured value that is invalid.
    for (name, configured, server, client, allow) in [
        ("any legacy", "0.0.0", "unknown", "", Some(true)),
        (
            "any descriptive",
            "0.0.0",
            "unknown",
            "0.5.59 (Windows amd64)",
            Some(true),
        ),
        ("old", "0.5.94", "0.5.95", "0.5.59", Some(false)),
        ("boundary", "0.5.94", "0.5.95", "0.5.94", Some(true)),
        ("newer", "0.5.94", "0.5.95", "0.6.0", Some(true)),
        ("missing", "0.5.94", "0.5.95", "", Some(false)),
        ("unknown", "0.5.94", "0.5.95", "unknown", Some(false)),
        (
            "malformed client",
            "0.5.94",
            "0.5.95",
            "0.5.94.1",
            Some(false),
        ),
        ("leading zero", "0.5.94", "0.5.95", "0.5.094", Some(false)),
        (
            "prerelease below stable",
            "0.5.94",
            "0.5.95",
            "0.5.94-rc.1",
            Some(false),
        ),
        (
            "later prerelease",
            "0.5.94",
            "0.5.95",
            "0.5.95-rc.1",
            Some(true),
        ),
        (
            "prerelease numeric order",
            "0.5.94-rc.10",
            "0.5.95",
            "0.5.94-rc.2",
            Some(false),
        ),
        (
            "metadata ignored",
            "0.5.94+server",
            "0.5.95",
            "v0.5.94+client.123",
            Some(true),
        ),
        (
            "sentinel old",
            "9.9.9",
            "0.5.94+server",
            "0.5.93",
            Some(false),
        ),
        (
            "sentinel equal",
            "9.9.9",
            "0.5.94+server",
            "0.5.94+client",
            Some(true),
        ),
        ("sentinel newer", "9.9.9", "0.5.94", "0.5.95", Some(true)),
        (
            "sentinel prerelease",
            "9.9.9",
            "0.5.94-rc.2",
            "0.5.94-rc.1",
            Some(false),
        ),
        ("sentinel unknown", "9.9.9", "unknown", "99.0.0", None),
        ("sentinel missing", "9.9.9", "", "99.0.0", None),
        ("four part invalid", "9.9.9.9", "0.5.94", "99.0.0", None),
        (
            "exact sentinel only",
            "v9.9.9",
            "0.5.94",
            "0.5.94",
            Some(false),
        ),
        (
            "metadata not sentinel",
            "9.9.9+build",
            "0.5.94",
            "0.5.94",
            Some(false),
        ),
        ("empty invalid", "", "0.5.94", "0.5.94", None),
        ("garbage invalid", "latest", "0.5.94", "0.5.94", None),
    ] {
        let policy = ClientMinimum::new(configured, server);
        assert_eq!(policy.is_err(), allow.is_none(), "{name}");
        let Ok(policy) = policy else { continue };
        let reason = policy.rejection(client);
        assert_eq!(reason.is_empty(), allow == Some(true), "{name}: {reason}");
        let actionable = reason.contains("required >=") && reason.contains("update noXa");
        assert!(
            reason.is_empty() || actionable,
            "{name}: not actionable: {reason}"
        );
    }
}

#[test]
fn client_recommended_versions() {
    for (name, configured, server, want) in [
        ("default is the server version", "", "0.6.1", Some("0.6.1")),
        ("default normalized", "", "v0.6.1+abc", Some("0.6.1+abc")),
        ("dev server recommends nothing", "", "0.6.1-dev", Some("")),
        ("unknown server recommends nothing", "", "unknown", Some("")),
        ("override", "0.6.0", "0.6.1", Some("0.6.0")),
        ("override normalized", "v0.6.0", "0.6.1", Some("0.6.0")),
        ("none disables", "none", "0.6.1", Some("")),
        ("garbage invalid", "latest", "0.6.1", None),
        ("four part invalid", "0.6.0.1", "0.6.1", None),
    ] {
        assert_eq!(client_recommended(configured, server).ok(), want, "{name}");
    }
}
