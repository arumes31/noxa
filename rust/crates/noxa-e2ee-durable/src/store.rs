//! Core transactional encrypted store (port of `internal/e2ee/durable/store.go`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead, aead::Payload};
use redb::{
    Database, DatabaseError, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    StorageError, TableDefinition, TableHandle, WriteTransaction,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroize;

use crate::account::RetiredMark;
use crate::admission::{AttemptDescriptor, check_send_authority, prepare_attempt};
use crate::backend::BoundedFileBackend;
use crate::json_wire::{
    bytes_b64, decode_ref, encode_aad, encode_namespace, encode_ref, serde_opt_receipt,
};
use crate::lock::{DirLock, lock_store_dir};
use crate::{
    ACCOUNT, CLAIM, DEVICE_PAIR_SCOPE, Error, INBOX, MAX_BATCH_BYTES, MAX_FANOUT,
    MAX_NAMESPACE_BYTES, MAX_OUTBOX_BYTES, MAX_OUTSTANDING_OTKS, MAX_READS, MAX_RECORD_BYTES,
    MAX_RECORDS, MAX_REVISION, Namespace, OBLIGATION, OUTBOX, PROTOCOL, PUBLICATION, Protection,
    Record, Ref, SESSION, Snapshot, TRUST, control_ref, valid_id, valid_ref,
};

pub(crate) const KEY_TABLE_NAME: &str = "key-v1";
pub(crate) const DATA_TABLE_NAME: &str = "protected-v1";

pub(crate) const KEY_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new(KEY_TABLE_NAME);
pub(crate) const DATA_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new(DATA_TABLE_NAME);

pub(crate) const MASTER_KEY_NAME: &[u8] = b"master";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Control {
    #[serde(rename = "Fence")]
    pub(crate) fence: u64,
    #[serde(rename = "Active")]
    pub(crate) active: bool,
    #[serde(rename = "Count")]
    pub(crate) count: i64,
    #[serde(rename = "Bytes")]
    pub(crate) bytes: i64,
    #[serde(rename = "Outstanding")]
    pub(crate) outstanding: i64,
    #[serde(rename = "AccountID")]
    pub(crate) account_id: String,
    #[serde(rename = "AccountEpoch")]
    pub(crate) account_epoch: i64,
    #[serde(rename = "SendingBlocked")]
    pub(crate) sending_blocked: bool,
    #[serde(rename = "NextAttempt")]
    pub(crate) next_attempt: i64,
    #[serde(rename = "Retired", default, skip_serializing_if = "Option::is_none")]
    pub(crate) retired: Option<RetiredMark>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TrustRecord {
    pub(crate) revoked: bool,
    #[serde(with = "bytes_b64")]
    pub(crate) value: Vec<u8>,
}

/// Immutable per-device-pair session context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    pub local_account_id: String,
    pub local_epoch: i64,
    pub peer_epoch: i64,
    pub peer_principal: String,
    pub peer_device: String,
    pub peer_identity: String,
    pub scope: String,
    pub protocol: String,
}

/// Reserved directory claim that created an outbound first-contact session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionClaim {
    pub claim_id: String,
    pub claim_until: i64,
}

/// Persisted session record payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(with = "bytes_b64")]
    pub snapshot: Vec<u8>,
    pub context: SessionContext,
    pub created_at: i64,
    pub retired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<SessionClaim>,
}

/// One outbound device-pair packet candidate for [`Store::commit_send`] or
/// [`Store::commit_attempt`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendCandidate {
    #[serde(rename = "SessionID")]
    pub session_id: String,
    #[serde(rename = "TrustID")]
    pub trust_id: String,
    #[serde(rename = "Replaces", default)]
    pub replaces: String,
    #[serde(rename = "State", default, with = "bytes_b64")]
    pub state: Vec<u8>,
    #[serde(rename = "Envelope", default, with = "bytes_b64")]
    pub envelope: Vec<u8>,
    #[serde(rename = "Context")]
    pub context: SessionContext,
    #[serde(rename = "TrustRevision", default)]
    pub trust_revision: u64,
    #[serde(rename = "Claim", default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<SessionClaim>,
}

/// Result of [`Store::commit_send`], [`Store::commit_attempt`], or
/// [`Store::retry_send`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendResult {
    pub data: Vec<u8>,
    pub reused: bool,
}

/// Protected committed outbound operation (not a network frame).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptDescriptor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_opt_receipt"
    )]
    pub receipt: Option<noxa_admission::Receipt>,
    #[serde(default)]
    pub packets: Vec<SendCandidate>,
    pub status: String,
    #[serde(with = "bytes_b64")]
    pub archive: Vec<u8>,
}

impl SendResult {
    /// Decodes the protected committed operation snapshot.
    pub fn operation(&self) -> Result<OutboundRecord, Error> {
        serde_json::from_slice(&self.data).map_err(|_| Error::Corrupt)
    }
}

/// Inbound candidate passed to [`Store::commit_receive`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiveCandidate {
    pub account_id: String,
    pub session_id: String,
    pub trust_id: String,
    pub session: Vec<u8>,
    pub account: Vec<u8>,
    pub archive: Vec<u8>,
    pub envelope: Vec<u8>,
    pub consumed_otk: String,
    pub context: SessionContext,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReceivedRecord {
    pub(crate) digest: String,
    #[serde(with = "bytes_b64")]
    pub(crate) archive: Vec<u8>,
}

/// Private one-time key obligation. Public expiry never retires a private key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OTKObligation {
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub publication_id: String,
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub consumed: bool,
    #[serde(default)]
    pub closed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub closure_proof: String,
    #[serde(default)]
    pub account_epoch: i64,
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub public_key: String,
}

/// Immutable committed publication record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationRecord {
    pub account_id: String,
    #[serde(with = "bytes_b64")]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaimRecord {
    #[serde(rename = "AccountID")]
    account_id: String,
    #[serde(rename = "AccountEpoch")]
    account_epoch: i64,
    #[serde(rename = "TrustID")]
    trust_id: String,
    #[serde(rename = "TrustRevision")]
    trust_revision: u64,
    #[serde(rename = "Request", with = "bytes_b64")]
    request: Vec<u8>,
}

/// Exclusive local transactional encrypted store for one authenticated
/// [`Namespace`].
pub struct Store {
    dir_lock: Mutex<Option<DirLock>>,
    db: RwLock<Option<Database>>,
    path: PathBuf,
    pub(crate) ns: String,
    key: RwLock<Option<[u8; 32]>>,
    aead: Aes256Gcm,
    max_db_size: Arc<AtomicU64>,
    max_namespace_bytes: AtomicUsize,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

impl fmt::Display for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        write!(f, "durable ratchet store ({name})")
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

pub(crate) fn valid_context(c: &SessionContext) -> bool {
    valid_id(&c.local_account_id)
        && c.local_epoch > 0
        && c.peer_epoch > 0
        && valid_id(&c.peer_principal)
        && valid_id(&c.peer_device)
        && valid_id(&c.peer_identity)
        && c.scope == DEVICE_PAIR_SCOPE
        && c.protocol == PROTOCOL
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub(crate) fn encode_json<T: Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).expect("serializing internal durable struct never fails")
}

fn create_dir_private(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

fn open_db_file(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn open_redb_with_timeout(
    file_path: &Path,
    timeout: Duration,
    max_db_size: Arc<AtomicU64>,
) -> Result<Database, Error> {
    let deadline = Instant::now() + timeout;
    loop {
        let file = open_db_file(file_path)?;
        let backend = BoundedFileBackend::new(file, Arc::clone(&max_db_size));
        match Database::builder().create_with_backend(backend) {
            Ok(db) => return Ok(db),
            Err(DatabaseError::DatabaseAlreadyOpen) => {
                if Instant::now() > deadline {
                    return Err(Error::InUse);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(DatabaseError::Storage(StorageError::Corrupted(_)))
            | Err(DatabaseError::UpgradeRequired(_))
            | Err(DatabaseError::RepairAborted) => return Err(Error::Corrupt),
            Err(DatabaseError::Storage(StorageError::Io(err)))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                return Err(Error::Corrupt);
            }
            Err(err) => return Err(Error::Backend(err.to_string())),
        }
    }
}

pub(crate) fn map_storage_err(err: StorageError) -> Error {
    match err {
        StorageError::Corrupted(_) => Error::Corrupt,
        StorageError::ValueTooLarge(_) => Error::Exhausted,
        other => Error::Backend(other.to_string()),
    }
}

impl Store {
    /// Exclusively locks a hashed namespace database file in `dir` before
    /// reading or creating its wrapped 32-byte master key. `timeout` defaults
    /// to 500 ms when zero or greater than 5 s. Immediate durability
    /// (`sync_data` on commit) is never disabled.
    pub fn open(
        dir: impl AsRef<Path>,
        ns: Namespace,
        protection: Protection,
        timeout: Duration,
    ) -> Result<Self, Error> {
        if !valid_id(&ns.server) || !valid_id(&ns.principal) || !valid_id(&ns.device) {
            return Err(Error::Invalid);
        }
        if !protection.is_available() {
            return Err(Error::Unavailable);
        }
        let timeout = if timeout.is_zero() || timeout > Duration::from_secs(5) {
            Duration::from_millis(500)
        } else {
            timeout
        };
        let dir = dir.as_ref();
        let namespace = encode_namespace(&ns);
        let hash = Sha256::digest(namespace.as_bytes());
        create_dir_private(dir)?;
        let file_path = dir.join(format!("{}.db", hex_lower(&hash)));
        let mut dir_lock = lock_store_dir(dir, false, timeout)?;
        let max_db_size = Arc::new(AtomicU64::new(0));
        let db = match open_redb_with_timeout(&file_path, timeout, Arc::clone(&max_db_size)) {
            Ok(db) => db,
            Err(err) => {
                dir_lock.release();
                return Err(err);
            }
        };

        let init_result = (|| -> Result<([u8; 32], Aes256Gcm), Error> {
            let mut tx = db
                .begin_write()
                .map_err(|e| Error::Backend(e.to_string()))?;
            tx.set_durability(Durability::Immediate)
                .map_err(|e| Error::Backend(e.to_string()))?;

            if tx
                .list_multimap_tables()
                .map_err(map_storage_err)?
                .next()
                .is_some()
            {
                return Err(Error::Corrupt);
            }
            let table_names: Vec<String> = tx
                .list_tables()
                .map_err(map_storage_err)?
                .map(|h| h.name().to_owned())
                .collect();
            for name in &table_names {
                if name != KEY_TABLE_NAME && name != DATA_TABLE_NAME {
                    return Err(Error::Corrupt);
                }
            }
            let has_key = table_names.iter().any(|n| n == KEY_TABLE_NAME);
            let has_data = table_names.iter().any(|n| n == DATA_TABLE_NAME);

            let mut key = [0u8; 32];
            let created = !has_key;
            if !has_key {
                // Only a completely bucketless database may initialize.
                if has_data {
                    return Err(Error::Corrupt);
                }
                getrandom::fill(&mut key)
                    .map_err(|e| Error::Backend(format!("random master key: {e}")))?;
                let wrapped = match protection.seal(&key) {
                    Ok(w) => w,
                    Err(err) => {
                        key.zeroize();
                        return Err(err);
                    }
                };
                {
                    let mut kt = tx
                        .open_table(KEY_TABLE)
                        .map_err(|e| Error::Backend(e.to_string()))?;
                    kt.insert(MASTER_KEY_NAME, wrapped.as_slice())
                        .map_err(map_storage_err)?;
                }
                {
                    let _dt = tx
                        .open_table(DATA_TABLE)
                        .map_err(|e| Error::Backend(e.to_string()))?;
                }
            } else {
                if !has_data {
                    return Err(Error::Corrupt);
                }
                let wrapped = {
                    let kt = tx
                        .open_table(KEY_TABLE)
                        .map_err(|e| Error::Backend(e.to_string()))?;
                    match kt.get(MASTER_KEY_NAME).map_err(map_storage_err)? {
                        Some(v) => v.value().to_vec(),
                        None => return Err(Error::Corrupt),
                    }
                };
                let mut opened = protection.open(&wrapped).map_err(|_| Error::Corrupt)?;
                if opened.len() != 32 {
                    opened.zeroize();
                    return Err(Error::Corrupt);
                }
                key.copy_from_slice(&opened);
                opened.zeroize();
            }

            let aead = Aes256Gcm::new_from_slice(&key).map_err(|_| Error::Corrupt)?;
            {
                let mut dt = tx
                    .open_table(DATA_TABLE)
                    .map_err(|e| Error::Backend(e.to_string()))?;
                let rec = get_record(&dt, &aead, &namespace, &control_ref())?;
                if rec.revision == 0 {
                    if !created {
                        key.zeroize();
                        return Err(Error::Corrupt);
                    }
                    if dt.len().map_err(map_storage_err)? != 0 {
                        key.zeroize();
                        return Err(Error::Corrupt);
                    }
                    let initial = Control {
                        fence: 1,
                        active: true,
                        account_id: "local".to_owned(),
                        account_epoch: 1,
                        ..Control::default()
                    };
                    put_record(
                        &mut dt,
                        &aead,
                        &namespace,
                        &control_ref(),
                        &Record {
                            revision: 1,
                            data: encode_json(&initial),
                        },
                    )?;
                } else {
                    if let Err(err) = parse_control(&rec) {
                        key.zeroize();
                        return Err(err);
                    }
                }
            }
            if let Err(err) = tx.commit() {
                key.zeroize();
                return Err(Error::Backend(err.to_string()));
            }
            Ok((key, aead))
        })();

        match init_result {
            Ok((key, aead)) => Ok(Self {
                dir_lock: Mutex::new(Some(dir_lock)),
                db: RwLock::new(Some(db)),
                path: file_path,
                ns: namespace,
                key: RwLock::new(Some(key)),
                aead,
                max_db_size,
                max_namespace_bytes: AtomicUsize::new(MAX_NAMESPACE_BYTES),
            }),
            Err(err) => {
                let _ = db.close();
                dir_lock.release();
                Err(err)
            }
        }
    }

    /// Closes the underlying database, zeroes the in-memory master key, and
    /// releases the store-directory lock.
    pub fn close(&self) -> Result<(), Error> {
        let db_res = {
            let mut guard = self
                .db
                .write()
                .map_err(|_| Error::Backend("store lock poisoned".to_owned()))?;
            match guard.take() {
                Some(db) => db.close().map_err(|e| Error::Backend(e.to_string())),
                None => Ok(()),
            }
        };
        if let Ok(mut guard) = self.key.write()
            && let Some(mut k) = guard.take()
        {
            k.zeroize();
        }
        if let Ok(mut guard) = self.dir_lock.lock()
            && let Some(mut dl) = guard.take()
        {
            dl.release();
        }
        db_res
    }

    /// Returns the filesystem path of the underlying database file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a copy of the 32-byte local key for `noxa-e2ee-ratchet`
    /// protected snapshots; never transmit it. Returns `None` after close.
    #[must_use]
    pub fn core_key(&self) -> Option<Vec<u8>> {
        let guard = self.key.read().ok()?;
        guard.as_ref().map(|k| k.to_vec())
    }

    pub(crate) fn namespace_limit(&self) -> i64 {
        self.max_namespace_bytes.load(Ordering::Acquire) as i64
    }

    pub(crate) fn view<T>(
        &self,
        f: impl FnOnce(&redb::ReadTransaction) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let guard = self
            .db
            .read()
            .map_err(|_| Error::Backend("store lock poisoned".to_owned()))?;
        let db = guard
            .as_ref()
            .ok_or_else(|| Error::Backend("store closed".to_owned()))?;
        let tx = db.begin_read().map_err(|e| Error::Backend(e.to_string()))?;
        f(&tx)
    }

    pub(crate) fn update<T>(
        &self,
        f: impl FnOnce(&mut WriteTransaction) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let guard = self
            .db
            .read()
            .map_err(|_| Error::Backend("store lock poisoned".to_owned()))?;
        let db = guard
            .as_ref()
            .ok_or_else(|| Error::Backend("store closed".to_owned()))?;
        let mut tx = db
            .begin_write()
            .map_err(|e| Error::Backend(e.to_string()))?;
        tx.set_durability(Durability::Immediate)
            .map_err(|e| Error::Backend(e.to_string()))?;
        let out = f(&mut tx)?;
        tx.commit().map_err(|e| Error::Backend(e.to_string()))?;
        Ok(out)
    }

    pub(crate) fn verify_protection(&self, protection: &Protection) -> Result<(), Error> {
        if !protection.has_open() {
            return Err(Error::Unavailable);
        }
        let wrapped = self.view(|tx| {
            let kt = tx
                .open_table(KEY_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            match kt.get(MASTER_KEY_NAME).map_err(map_storage_err)? {
                Some(v) => Ok(v.value().to_vec()),
                None => Err(Error::Corrupt),
            }
        })?;
        let mut candidate = protection.open(&wrapped).map_err(|_| Error::Corrupt)?;
        let Some(mut core) = self.core_key() else {
            candidate.zeroize();
            return Err(Error::Corrupt);
        };
        use subtle::ConstantTimeEq;
        let matches = candidate.len() == core.len() && bool::from(candidate.ct_eq(&core));
        candidate.zeroize();
        core.zeroize();
        if matches { Ok(()) } else { Err(Error::Corrupt) }
    }

    pub(crate) fn get<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
        r: &Ref,
    ) -> Result<Record, Error> {
        get_record(table, &self.aead, &self.ns, r)
    }

    pub(crate) fn put(
        &self,
        table: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
        r: &Ref,
        v: &Record,
    ) -> Result<(), Error> {
        put_record(table, &self.aead, &self.ns, r, v)
    }

    pub(crate) fn control<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
    ) -> Result<Control, Error> {
        let r = self.get(table, &control_ref())?;
        parse_control(&r)
    }

    pub(crate) fn fence<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
        snap: &Snapshot,
    ) -> Result<Control, Error> {
        if snap.namespace != self.ns {
            return Err(Error::Invalid);
        }
        let c = self.control(table)?;
        if !c.active || c.fence != snap.fence {
            return Err(Error::Fenced);
        }
        Ok(c)
    }

    pub(crate) fn fence_by_id<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
        fence: u64,
    ) -> Result<Control, Error> {
        let c = self.control(table)?;
        if !c.active || c.fence != fence {
            return Err(Error::Fenced);
        }
        Ok(c)
    }

    pub(crate) fn cas<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
        snap: &Snapshot,
    ) -> Result<(), Error> {
        if snap.records.len() > MAX_READS {
            return Err(Error::Exhausted);
        }
        for (r, want) in &snap.records {
            if !valid_ref(r) {
                return Err(Error::Invalid);
            }
            let got = self.get(table, r)?;
            if got.revision != want.revision {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }

    pub(crate) fn changes(
        &self,
        table: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
        mut c: Control,
        snap: &Snapshot,
        changes: BTreeMap<Ref, Vec<u8>>,
    ) -> Result<(), Error> {
        let mut total: usize = 0;
        for (r, data) in changes {
            if !valid_ref(&r) || data.is_empty() {
                return Err(Error::Invalid);
            }
            let limit = if r.kind == OUTBOX {
                MAX_OUTBOX_BYTES
            } else {
                MAX_RECORD_BYTES
            };
            if data.len() > limit {
                return Err(Error::Exhausted);
            }
            total = total.saturating_add(data.len());
            if total > MAX_BATCH_BYTES {
                return Err(Error::Exhausted);
            }
            let old = self.get(table, &r)?;
            if old.revision == 0 {
                c.count += 1;
            }
            c.bytes += data.len() as i64 - old.data.len() as i64;
            if r.kind == OBLIGATION {
                let after: OTKObligation =
                    serde_json::from_slice(&data).map_err(|_| Error::Invalid)?;
                let before: Option<OTKObligation> = if old.revision > 0 {
                    Some(serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?)
                } else {
                    None
                };
                if old.revision == 0 && !after.consumed && !after.closed {
                    c.outstanding += 1;
                }
                if let Some(b) = before
                    && !b.consumed
                    && !b.closed
                    && (after.consumed || after.closed)
                {
                    c.outstanding -= 1;
                }
            }
            if !snap.records.contains_key(&r) && old.revision != 0 {
                return Err(Error::Conflict);
            }
            self.put(
                table,
                &r,
                &Record {
                    revision: old.revision + 1,
                    data,
                },
            )?;
        }
        if total > MAX_BATCH_BYTES
            || c.count > MAX_RECORDS as i64
            || c.bytes > self.namespace_limit()
            || c.outstanding > MAX_OUTSTANDING_OTKS as i64
        {
            return Err(Error::Exhausted);
        }
        self.put_control(table, &c)
    }

    pub(crate) fn put_control(
        &self,
        table: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
        c: &Control,
    ) -> Result<(), Error> {
        let old = self.get(table, &control_ref())?;
        self.put(
            table,
            &control_ref(),
            &Record {
                revision: old.revision + 1,
                data: encode_json(c),
            },
        )
    }

    pub(crate) fn drop_record(
        &self,
        table: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
        c: &mut Control,
        r: &Ref,
    ) -> Result<(), Error> {
        let old = self.get(table, r)?;
        if old.revision == 0 {
            return Ok(());
        }
        c.count -= 1;
        c.bytes -= old.data.len() as i64;
        let key = encode_ref(r);
        table.remove(key.as_slice()).map_err(map_storage_err)?;
        Ok(())
    }

    pub(crate) fn check_trust<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
        snap: &Snapshot,
        id: &str,
    ) -> Result<(), Error> {
        let r = Ref::new(TRUST, id);
        if !snap.records.contains_key(&r) {
            return Err(Error::Invalid);
        }
        let v = self.get(table, &r)?;
        if v.revision == 0 {
            return Err(Error::Invalid);
        }
        let tr: TrustRecord = serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)?;
        if tr.revoked {
            return Err(Error::Revoked);
        }
        Ok(())
    }

    fn session_value<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        table: &T,
        id: &str,
        state: &[u8],
        context: &SessionContext,
        receiving: bool,
        claim: Option<&SessionClaim>,
    ) -> Result<Vec<u8>, Error> {
        if state.is_empty()
            || !valid_context(context)
            || claim.is_some_and(|cl| receiving || !valid_id(&cl.claim_id) || cl.claim_until <= 0)
        {
            return Err(Error::Invalid);
        }
        let old = self.get(table, &Ref::new(SESSION, id))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let mut v = SessionState {
            snapshot: state.to_vec(),
            context: context.clone(),
            created_at: now,
            retired: false,
            pending: claim.cloned(),
        };
        if old.revision > 0 {
            let prev: SessionState =
                serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
            if prev.context != *context {
                return Err(Error::Conflict);
            }
            v.created_at = prev.created_at;
            v.retired = prev.retired;
            if prev.retired && !receiving {
                return Err(Error::Conflict);
            }
            if !receiving && prev.pending.is_some() && claim.is_none() {
                return Err(Error::Conflict);
            }
            if let Some(cl) = claim
                && prev.pending.as_ref() != Some(cl)
            {
                return Err(Error::Conflict);
            }
            v.pending = if receiving { None } else { prev.pending };
        }
        Ok(encode_json(&v))
    }

    /// Reads the requested records in one consistent snapshot. Missing records
    /// appear with `revision == 0` and empty `data`.
    pub fn read(&self, refs: &[Ref]) -> Result<Snapshot, Error> {
        if refs.len() > MAX_READS {
            return Err(Error::Exhausted);
        }
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.control(&table)?;
            if !c.active {
                return Err(Error::Fenced);
            }
            let mut records = BTreeMap::new();
            let mut total: usize = 0;
            for r in refs {
                if !valid_ref(r) {
                    return Err(Error::Invalid);
                }
                let v = self.get(&table, r)?;
                total = total.saturating_add(v.data.len());
                if total > MAX_BATCH_BYTES {
                    return Err(Error::Exhausted);
                }
                records.insert(r.clone(), v);
            }
            Ok(Snapshot {
                namespace: self.ns.clone(),
                fence: c.fence,
                records,
            })
        })
    }

    /// Advances trust revision for `id`. Revocation is sticky and permanent
    /// for `id`.
    pub fn set_trust(
        &self,
        snap: &Snapshot,
        id: &str,
        value: &[u8],
        revoked: bool,
    ) -> Result<(), Error> {
        let r = Ref::new(TRUST, id);
        if !snap.records.contains_key(&r) {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let old = self.get(&table, &r)?;
            if old.revision > 0 {
                let tr: TrustRecord =
                    serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
                if tr.revoked && !revoked {
                    return Err(Error::Revoked);
                }
            }
            let mut changes = BTreeMap::new();
            changes.insert(
                r,
                encode_json(&TrustRecord {
                    revoked,
                    value: value.to_vec(),
                }),
            );
            self.changes(&mut table, c, snap, changes)
        })
    }

    /// Atomically commits every candidate session and one exact complete
    /// fanout record together.
    pub fn commit_send(
        &self,
        snap: &Snapshot,
        id: &str,
        packets: &[SendCandidate],
        archive: &[u8],
    ) -> Result<SendResult, Error> {
        self.commit_send_inner(snap, id, packets, archive, None)
    }

    pub(crate) fn commit_send_inner(
        &self,
        snap: &Snapshot,
        id: &str,
        packets: &[SendCandidate],
        archive: &[u8],
        attempt: Option<AttemptDescriptor>,
    ) -> Result<SendResult, Error> {
        if archive.len() > MAX_RECORD_BYTES {
            return Err(Error::Exhausted);
        }
        if !valid_id(id) || (packets.is_empty() && attempt.is_none()) || archive.is_empty() {
            return Err(Error::Invalid);
        }
        if packets.len() > MAX_FANOUT {
            return Err(Error::Exhausted);
        }
        let out_ref = Ref::new(OUTBOX, id);
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence(&table, snap)?;
            let old = self.get(&table, &out_ref)?;
            if old.revision > 0 {
                let saved: OutboundRecord =
                    serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
                check_send_authority(&c, &saved.packets, saved.attempt.as_ref())?;
                for p in &saved.packets {
                    self.check_trust(&table, snap, &p.trust_id)?;
                    let current = self.get(&table, &Ref::new(TRUST, &p.trust_id))?;
                    if current.revision != p.trust_revision {
                        return Err(Error::Conflict);
                    }
                }
                return Ok(SendResult {
                    data: old.data,
                    reused: true,
                });
            }
            self.cas(&table, snap)?;
            let mut changes = BTreeMap::new();
            let mut saved = OutboundRecord {
                attempt: attempt.clone(),
                receipt: None,
                packets: Vec::with_capacity(packets.len()),
                status: "pending".to_owned(),
                archive: archive.to_vec(),
            };
            check_send_authority(&c, packets, attempt.as_ref())?;
            if let Some(ref desc) = attempt {
                prepare_attempt(self, &table, &mut c, snap, desc, &mut changes)?;
            }
            for p in packets {
                let r = Ref::new(SESSION, &p.session_id);
                let Some(snap_rec) = snap.records.get(&r) else {
                    return Err(Error::Invalid);
                };
                if changes.contains_key(&r) {
                    return Err(Error::Invalid);
                }
                if p.envelope.len() > MAX_RECORD_BYTES || p.state.len() > MAX_RECORD_BYTES {
                    return Err(Error::Exhausted);
                }
                if p.envelope.is_empty() {
                    return Err(Error::Invalid);
                }
                if attempt.is_some() && snap_rec.revision == 0 && p.claim.is_none() {
                    return Err(Error::Invalid);
                }
                self.check_trust(&table, snap, &p.trust_id)?;
                let state = self.session_value(
                    &table,
                    &p.session_id,
                    &p.state,
                    &p.context,
                    false,
                    p.claim.as_ref(),
                )?;
                changes.insert(r, state);
                if !p.replaces.is_empty() {
                    let old_ref = Ref::new(SESSION, &p.replaces);
                    let Some(old_snap) = snap.records.get(&old_ref) else {
                        return Err(Error::Invalid);
                    };
                    if old_snap.revision == 0
                        || snap_rec.revision != 0
                        || p.replaces == p.session_id
                        || changes.contains_key(&old_ref)
                    {
                        return Err(Error::Invalid);
                    }
                    let mut previous: SessionState =
                        serde_json::from_slice(&old_snap.data).map_err(|_| Error::Corrupt)?;
                    if previous.context != p.context || previous.retired {
                        return Err(Error::Conflict);
                    }
                    previous.retired = true;
                    changes.insert(old_ref, encode_json(&previous));
                }
                let trust_rev = snap
                    .records
                    .get(&Ref::new(TRUST, &p.trust_id))
                    .map_or(0, |tr| tr.revision);
                saved.packets.push(SendCandidate {
                    session_id: p.session_id.clone(),
                    trust_id: p.trust_id.clone(),
                    replaces: String::new(),
                    state: Vec::new(),
                    envelope: p.envelope.clone(),
                    context: p.context.clone(),
                    trust_revision: trust_rev,
                    claim: None,
                });
            }
            let out = encode_json(&saved);
            changes.insert(out_ref, out.clone());
            self.changes(&mut table, c, snap, changes)?;
            Ok(SendResult {
                data: out,
                reused: false,
            })
        })
    }

    /// Marks a legacy outbox batch `"sent"`. Never rewinds session state or
    /// modifies attempt records.
    pub fn ack(&self, snap: &Snapshot, id: &str) -> Result<(), Error> {
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let r = Ref::new(OUTBOX, id);
            let v = self.get(&table, &r)?;
            if v.revision == 0 {
                return Err(Error::Invalid);
            }
            let mut b: OutboundRecord =
                serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)?;
            if b.attempt.is_some() {
                return Err(Error::Invalid);
            }
            if b.status == "sent" {
                return Ok(());
            }
            b.status = "sent".to_owned();
            let mut changes = BTreeMap::new();
            changes.insert(r, encode_json(&b));
            self.changes(&mut table, c, snap, changes)
        })
    }

    /// Atomically commits a received session update, optional consumed OTK +
    /// account update, inbox dedup record, and readable archive.
    pub fn commit_receive(
        &self,
        snap: &Snapshot,
        id: &str,
        p: &ReceiveCandidate,
    ) -> Result<Vec<u8>, Error> {
        if (!p.account.is_empty()) != (!p.consumed_otk.is_empty()) {
            return Err(Error::Invalid);
        }
        if p.envelope.len() > MAX_RECORD_BYTES || p.archive.len() > MAX_RECORD_BYTES {
            return Err(Error::Exhausted);
        }
        if !valid_id(id) || p.envelope.is_empty() || p.archive.is_empty() {
            return Err(Error::Invalid);
        }
        let inbox_ref = Ref::new(INBOX, id);
        let digest = hex_lower(&Sha256::digest(&p.envelope));
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            let old = self.get(&table, &inbox_ref)?;
            if old.revision > 0 {
                let rec: ReceivedRecord =
                    serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
                if rec.digest != digest {
                    return Err(Error::Conflict);
                }
                return Ok(rec.archive);
            }
            self.cas(&table, snap)?;
            self.check_trust(&table, snap, &p.trust_id)?;
            let sr = Ref::new(SESSION, &p.session_id);
            if !snap.records.contains_key(&sr) {
                return Err(Error::Invalid);
            }
            let state =
                self.session_value(&table, &p.session_id, &p.session, &p.context, true, None)?;
            let mut changes = BTreeMap::new();
            changes.insert(sr, state);
            changes.insert(
                inbox_ref,
                encode_json(&ReceivedRecord {
                    digest: digest.clone(),
                    archive: p.archive.clone(),
                }),
            );
            let account_id = if p.account_id.is_empty() {
                "local"
            } else {
                &p.account_id
            };
            if !p.account.is_empty() {
                let ar = Ref::new(ACCOUNT, account_id);
                if !snap.records.contains_key(&ar) {
                    return Err(Error::Invalid);
                }
                changes.insert(ar, p.account.clone());
            }
            if !p.consumed_otk.is_empty() {
                let or = Ref::new(OBLIGATION, &p.consumed_otk);
                let Some(v) = snap.records.get(&or) else {
                    return Err(Error::Invalid);
                };
                if v.revision == 0 || p.account.is_empty() {
                    return Err(Error::Invalid);
                }
                let mut o: OTKObligation =
                    serde_json::from_slice(&v.data).map_err(|_| Error::Corrupt)?;
                if o.account_id != account_id || o.closed {
                    return Err(Error::Conflict);
                }
                o.consumed = true;
                changes.insert(or, encode_json(&o));
            }
            self.changes(&mut table, c, snap, changes)?;
            Ok(p.archive.clone())
        })
    }

    /// Destroys all active protected state and advances the persistent fence
    /// to an inactive generation in one atomic commit.
    pub fn logout(&self, fence: u64) -> Result<(), Error> {
        self.update(|tx| {
            let next_fence = {
                let table = tx
                    .open_table(DATA_TABLE)
                    .map_err(|e| Error::Backend(e.to_string()))?;
                let c = self.control(&table)?;
                if c.fence != fence {
                    return Err(Error::Fenced);
                }
                if c.fence == MAX_REVISION {
                    return Err(Error::Exhausted);
                }
                c.fence + 1
            };
            tx.delete_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let next = Control {
                fence: next_fence,
                active: false,
                ..Control::default()
            };
            self.put(
                &mut table,
                &control_ref(),
                &Record {
                    revision: 1,
                    data: encode_json(&next),
                },
            )
        })
    }

    /// Commits a publication for the default `"local"` account ID.
    pub fn commit_publication(
        &self,
        snap: &Snapshot,
        id: &str,
        account: &[u8],
        signed: &[u8],
        otks: &BTreeMap<String, OTKObligation>,
    ) -> Result<Vec<u8>, Error> {
        self.commit_publication_for_account(snap, "local", id, account, signed, otks)
    }

    /// Atomically commits a candidate account, immutable publication payload,
    /// and private OTK obligations for `account_id`.
    pub fn commit_publication_for_account(
        &self,
        snap: &Snapshot,
        account_id: &str,
        id: &str,
        account: &[u8],
        signed: &[u8],
        otks: &BTreeMap<String, OTKObligation>,
    ) -> Result<Vec<u8>, Error> {
        if !valid_id(account_id) || !valid_id(id) || account.is_empty() || signed.is_empty() {
            return Err(Error::Invalid);
        }
        if otks.is_empty() || otks.len() > MAX_OUTSTANDING_OTKS {
            return Err(Error::Exhausted);
        }
        let pub_ref = Ref::new(PUBLICATION, id);
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            if c.sending_blocked || account_id != c.account_id {
                return Err(Error::Fenced);
            }
            let old = self.get(&table, &pub_ref)?;
            if old.revision > 0 {
                let publication: PublicationRecord =
                    serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
                if publication.account_id != account_id {
                    return Err(Error::Conflict);
                }
                return Ok(publication.payload);
            }
            self.cas(&table, snap)?;
            let ar = Ref::new(ACCOUNT, account_id);
            if !snap.records.contains_key(&ar) {
                return Err(Error::Invalid);
            }
            if c.outstanding + otks.len() as i64 > MAX_OUTSTANDING_OTKS as i64 {
                return Err(Error::Exhausted);
            }
            let mut changes = BTreeMap::new();
            changes.insert(ar, account.to_vec());
            changes.insert(
                pub_ref.clone(),
                encode_json(&PublicationRecord {
                    account_id: account_id.to_owned(),
                    payload: signed.to_vec(),
                }),
            );
            for (otk_id, orig) in otks {
                let r = Ref::new(OBLIGATION, otk_id);
                let v = self.get(&table, &r)?;
                if v.revision != 0
                    || orig.publication_id != pub_ref.id
                    || orig.consumed
                    || orig.closed
                {
                    return Err(Error::Conflict);
                }
                let mut o = orig.clone();
                if !o.account_id.is_empty() && o.account_id != account_id {
                    return Err(Error::Invalid);
                }
                o.account_id = account_id.to_owned();
                if o.account_epoch != 0 && o.account_epoch != c.account_epoch {
                    return Err(Error::Conflict);
                }
                o.account_epoch = c.account_epoch;
                if o.key_id.is_empty() {
                    o.key_id = otk_id.clone();
                }
                changes.insert(r, encode_json(&o));
            }
            self.changes(&mut table, c, snap, changes)?;
            Ok(signed.to_vec())
        })
    }

    /// Freezes exact signed-directory claim request bytes before transport.
    pub fn reserve_claim(
        &self,
        snap: &Snapshot,
        id: &str,
        trust_id: &str,
        request: &[u8],
    ) -> Result<Vec<u8>, Error> {
        if !valid_id(id) || !valid_id(trust_id) || request.is_empty() {
            return Err(Error::Invalid);
        }
        if request.len() > MAX_RECORD_BYTES {
            return Err(Error::Exhausted);
        }
        let claim_ref = Ref::new(CLAIM, id);
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            if c.sending_blocked {
                return Err(Error::Fenced);
            }
            self.check_trust(&table, snap, trust_id)?;
            let old = self.get(&table, &claim_ref)?;
            if old.revision > 0 {
                let saved: ClaimRecord =
                    serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
                let current = self.get(&table, &Ref::new(TRUST, &saved.trust_id))?;
                if saved.account_id != c.account_id || saved.account_epoch != c.account_epoch {
                    return Err(Error::Fenced);
                }
                if saved.trust_id != trust_id || current.revision != saved.trust_revision {
                    return Err(Error::Conflict);
                }
                return Ok(saved.request);
            }
            self.cas(&table, snap)?;
            let trust_rev = snap
                .records
                .get(&Ref::new(TRUST, trust_id))
                .map_or(0, |tr| tr.revision);
            let mut changes = BTreeMap::new();
            changes.insert(
                claim_ref,
                encode_json(&ClaimRecord {
                    account_id: c.account_id.clone(),
                    account_epoch: c.account_epoch,
                    trust_id: trust_id.to_owned(),
                    trust_revision: trust_rev,
                    request: request.to_vec(),
                }),
            );
            self.changes(&mut table, c, snap, changes)?;
            Ok(request.to_vec())
        })
    }

    /// Bounded recovery enumeration (at most 200 references per call).
    pub fn pending_refs(&self, kind: &str, after: &str, limit: usize) -> Result<Vec<Ref>, Error> {
        if !valid_ref(&Ref::new(kind, "probe")) || !(1..=200).contains(&limit) {
            return Err(Error::Invalid);
        }
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.control(&table)?;
            if !c.active {
                return Err(Error::Fenced);
            }
            let prefix = format!("{{\"Kind\":\"{kind}\",\"ID\":").into_bytes();
            let start = if after.is_empty() {
                prefix.clone()
            } else {
                encode_ref(&Ref::new(kind, after))
            };
            let mut refs = Vec::new();
            let iter = table.range(start.as_slice()..).map_err(map_storage_err)?;
            for item in iter {
                let (k, _) = item.map_err(map_storage_err)?;
                let kb = k.value();
                if !kb.starts_with(&prefix) || refs.len() >= limit {
                    break;
                }
                let r = decode_ref(kb).ok_or(Error::Corrupt)?;
                if r.id == after {
                    continue;
                }
                refs.push(r);
            }
            Ok(refs)
        })
    }

    /// Revalidates identity and current peer trust under a read transaction
    /// and returns the original committed operation with `reused == true`.
    pub fn retry_send(&self, fence: u64, id: &str) -> Result<SendResult, Error> {
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence_by_id(&table, fence)?;
            let v = self.get(&table, &Ref::new(OUTBOX, id))?;
            if v.revision == 0 {
                return Err(Error::Invalid);
            }
            let saved: OutboundRecord =
                serde_json::from_slice(&v.data).map_err(|_| Error::Corrupt)?;
            check_send_authority(&c, &saved.packets, saved.attempt.as_ref())?;
            if saved.attempt.is_some() && saved.status != "pending" {
                return Err(Error::Conflict);
            }
            for p in &saved.packets {
                let r = self.get(&table, &Ref::new(TRUST, &p.trust_id))?;
                if r.revision == 0 {
                    return Err(Error::Corrupt);
                }
                let trust: TrustRecord =
                    serde_json::from_slice(&r.data).map_err(|_| Error::Corrupt)?;
                if trust.revoked {
                    return Err(Error::Revoked);
                }
                if r.revision != p.trust_revision {
                    return Err(Error::Conflict);
                }
            }
            Ok(SendResult {
                data: v.data,
                reused: true,
            })
        })
    }

    /// Replaces the readable archive of one `Inbox` or terminal `Outbox`
    /// record while preserving delivery and dedupe metadata.
    pub fn redact_archive(&self, snap: &Snapshot, r: &Ref, archive: &[u8]) -> Result<(), Error> {
        if archive.is_empty()
            || archive.len() > MAX_RECORD_BYTES
            || (r.kind != INBOX && r.kind != OUTBOX)
            || !valid_ref(r)
        {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            if !snap.records.contains_key(r) {
                return Err(Error::Invalid);
            }
            self.cas(&table, snap)?;
            let v = self.get(&table, r)?;
            if v.revision == 0 {
                return Err(Error::Invalid);
            }
            let data = if r.kind == INBOX {
                let mut rec: ReceivedRecord =
                    serde_json::from_slice(&v.data).map_err(|_| Error::Corrupt)?;
                rec.archive = archive.to_vec();
                encode_json(&rec)
            } else {
                let mut b: OutboundRecord =
                    serde_json::from_slice(&v.data).map_err(|_| Error::Corrupt)?;
                if b.attempt.is_some() {
                    let terminal = b.receipt.as_ref().is_some_and(|rcpt| {
                        matches!(rcpt.state.as_str(), "accepted" | "rejected" | "aborted")
                    });
                    if !terminal {
                        return Err(Error::Conflict);
                    }
                } else if b.status != "sent" {
                    return Err(Error::Conflict);
                }
                b.archive = archive.to_vec();
                encode_json(&b)
            };
            let mut changes = BTreeMap::new();
            changes.insert(r.clone(), data);
            self.changes(&mut table, c, snap, changes)
        })
    }

    /// Reports the namespace's current record count and logical stored bytes.
    pub fn usage(&self) -> Result<(i64, i64), Error> {
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.control(&table)?;
            Ok((c.count, c.bytes))
        })
    }

    /// Test-support: returns the number of outstanding OTK obligations and
    /// whether sending is blocked.
    #[doc(hidden)]
    pub fn outstanding_obligations_for_test(&self) -> Result<(i64, bool), Error> {
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.control(&table)?;
            Ok((c.outstanding, c.sending_blocked))
        })
    }

    /// Test-support: enforces a simulated backend file-size ceiling (0 disables).
    #[doc(hidden)]
    pub fn set_max_db_size_for_test(&self, max_bytes: u64) {
        self.max_db_size.store(max_bytes, Ordering::Release);
    }

    /// Test-support: overrides the logical namespace byte ceiling for this store.
    #[doc(hidden)]
    pub fn set_max_namespace_bytes_for_test(&self, limit: usize) {
        self.max_namespace_bytes.store(limit, Ordering::Release);
    }

    /// Test-support: flips one bit in the encrypted ciphertext of record `r`.
    #[doc(hidden)]
    pub fn corrupt_record_for_test(&self, r: &Ref) -> Result<(), Error> {
        let key = encode_ref(r);
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut raw = match table.get(key.as_slice()).map_err(map_storage_err)? {
                Some(v) => v.value().to_vec(),
                None => return Err(Error::Invalid),
            };
            if let Some(last) = raw.last_mut() {
                *last ^= 1;
            }
            table
                .insert(key.as_slice(), raw.as_slice())
                .map_err(map_storage_err)?;
            Ok(())
        })
    }

    /// Test-support: directly sets the `RetiredMark` in the control record
    /// (simulates namespaces upgraded from versions before `NoteRetired`
    /// dropped controls).
    #[doc(hidden)]
    pub fn set_retired_mark_for_test(&self, mark: RetiredMark) -> Result<(), Error> {
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.control(&table)?;
            c.retired = Some(mark);
            self.put_control(&mut table, &c)
        })
    }

    /// Test-support: opens a write transaction, stages encrypted records
    /// WITHOUT committing, invokes `on_staged`, and then aborts the
    /// transaction (used by subprocess kill durability tests).
    #[doc(hidden)]
    pub fn stage_uncommitted_for_test(
        &self,
        writes: &[(Ref, Vec<u8>)],
        on_staged: impl FnOnce(),
    ) -> Result<(), Error> {
        let guard = self
            .db
            .read()
            .map_err(|_| Error::Backend("store lock poisoned".to_owned()))?;
        let db = guard
            .as_ref()
            .ok_or_else(|| Error::Backend("store closed".to_owned()))?;
        let tx = db
            .begin_write()
            .map_err(|e| Error::Backend(e.to_string()))?;
        {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            for (r, data) in writes {
                self.put(
                    &mut table,
                    r,
                    &Record {
                        revision: 1,
                        data: data.clone(),
                    },
                )?;
            }
        }
        on_staged();
        tx.abort().map_err(map_storage_err)?;
        Ok(())
    }
}

fn get_record<T: ReadableTable<&'static [u8], &'static [u8]>>(
    table: &T,
    aead: &Aes256Gcm,
    ns: &str,
    r: &Ref,
) -> Result<Record, Error> {
    let key = encode_ref(r);
    let Some(raw_guard) = table.get(key.as_slice()).map_err(map_storage_err)? else {
        return Ok(Record::default());
    };
    let raw = raw_guard.value();
    if raw.len() < 8 + NONCE_LEN + TAG_LEN {
        return Err(Error::Corrupt);
    }
    let rev = u64::from_be_bytes(raw[..8].try_into().map_err(|_| Error::Corrupt)?);
    if rev == 0 || rev > MAX_REVISION {
        return Err(Error::Corrupt);
    }
    let nonce_bytes: [u8; NONCE_LEN] = raw[8..8 + NONCE_LEN]
        .try_into()
        .map_err(|_| Error::Corrupt)?;
    let nonce = Nonce::from(nonce_bytes);
    let aad = encode_aad(ns, r, rev);
    let plain = aead
        .decrypt(
            &nonce,
            Payload {
                msg: &raw[8 + NONCE_LEN..],
                aad: &aad,
            },
        )
        .map_err(|_| Error::Corrupt)?;
    Ok(Record {
        revision: rev,
        data: plain,
    })
}

fn put_record(
    table: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
    aead: &Aes256Gcm,
    ns: &str,
    r: &Ref,
    v: &Record,
) -> Result<(), Error> {
    if v.revision == 0 || v.revision > MAX_REVISION {
        return Err(Error::Exhausted);
    }
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce_bytes).map_err(|e| Error::Backend(format!("random nonce: {e}")))?;
    let nonce = Nonce::from(nonce_bytes);
    let aad = encode_aad(ns, r, v.revision);
    let ct = aead
        .encrypt(
            &nonce,
            Payload {
                msg: &v.data,
                aad: &aad,
            },
        )
        .map_err(|_| Error::Corrupt)?;
    let mut raw = Vec::with_capacity(8 + NONCE_LEN + ct.len());
    raw.extend_from_slice(&v.revision.to_be_bytes());
    raw.extend_from_slice(&nonce_bytes);
    raw.extend_from_slice(&ct);
    let key = encode_ref(r);
    table
        .insert(key.as_slice(), raw.as_slice())
        .map_err(map_storage_err)?;
    Ok(())
}

fn parse_control(r: &Record) -> Result<Control, Error> {
    if r.revision == 0 {
        return Err(Error::Corrupt);
    }
    let c: Control = serde_json::from_slice(&r.data).map_err(|_| Error::Corrupt)?;
    if c.fence == 0 || c.fence > MAX_REVISION || c.count < 0 || c.bytes < 0 {
        return Err(Error::Corrupt);
    }
    Ok(c)
}
