//! File-backed `redb::StorageBackend` wrapper that delegates every I/O and
//! locking call to `redb::backends::FileBackend` while supporting an optional
//! dynamic file-size ceiling (used to simulate backend allocation failures in
//! durability tests, mirroring Go's `bbolt.DB.MaxSize`).

use std::fs::File;
use std::io;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use redb::{BackendError, StorageBackend, backends::FileBackend};

#[derive(Debug)]
pub(crate) struct BoundedFileBackend {
    inner: FileBackend,
    max_size: Arc<AtomicU64>,
}

impl BoundedFileBackend {
    pub(crate) fn new(file: File, max_size: Arc<AtomicU64>) -> Self {
        Self {
            inner: FileBackend::new(file),
            max_size,
        }
    }

    fn check_limit(&self, needed_len: u64) -> Result<(), BackendError> {
        let limit = self.max_size.load(Ordering::Acquire);
        if limit > 0 && needed_len > limit {
            return Err(BackendError::Io(io::Error::other(
                "database max size reached",
            )));
        }
        Ok(())
    }
}

impl StorageBackend for BoundedFileBackend {
    fn len(&self) -> Result<u64, BackendError> {
        self.inner.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.inner.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.check_limit(len)?;
        self.inner.set_len(len)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.inner.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| BackendError::Io(io::Error::other("write offset overflow")))?;
        self.check_limit(end)?;
        self.inner.write(offset, data)
    }

    fn close(&self) -> Result<(), BackendError> {
        self.inner.close()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.inner.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.query_lock_range(start, end)
    }
}
