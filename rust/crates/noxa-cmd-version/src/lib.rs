//! Build metadata CLI for noXa.
//!
//! Calculates noXa build metadata without modifying source files. Shared by
//! local builds, release CI, and container publishing.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use noxa_gocompat_strconv::quote;
use noxa_version::Metadata;
use serde::{Deserialize, Serialize};

/// Error returned by [`run`] and its helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn q(s: &str) -> String {
    quote(s.as_bytes())
}

struct Options {
    format: String,
    root: String,
    check: bool,
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn parse_flags(args: &[String], stderr: &mut dyn Write) -> Result<Options, Error> {
    let mut format = String::from("version");
    let mut root = String::new();
    let mut check = false;
    let mut positional: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            for rest in &args[i + 1..] {
                positional.push(rest);
            }
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            for rest in &args[i..] {
                positional.push(rest);
            }
            break;
        }
        let stripped = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .unwrap_or(arg);
        if stripped.is_empty() || stripped.starts_with('-') || stripped.starts_with('=') {
            let msg = format!("bad flag syntax: {arg}");
            let _ = writeln!(stderr, "{msg}");
            return Err(Error::new(msg));
        }
        let (name, inline_val) = match stripped.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (stripped, None),
        };
        match name {
            "h" | "help" => {
                let _ = writeln!(
                    stderr,
                    "Usage of version:\n  -check\n    \tverify all tracked version declarations\n  -format string\n    \toutput: version, runtime, json, github, docker, base, or next-release (default \"version\")\n  -root string\n    \trepository root (auto-detected by default)"
                );
                return Err(Error::new("flag: help requested"));
            }
            "check" => {
                if let Some(val) = inline_val {
                    check = parse_bool(val).ok_or_else(|| {
                        let msg =
                            format!("invalid boolean value {} for -check: parse error", q(val));
                        let _ = writeln!(stderr, "{msg}");
                        Error::new(msg)
                    })?;
                } else {
                    check = true;
                }
            }
            "format" | "root" => {
                let value = if let Some(val) = inline_val {
                    val.to_string()
                } else {
                    i += 1;
                    if i >= args.len() {
                        let msg = format!("flag needs an argument: -{name}");
                        let _ = writeln!(stderr, "{msg}");
                        return Err(Error::new(msg));
                    }
                    args[i].clone()
                };
                if name == "format" {
                    format = value;
                } else {
                    root = value;
                }
            }
            _ => {
                let msg = format!("flag provided but not defined: -{name}");
                let _ = writeln!(stderr, "{msg}");
                return Err(Error::new(msg));
            }
        }
        i += 1;
    }

    if let Some(first) = positional.first() {
        return Err(Error::new(format!("unexpected argument {}", q(first))));
    }

    Ok(Options {
        format,
        root,
        check,
    })
}

/// Runs the `version` CLI with the given arguments and output writers.
pub fn run(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> Result<(), Error> {
    let opts = parse_flags(args, stderr)?;
    if opts.format == "runtime" && !opts.check {
        writeln!(stdout, "{}", noxa_version::string()).map_err(|e| Error::new(e.to_string()))?;
        return Ok(());
    }

    let project_root = resolve_root(&opts.root)?;
    let metadata = noxa_version::detect(&project_root).map_err(|e| Error::new(e.to_string()))?;
    if opts.check {
        check_declarations(&project_root)?;
    }

    match opts.format.as_str() {
        "version" => {
            writeln!(stdout, "{}", metadata.version).map_err(|e| Error::new(e.to_string()))?;
        }
        "base" => {
            let (base, _) = noxa_version::parse(&metadata.version);
            writeln!(stdout, "{base}").map_err(|e| Error::new(e.to_string()))?;
        }
        "next-release" => {
            let next =
                noxa_version::next_release(&project_root).map_err(|e| Error::new(e.to_string()))?;
            writeln!(stdout, "{next}").map_err(|e| Error::new(e.to_string()))?;
        }
        "json" => {
            write_json(stdout, &metadata)?;
        }
        "runtime" => {
            writeln!(stdout, "{}", noxa_version::string())
                .map_err(|e| Error::new(e.to_string()))?;
        }
        "github" => {
            write_github_environment(stdout, &metadata)?;
        }
        "docker" => {
            for arg in docker_arguments(&metadata) {
                writeln!(stdout, "{arg}").map_err(|e| Error::new(e.to_string()))?;
            }
        }
        other => {
            return Err(Error::new(format!("unknown format {}", q(other))));
        }
    }
    Ok(())
}

fn write_json(stdout: &mut dyn Write, metadata: &Metadata) -> Result<(), Error> {
    #[derive(Serialize)]
    struct JsonMetadata<'a> {
        version: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        build: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        commit: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        build_date: &'a str,
        dirty: bool,
    }
    let payload = JsonMetadata {
        version: &metadata.version,
        build: &metadata.build,
        commit: &metadata.commit,
        build_date: &metadata.build_date,
        dirty: metadata.dirty,
    };
    let rendered = serde_json::to_string_pretty(&payload).map_err(|e| Error::new(e.to_string()))?;
    writeln!(stdout, "{rendered}").map_err(|e| Error::new(e.to_string()))?;
    Ok(())
}

/// Resolves the repository root containing both `VERSION` and `rust/Cargo.toml`,
/// walking up from `value` (or the current working directory when empty).
pub fn resolve_root(value: &str) -> Result<PathBuf, Error> {
    let start = if !value.is_empty() {
        abs_clean(Path::new(value))
    } else {
        std::env::current_dir().map(|p| clean_path(&p))
    }
    .map_err(|e| Error::new(format!("resolving start directory: {e}")))?;

    let mut directory = start;
    loop {
        if file_exists(&directory.join("VERSION"))
            && file_exists(&directory.join("rust").join("Cargo.toml"))
        {
            return Ok(directory);
        }
        let Some(parent) = directory.parent() else {
            return Err(Error::new(
                "could not find repository root containing VERSION and rust/Cargo.toml",
            ));
        };
        if parent == directory {
            return Err(Error::new(
                "could not find repository root containing VERSION and rust/Cargo.toml",
            ));
        }
        directory = parent.to_path_buf();
    }
}

fn abs_clean(path: &Path) -> std::io::Result<PathBuf> {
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

fn file_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| !meta.is_dir())
}

/// Writes GitHub Actions `GITHUB_ENV` / `GITHUB_OUTPUT`-formatted lines for `metadata`.
pub fn write_github_environment(writer: &mut dyn Write, metadata: &Metadata) -> Result<(), Error> {
    let dirty = if metadata.dirty { "true" } else { "false" };
    let prerelease = if noxa_version::is_prerelease(&metadata.version) {
        "true"
    } else {
        "false"
    };
    let values = [
        ("NOXA_VERSION", metadata.version.as_str()),
        ("NOXA_COMMIT", metadata.commit.as_str()),
        ("NOXA_BUILD_DATE", metadata.build_date.as_str()),
        ("NOXA_DIRTY", dirty),
        ("NOXA_PRERELEASE", prerelease),
    ];
    for (name, value) in values {
        if value.contains(['\r', '\n']) {
            return Err(Error::new(format!("{name} contains a newline")));
        }
        writeln!(writer, "{name}={value}").map_err(|e| Error::new(e.to_string()))?;
    }
    Ok(())
}

/// Formats `--build-arg` CLI arguments for Docker builds.
pub fn docker_arguments(metadata: &Metadata) -> Vec<String> {
    let dirty = if metadata.dirty { "true" } else { "false" };
    let values = [
        ("NOXA_VERSION", metadata.version.as_str()),
        ("NOXA_COMMIT", metadata.commit.as_str()),
        ("NOXA_DIRTY", dirty),
        ("NOXA_BUILD_DATE", metadata.build_date.as_str()),
    ];
    let mut parts = Vec::with_capacity(values.len() * 2);
    for (name, value) in values {
        parts.push("--build-arg".to_string());
        parts.push(format!("{name}={value}"));
    }
    parts
}

/// Verifies all tracked version declarations under `root` match `VERSION`.
pub fn check_declarations(root: &Path) -> Result<(), Error> {
    let declared = fs::read_to_string(root.join("VERSION"))
        .map_err(|e| Error::new(format!("reading version declaration: {e}")))?;
    let base = declared.trim();

    let package_version =
        read_json_version(&root.join("client").join("frontend").join("package.json"))?;
    let lock_version = read_lock_version(
        &root
            .join("client")
            .join("frontend")
            .join("package-lock.json"),
    )?;
    let cargo_version = read_rust_workspace_version(&root.join("rust").join("Cargo.toml"))?;

    let checks = [
        (
            "client/frontend/package.json",
            package_version.as_str(),
            base,
        ),
        (
            "client/frontend/package-lock.json",
            lock_version.as_str(),
            base,
        ),
        (
            "rust/Cargo.toml [workspace.package].version",
            cargo_version.as_str(),
            base,
        ),
        (
            "noxa-version DECLARED_RELEASE",
            noxa_version::DECLARED_RELEASE,
            base,
        ),
    ];

    let mut problems: Vec<String> = Vec::new();
    for (name, actual, wanted) in checks {
        if actual != wanted {
            problems.push(format!("{name} is {}, want {}", q(actual), q(wanted)));
        }
    }
    if !problems.is_empty() {
        problems.sort();
        return Err(Error::new(problems.join("; ")));
    }
    Ok(())
}

fn read_json_version(path: &Path) -> Result<String, Error> {
    #[derive(Deserialize, Default)]
    struct Doc {
        #[serde(default)]
        version: Option<String>,
    }
    let doc: Doc = decode_json::<Option<Doc>>(path)?.unwrap_or_default();
    Ok(doc.version.unwrap_or_default())
}

fn read_lock_version(path: &Path) -> Result<String, Error> {
    #[derive(Deserialize, Default)]
    struct Pkg {
        #[serde(default)]
        version: Option<String>,
    }
    #[derive(Deserialize, Default)]
    struct Doc {
        #[serde(default)]
        version: Option<String>,
        #[serde(default)]
        packages: Option<HashMap<String, Option<Pkg>>>,
    }
    let doc: Doc = decode_json::<Option<Doc>>(path)?.unwrap_or_default();
    let version = doc.version.unwrap_or_default();
    let root_version = doc
        .packages
        .as_ref()
        .and_then(|pkgs| pkgs.get(""))
        .and_then(|pkg| pkg.as_ref())
        .and_then(|pkg| pkg.version.as_deref())
        .unwrap_or("");
    if root_version != version {
        return Err(Error::new(format!(
            "{} has inconsistent root versions {} and {}",
            path.display(),
            q(&version),
            q(root_version)
        )));
    }
    Ok(version)
}

fn decode_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Error> {
    let raw = fs::read_to_string(path)
        .map_err(|e| Error::new(format!("opening {}: {e}", path.display())))?;
    let mut stream = serde_json::Deserializer::from_str(&raw).into_iter::<T>();
    let value = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => return Err(Error::new(format!("decoding {}: {e}", path.display()))),
        None => return Err(Error::new(format!("decoding {}: EOF", path.display()))),
    };
    let rest = raw[stream.byte_offset()..].trim_matches([' ', '\t', '\r', '\n']);
    if !rest.is_empty() {
        let mut rest_stream =
            serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
        match rest_stream.next() {
            Some(Ok(_)) => {
                return Err(Error::new(format!(
                    "decoding {}: multiple JSON values",
                    path.display()
                )));
            }
            Some(Err(e)) => {
                return Err(Error::new(format!("decoding {}: {e}", path.display())));
            }
            None => {}
        }
    }
    Ok(value)
}

/// Reads `[workspace.package].version` from a Cargo workspace manifest.
fn read_rust_workspace_version(path: &Path) -> Result<String, Error> {
    let raw = fs::read_to_string(path)
        .map_err(|e| Error::new(format!("reading {}: {e}", path.display())))?;
    parse_workspace_package_version(&raw)
        .map_err(|e| Error::new(format!("parsing {}: {e}", path.display())))
}

fn parse_workspace_package_version(src: &str) -> Result<String, String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut in_workspace_package = false;
    let mut array_depth: usize = 0;
    let mut found: Option<String> = None;

    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if array_depth > 0 {
            update_toml_array_depth(line, &mut array_depth);
            continue;
        }
        if line.starts_with('[') {
            let Some(header) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            else {
                return Err(format!("line {line_no}: malformed table header"));
            };
            // Normalize `[ workspace . package ]` spacing.
            let normalized: String = header.chars().filter(|c| !c.is_whitespace()).collect();
            in_workspace_package = normalized == "workspace.package";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            update_toml_array_depth(line, &mut array_depth);
            continue;
        };
        let value = value.trim();
        update_toml_array_depth(value, &mut array_depth);
        if !in_workspace_package || key.trim() != "version" {
            continue;
        }
        if found.is_some() {
            return Err(format!(
                "line {line_no}: duplicate version in [workspace.package]"
            ));
        }
        let parsed = parse_toml_string(value)
            .map_err(|e| format!("line {line_no}: invalid [workspace.package].version: {e}"))?;
        found = Some(parsed);
    }

    found.ok_or_else(|| "missing [workspace.package].version".to_string())
}

fn update_toml_array_depth(line: &str, depth: &mut usize) {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in line.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '[' => *depth = depth.saturating_add(1),
                ']' => *depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn parse_toml_string(value: &str) -> Result<String, &'static str> {
    if let Some(rest) = value.strip_prefix('\'') {
        let Some(inner) = rest.strip_suffix('\'') else {
            return Err("unterminated literal string");
        };
        if inner.contains('\'') {
            return Err("unexpected single quote");
        }
        return Ok(inner.to_string());
    }
    if let Some(rest) = value.strip_prefix('"') {
        let Some(inner) = rest.strip_suffix('"') else {
            return Err("unterminated basic string");
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    _ => return Err("unsupported escape sequence"),
                }
            } else if c == '"' {
                return Err("unexpected quote inside string");
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    Err("expected quoted string")
}
