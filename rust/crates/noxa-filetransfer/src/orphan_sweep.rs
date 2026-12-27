//! Orphan blob & stale partial sweep configuration and results (port of
//! `internal/filetransfer/orphan_sweep.go`).

use std::time::{Duration, SystemTime};

/// How often a full orphan sweep pass starts (6 hours).
pub const ORPHAN_SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 3600);

/// Default minimum age of an unreferenced blob before removal (24 hours).
pub const DEFAULT_ORPHAN_GRACE: Duration = Duration::from_secs(24 * 3600);

/// Floor on `OrphanPolicy::grace` to avoid racing live uploads (1 hour).
pub const MIN_ORPHAN_GRACE: Duration = Duration::from_secs(3600);

/// Configuration for the bounded orphan-file retention sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrphanPolicy {
    /// Turns the whole sweep off, partial cleanup included.
    pub disabled: bool,
    /// Logs and counts what would be removed without removing it.
    pub dry_run: bool,
    /// Minimum age of an unreferenced blob before removal (clamped to >= 1h).
    pub grace: Duration,
    /// Removes `files` rows whose blob is gone (off by default).
    pub delete_missing_rows: bool,
}

impl Default for OrphanPolicy {
    fn default() -> Self {
        Self {
            disabled: false,
            dry_run: false,
            grace: DEFAULT_ORPHAN_GRACE,
            delete_missing_rows: false,
        }
    }
}

impl OrphanPolicy {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        if self.grace < MIN_ORPHAN_GRACE {
            self.grace = DEFAULT_ORPHAN_GRACE;
        }
        self
    }
}

/// Counts for one orphan sweep pass (or one tick of a pass).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrphanSweepResult {
    pub stale_partials: usize,
    pub orphan_blobs: usize,
    pub orphan_bytes: i64,
    pub missing_blobs: usize,
    pub rows_removed: usize,
    pub channels_done: usize,
    pub pass_completed: bool,
    pub dry_run: bool,
    pub removal_failure: usize,
}

impl OrphanSweepResult {
    pub fn add(&mut self, other: Self) {
        self.stale_partials += other.stale_partials;
        self.orphan_blobs += other.orphan_blobs;
        self.orphan_bytes += other.orphan_bytes;
        self.missing_blobs += other.missing_blobs;
        self.rows_removed += other.rows_removed;
        self.removal_failure += other.removal_failure;
    }
}

#[derive(Default)]
pub(crate) struct OrphanSweepState {
    pub next: Option<SystemTime>,
    pub pending: Vec<i64>,
    pub running: bool,
    pub total: OrphanSweepResult,
    pub last_pass: OrphanSweepResult,
}
