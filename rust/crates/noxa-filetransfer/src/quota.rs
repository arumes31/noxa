//! Per-channel and per-uploader physical byte quota math (port of
//! `Quota` in `server.go` and `quota.go`).

/// One axis of the file quota model (per-channel or per-uploader).
/// `limit == 0` means unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quota {
    pub used: i64,
    pub limit: i64,
}

impl Quota {
    /// Reports whether storing `size` additional bytes would exceed `limit`,
    /// without integer overflow even when `size == i64::MAX`.
    #[must_use]
    pub const fn exceeded(&self, size: i64) -> bool {
        self.limit > 0 && (self.used > self.limit || size > self.limit - self.used)
    }
}

/// Pairs physical usage with a MiB ceiling (`limit_mb <= 0` => unlimited).
#[must_use]
pub const fn quota_for(used: i64, limit_mb: i64) -> Quota {
    if limit_mb <= 0 {
        return Quota { used, limit: 0 };
    }
    let limit = if limit_mb > (i64::MAX >> 20) {
        i64::MAX
    } else {
        limit_mb << 20
    };
    Quota { used, limit }
}
