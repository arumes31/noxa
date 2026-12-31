//! Filesystem confinement and atomic private file helpers matching Go's
//! `writePrivateFileAtomic`, `openParentRoot`, and `os.UserConfigDir`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

/// Like [`fs::canonicalize`], but without the `\\?\` prefix Windows adds: people
/// see these paths and Explorer refuses them. The prefix stays where the plain
/// path would name something else, such as a file called `aux`.
pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let full = fs::canonicalize(path)?;
    #[cfg(windows)]
    if let Some(plain) = without_verbatim_prefix(&full)
        && fs::canonicalize(&plain).is_ok_and(|resolved| resolved == full)
    {
        return Ok(plain);
    }
    Ok(full)
}

#[cfg(windows)]
fn without_verbatim_prefix(path: &Path) -> Option<PathBuf> {
    let rest = path.to_str()?.strip_prefix(r"\\?\")?;
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}").into());
    }
    matches!(rest.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
        .then(|| rest.into())
}

/// Creates `path`'s parent directory with owner-only permissions (0700 on Unix)
/// and replaces `path` atomically after writing and syncing a temporary 0600 file.
pub fn write_private_file_atomic(path: &Path, raw: &[u8]) -> io::Result<()> {
    write_private_file_atomic_with_mode(path, raw, ".identity-", 0o700)
}

/// Same as [`write_private_file_atomic`], allowing a custom directory mode and
/// temp prefix (e.g. `.settings-` with `0o750`).
pub(crate) fn write_private_file_atomic_with_mode(
    path: &Path,
    raw: &[u8],
    temp_prefix: &str,
    dir_mode: u32,
) -> io::Result<()> {
    write_private_file_atomic_with_rename(path, raw, temp_prefix, dir_mode, |src, dst| {
        fs::rename(src, dst)
    })
}

/// Core atomic writer with an injectable rename step for atomicity tests.
pub(crate) fn write_private_file_atomic_with_rename<F>(
    path: &Path,
    raw: &[u8],
    temp_prefix: &str,
    dir_mode: u32,
    rename_fn: F,
) -> io::Result<()>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
{
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_dir_all_mode(dir, dir_mode)?;

    let (mut file, tmp_path) = create_unique_private_temp(dir, temp_prefix)?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(raw)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = rename_fn(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub(crate) fn create_dir_all_mode(dir: &Path, _mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if !dir.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(_mode);
            builder.create(dir)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

fn create_unique_private_temp(dir: &Path, prefix: &str) -> io::Result<(fs::File, PathBuf)> {
    let mut rnd = [0u8; 8];
    for _ in 0..64 {
        getrandom::fill(&mut rnd).map_err(|e| io::Error::other(e.to_string()))?;
        let name = format!("{prefix}{}.tmp", hex::encode(rnd));
        let candidate = dir.join(name);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary file",
    ))
}

/// Confines a single-file operation to the file's parent directory via
/// `cap_std::fs::Dir` (Rust equivalent of Go's `os.OpenRoot`), preventing a
/// replaced leaf symlink from escaping that directory.
pub fn open_parent_root(path: &Path) -> io::Result<(Dir, OsString)> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path is empty",
        ));
    }
    let clean = clean_path(path);
    let name = clean.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path must name a local file",
        )
    })?;
    if !is_local_file_name(Path::new(name)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path must name a local file",
        ));
    }
    let parent = clean
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = Dir::open_ambient_dir(parent, ambient_authority())?;
    Ok((dir, name.to_os_string()))
}

/// Returns true iff `name` is a single normal path component (matching Go's
/// `filepath.IsLocal(name) && filepath.Base(name) == name`).
pub(crate) fn is_local_file_name(name: &Path) -> bool {
    let s = name.to_string_lossy();
    if s.is_empty() || s == "." || s == ".." || s.contains('/') || s.contains('\\') {
        return false;
    }
    let mut comps = name.components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Lexically cleans a path like Go's `filepath.Clean` (collapsing `.` and `..`
/// where possible without touching the filesystem).
pub(crate) fn clean_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(_) => {
                stack.push(comp);
            }
            Component::RootDir => {
                has_root = true;
                stack.push(comp);
            }
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) => {
                    // Ignore `..` immediately after root (`/..` -> `/`, `C:\..` -> `C:\`).
                }
                _ if !has_root => {
                    // Relative path: preserve leading/unresolved `..` segments.
                    stack.push(Component::ParentDir);
                }
                _ => {}
            },
            Component::Normal(_) => {
                stack.push(comp);
            }
        }
    }
    if stack.is_empty() {
        PathBuf::from(".")
    } else {
        stack.into_iter().collect()
    }
}

/// Returns the default OS user configuration directory, matching Go's
/// `os.UserConfigDir()`.
pub fn user_config_dir() -> io::Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("AppData")
            && !appdata.is_empty()
        {
            return Ok(PathBuf::from(appdata));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "%AppData% is not defined",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home).join("Library/Application Support"));
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "$HOME is not defined",
        ));
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Ok(PathBuf::from(xdg));
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home).join(".config"));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "neither $XDG_CONFIG_HOME nor $HOME are defined",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn canonical_paths_have_no_verbatim_prefix() {
        let dir = std::env::temp_dir();
        let plain = canonicalize(&dir).unwrap();
        assert!(!plain.to_str().unwrap().starts_with(r"\\?\"), "{plain:?}");
        assert_eq!(
            fs::canonicalize(&plain).unwrap(),
            fs::canonicalize(&dir).unwrap()
        );

        for (path, want) in [
            (r"\\?\C:\Users\a", Some(r"C:\Users\a")),
            (r"\\?\UNC\server\share\a", Some(r"\\server\share\a")),
            (r"\\?\Volume{00000000-0000-0000-0000-000000000000}\a", None),
            (r"C:\Users\a", None),
        ] {
            assert_eq!(
                without_verbatim_prefix(Path::new(path)).as_deref(),
                want.map(Path::new)
            );
        }

        // Without the prefix this folder name would lose its last dot.
        let odd = fs::canonicalize(&dir)
            .unwrap()
            .join(format!("noxa-canonical-{}.", std::process::id()));
        fs::create_dir(&odd).unwrap();
        let resolved = canonicalize(&odd);
        fs::remove_dir(&odd).unwrap();
        assert_eq!(resolved.unwrap(), odd);
    }

    #[test]
    fn clean_path_matches_filepath_clean() {
        assert_eq!(clean_path(Path::new("../../a")), PathBuf::from("../../a"));
        assert_eq!(
            clean_path(Path::new("../../../a")),
            PathBuf::from("../../../a")
        );
        assert_eq!(
            clean_path(Path::new("../../secret.json")),
            PathBuf::from("../../secret.json")
        );
        assert_eq!(clean_path(Path::new("/a/../../b")), PathBuf::from("/b"));
        assert_eq!(clean_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(clean_path(Path::new("a/../b")), PathBuf::from("b"));
        assert_eq!(clean_path(Path::new("a/..")), PathBuf::from("."));
        assert_eq!(clean_path(Path::new(".")), PathBuf::from("."));
        assert_eq!(clean_path(Path::new("")), PathBuf::from("."));
        assert_eq!(clean_path(Path::new("a/../../b")), PathBuf::from("../b"));
    }
}
