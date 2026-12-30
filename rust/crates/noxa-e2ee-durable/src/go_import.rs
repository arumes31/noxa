//! One-time import of the Go client's bbolt store (<= v0.7.50) into redb.
//!
//! Both clients use the same path, tables, keys and AEAD, so the encrypted
//! records move over byte for byte: same revisions, same ratchet snapshots.
//!
//! Ratchet safety: a snapshot must never be used again after a later one has
//! sent a message, or message keys repeat. Therefore
//! - the source stays locked against a running Go client while it is read;
//! - the finished redb file atomically replaces the bbolt file at the *same*
//!   path. A Go client started later refuses to open it instead of continuing
//!   from its old state, and there is never a moment without a store;
//! - a redb file is never replaced;
//! - the state file records that the import is finished *before* the new store
//!   can be used. If the bbolt file comes back later (a restored backup), it is
//!   older than what was already sent and is refused.
//!
//! Until the replacement, the bbolt file is untouched, so a crash or an error
//! only means that the import starts again.

use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::{Duration, Instant};

use aes_gcm::{Aes256Gcm, KeyInit};
use redb::{Durability, ReadableDatabase, ReadableTable};
use zeroize::Zeroizing;

use crate::bbolt;
use crate::json_wire::{decode_ref, encode_ref};
use crate::store::{
    DATA_TABLE, DATA_TABLE_NAME, KEY_TABLE, KEY_TABLE_NAME, MASTER_KEY_NAME, decode_record,
    map_commit_err, map_storage_err, map_table_err, map_transaction_err, open_db_file,
    open_redb_with_timeout, parse_control,
};
use crate::{Error, Protection, control_ref, valid_ref};

const REDB_MAGIC: &[u8] = b"redb\x1A\x0A\xA9\x0D\x0A";
const ERROR_LOCK_VIOLATION: i32 = 33;
const DONE: &[u8] = b"imported\n";
/// shortcut: the file is read into memory, stream it if stores outgrow this.
/// A full namespace holds 128 MiB of records.
const MAX_SOURCE_BYTES: u64 = 1 << 30;

fn failed(what: impl std::fmt::Display) -> Error {
    Error::Backend(format!(
        "ratchet store: the message store of the previous noXa version could not be imported and was left unchanged: {what}"
    ))
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Where the untouched Go file is kept after an import.
pub(crate) fn backup_path(path: &Path) -> PathBuf {
    sibling(path, ".go-backup")
}

pub(crate) fn state_path(path: &Path) -> PathBuf {
    sibling(path, ".go-import")
}

pub(crate) fn temp_path(path: &Path) -> PathBuf {
    sibling(path, ".go-import-tmp")
}

fn read_head(path: &Path, timeout: Duration) -> Result<Vec<u8>, Error> {
    retry(timeout, || {
        let mut head = Vec::new();
        let file = match File::open(path) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Some(head)),
            file => file?,
        };
        match file.take(bbolt::PROBE_LEN as u64).read_to_end(&mut head) {
            // Another client has the redb file open.
            Err(err) if cfg!(windows) && err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) => {
                Ok(None)
            }
            result => {
                result?;
                Ok(Some(head))
            }
        }
    })
}

fn retry<T>(
    timeout: Duration,
    mut attempt: impl FnMut() -> Result<Option<T>, Error>,
) -> Result<T, Error> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(done) = attempt()? {
            return Ok(done);
        }
        if Instant::now() > deadline {
            return Err(Error::InUse);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn try_lock(file: &File) -> Result<Option<()>, Error> {
    match file.try_lock() {
        Ok(()) => Ok(Some(())),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) if err.kind() == ErrorKind::Interrupted => Ok(None),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Opens the bbolt file so that no Go client has it open or can open it.
#[cfg(windows)]
fn lock_source(path: &Path, timeout: Duration) -> Result<File, Error> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    // Lets this process replace the file while it still holds the lock.
    const FILE_SHARE_DELETE: u32 = 4;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    // bbolt locks a byte std cannot address, but it needs write access, which
    // this share mode excludes.
    retry(timeout, || {
        match fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path)
        {
            Ok(f) => Ok(Some(f)),
            Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
            Err(err) => Err(err.into()),
        }
    })
}

/// Takes the flock that bbolt itself uses.
#[cfg(not(windows))]
fn lock_source(path: &Path, timeout: Duration) -> Result<File, Error> {
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    retry(timeout, || try_lock(&file))?;
    Ok(file)
}

fn write_synced(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = open_db_file(path)?;
    f.set_len(0)?;
    f.write_all(data)?;
    f.sync_all()
}

fn sync_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn mark_done(state: &mut File, path: &Path) -> Result<(), Error> {
    state.set_len(0)?;
    state.seek(SeekFrom::Start(0))?;
    state.write_all(DONE)?;
    state.sync_all()?;
    sync_dir(path)?;
    Ok(())
}

/// Decrypts every record and checks the totals kept in the control record, so
/// that a missing or damaged record is noticed before the import replaces
/// anything. `None` means the Go client never finished its first start.
fn validate<'a>(
    buckets: Vec<(&[u8], bbolt::Pairs<'a>)>,
    ns: &str,
    protection: &Protection,
) -> Result<Option<(&'a [u8], bbolt::Pairs<'a>)>, Error> {
    if buckets.is_empty() {
        return Ok(None);
    }
    let mut wrapped = None;
    let mut records = None;
    for (name, pairs) in buckets {
        if name == KEY_TABLE_NAME.as_bytes() {
            wrapped = pairs
                .into_iter()
                .find_map(|(k, v)| (k == MASTER_KEY_NAME).then_some(v));
        } else if name == DATA_TABLE_NAME.as_bytes() {
            records = Some(pairs);
        } else {
            return Err(failed("the file has an unknown layout"));
        }
    }
    let (Some(wrapped), Some(records)) = (wrapped, records) else {
        return Err(failed("the file is incomplete"));
    };
    let locked = || failed("its key cannot be unlocked by this user account and identity");
    let key = Zeroizing::new(protection.open(wrapped).map_err(|_| locked())?);
    let aead = Aes256Gcm::new_from_slice(&key).map_err(|_| locked())?;

    let mut control = None;
    let (mut count, mut size) = (0i64, 0i64);
    for (raw_key, raw) in &records {
        let damaged = || failed("a stored record is damaged");
        let r = decode_ref(raw_key)
            .filter(|r| encode_ref(r) == *raw_key)
            .ok_or_else(damaged)?;
        let record = decode_record(raw, &aead, ns, &r).map_err(|_| damaged())?;
        if r == control_ref() {
            control = Some(parse_control(&record).map_err(|_| damaged())?);
        } else if valid_ref(&r) {
            count += 1;
            size += record.data.len() as i64;
        } else {
            return Err(damaged());
        }
    }
    match control {
        Some(c) if c.count == count && c.bytes == size => Ok(Some((wrapped, records))),
        _ => Err(failed("stored records are missing")),
    }
}

fn build(
    temp: &Path,
    content: Option<(&[u8], bbolt::Pairs<'_>)>,
    timeout: Duration,
) -> Result<(), Error> {
    let db = open_redb_with_timeout(temp, timeout, Arc::new(AtomicU64::new(0)))?;
    if let Some((wrapped, records)) = content {
        let master = [(MASTER_KEY_NAME, wrapped)];
        let tables = [(KEY_TABLE, &master[..]), (DATA_TABLE, &records[..])];
        let mut tx = db.begin_write().map_err(map_transaction_err)?;
        tx.set_durability(Durability::Immediate)
            .map_err(|e| Error::Backend(e.to_string()))?;
        for (definition, pairs) in tables {
            let mut table = tx.open_table(definition).map_err(map_table_err)?;
            for (k, v) in pairs {
                table.insert(*k, *v).map_err(map_storage_err)?;
            }
        }
        tx.commit().map_err(map_commit_err)?;

        let tx = db.begin_read().map_err(map_transaction_err)?;
        for (definition, pairs) in tables {
            let table = tx.open_table(definition).map_err(map_table_err)?;
            let mut want = pairs.iter();
            for item in table.iter().map_err(map_storage_err)? {
                let (k, v) = item.map_err(map_storage_err)?;
                if want.next() != Some(&(k.value(), v.value())) {
                    return Err(Error::Corrupt);
                }
            }
            if want.next().is_some() {
                return Err(Error::Corrupt);
            }
        }
    }
    db.close().map_err(|e| Error::Backend(e.to_string()))
}

/// Replaces a bbolt file at `path` with an equivalent redb file. Does nothing
/// for a missing file, a redb file or anything else that is not bbolt.
pub(crate) fn import_go_store(
    path: &Path,
    ns: &str,
    protection: &Protection,
    timeout: Duration,
) -> Result<(), Error> {
    let is_redb = |head: &[u8]| head.starts_with(REDB_MAGIC);
    // Encrypted redb pages may contain the bbolt magic by chance.
    let is_bbolt = |head: &[u8]| !is_redb(head) && bbolt::is_bbolt(head);
    let state_file = state_path(path);
    let head = read_head(path, timeout)?;
    if !is_bbolt(&head) && !(is_redb(&head) && state_file.exists()) {
        return Ok(());
    }

    let mut state = open_db_file(&state_file)?;
    retry(timeout, || try_lock(&state))?;
    let mut done = Vec::new();
    state.read_to_end(&mut done)?;
    // Another process may have finished the import while this one waited.
    let head = read_head(path, timeout)?;
    if !is_bbolt(&head) {
        if is_redb(&head) && done != DONE {
            mark_done(&mut state, path)?;
        }
        return Ok(());
    }
    if done == DONE {
        return Err(Error::Backend(
            "ratchet store: this message store of an older noXa version was already imported and is out of date; it is not used again because that could expose messages. Restore the newer store, or link this device again".to_owned(),
        ));
    }

    let source = lock_source(path, timeout)?;
    let mut data = Vec::new();
    (&source)
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_SOURCE_BYTES {
        return Err(failed("the file is too large"));
    }
    let content = validate(bbolt::read(&data).map_err(failed)?, ns, protection)?;

    let temp = temp_path(path);
    match fs::remove_file(&temp) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(failed(err)),
        _ => {}
    }
    build(&temp, content, timeout).map_err(failed)?;
    write_synced(&backup_path(path), &data).map_err(failed)?;
    sync_dir(path).map_err(failed)?;
    fs::rename(&temp, path).map_err(failed)?;
    // On Unix a Go client may already wait for the lock of the replaced file.
    // Without its headers that client reports an invalid database instead of
    // continuing from the old state.
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::FileExt as _;
        source.write_all_at(&vec![0; data.len().min(bbolt::PROBE_LEN)], 0)?;
        source.sync_all()?;
    }
    drop(source);
    sync_dir(path)?;
    mark_done(&mut state, path)
}
