//! Tests of cmd/version (`cmd/version/main_test.go` and full CLI coverage).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use noxa_cmd_version::{
    check_declarations, docker_arguments, linker_flags, resolve_root, run, write_github_environment,
};
use noxa_version::{DECLARED_RELEASE, Metadata};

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

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, content).expect("write");
}

fn write_valid_declarations(root: &Path, ver: &str) {
    write_file(&root.join("VERSION"), &format!("{ver}\n"));
    write_file(&root.join("go.mod"), "module noxa\n\ngo 1.27.5\n");
    write_file(
        &root.join("client/frontend/package.json"),
        &format!("{{\"name\":\"noxa\",\"version\":\"{ver}\"}}\n"),
    );
    write_file(
        &root.join("client/frontend/package-lock.json"),
        &format!(
            "{{\"name\":\"noxa\",\"version\":\"{ver}\",\"packages\":{{\"\":{{\"version\":\"{ver}\"}}}}}}\n"
        ),
    );
    write_file(
        &root.join("client/wails.json"),
        &format!("{{\"info\":{{\"productVersion\":\"{ver}\"}}}}\n"),
    );
    write_file(
        &root.join("client/go.mod"),
        &format!("module noxa/client\n\nrequire (\n\tnoxa v{ver}\n)\n"),
    );
}

#[test]
fn test_linker_flags() {
    let metadata = Metadata {
        version: "0.4.0-dev+gabc1234.dirty.hdef5678".into(),
        commit: "abc1234".into(),
        build_date: "2026-08-08T10:00:00Z".into(),
        dirty: true,
        ..Metadata::default()
    };
    let got = linker_flags(&metadata);
    for expected in [
        "-X=noxa/internal/version.Version=0.4.0-dev+gabc1234.dirty.hdef5678",
        "-X=noxa/internal/version.Commit=abc1234",
        "-X=noxa/internal/version.BuildDate=2026-08-08T10:00:00Z",
        "-X=noxa/internal/version.Dirty=true",
    ] {
        assert!(
            got.contains(expected),
            "linker_flags() = {got:?}, missing {expected:?}"
        );
    }
}

#[test]
fn test_write_github_environment() {
    let metadata = Metadata {
        version: "0.4.0-dev+gabc".into(),
        commit: "abc".into(),
        ..Metadata::default()
    };
    let mut output = Vec::new();
    write_github_environment(&mut output, &metadata).expect("write");
    let text = String::from_utf8(output).expect("utf8");
    for expected in [
        "NOXA_VERSION=0.4.0-dev+gabc\n",
        "NOXA_COMMIT=abc\n",
        "NOXA_DIRTY=false\n",
        "NOXA_PRERELEASE=true\n",
        "NOXA_LDFLAGS=",
    ] {
        assert!(
            text.contains(expected),
            "env = {text:?}, missing {expected:?}"
        );
    }

    let bad = Metadata {
        version: "0.4.0\ninjected".into(),
        ..Metadata::default()
    };
    let mut out2 = Vec::new();
    let err = write_github_environment(&mut out2, &bad).unwrap_err();
    assert_eq!(err.to_string(), "NOXA_VERSION contains a newline");
}

#[test]
fn test_docker_arguments() {
    let metadata = Metadata {
        version: "0.7.1".into(),
        commit: "abc123".into(),
        build_date: "2026-01-01T00:00:00Z".into(),
        dirty: false,
        ..Metadata::default()
    };
    assert_eq!(
        docker_arguments(&metadata),
        vec![
            "--build-arg",
            "NOXA_VERSION=0.7.1",
            "--build-arg",
            "NOXA_COMMIT=abc123",
            "--build-arg",
            "NOXA_DIRTY=false",
            "--build-arg",
            "NOXA_BUILD_DATE=2026-01-01T00:00:00Z",
        ]
    );
}

#[test]
fn test_resolve_root() {
    let root = TempDir::new("noxa-cmd-version-root");
    write_file(&root.0.join("VERSION"), "1.2.3\n");
    write_file(&root.0.join("go.mod"), "module example\n");
    let nested = root.0.join("one/two");
    fs::create_dir_all(&nested).expect("mkdir");
    let got = resolve_root(nested.to_str().unwrap()).expect("resolve");
    assert_eq!(got, root.0);
}

#[test]
fn test_check_declarations_and_runtime_format() {
    let root = TempDir::new("noxa-cmd-version-check");
    write_valid_declarations(&root.0, DECLARED_RELEASE);
    check_declarations(&root.0).expect("valid declarations");

    // Inconsistent package-lock.json
    write_file(
        &root.0.join("client/frontend/package-lock.json"),
        &format!(
            "{{\"version\":\"{DECLARED_RELEASE}\",\"packages\":{{\"\":{{\"version\":\"0.0.1\"}}}}}}\n"
        ),
    );
    let err = check_declarations(&root.0).unwrap_err();
    assert!(err.to_string().contains("inconsistent root versions"));

    // Runtime format without -check needs no repository root.
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run(
        &["-format".into(), "runtime".into()],
        &mut stdout,
        &mut stderr,
    )
    .expect("runtime");
    let out = String::from_utf8(stdout).expect("utf8");
    assert!(out.trim().starts_with(&format!("{DECLARED_RELEASE}-dev+")));
}

#[test]
fn test_binary_invocation() {
    let bin = env!("CARGO_BIN_EXE_noxa-cmd-version");
    let output = Command::new(bin)
        .args(["-format", "runtime"])
        .output()
        .expect("run bin");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .trim()
            .starts_with(&format!("{DECLARED_RELEASE}-dev+"))
    );
}
