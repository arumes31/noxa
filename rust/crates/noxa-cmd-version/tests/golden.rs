//! Repeats every line of rust/golden/cmd-version/golden.txt, which the Go
//! cmd/version binary printed (see gen.go there for the format).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use noxa_version::DECLARED_RELEASE;

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/cmd-version/golden.txt"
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

fn decode_args(raw: &str) -> Vec<String> {
    if raw == "-" {
        return Vec::new();
    }
    raw.split(',').map(text).collect()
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
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_declarations(root: &Path, ver: &str) {
    write_file(&root.join("VERSION"), &format!("{ver}\n"), 0o644);
    write_file(&root.join("go.mod"), "module noxa\n\ngo 1.27.5\n", 0o644);
    write_file(
        &root.join("client/frontend/package.json"),
        &format!("{{\"name\":\"noxa\",\"version\":\"{ver}\"}}\n"),
        0o644,
    );
    write_file(
        &root.join("client/frontend/package-lock.json"),
        &format!(
            "{{\"name\":\"noxa\",\"version\":\"{ver}\",\"packages\":{{\"\":{{\"version\":\"{ver}\"}}}}}}\n"
        ),
        0o644,
    );
    write_file(
        &root.join("client/wails.json"),
        &format!("{{\"info\":{{\"productVersion\":\"{ver}\"}}}}\n"),
        0o644,
    );
    write_file(
        &root.join("client/go.mod"),
        &format!("module noxa/client\n\nrequire (\n\tnoxa v{ver}\n)\n"),
        0o644,
    );
}

fn build_scenario(base: &Path, name: &str) -> (PathBuf, PathBuf) {
    let root = base.join(name);
    fs::create_dir_all(&root).expect("mkdir");
    let mut start = root.clone();
    let rel = DECLARED_RELEASE;
    match name {
        "repo-clean" => {
            write_declarations(&root, rel);
            run_git(&root, &["init", "-b", "main"]);
            run_git(&root, &["add", "."]);
            run_git(&root, &["commit", "-m", "initial"]);
        }
        "repo-nested" => {
            write_declarations(&root, rel);
            run_git(&root, &["init", "-b", "main"]);
            run_git(&root, &["add", "."]);
            run_git(&root, &["commit", "-m", "initial"]);
            let nested = root.join("sub/dir");
            fs::create_dir_all(&nested).expect("mkdir");
            start = nested;
        }
        "repo-release" => {
            write_declarations(&root, rel);
            run_git(&root, &["init", "-b", "main"]);
            run_git(&root, &["add", "."]);
            run_git(&root, &["commit", "-m", "initial"]);
            run_git(&root, &["tag", "-a", &format!("v{rel}"), "-m", "release"]);
        }
        "repo-dirty" => {
            write_declarations(&root, rel);
            run_git(&root, &["init", "-b", "main"]);
            run_git(&root, &["add", "."]);
            run_git(&root, &["commit", "-m", "initial"]);
            write_file(&root.join("extra.txt"), "dirty\n", 0o644);
        }
        "repo-archive" => {
            write_declarations(&root, rel);
        }
        "repo-check-mismatch" => {
            write_declarations(&root, rel);
            write_file(
                &root.join("client/frontend/package.json"),
                "{\"version\":\"0.0.1\"}\n",
                0o644,
            );
            write_file(
                &root.join("client/wails.json"),
                "{\"info\":{\"productVersion\":\"0.0.2\"}}\n",
                0o644,
            );
        }
        "repo-check-lock-inconsistent" => {
            write_declarations(&root, rel);
            write_file(
                &root.join("client/frontend/package-lock.json"),
                &format!(
                    "{{\"version\":\"{rel}\",\"packages\":{{\"\":{{\"version\":\"0.0.9\"}}}}}}\n"
                ),
                0o644,
            );
        }
        "repo-check-gomod-zero" => {
            write_declarations(&root, rel);
            write_file(&root.join("client/go.mod"), "module noxa/client\n", 0o644);
        }
        "repo-check-gomod-dup" => {
            write_declarations(&root, rel);
            write_file(
                &root.join("client/go.mod"),
                &format!("module noxa/client\nrequire noxa v{rel}\nrequire noxa v{rel}\n"),
                0o644,
            );
        }
        "repo-check-json-multi" => {
            write_declarations(&root, rel);
            write_file(
                &root.join("client/frontend/package.json"),
                &format!("{{\"version\":\"{rel}\"}}{{}}\n"),
                0o644,
            );
        }
        "repo-no-gomod" => {
            write_file(&root.join("VERSION"), &format!("{rel}\n"), 0o644);
        }
        _ => panic!("unknown scenario: {name}"),
    }
    (root, start)
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = fs::read_to_string(GOLDEN).expect("golden file");
    let scratch = TempDir::new("noxa-cmd-version-golden");
    let mut built: HashMap<String, (PathBuf, PathBuf)> = HashMap::new();
    let bin = env!("CARGO_BIN_EXE_noxa-cmd-version");
    let mut read = 0;

    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("=>");
        let parts: Vec<&str> = call.split('\t').collect();
        let got = match parts.as_slice() {
            ["cmd", scenario_hex, args_hex] => {
                let scenario = text(scenario_hex);
                let args = decode_args(args_hex);
                let (root, start) = built
                    .entry(scenario.clone())
                    .or_insert_with(|| build_scenario(&scratch.0, &scenario));
                let out = Command::new(bin)
                    .arg("-root")
                    .arg(start.as_os_str())
                    .args(&args)
                    .output()
                    .expect("run noxa-cmd-version");
                if out.status.success() {
                    let stdout = String::from_utf8(out.stdout).expect("utf8");
                    format!("ok\t{}", h(&stdout))
                } else {
                    let stderr = String::from_utf8(out.stderr).expect("utf8");
                    let normalized = stderr.replace(&root.display().to_string(), "<root>");
                    format!("error\t{}", h(&normalized))
                }
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_number}: {call}");
        read += 1;
    }
    assert_eq!(read, golden.bytes().filter(|&b| b == b'\n').count());
    println!("golden cmd-version: {read} lines");
}
