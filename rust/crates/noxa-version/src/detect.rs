//! Repository version detection, release patch selection, and running-binary
//! metadata (`internal/version/{detect.go,release.go,metadata.go}`).

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use noxa_gocompat_strconv::quote;
use sha2::{Digest, Sha256};

use crate::{DEFAULT_VERSION, Metadata, compare, normalize, parse, semver};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Error returned by [`detect`], [`next_release`], and related repository helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectError(String);

impl DetectError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for DetectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DetectError {}

fn q(s: &str) -> String {
    quote(s.as_bytes())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Returns the metadata embedded in the running binary at compile time via
/// `NOXA_VERSION`, `NOXA_BUILD`, `NOXA_COMMIT`, `NOXA_BUILD_DATE`, and
/// `NOXA_DIRTY`. Missing values fall back to a SHA-256 fingerprint of the
/// running executable so unstamped builds are never reported as `0.0.0`.
pub fn current() -> Metadata {
    let stamped_version = option_env!("NOXA_VERSION").unwrap_or(DEFAULT_VERSION);
    let stamped_build = option_env!("NOXA_BUILD").unwrap_or("");
    let stamped_commit = option_env!("NOXA_COMMIT").unwrap_or("");
    let stamped_date = option_env!("NOXA_BUILD_DATE").unwrap_or("");
    let stamped_dirty = option_env!("NOXA_DIRTY").unwrap_or("");

    let stamped = Metadata {
        version: stamped_version.to_string(),
        build: stamped_build.to_string(),
        commit: stamped_commit.to_string(),
        build_date: stamped_date.to_string(),
        dirty: stamped_dirty == "true",
    };
    let dirty_set = !stamped_dirty.is_empty();
    // Hashing the executable takes most of a client start; a release never needs it.
    if needs_fallback_version(normalize(stamped_version)) {
        current_with(&stamped, dirty_set, runtime_fallback())
    } else {
        current_with(&stamped, dirty_set, &Metadata::default())
    }
}

fn needs_fallback_version(version: &str) -> bool {
    version.is_empty() || version == DEFAULT_VERSION || version.starts_with("0.0.0")
}

/// Merges stamped metadata with a fallback identity following Go's `Current`.
pub fn current_with(stamped: &Metadata, dirty_set: bool, fallback: &Metadata) -> Metadata {
    let mut result = Metadata {
        version: normalize(&stamped.version).to_string(),
        build: stamped.build.clone(),
        commit: stamped.commit.clone(),
        build_date: stamped.build_date.clone(),
        dirty: stamped.dirty,
    };
    if needs_fallback_version(&result.version) {
        result.version = fallback.version.clone();
    }
    if result.commit.is_empty() {
        result.commit = fallback.commit.clone();
    }
    if result.build_date.is_empty() {
        result.build_date = fallback.build_date.clone();
    }
    if !dirty_set {
        result.dirty = fallback.dirty;
    }
    result
}

/// Returns the complete semantic build identity of the running binary.
pub fn string() -> String {
    current().to_string()
}

/// Returns the canonical semantic build identity used in the UI and updates.
pub fn short() -> String {
    current().short()
}

fn runtime_fallback() -> &'static Metadata {
    static FALLBACK: OnceLock<Metadata> = OnceLock::new();
    FALLBACK.get_or_init(|| Metadata {
        version: development_version("", false, &executable_fingerprint()),
        ..Metadata::default()
    })
}

/// Extracts a release module version (rejecting `(devel)` and `0.0.0*`
/// Go VCS pseudo-versions).
pub fn release_module_version(value: &str) -> Option<String> {
    let value = normalize(value);
    if value.is_empty() || value == "(devel)" {
        return None;
    }
    semver(value)?;
    let (base, _) = parse(value);
    if base == "0.0.0" {
        return None;
    }
    Some(value.to_string())
}

/// Builds a development version string on [`DEFAULT_VERSION`].
pub fn development_version(commit: &str, dirty: bool, fingerprint: &str) -> String {
    let mut metadata = String::from("unknown");
    if !commit.is_empty() {
        metadata = format!("g{}", short_revision(commit));
    } else if !fingerprint.is_empty() {
        metadata = format!("bin.h{}", short_revision(fingerprint));
    }
    if dirty {
        metadata.push_str(".dirty");
        if !commit.is_empty() && !fingerprint.is_empty() {
            metadata.push_str(".h");
            metadata.push_str(short_revision(fingerprint));
        }
    }
    format!("{DEFAULT_VERSION}+{metadata}")
}

/// Builds a development version string on an arbitrary `base` release line.
pub fn development_version_for_base(
    base: &str,
    commit: &str,
    dirty: bool,
    fingerprint: &str,
) -> String {
    let mut metadata = String::from("unknown");
    if !commit.is_empty() {
        metadata = format!("g{}", short_revision(commit));
    }
    if dirty {
        metadata.push_str(".dirty");
        if !fingerprint.is_empty() {
            metadata.push_str(".h");
            metadata.push_str(short_revision(fingerprint));
        }
    }
    format!("{base}-dev+{metadata}")
}

fn short_revision(revision: &str) -> &str {
    let revision = revision.trim();
    if revision.len() > 12 {
        let end = revision.floor_char_boundary(12);
        &revision[..end]
    } else {
        revision
    }
}

fn executable_fingerprint() -> String {
    let Ok(path) = std::env::current_exe() else {
        return String::new();
    };
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    reader_fingerprint(file)
}

fn hash_reader(reader: &mut impl Read, hasher: &mut Sha256) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        hasher.update(&buf[..n]);
    }
}

/// Returns the first 12 hex characters of the SHA-256 digest of `reader`,
/// or empty string on read error.
pub fn reader_fingerprint(mut reader: impl Read) -> String {
    let mut hasher = Sha256::new();
    if hash_reader(&mut reader, &mut hasher).is_err() {
        return String::new();
    }
    hex_encode(&hasher.finalize())[..12].to_string()
}

/// Calculates a deterministic version from `VERSION` and the repository
/// state rooted at `root`. It does not modify tracked files.
pub fn detect(root: impl AsRef<Path>) -> Result<Metadata, DetectError> {
    let root = abs_clean(root.as_ref())
        .map_err(|err| DetectError::new(format!("resolving repository root: {err}")))?;
    let base = read_base_version(&root)?;

    let runner = GitRunner { root: &root };
    if runner.run(&["rev-parse", "--is-inside-work-tree"]).is_err() {
        return detect_source_archive(&root, &base);
    }
    let Ok(top_level) = runner.text(&["rev-parse", "--show-toplevel"]) else {
        return detect_source_archive(&root, &base);
    };
    if !same_path(&root, Path::new(top_level.trim())) {
        return detect_source_archive(&root, &base);
    }

    let commit = runner
        .text(&["rev-parse", "HEAD"])
        .map_err(|err| DetectError::new(format!("reading git revision: {err}")))?;
    let build_date = runner
        .text(&["show", "-s", "--format=%cI", "HEAD"])
        .map_err(|err| DetectError::new(format!("reading git commit time: {err}")))?;
    let status = runner
        .run(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ])
        .map_err(|err| DetectError::new(format!("reading git status: {err}")))?;
    let dirty = !status.is_empty();

    let mut result = Metadata {
        version: String::new(),
        build: String::new(),
        commit: commit.trim().to_string(),
        build_date: build_date.trim().to_string(),
        dirty,
    };

    let tag = exact_version_tag(&runner, &base)?;
    if !tag.is_empty() && !dirty {
        result.version = normalize(&tag).to_string();
        return Ok(result);
    }

    let fingerprint = if dirty {
        dirty_fingerprint(&root, &runner)
            .map_err(|err| DetectError::new(format!("fingerprinting dirty source: {err}")))?
    } else {
        String::new()
    };
    result.version = development_version_for_base(&base, &result.commit, dirty, &fingerprint);
    Ok(result)
}

fn detect_source_archive(root: &Path, base: &str) -> Result<Metadata, DetectError> {
    let fingerprint = source_fingerprint(root)
        .map_err(|err| DetectError::new(format!("fingerprinting source archive: {err}")))?;
    Ok(Metadata {
        version: format!("{base}-dev+src.h{}", short_revision(&fingerprint)),
        ..Metadata::default()
    })
}

/// Reads and validates `<root>/VERSION` as plain `MAJOR.MINOR.PATCH`.
pub fn read_base_version(root: impl AsRef<Path>) -> Result<String, DetectError> {
    let raw = fs::read_to_string(root.as_ref().join("VERSION"))
        .map_err(|err| DetectError::new(format!("reading VERSION: {err}")))?;
    let base = raw.trim();
    if semver(base).is_none() || base.contains(['+', '-']) || base.starts_with('v') {
        return Err(DetectError::new(format!(
            "VERSION must contain MAJOR.MINOR.PATCH, got {}",
            q(base)
        )));
    }
    Ok(base.to_string())
}

/// Selects the next unused stable patch on the `VERSION` release line.
/// Prerelease tags never advance the stable sequence.
pub fn next_release(root: impl AsRef<Path>) -> Result<String, DetectError> {
    let root = root.as_ref();
    let base = read_base_version(root)?;
    let tags_text = (GitRunner { root })
        .text(&["tag", "--list"])
        .map_err(|err| DetectError::new(format!("reading release tags: {err}")))?;
    let tags: Vec<&str> = tags_text.split_whitespace().collect();
    next_release_for_tags(&base, &tags)
}

/// Pure core of [`next_release`] over an explicit list of git tag names.
pub fn next_release_for_tags(base: &str, tags: &[&str]) -> Result<String, DetectError> {
    let Some(baseline) = semver(base) else {
        return Err(DetectError::new(format!(
            "invalid stable release baseline {}",
            q(base)
        )));
    };
    if !baseline.prerelease.is_empty() || base.contains('+') {
        return Err(DetectError::new(format!(
            "invalid stable release baseline {}",
            q(base)
        )));
    }
    let mut patch = baseline.numbers[2];
    for &tag in tags {
        if !tag.starts_with('v') {
            continue;
        }
        let Some(candidate) = semver(tag) else {
            continue;
        };
        if !candidate.prerelease.is_empty() {
            continue;
        }
        if candidate.numbers[0] > baseline.numbers[0]
            || (candidate.numbers[0] == baseline.numbers[0]
                && candidate.numbers[1] > baseline.numbers[1])
        {
            return Err(DetectError::new(format!(
                "stable tag {} is newer than the VERSION release line {}",
                q(tag),
                q(base)
            )));
        }
        if candidate.numbers[0] == baseline.numbers[0]
            && candidate.numbers[1] == baseline.numbers[1]
            && candidate.numbers[2] >= patch
        {
            if candidate.numbers[2] == i64::MAX {
                return Err(DetectError::new(format!(
                    "patch version exhausted for {}",
                    q(tag)
                )));
            }
            patch = candidate.numbers[2] + 1;
        }
    }
    Ok(format!(
        "{}.{}.{}",
        baseline.numbers[0], baseline.numbers[1], patch
    ))
}

fn abs_clean(path: &Path) -> io::Result<PathBuf> {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(clean_path(&full))
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => {
                has_root = true;
                out.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !has_root {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn equal_fold(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = clean_path(a);
    let b = clean_path(b);
    if let (Some(sa), Some(sb)) = (a.to_str(), b.to_str())
        && equal_fold(sa, sb)
    {
        return true;
    }
    match (fs::canonicalize(&a), fs::canonicalize(&b)) {
        (Ok(ra), Ok(rb)) => match (ra.to_str(), rb.to_str()) {
            (Some(sa), Some(sb)) => equal_fold(sa, sb),
            _ => ra == rb,
        },
        _ => false,
    }
}

struct GitRunner<'a> {
    root: &'a Path,
}

impl GitRunner<'_> {
    fn run(&self, args: &[&str]) -> Result<Vec<u8>, DetectError> {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(self.root)
            .arg("--no-optional-locks")
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|err| DetectError::new(format!("git {}: {err}", args.join(" "))))?;

        let mut stdout_pipe = child.stdout.take().expect("piped stdout");
        let mut stderr_pipe = child.stderr.take().expect("piped stderr");
        let out_thread = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let err_thread = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + GIT_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_thread.join();
                        let _ = err_thread.join();
                        return Err(DetectError::new(format!(
                            "git {}: context deadline exceeded",
                            args.join(" ")
                        )));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(DetectError::new(format!("git {}: {err}", args.join(" "))));
                }
            }
        };

        let stdout = out_thread.join().unwrap_or_default();
        let stderr = err_thread.join().unwrap_or_default();
        if !status.success() {
            let message = String::from_utf8_lossy(&stderr).trim().to_string();
            if !message.is_empty() {
                return Err(DetectError::new(format!(
                    "git {}: {message}",
                    args.join(" ")
                )));
            }
            return Err(DetectError::new(format!(
                "git {}: exit status {}",
                args.join(" "),
                status.code().unwrap_or(1)
            )));
        }
        Ok(stdout)
    }

    fn text(&self, args: &[&str]) -> Result<String, DetectError> {
        let bytes = self.run(args)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn exact_version_tag(runner: &GitRunner<'_>, base: &str) -> Result<String, DetectError> {
    let output = runner
        .text(&["tag", "--points-at", "HEAD", "--format=%(refname:short)"])
        .map_err(|err| DetectError::new(format!("reading git tags: {err}")))?;
    let mut tags: Vec<String> = Vec::new();
    let mut main_tag = String::new();
    let baseline = semver(base).expect("validated base version");

    for tag in output.split_whitespace() {
        if !tag.starts_with('v') {
            continue;
        }
        let normalized = normalize(tag);
        let Some(candidate) = semver(normalized) else {
            return Err(DetectError::new(format!(
                "release tag {} is not valid semantic versioning",
                q(tag)
            )));
        };
        let (tag_base, _) = parse(normalized);
        if candidate.numbers[0] != baseline.numbers[0]
            || candidate.numbers[1] != baseline.numbers[1]
            || candidate.numbers[2] < baseline.numbers[2]
        {
            return Err(DetectError::new(format!(
                "release tag {} is outside the patch release line starting at VERSION {}",
                q(tag),
                q(base)
            )));
        }
        let prefix = format!("{tag_base}-main.");
        if let Some(run) = normalized.strip_prefix(&prefix)
            && !run.is_empty()
            && run.bytes().all(|b| b.is_ascii_digit())
        {
            if main_tag.is_empty() || compare(tag, &main_tag) {
                main_tag = tag.to_string();
            }
            continue;
        }
        tags.push(tag.to_string());
    }
    if tags.len() > 1 {
        return Err(DetectError::new(format!(
            "multiple release tags point at HEAD: {}",
            tags.join(", ")
        )));
    }
    if tags.len() == 1 {
        return Ok(tags.remove(0));
    }
    Ok(main_tag)
}

fn dirty_fingerprint(root: &Path, runner: &GitRunner<'_>) -> Result<String, DetectError> {
    let files_output = runner.run(&[
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
        "--",
        ".",
    ])?;
    let mut files = split_null(&files_output);
    files.sort();

    let mut hasher = Sha256::new();
    for name in &files {
        let full = root.join(from_slash(name));
        match fs::symlink_metadata(&full) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(DetectError::new(format!("reading {}: {err}", q(name)))),
            Ok(_) => {}
        }
        hash_path(&mut hasher, root, name)?;
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// Computes the deterministic SHA-256 fingerprint of a source tree outside git.
pub fn source_fingerprint(root: impl AsRef<Path>) -> Result<String, DetectError> {
    let root = root.as_ref();
    let mut hasher = Sha256::new();
    walk_source(root, root, &mut hasher)?;
    Ok(hex_encode(&hasher.finalize()))
}

fn walk_source(root: &Path, dir: &Path, hasher: &mut Sha256) -> Result<(), DetectError> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .map_err(|err| DetectError::new(err.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| DetectError::new(err.to_string()))?;
    entries.sort_by_key(fs::DirEntry::file_name);

    for entry in entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .map_err(|err| DetectError::new(err.to_string()))?;
        let name = to_slash(rel);
        let file_type = entry
            .file_type()
            .map_err(|err| DetectError::new(err.to_string()))?;
        if file_type.is_dir() {
            if excluded_source_directory(&name) {
                continue;
            }
            walk_source(root, &path, hasher)?;
            continue;
        }
        if excluded_source_file(&name) {
            continue;
        }
        hash_path(hasher, root, &name)?;
    }
    Ok(())
}

fn excluded_source_directory(name: &str) -> bool {
    let trimmed = name.trim_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if matches!(base, ".git" | ".cache" | "node_modules") || base.starts_with(".test-results-full-")
    {
        return true;
    }
    matches!(
        trimmed,
        "bin"
            | "data"
            | "dist"
            | "graphify-out"
            | "out"
            | "temp"
            | "rust/target"
            | "internal/e2ee/ratchet/rust/target"
            | "client/build/bin"
            | "client/frontend/dist"
            | "client/frontend/playwright-report"
            | "client/frontend/test-results"
    )
}

fn excluded_source_file(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    base == ".env" || base.ends_with(".exe") || base.ends_with(".test")
}

fn clean_rel_slash(name: &str) -> String {
    #[cfg(windows)]
    let is_abs = name.starts_with('/') || name.starts_with('\\');
    #[cfg(not(windows))]
    let is_abs = name.starts_with('/');

    let mut parts: Vec<&str> = Vec::new();
    #[cfg(windows)]
    let split = name.split(['/', '\\']);
    #[cfg(not(windows))]
    let split = name.split('/');

    for part in split {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|&last| last != "..") => {
                parts.pop();
            }
            ".." if is_abs => {}
            _ => parts.push(part),
        }
    }
    match (is_abs, parts.is_empty()) {
        (true, _) => format!("/{}", parts.join("/")),
        (false, true) => ".".to_string(),
        (false, false) => parts.join("/"),
    }
}

fn is_safe_rel_path(clean: &str) -> bool {
    if clean == "." || clean.starts_with('/') || clean == ".." || clean.starts_with("../") {
        return false;
    }
    let rel = from_slash(clean);
    if rel.is_absolute() {
        return false;
    }
    !rel.components().any(|c| {
        matches!(
            c,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    })
}

fn hash_path(hasher: &mut Sha256, root: &Path, name: &str) -> Result<(), DetectError> {
    let clean = clean_rel_slash(name);
    if !is_safe_rel_path(&clean) {
        return Err(DetectError::new(format!(
            "unsafe repository path {}",
            q(name)
        )));
    }
    let path = root.join(from_slash(&clean));
    let meta = fs::symlink_metadata(&path)
        .map_err(|err| DetectError::new(format!("reading {}: {err}", q(name))))?;
    hasher.update(clean.as_bytes());
    hasher.update(b"\x00");
    hasher.update(go_file_mode_string(&meta).as_bytes());
    hasher.update(b"\x00");

    if meta.file_type().is_symlink() {
        let target = fs::read_link(&path)
            .map_err(|err| DetectError::new(format!("reading symlink {}: {err}", q(name))))?;
        hasher.update(target.to_string_lossy().as_bytes());
        hasher.update(b"\x00");
        return Ok(());
    }

    let mut file = fs::File::open(&path)
        .map_err(|err| DetectError::new(format!("opening {}: {err}", q(name))))?;
    hash_reader(&mut file, hasher)
        .map_err(|err| DetectError::new(format!("hashing {}: {err}", q(name))))?;
    hasher.update(b"\x00");
    Ok(())
}

/// Formats file metadata identically to Go's `io/fs.FileMode.String()`.
#[cfg(unix)]
fn go_file_mode_string(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;

    let raw = meta.mode();
    let mut go_mode: u32 = raw & 0o777;
    const S_IFMT: u32 = 0o170_000;
    const S_IFIFO: u32 = 0o010_000;
    const S_IFCHR: u32 = 0o020_000;
    const S_IFDIR: u32 = 0o040_000;
    const S_IFBLK: u32 = 0o060_000;
    const S_IFREG: u32 = 0o100_000;
    const S_IFLNK: u32 = 0o120_000;
    const S_IFSOCK: u32 = 0o140_000;
    const S_ISVTX: u32 = 0o001_000;
    const S_ISGID: u32 = 0o002_000;
    const S_ISUID: u32 = 0o004_000;

    match raw & S_IFMT {
        S_IFBLK => go_mode |= 1 << (31 - 5), // ModeDevice
        S_IFCHR => go_mode |= (1 << (31 - 5)) | (1 << (31 - 10)), // ModeDevice | ModeCharDevice
        S_IFDIR => go_mode |= 1 << 31,       // ModeDir
        S_IFIFO => go_mode |= 1 << (31 - 6), // ModeNamedPipe
        S_IFLNK => go_mode |= 1 << (31 - 4), // ModeSymlink
        S_IFREG => {}
        S_IFSOCK => go_mode |= 1 << (31 - 7), // ModeSocket
        _ => go_mode |= 1 << (31 - 12),       // ModeIrregular
    }
    if raw & S_ISUID != 0 {
        go_mode |= 1 << (31 - 8);
    }
    if raw & S_ISGID != 0 {
        go_mode |= 1 << (31 - 9);
    }
    if raw & S_ISVTX != 0 {
        go_mode |= 1 << (31 - 11);
    }

    format_go_file_mode(go_mode)
}

#[cfg(not(unix))]
fn go_file_mode_string(meta: &fs::Metadata) -> String {
    let mut go_mode: u32 = if meta.permissions().readonly() {
        0o444
    } else {
        0o666
    };
    if meta.file_type().is_symlink() {
        go_mode |= 1 << (31 - 4);
    } else if meta.is_dir() {
        go_mode |= (1 << 31) | 0o111;
    }
    format_go_file_mode(go_mode)
}

fn format_go_file_mode(mode: u32) -> String {
    const PREFIX: &[u8] = b"dalTLDpSugct?";
    const RWX: &[u8] = b"rwxrwxrwx";
    let mut out = String::with_capacity(16);
    for (i, &c) in PREFIX.iter().enumerate() {
        if mode & (1u32 << (31 - i)) != 0 {
            out.push(c as char);
        }
    }
    if out.is_empty() {
        out.push('-');
    }
    for (i, &c) in RWX.iter().enumerate() {
        if mode & (1u32 << (8 - i)) != 0 {
            out.push(c as char);
        } else {
            out.push('-');
        }
    }
    out
}

fn split_null(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

fn from_slash(name: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in name.split('/') {
        out.push(part);
    }
    out
}

fn to_slash(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_version_does_not_hash_the_executable() {
        for version in ["0.7.71", "0.8.0-rc.1", "0.7.1-dev+gabc"] {
            assert!(!needs_fallback_version(version), "{version}");
        }
        for version in ["", DEFAULT_VERSION, "0.0.0-2026"] {
            assert!(needs_fallback_version(version), "{version}");
        }
    }

    #[test]
    fn clean_rel_slash_and_safety_checks() {
        assert!(!is_safe_rel_path("."));
        assert!(!is_safe_rel_path(".."));
        assert!(!is_safe_rel_path("../secret"));
        assert!(!is_safe_rel_path("/etc/passwd"));
        assert!(is_safe_rel_path("a/b.txt"));

        #[cfg(not(windows))]
        {
            assert_eq!(clean_rel_slash(r"dir\file.txt"), r"dir\file.txt");
            assert!(is_safe_rel_path(&clean_rel_slash(r"dir\file.txt")));
        }

        #[cfg(windows)]
        {
            assert!(!is_safe_rel_path(&clean_rel_slash("C:foo")));
            assert!(!is_safe_rel_path(&clean_rel_slash(r"C:\foo")));
        }
    }
}
