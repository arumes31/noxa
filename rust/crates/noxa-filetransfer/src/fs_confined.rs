//! Capability-confined filesystem root (`cap-std::fs::Dir`), file/folder
//! validation (`noxa-netproto::valid_file_leaf` + DOS device rules), `O_NOFOLLOW`
//! regular-file opens, `same-file` identity checks, case-insensitive alias
//! detection, atomic exclusive temp files, and empty-directory pruning.

use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;
use std::time::SystemTime;

use cap_std::fs::{Dir, DirBuilder, OpenOptions};
use noxa_netproto::valid_file_leaf;
use same_file::Handle;
use sha2::{Digest, Sha256};

use crate::error::Error;

/// Maximum virtual folder path length in bytes.
pub const MAX_FOLDER_LEN: usize = 4096;

/// Maximum file name length in bytes for newly created or renamed files
/// (reserves 39 bytes for `.part-r<32 hex>` inside 255-byte filesystem limits).
pub const MAX_CREATABLE_NAME_BYTES: usize = 216;

/// Number of rotated old versions kept on overwrite (`.v1`..`.v3`).
pub const MAX_FILE_VERSIONS: usize = 3;

/// Suffix marking a client-encrypted chat attachment.
pub const ENCRYPTED_SUFFIX: &str = ".vcx";

/// Hex prefix length of the SHA-256 digest in a `.vcx` attachment name.
pub const ENCRYPTED_NAME_LEN: usize = 32;

/// Marker for resumable upload partials (`<name>.part-r<32 hex>`).
pub const RESUMABLE_PARTIAL_PREFIX: &str = ".part-r";

/// Marker for legacy single-shot upload partials (`<name>.part-<16 hex>`).
pub const LEGACY_PARTIAL_PREFIX: &str = ".part-";

/// Encodes `bytes` as lowercase hex.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

/// Computes lowercase hex SHA-256 of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let sum: [u8; 32] = Sha256::digest(data).into();
    hex_encode(&sum)
}

/// Generates `n` cryptographically secure random bytes as lowercase hex.
pub fn random_hex(n: usize) -> Result<String, Error> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).map_err(|e| Error::other(format!("generating random token: {e}")))?;
    Ok(hex_encode(&buf))
}

/// Reports whether `name` is a client-encrypted chat attachment (`.vcx`).
#[must_use]
pub fn is_encrypted_attachment(name: &str) -> bool {
    name.ends_with(ENCRYPTED_SUFFIX)
}

/// Reports whether `sum` is a 64-digit lowercase or uppercase hex SHA-256 string.
#[must_use]
pub fn valid_sha256(sum: &str) -> bool {
    sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Reports whether `s` consists of exactly `n` lowercase hex digits.
#[must_use]
pub fn is_lower_hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reports `<non-empty>.part-r<32 lowercase hex>`.
#[must_use]
pub fn is_resumable_partial_name(base: &str) -> bool {
    let Some(idx) = base.rfind(RESUMABLE_PARTIAL_PREFIX) else {
        return false;
    };
    if idx == 0 {
        return false;
    }
    is_lower_hex(&base[idx + RESUMABLE_PARTIAL_PREFIX.len()..], 32)
}

/// Reports `<non-empty>.part-<16 lowercase hex>`.
#[must_use]
pub fn is_legacy_partial_name(base: &str) -> bool {
    let Some(idx) = base.rfind(LEGACY_PARTIAL_PREFIX) else {
        return false;
    };
    if idx == 0 {
        return false;
    }
    is_lower_hex(&base[idx + LEGACY_PARTIAL_PREFIX.len()..], 16)
}

/// Reports whether `name` falls in the version-rotation namespace (`*.v1`..`*.v3`).
#[must_use]
pub fn is_version_name(name: &str) -> bool {
    for v in 1..=MAX_FILE_VERSIONS {
        if name.ends_with(&format!(".v{v}")) {
            return true;
        }
    }
    false
}

/// Derives the deterministic relative partial path for a resumable upload.
#[must_use]
pub fn resumable_partial_path(
    channel_id: i64,
    folder: &str,
    name: &str,
    uploader: &str,
    size: i64,
    sum: &str,
) -> String {
    let mut h = Sha256::new();
    let ch = channel_id.to_string();
    let sz = size.to_string();
    let sum_lower = sum.to_ascii_lowercase();
    for part in [
        "noxa-upload-partial-v1",
        ch.as_str(),
        folder,
        name,
        uploader,
        sz.as_str(),
        sum_lower.as_str(),
    ] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    let digest: [u8; 32] = h.finalize().into();
    let key = &hex_encode(&digest)[..32];
    format!(
        "{}{RESUMABLE_PARTIAL_PREFIX}{key}",
        blob_path(channel_id, folder, name)
    )
}

/// Validates a bare file leaf name for on-disk storage.
pub fn sanitize_name(name: &str) -> Result<String, Error> {
    if !valid_file_leaf(name) {
        return Err(Error::invalid_name(format!("{name:?}")));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(Error::invalid_name(format!("{name:?}")));
    }
    if name.contains(['/', '\\']) || name.contains("..") {
        return Err(Error::invalid_name(format!("{name:?}")));
    }
    if Path::new(name).is_absolute()
        || Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name)
    {
        return Err(Error::invalid_name(format!("{name:?}")));
    }
    if is_dos_device_name(name) {
        return Err(Error::invalid_name(format!("{name:?}")));
    }
    Ok(name.to_owned())
}

/// Like [`sanitize_name`], also rejecting upload-partial names, version names
/// (`.v1`..`.v3`), and names longer than [`MAX_CREATABLE_NAME_BYTES`].
pub fn creatable_name(name: &str) -> Result<String, Error> {
    let name = sanitize_name(name)?;
    if is_resumable_partial_name(&name) || is_legacy_partial_name(&name) || is_version_name(&name) {
        return Err(Error::invalid_name(format!("{name:?}")));
    }
    if name.len() > MAX_CREATABLE_NAME_BYTES {
        return Err(Error::invalid_name(format!(
            "name longer than {MAX_CREATABLE_NAME_BYTES} bytes"
        )));
    }
    Ok(name)
}

/// Applies Windows reserved DOS device name rules on every platform.
#[must_use]
pub fn is_dos_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let stem = stem.trim_end_matches([' ', '.']);
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(suffix) = upper.strip_prefix(prefix)
            && is_dos_device_number(suffix)
        {
            return true;
        }
    }
    false
}

fn is_dos_device_number(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    matches!(
        ch,
        '1' | '2' | '3' | '4' | '5' | '6' | '7' | '8' | '9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}'
    )
}

/// Validates a virtual folder path (`""` = channel root; otherwise
/// `/`-separated bare names).
pub fn sanitize_folder(folder: &str) -> Result<String, Error> {
    if folder.is_empty() {
        return Ok(String::new());
    }
    if folder.len() > MAX_FOLDER_LEN {
        return Err(Error::invalid_name("folder path too long"));
    }
    if folder.contains('\\')
        || folder.starts_with('/')
        || folder.ends_with('/')
        || folder.contains("//")
    {
        return Err(Error::invalid_name(format!("{folder:?}")));
    }
    for seg in folder.split('/') {
        if sanitize_name(seg).is_err() {
            return Err(Error::invalid_name(format!("{folder:?}")));
        }
    }
    Ok(folder.to_owned())
}

/// Returns the canonical forward-slash relative path inside the storage root.
#[must_use]
pub fn blob_path(channel_id: i64, folder: &str, name: &str) -> String {
    if folder.is_empty() {
        format!("{channel_id}/{name}")
    } else {
        format!("{channel_id}/{folder}/{name}")
    }
}

/// Turns `<channel>/<folder...>/<name>` back into `(folder, name)`.
#[must_use]
pub fn split_blob_path(channel_id: i64, rel: &str) -> Option<(String, String)> {
    let normalized = rel.replace('\\', "/");
    let prefix = format!("{channel_id}/");
    let inner = normalized.strip_prefix(&prefix)?;
    if inner.is_empty() || inner.starts_with("../") || inner.contains("/../") {
        return None;
    }
    let (folder, name) = match inner.rfind('/') {
        Some(idx) => (&inner[..idx], &inner[idx + 1..]),
        None => ("", inner),
    };
    if name.is_empty() {
        return None;
    }
    Some((folder.to_owned(), name.to_owned()))
}

/// Returns the parent of a forward-slash relative path (or `"."` if top-level).
#[must_use]
pub fn rel_parent(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(idx) if idx > 0 => &rel[..idx],
        _ => ".",
    }
}

/// Returns the base filename of a forward-slash relative path.
#[must_use]
pub fn rel_base(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(idx) => &rel[idx + 1..],
        None => rel,
    }
}

/// Platform-native file generation identity (inode/file-index + size + mtime)
/// used to detect replacement, deletion, or rewrite of a linked file.
#[derive(Debug)]
pub struct FileIdentity {
    pub handle: Handle,
    pub size: u64,
    pub modified: SystemTime,
}

impl FileIdentity {
    /// Captures identity from an open regular file handle without closing it.
    pub fn from_file(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let cloned = file.try_clone()?;
        let handle = Handle::from_file(cloned)?;
        Ok(Self {
            handle,
            size: meta.len(),
            modified,
        })
    }

    /// Reports whether `other` is the exact same filesystem object, size, and
    /// modification time (`sameLinkedFile`).
    #[must_use]
    pub fn same_generation(&self, other: &Self) -> bool {
        self.handle == other.handle && self.size == other.size && self.modified == other.modified
    }

    /// Reports whether `other` is the same underlying filesystem object
    /// (`os.SameFile`).
    #[must_use]
    pub fn same_file(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}

/// What a download link remembers of its file. Unlike [`FileIdentity`] it holds
/// no open handle, so links neither use up descriptors nor keep the space of
/// deleted files (`links.go:link.identity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileFacts {
    /// Hash of device and file number, which is all a handle is hashed from.
    object: u64,
    pub(crate) size: u64,
    modified: SystemTime,
}

impl FileFacts {
    pub(crate) fn from_file(file: &File) -> io::Result<Self> {
        let identity = FileIdentity::from_file(file)?;
        let mut hasher = DefaultHasher::new();
        identity.handle.hash(&mut hasher);
        Ok(Self {
            object: hasher.finish(),
            size: identity.size,
            modified: identity.modified,
        })
    }
}

/// Capability-confined storage root equivalent to Go's `*os.Root`.
pub struct BlobRoot {
    dir: Dir,
}

impl BlobRoot {
    /// Ensures `root_dir` exists (`0o700` on Unix) and opens a capability-confined
    /// handle rejecting path traversal and symlink escapes.
    pub fn open_or_create(root_dir: &Path) -> Result<Self, Error> {
        create_dir_all_0700(root_dir)
            .map_err(|e| Error::other(format!("creating file root {}: {e}", root_dir.display())))?;
        let dir = Dir::open_ambient_dir(root_dir, cap_std::ambient_authority())
            .map_err(|e| Error::other(format!("opening file root {}: {e}", root_dir.display())))?;
        Ok(Self { dir })
    }

    /// Opens an existing `root_dir` without creating it.
    pub fn open_existing(root_dir: &Path) -> io::Result<Self> {
        let dir = Dir::open_ambient_dir(root_dir, cap_std::ambient_authority())?;
        Ok(Self { dir })
    }

    /// Creates all directories in `rel` inside the confined root (`0o700` on Unix).
    pub fn mkdir_all(&self, rel: &str) -> io::Result<()> {
        if rel.is_empty() || rel == "." {
            return Ok(());
        }
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use cap_std::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        self.dir.create_dir_with(rel, &builder)
    }

    /// Inspects `rel` without following symlinks (`root.Lstat`).
    pub fn lstat(&self, rel: &str) -> io::Result<cap_std::fs::Metadata> {
        self.dir.symlink_metadata(rel)
    }

    /// Opens an existing regular file with `O_NOFOLLOW` on Unix and verifies
    /// both `lstat` and opened `fstat` report a regular file.
    pub fn open_regular_blob(&self, rel: &str) -> io::Result<File> {
        let info = self.dir.symlink_metadata(rel)?;
        if info.file_type().is_symlink() || !info.is_file() {
            return Err(io::Error::other(format!(
                "blob {rel:?} is not a regular file"
            )));
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let f = self.dir.open_with(rel, &opts)?.into_std();
        let opened = f.metadata()?;
        if !opened.is_file() {
            return Err(io::Error::other(format!(
                "blob {rel:?} is not a regular file"
            )));
        }
        Ok(f)
    }

    /// Creates a new exclusive (`O_CREAT | O_EXCL`, `0o600` on Unix, `O_NOFOLLOW`)
    /// file inside the confined root.
    pub fn create_exclusive(&self, rel: &str) -> io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        Ok(self.dir.open_with(rel, &opts)?.into_std())
    }

    /// Opens or creates a resumable partial file (`O_RDWR | O_CREAT`, `0o600`,
    /// `O_NOFOLLOW`), refusing non-regular files/symlinks.
    pub fn open_resumable_partial_file(&self, rel: &str) -> io::Result<File> {
        if let Ok(info) = self.dir.symlink_metadata(rel)
            && (info.file_type().is_symlink() || !info.is_file())
        {
            return Err(io::Error::other("partial upload is not a regular file"));
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let f = self.dir.open_with(rel, &opts)?.into_std();
        let info = f.metadata()?;
        if !info.is_file() {
            return Err(io::Error::other("partial upload is not a regular file"));
        }
        Ok(f)
    }

    /// Removes a regular file or symlink inside the confined root.
    pub fn remove_file(&self, rel: &str) -> io::Result<()> {
        self.dir.remove_file(rel)
    }

    /// Removes an empty directory inside the confined root.
    pub fn remove_dir(&self, rel: &str) -> io::Result<()> {
        self.dir.remove_dir(rel)
    }

    /// Recursively removes a directory tree inside the confined root (`RemoveAll`).
    pub fn remove_all(&self, rel: &str) -> io::Result<()> {
        match self.dir.symlink_metadata(rel) {
            Ok(meta) if meta.is_dir() => self.dir.remove_dir_all(rel),
            Ok(_) => self.dir.remove_file(rel),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Atomically renames `from` to `to` within the confined root.
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.dir.rename(from, &self.dir, to)
    }

    /// Creates a hard link `dst` pointing to `src` within the confined root.
    pub fn hard_link(&self, src: &str, dst: &str) -> io::Result<()> {
        self.dir.hard_link(src, &self.dir, dst)
    }

    /// Lists entry names directly inside directory `rel` (`"."` for root).
    pub fn read_dir_names(&self, rel: &str) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in self.dir.read_dir(rel)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                out.push(name.to_owned());
            }
        }
        Ok(out)
    }

    /// Lists `(name, is_dir)` for direct entries inside `rel`.
    pub fn read_dir_entries(&self, rel: &str) -> io::Result<Vec<(String, cap_std::fs::FileType)>> {
        let mut out = Vec::new();
        for entry in self.dir.read_dir(rel)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if let Some(name) = entry.file_name().to_str() {
                out.push((name.to_owned(), ft));
            }
        }
        Ok(out)
    }

    /// Reports whether any existing segment of `rel` resolves to a differently
    /// spelled directory entry (case-insensitive filesystem alias protection).
    pub fn blob_alias(&self, rel: &str, allowed: Option<&FileIdentity>) -> Result<bool, Error> {
        let clean = rel.trim_start_matches("./");
        let mut parent = String::from(".");
        for part in clean.split('/').filter(|s| !s.is_empty() && *s != ".") {
            let next = if parent == "." {
                part.to_owned()
            } else {
                format!("{parent}/{part}")
            };
            match self.dir.symlink_metadata(&next) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(Error::other(format!("checking destination blob: {e}"))),
                Ok(_) => {}
            }
            let names = self
                .read_dir_names(&parent)
                .map_err(|e| Error::other(format!("listing destination folder: {e}")))?;
            if !names.iter().any(|n| n == part) {
                if next == clean
                    && let Some(allowed_id) = allowed
                    && let Ok(f) = self.open_regular_blob(&next)
                    && let Ok(dest_id) = FileIdentity::from_file(&f)
                    && dest_id.same_file(allowed_id)
                {
                    return Ok(false);
                }
                return Ok(true);
            }
            parent = next;
        }
        Ok(false)
    }

    /// Removes `dir` and its empty ancestor subdirectories without ever
    /// removing the channel root directory (first path component).
    pub fn prune_empty_dirs(&self, dir: &str) {
        let mut cur = dir;
        while rel_parent(cur) != "." {
            match self.dir.symlink_metadata(cur) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    cur = rel_parent(cur);
                    continue;
                }
                Ok(meta) if meta.is_dir() => {
                    if self.dir.remove_dir(cur).is_err() {
                        return;
                    }
                }
                _ => return,
            }
            cur = rel_parent(cur);
        }
    }

    /// Renames a blob within the root, checking for case-insensitive aliases
    /// and falling back to exclusive copy + sync + remove on cross-device rename
    /// failures (`EXDEV`). Missing source is not an error.
    pub fn move_blob(&self, old_path: &str, new_path: &str) -> Result<(), Error> {
        let info = match self.dir.symlink_metadata(old_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::other(format!("checking source blob: {e}"))),
            Ok(m) => m,
        };
        if info.file_type().is_symlink() || !info.is_file() {
            return Err(Error::other(format!(
                "source blob {old_path:?} is not a regular file"
            )));
        }
        let src_id = self
            .open_regular_blob(old_path)
            .ok()
            .and_then(|f| FileIdentity::from_file(&f).ok());
        if self.blob_alias(new_path, src_id.as_ref())? {
            return Err(Error::NameAliasesExistingFile);
        }
        match self.dir.rename(old_path, &self.dir, new_path) {
            Ok(()) => Ok(()),
            Err(rename_err) => self.copy_blob_and_remove(old_path, new_path, &rename_err),
        }
    }

    fn copy_blob_and_remove(
        &self,
        old_path: &str,
        new_path: &str,
        rename_err: &io::Error,
    ) -> Result<(), Error> {
        let mut src = match self.open_regular_blob(old_path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(Error::other(format!(
                    "copy fallback after rename failed ({rename_err}): {e}"
                )));
            }
        };
        let mut dst = self.create_exclusive(new_path)?;
        if let Err(e) = io::copy(&mut src, &mut dst) {
            drop(dst);
            let _ = self.dir.remove_file(new_path);
            return Err(Error::Io(e));
        }
        if let Err(e) = dst.sync_all() {
            drop(dst);
            let _ = self.dir.remove_file(new_path);
            return Err(Error::Io(e));
        }
        drop(dst);
        drop(src);
        if let Err(e) = self.dir.remove_file(old_path)
            && e.kind() != io::ErrorKind::NotFound
        {
            let _ = self.dir.remove_file(new_path);
            return Err(Error::Io(e));
        }
        Ok(())
    }

    /// Recursively walks a subdirectory inside the root, visiting every entry
    /// with its forward-slash relative path and `cap_std::fs::Metadata` (via
    /// `symlink_metadata`, never following symlinks).
    pub fn walk_dir<F>(&self, start: &str, visit: &mut F) -> Result<(), Error>
    where
        F: FnMut(&str, &cap_std::fs::Metadata) -> Result<(), Error>,
    {
        match self.dir.symlink_metadata(start) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::Io(e)),
            Ok(meta) => {
                if !meta.is_dir() {
                    return Ok(());
                }
            }
        }
        let mut stack = vec![start.to_owned()];
        while let Some(dir_rel) = stack.pop() {
            let mut entries = match self.read_dir_names(&dir_rel) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::Io(e)),
            };
            entries.sort();
            let mut subdirs = Vec::new();
            for name in entries {
                let child = format!("{dir_rel}/{name}");
                let meta = match self.dir.symlink_metadata(&child) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(Error::Io(e)),
                };
                visit(&child, &meta)?;
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    subdirs.push(child);
                }
            }
            // Push in reverse so stack pops in ascending alphabetical order.
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
        Ok(())
    }
}

fn create_dir_all_0700(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_dir_all_0700(parent)?;
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> (std::path::PathBuf, BlobRoot) {
        let path = std::env::temp_dir().join(format!(
            "noxa-fs-confined-{label}-{}-{}",
            std::process::id(),
            random_hex(6).unwrap()
        ));
        let root = BlobRoot::open_or_create(&path).unwrap();
        (path, root)
    }

    #[test]
    fn move_blob_errors_when_destination_parent_missing() {
        let (dir, root) = temp_root("missing-dst-parent");
        root.mkdir_all("7").unwrap();
        fs::write(dir.join("7/src.txt"), b"payload").unwrap();

        let err = root
            .move_blob("7/src.txt", "7/no_such_dir/dst.txt")
            .unwrap_err();
        assert!(
            matches!(err, Error::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound),
            "expected NotFound error for missing destination parent, got: {err}"
        );
        // Source must remain intact when destination parent is missing.
        assert!(dir.join("7/src.txt").exists());
        // Missing source is still treated as a no-op Ok(()).
        root.move_blob("7/absent.txt", "7/no_such_dir/dst.txt")
            .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_blob_and_remove_succeeds_and_removes_source() {
        let (dir, root) = temp_root("copy-fallback");
        root.mkdir_all("7").unwrap();
        root.mkdir_all("8").unwrap();
        fs::write(dir.join("7/a.bin"), b"cross-dev-content").unwrap();

        let fake_exdev = io::Error::other("simulated EXDEV");
        root.copy_blob_and_remove("7/a.bin", "8/b.bin", &fake_exdev)
            .unwrap();
        assert!(!dir.join("7/a.bin").exists());
        assert_eq!(fs::read(dir.join("8/b.bin")).unwrap(), b"cross-dev-content");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn copy_blob_and_remove_propagates_source_unlink_error_and_cleans_destination() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, root) = temp_root("unlink-err");
        root.mkdir_all("7/locked").unwrap();
        root.mkdir_all("8").unwrap();
        fs::write(dir.join("7/locked/a.bin"), b"immutable-dir").unwrap();

        // Make source directory read+execute only so unlinking `a.bin` fails
        // for non-root users; skip assertion if running as root (UID 0).
        let locked_dir = dir.join("7/locked");
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o500)).unwrap();

        let probe_unlink_allowed = fs::remove_file(dir.join("7/locked/nonexistent"))
            .err()
            .is_some_and(|e| e.kind() == io::ErrorKind::NotFound);
        let is_root = fs::File::create(locked_dir.join(".root_check")).is_ok();
        if is_root {
            let _ = fs::remove_file(locked_dir.join(".root_check"));
        } else if probe_unlink_allowed {
            let fake_exdev = io::Error::other("simulated EXDEV");
            let err = root
                .copy_blob_and_remove("7/locked/a.bin", "8/b.bin", &fake_exdev)
                .unwrap_err();
            assert!(
                matches!(err, Error::Io(_)),
                "expected IO error on source unlink failure, got {err}"
            );
            assert!(
                !dir.join("8/b.bin").exists(),
                "copied destination must be cleaned up when removing source fails"
            );
            assert!(dir.join("7/locked/a.bin").exists());
        }

        let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&dir);
    }
}
