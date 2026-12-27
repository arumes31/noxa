//! Repeats every line of rust/golden/version/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it. Go takes any bytes as a version and the port
//! takes text, so a line with a version that is not UTF-8 would fail here.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use noxa_version::{
    ClientMinimum, DECLARED_RELEASE, Metadata, client_recommended, compare, detect, is_prerelease,
    is_release, next_release, parse,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/version/golden.txt"
);

fn text(hex: &str) -> String {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
        .collect();
    String::from_utf8(bytes).expect("text")
}

fn h(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn result(got: Result<&str, noxa_version::Error>) -> String {
    match got {
        Ok(value) => format!("ok\t{}", h(value)),
        Err(error) => format!("error\t{}", h(&error.to_string())),
    }
}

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

fn write_file(path: &Path, content: &str, mode: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, content).expect("write");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    }
    #[cfg(not(unix))]
    let _ = mode;
}

fn run_git(root: &Path, args: &[&str]) {
    let path_env = std::env::var("PATH").unwrap_or_default();
    let dev_null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env_clear()
        .env("PATH", path_env)
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dev_null)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "Version Test")
        .env("GIT_AUTHOR_EMAIL", "version-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Version Test")
        .env("GIT_COMMITTER_EMAIL", "version-test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-02T03:04:05+02:00")
        .env("GIT_COMMITTER_DATE", "2026-01-02T03:04:05+02:00");
    #[cfg(windows)]
    for key in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    let out = cmd.output().expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed:\n{}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(root: &Path, ver: &str) {
    write_file(&root.join("VERSION"), &format!("{ver}\n"), 0o644);
    write_file(&root.join("main.go"), "package main\n", 0o644);
    write_file(&root.join(".gitignore"), "ignored/\n", 0o644);
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial"]);
}

fn build_detect_scenario(base: &Path, name: &str) -> PathBuf {
    let root = base.join(name);
    fs::create_dir_all(&root).expect("mkdir");
    match name {
        "archive-basic" => {
            write_file(&root.join("VERSION"), "0.4.0\n", 0o644);
            write_file(&root.join("main.go"), "package main\n", 0o644);
        }
        "archive-excluded" => {
            write_file(&root.join("VERSION"), "0.4.0\n", 0o644);
            write_file(&root.join("main.go"), "package main\n", 0o644);
            write_file(&root.join("dist/generated.js"), "ignored", 0o644);
            write_file(&root.join("bin/a"), "ignored", 0o644);
            write_file(&root.join("data/b"), "ignored", 0o644);
            write_file(&root.join("node_modules/c"), "ignored", 0o644);
            write_file(&root.join(".cache/d"), "ignored", 0o644);
            write_file(&root.join("client/build/bin/e"), "ignored", 0o644);
            write_file(&root.join("client/frontend/dist/f"), "ignored", 0o644);
            write_file(&root.join(".test-results-full-1/x"), "ignored", 0o644);
            write_file(&root.join("app.exe"), "ignored", 0o644);
            write_file(&root.join("foo.test"), "ignored", 0o644);
            write_file(&root.join(".env"), "SECRET=1", 0o644);
        }
        "archive-tracked-build" => {
            write_file(&root.join("VERSION"), "0.4.0\n", 0o644);
            write_file(&root.join("main.go"), "package main\n", 0o644);
            write_file(&root.join("client/build/info.json"), "first", 0o644);
        }
        "archive-exec-and-symlink" => {
            write_file(&root.join("VERSION"), "0.4.0\n", 0o644);
            write_file(&root.join("run.sh"), "#!/bin/sh\n", 0o755);
            #[cfg(unix)]
            std::os::unix::fs::symlink("VERSION", root.join("link")).expect("symlink");
        }
        "archive-bad-v" => write_file(&root.join("VERSION"), "v1.2.3\n", 0o644),
        "archive-bad-prerelease" => write_file(&root.join("VERSION"), "1.2.3-rc.1\n", 0o644),
        "archive-bad-incomplete" => write_file(&root.join("VERSION"), "1.2\n", 0o644),
        "archive-bad-leading-zero" => write_file(&root.join("VERSION"), "01.2.3\n", 0o644),
        "git-clean" => init_git_repo(&root, "0.4.0"),
        "git-nested-archive" => {
            init_git_repo(&root, "0.4.0");
            let nested = root.join("ignored/source-archive");
            write_file(&nested.join("VERSION"), "0.4.0\n", 0o644);
            write_file(&nested.join("go.mod"), "module archive\n", 0o644);
            write_file(&nested.join("main.go"), "package main\n", 0o644);
            return nested;
        }
        "git-ignored-file" => {
            init_git_repo(&root, "0.4.0");
            write_file(&root.join("ignored/output.bin"), "ignored", 0o644);
        }
        "git-dirty-modified" => {
            init_git_repo(&root, "0.4.0");
            write_file(&root.join("main.go"), "package changed\n", 0o644);
        }
        "git-dirty-staged" => {
            init_git_repo(&root, "0.4.0");
            write_file(&root.join("main.go"), "package changed\n", 0o644);
            run_git(&root, &["add", "main.go"]);
        }
        "git-dirty-untracked" => {
            init_git_repo(&root, "0.4.0");
            write_file(&root.join("main.go"), "package changed\n", 0o644);
            write_file(&root.join("new.go"), "package main\n", 0o644);
        }
        "git-dirty-deleted" => {
            init_git_repo(&root, "0.4.0");
            fs::remove_file(root.join("main.go")).expect("remove");
        }
        "git-tag-main-9" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "v0.4.0-main.9"]);
        }
        "git-tag-main-10" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "v0.4.0-main.9"]);
            run_git(&root, &["tag", "v0.4.0-main.10"]);
        }
        "git-tag-release" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "v0.4.0-main.9"]);
            run_git(&root, &["tag", "v0.4.0-main.10"]);
            run_git(&root, &["tag", "-a", "v0.4.0", "-m", "release"]);
        }
        "git-tag-release-dirty" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "-a", "v0.4.0", "-m", "release"]);
            write_file(&root.join("main.go"), "package changed\n", 0o644);
        }
        "git-tag-ambiguous" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "v0.4.0"]);
            run_git(&root, &["tag", "v0.4.0-rc.1"]);
        }
        "git-tag-below-baseline" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.4.2"]);
        }
        "git-tag-outside-minor" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "v0.5.0"]);
        }
        "git-tag-invalid" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "vnot-semver"]);
        }
        "git-tag-patch-above" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.4.4"]);
        }
        "git-tag-non-v" => {
            init_git_repo(&root, "0.4.0");
            run_git(&root, &["tag", "release-notes"]);
        }
        _ => panic!("unknown detect scenario: {name}"),
    }
    root
}

fn build_next_release_scenario(base: &Path, name: &str) -> PathBuf {
    let root = base.join(name);
    fs::create_dir_all(&root).expect("mkdir");
    match name {
        "next-initial" => init_git_repo(&root, "0.4.3"),
        "next-existing-lower" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.4.1"]);
            run_git(&root, &["tag", "v0.4.2"]);
            run_git(&root, &["tag", "v0.4.0-main.102"]);
        }
        "next-patch" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.4.3"]);
        }
        "next-numeric" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.4.10"]);
            run_git(&root, &["tag", "v0.4.9"]);
            run_git(&root, &["tag", "v0.4.2"]);
        }
        "next-ignore-previews" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.4.99-rc.1"]);
            run_git(&root, &["tag", "v0.4.3-main.200"]);
            run_git(&root, &["tag", "unrelated"]);
            run_git(&root, &["tag", "vbad"]);
        }
        "next-new-minor" => {
            init_git_repo(&root, "0.5.0");
            run_git(&root, &["tag", "v0.4.20"]);
        }
        "next-newer-line" => {
            init_git_repo(&root, "0.4.3");
            run_git(&root, &["tag", "v0.5.0"]);
        }
        "next-bad-version" => {
            init_git_repo(&root, "0.4.3");
            write_file(&root.join("VERSION"), "v0.4.3\n", 0o644);
        }
        _ => panic!("unknown next_release scenario: {name}"),
    }
    root
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = std::fs::read_to_string(GOLDEN).expect("golden file");
    let scratch = TempDir::new("noxa-version-golden");
    let mut read = 0;
    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("=>");
        let fields: Vec<String> = call.split('\t').skip(1).map(text).collect();
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        let got = match (call.split('\t').next().expect("call"), &fields[..]) {
            ("declared", []) => DECLARED_RELEASE.to_string(),
            ("parse", [v]) => {
                let (base, build) = parse(v);
                format!("{}\t{build}", h(base))
            }
            ("prerelease", [v]) => is_prerelease(v).to_string(),
            ("release", [v]) => is_release(v).to_string(),
            ("metadata", [v]) => {
                let metadata = Metadata {
                    version: v.to_string(),
                    build: "5".into(),
                    commit: "abc".into(),
                    build_date: "2026-01-01T00:00:00Z".into(),
                    dirty: true,
                };
                format!("{}\t{}", h(&metadata.to_string()), h(&metadata.short()))
            }
            ("compare", [a, b]) => compare(a, b).to_string(),
            ("minimum", [configured, server]) => {
                let minimum = ClientMinimum::new(configured, server);
                result(
                    minimum
                        .as_ref()
                        .map(ClientMinimum::required)
                        .map_err(|error| *error),
                )
            }
            ("rejection", [configured, server, client]) => {
                let minimum = ClientMinimum::new(configured, server).expect("minimum");
                h(&minimum.rejection(client))
            }
            ("recommended", [configured, server]) => result(client_recommended(configured, server)),
            ("detect", [scenario]) => {
                let dir = build_detect_scenario(&scratch.0, scenario);
                match detect(&dir) {
                    Ok(meta) => format!(
                        "ok\t{}\t{}\t{}\t{}",
                        h(&meta.version),
                        h(&meta.commit),
                        h(&meta.build_date),
                        meta.dirty
                    ),
                    Err(err) => format!("error\t{}", h(&err.to_string())),
                }
            }
            ("next_release", [scenario]) => {
                let dir = build_next_release_scenario(&scratch.0, scenario);
                match next_release(&dir) {
                    Ok(next) => format!("ok\t{}", h(&next)),
                    Err(err) => format!("error\t{}", h(&err.to_string())),
                }
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_number}: {call}");
        read += 1;
    }
    assert_eq!(read, golden.bytes().filter(|&byte| byte == b'\n').count());
    println!("golden version: {read} lines");
}
