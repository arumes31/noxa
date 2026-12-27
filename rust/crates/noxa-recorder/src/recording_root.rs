//! Capability-confined recording root directory hardening, ownership checks,
//! unique artifact creation, and output securing (`recording_root.go`,
//! `recording_owner_unix.go`, `recording_owner_windows.go`,
//! `recording_owner_other.go`).

use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use cap_std::fs::{Dir, OpenOptions, ReadDir};
use noxa_gocompat_time::Time;

use crate::{ErrorKind, RecorderError, format_recording_timestamp, hex_encode};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

/// Retained capability-confined directory handle equivalent to Go's `*os.Root`.
pub struct RecordingRoot {
    dir: Mutex<Option<Dir>>,
}

impl RecordingRoot {
    fn from_dir(dir: Dir) -> Self {
        Self {
            dir: Mutex::new(Some(dir)),
        }
    }

    fn with_dir<T>(
        &self,
        f: impl FnOnce(&Dir) -> Result<T, RecorderError>,
    ) -> Result<T, RecorderError> {
        let guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref dir) = *guard else {
            return Err(RecorderError::other("recording root is closed"));
        };
        f(dir)
    }

    /// Opens `"."` as a standard `std::fs::File` handle pointing to the
    /// retained root directory itself.
    pub fn open_dot_std(&self) -> Result<File, RecorderError> {
        self.with_dir(|dir| {
            dir.open(".")
                .map(cap_std::fs::File::into_std)
                .map_err(|e| RecorderError::other(format!("opening retained recording root: {e}")))
        })
    }

    /// Stats `"."` on the retained directory handle.
    pub fn stat_dot(&self) -> Result<Metadata, RecorderError> {
        let f = self.open_dot_std()?;
        f.metadata()
            .map_err(|e| RecorderError::other(format!("inspecting retained recording root: {e}")))
    }

    /// Opens a streaming directory entry cursor for `"."` (`retention.go`).
    pub fn read_dir_cursor(&self) -> Result<ReadDir, RecorderError> {
        self.with_dir(|dir| {
            dir.entries()
                .map_err(|e| RecorderError::other(format!("reading recording root entries: {e}")))
        })
    }

    /// Inspects `name` inside the root without following symlinks (`root.Lstat`).
    pub fn lstat(&self, name: &str) -> io::Result<cap_std::fs::Metadata> {
        let guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref dir) = *guard else {
            return Err(io::Error::other("recording root is closed"));
        };
        dir.symlink_metadata(name)
    }

    /// Opens an existing file inside the root read-only (`root.Open`).
    pub fn open(&self, name: &str) -> io::Result<File> {
        let guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref dir) = *guard else {
            return Err(io::Error::other("recording root is closed"));
        };
        dir.open(name).map(cap_std::fs::File::into_std)
    }

    /// Opens a file inside the root with custom options (`root.OpenFile`).
    pub fn open_with(&self, name: &str, opts: &OpenOptions) -> io::Result<File> {
        let guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref dir) = *guard else {
            return Err(io::Error::other("recording root is closed"));
        };
        dir.open_with(name, opts).map(cap_std::fs::File::into_std)
    }

    /// Removes a file inside the root (`root.Remove`).
    pub fn remove_file(&self, name: &str) -> io::Result<()> {
        let guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref dir) = *guard else {
            return Err(io::Error::other("recording root is closed"));
        };
        dir.remove_file(name)
    }

    /// Renames `from` to `to` within the same root (`root.Rename`).
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref dir) = *guard else {
            return Err(io::Error::other("recording root is closed"));
        };
        dir.rename(from, dir, to)
    }

    /// Closes the retained directory handle explicitly.
    pub fn close(&self) -> Result<(), RecorderError> {
        let mut guard = self.dir.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        Ok(())
    }
}

/// Resolves `path` to an absolute cleaned path without following symlinks
/// (matching Go's `filepath.Abs` + `filepath.Clean`).
pub(crate) fn abs_clean_path(path: &Path) -> Result<PathBuf, RecorderError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd = std::env::current_dir().map_err(|e| {
            RecorderError::other(format!("resolving current working directory: {e}"))
        })?;
        cwd.join(path)
    };
    Ok(lexical_clean(&joined))
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn is_single_leaf_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    let p = Path::new(name);
    let mut comps = p.components();
    matches!(comps.next(), Some(Component::Normal(s)) if s == OsStr::new(name))
        && comps.next().is_none()
}

/// Reports whether two standard `Metadata` values refer to the same OS file
/// (matching Go's `os.SameFile`).
pub(crate) fn same_file_meta(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        // On non-Unix platforms without unsafe Win32 file-index calls, fall back
        // to file type + size + modified timestamp equality when comparing
        // metadata snapshots of the same path.
        a.file_type() == b.file_type()
            && a.len() == b.len()
            && a.modified().ok() == b.modified().ok()
    }
}

/// Validates platform-specific directory ownership (`recording_owner_*.go`).
fn validate_recording_directory_owner(meta: &Metadata) -> Result<(), String> {
    #[cfg(unix)]
    {
        let euid = rustix::process::geteuid().as_raw();
        let uid = meta.uid();
        if i64::from(uid) != i64::from(euid) {
            return Err(format!(
                "existing recording directory owner {uid} does not match process owner {euid}"
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = meta;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = meta;
        Err("recording directory ownership validation is unsupported on this platform".to_owned())
    }
}

fn is_volume_or_fs_root(dir: &Path) -> bool {
    dir.parent().is_none()
}

fn validate_recording_root_target(dir: &Path) -> Result<(), RecorderError> {
    if !dir.is_absolute() {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "recording directory must resolve to an absolute path",
        ));
    }
    if is_volume_or_fs_root(dir) {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "recording directory must not be a filesystem or volume root",
        ));
    }
    let cwd = std::env::current_dir()
        .map_err(|e| RecorderError::other(format!("resolving current working directory: {e}")))?;
    let cwd_clean = abs_clean_path(&cwd)?;
    if lexical_clean(dir) == cwd_clean {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "recording directory must not be the current working directory",
        ));
    }
    Ok(())
}

fn ensure_recording_directory(dir: &Path) -> Result<bool, RecorderError> {
    match fs::symlink_metadata(dir) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(RecorderError::other(format!(
                "inspecting recording dir before creation: {e}"
            )));
        }
    }
    #[cfg(windows)]
    {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "Windows recording directory must already exist with its acknowledged restricted NTFS DACL",
        ));
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = dir.parent() {
            create_dir_all_0700(parent)
                .map_err(|e| RecorderError::other(format!("creating recording dir parent: {e}")))?;
        }
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(RecorderError::other(format!("creating recording dir: {e}"))),
        }
    }
}

#[cfg(not(windows))]
fn create_dir_all_0700(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_dir_all_0700(parent)?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn validate_existing_recording_directory(meta: &Metadata) -> Result<(), RecorderError> {
    if !meta.is_dir() {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "existing recording path is not a directory",
        ));
    }
    #[cfg(unix)]
    {
        let perm = meta.permissions().mode() & 0o777;
        if perm & 0o077 != 0 {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                format!(
                    "existing recording directory permissions {perm:o} allow group or other access"
                ),
            ));
        }
    }
    validate_recording_directory_owner(meta)
        .map_err(|msg| RecorderError::with_context(ErrorKind::InvalidConfig, msg))?;
    Ok(())
}

fn reject_current_working_directory(dir: &Path, info: &Metadata) -> Result<(), RecorderError> {
    let cwd = std::env::current_dir()
        .map_err(|e| RecorderError::other(format!("resolving current working directory: {e}")))?;
    let cwd_info = fs::metadata(&cwd)
        .map_err(|e| RecorderError::other(format!("inspecting current working directory: {e}")))?;
    if same_file_meta(info, &cwd_info) {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            format!(
                "recording directory must not be the current working directory {:?}",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Opens and hardens a recording root directory (`recording_root.go:openRecordingRoot`).
pub fn open_recording_root(dir: &Path) -> Result<RecordingRoot, RecorderError> {
    let abs = abs_clean_path(dir)?;
    validate_recording_root_target(&abs)?;
    ensure_recording_directory(&abs)?;
    let before = fs::symlink_metadata(&abs)
        .map_err(|e| RecorderError::other(format!("inspecting recording dir: {e}")))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "recording path must be a real directory",
        ));
    }
    validate_existing_recording_directory(&before)?;
    reject_current_working_directory(&abs, &before)?;

    let opened = Dir::open_ambient_dir(&abs, cap_std::ambient_authority())
        .map_err(|e| RecorderError::other(format!("opening recording root: {e}")))?;
    let root = RecordingRoot::from_dir(opened);
    if let Err(err) = verify_opened_recording_root(&root, &before) {
        let _ = root.close();
        return Err(err);
    }
    Ok(root)
}

/// Re-verifies that `dir` still refers to the same real directory as `root`
/// (`recording_root.go:verifyRecordingRoot`).
pub fn verify_recording_root(dir: &Path, root: &RecordingRoot) -> Result<(), RecorderError> {
    let before = fs::symlink_metadata(dir)
        .map_err(|e| RecorderError::other(format!("inspecting recording root path: {e}")))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "recording root path is not a real directory",
        ));
    }
    verify_opened_recording_root(root, &before)
}

pub(crate) fn verify_opened_recording_root(
    root: &RecordingRoot,
    expected: &Metadata,
) -> Result<(), RecorderError> {
    let opened = root.stat_dot()?;
    if !opened.is_dir() || !same_file_meta(expected, &opened) {
        return Err(RecorderError::with_context(
            ErrorKind::InvalidConfig,
            "recording root changed while opening",
        ));
    }
    validate_existing_recording_directory(&opened)?;
    Ok(())
}

/// Returned paths from [`create_recording_paths`].
#[derive(Debug, Clone)]
pub struct CreatedRecordingPaths {
    pub sdp_name: String,
    pub output_name: String,
    pub sdp_path: PathBuf,
    pub out_path: PathBuf,
}

/// Creates a unique `0600` SDP file and reserves a non-colliding output name
/// inside `root` (`recording_root.go:createRecordingPaths`).
pub fn create_recording_paths(
    root: &RecordingRoot,
    dir: &Path,
    channel_id: i64,
    started_at: Time,
    format: &str,
    sdp: &str,
) -> Result<CreatedRecordingPaths, RecorderError> {
    let prefix = format!(
        "channel-{channel_id}-{}-",
        format_recording_timestamp(started_at)
    );
    let (mut file, sdp_name, output_name) = create_unique_recording_files(root, &prefix, format)?;

    let write_res: Result<(), RecorderError> = (|| {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| RecorderError::other(format!("restricting sdp permissions: {e}")))?;
        file.write_all(sdp.as_bytes())
            .map_err(|e| RecorderError::other(format!("writing sdp file: {e}")))?;
        file.sync_all()
            .map_err(|e| RecorderError::other(format!("syncing sdp file: {e}")))?;
        Ok(())
    })();

    drop(file);
    if let Err(err) = write_res {
        let rm_err = root
            .remove_file(&sdp_name)
            .err()
            .filter(|e| e.kind() != io::ErrorKind::NotFound)
            .map(|e| RecorderError::other(e.to_string()));
        return Err(RecorderError::join([Some(err), rm_err]).unwrap());
    }

    Ok(CreatedRecordingPaths {
        sdp_path: dir.join(&sdp_name),
        out_path: dir.join(&output_name),
        sdp_name,
        output_name,
    })
}

fn create_unique_recording_files(
    root: &RecordingRoot,
    prefix: &str,
    format: &str,
) -> Result<(File, String, String), RecorderError> {
    for _ in 0..16 {
        let mut entropy = [0u8; 12];
        getrandom::fill(&mut entropy)
            .map_err(|e| RecorderError::other(format!("generating recording filename: {e}")))?;
        let base = format!("{prefix}{}", hex_encode(&entropy));
        let sdp_name = format!("{base}.sdp");
        let output_name = format!("{base}.{format}");
        match root.lstat(&output_name) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(RecorderError::other(format!(
                    "checking recording output collision: {e}"
                )));
            }
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match root.open_with(&sdp_name, &opts) {
            Ok(file) => return Ok((file, sdp_name, output_name)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(RecorderError::other(format!(
                    "creating unique sdp file: {e}"
                )));
            }
        }
    }
    Err(RecorderError::other(
        "creating unique recording paths: collision retry limit exceeded",
    ))
}

/// Removes startup SDP and partial output files after a failed start; if output
/// removal fails, still attempts [`secure_recording_output`]
/// (`recording_root.go:cleanupFailedRecordingFiles`).
pub fn cleanup_failed_recording_files(
    root: &RecordingRoot,
    sdp_name: &str,
    output_name: &str,
) -> Result<(), RecorderError> {
    let mut errs: Vec<Option<RecorderError>> = Vec::new();
    if let Err(e) = remove_recording_artifact(root, sdp_name) {
        errs.push(Some(RecorderError::wrap("removing startup sdp", e)));
    }
    if let Err(e) = remove_recording_artifact(root, output_name) {
        errs.push(Some(RecorderError::wrap(
            "removing partial recording output",
            e,
        )));
        if let Err(sec_err) = secure_recording_output(root, output_name) {
            errs.push(Some(RecorderError::wrap(
                "securing retained partial output",
                sec_err,
            )));
        }
    }
    match RecorderError::join(errs) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Removes one validated single-component artifact from `root`, ignoring
/// `NotFound` (`recording_root.go:removeRecordingArtifact`).
pub fn remove_recording_artifact(root: &RecordingRoot, name: &str) -> Result<(), RecorderError> {
    if !is_single_leaf_name(name) {
        return Err(RecorderError::other("recording artifact name is invalid"));
    }
    match root.remove_file(name) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(RecorderError::other(e.to_string())),
    }
}

/// Verifies that `name` is a regular file (not symlink), enforces mode `0600`
/// on Unix, and syncs it to disk (`recording_root.go:secureRecordingOutput`).
pub fn secure_recording_output(root: &RecordingRoot, name: &str) -> Result<(), RecorderError> {
    if !is_single_leaf_name(name) {
        return Err(RecorderError::other("recording output name is invalid"));
    }
    let before = match root.lstat(name) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(RecorderError::other(
                "recording output is missing after ffmpeg exit",
            ));
        }
        Err(e) => {
            return Err(RecorderError::other(format!(
                "inspecting recording output: {e}"
            )));
        }
    };
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(RecorderError::other(
            "recording output is not a regular file",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    let file = root
        .open_with(name, &opts)
        .map_err(|e| RecorderError::other(format!("opening recording output: {e}")))?;
    let opened = file
        .metadata()
        .map_err(|e| RecorderError::other(format!("inspecting opened recording output: {e}")))?;
    if !opened.is_file() || !same_cap_and_std_meta(&before, &opened) {
        return Err(RecorderError::other(
            "recording output changed while opening",
        ));
    }
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| RecorderError::other(format!("restricting recording permissions: {e}")))?;
    file.sync_all()
        .map_err(|e| RecorderError::other(format!("syncing recording output: {e}")))?;
    Ok(())
}

pub(crate) fn same_cap_and_std_meta(cap_meta: &cap_std::fs::Metadata, std_meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as CapMetaExt;
        cap_meta.dev() == std_meta.dev() && cap_meta.ino() == std_meta.ino()
    }
    #[cfg(not(unix))]
    {
        cap_meta.is_file() == std_meta.is_file() && cap_meta.len() == std_meta.len()
    }
}
