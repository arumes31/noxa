//! Ephemeral window placement handoff across update restarts
//! (port of `client/update_window.go` and `client/update_window_other.go`).

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::Error;

/// Environment variable carrying serialized window placement across restart.
pub const UPDATE_WINDOW_ENV: &str = "NOXA_UPDATE_WINDOW";
/// Maximum byte length of a serialized window placement payload.
pub const UPDATE_WINDOW_MAX_BYTES: usize = 1024;
/// Lifetime of a window placement handoff payload.
pub const UPDATE_WINDOW_TTL: Duration = Duration::from_secs(10 * 60);

/// Serialized window rectangle and maximized state passed to the successor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateWindowPlacement {
    pub version: i32,
    pub expires: i64,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub maximized: bool,
}

/// Encodes `placement` with version 1 and a 10-minute expiry from `now_unix`.
pub fn encode_update_window(
    mut placement: UpdateWindowPlacement,
    now_unix: i64,
) -> Result<String, Error> {
    placement.version = 1;
    placement.expires = now_unix.saturating_add(UPDATE_WINDOW_TTL.as_secs() as i64);
    let raw = serde_json::to_string(&placement)
        .map_err(|e| Error::msg(format!("encode window placement: {e}")))?;
    let _ = decode_update_window(&raw, now_unix)?;
    Ok(raw)
}

/// Validates and decodes an ephemeral window placement payload against `now_unix`.
///
/// Port of `decodeUpdateWindow` in `client/update_window.go`.
pub fn decode_update_window(raw: &str, now_unix: i64) -> Result<UpdateWindowPlacement, Error> {
    if raw.len() > UPDATE_WINDOW_MAX_BYTES {
        return Err(Error::msg("invalid or expired window placement"));
    }
    let p: UpdateWindowPlacement =
        serde_json::from_str(raw).map_err(|_| Error::msg("invalid or expired window placement"))?;
    let max_expires = now_unix.saturating_add(UPDATE_WINDOW_TTL.as_secs() as i64);
    if p.version != 1 || p.expires < now_unix || p.expires > max_expires {
        return Err(Error::msg("invalid or expired window placement"));
    }
    let w = i64::from(p.right) - i64::from(p.left);
    let h = i64::from(p.bottom) - i64::from(p.top);
    if !(100..=32768).contains(&w)
        || !(100..=32768).contains(&h)
        || p.left < -131_072
        || p.top < -131_072
        || p.right > 131_072
        || p.bottom > 131_072
    {
        return Err(Error::msg("invalid window bounds"));
    }
    Ok(p)
}

/// Platform hook for capturing and restoring native window geometry without
/// `unsafe` in portable code.
pub trait WindowPlacementBackend: Send + Sync {
    fn capture(&self) -> Result<Option<UpdateWindowPlacement>, Error>;
    fn apply(&self, placement: UpdateWindowPlacement) -> Result<(), Error>;
}

/// Portable no-op window placement backend (matches `update_window_other.go`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopWindowBackend;

impl WindowPlacementBackend for NoopWindowBackend {
    fn capture(&self) -> Result<Option<UpdateWindowPlacement>, Error> {
        Ok(None)
    }

    fn apply(&self, _placement: UpdateWindowPlacement) -> Result<(), Error> {
        Ok(())
    }
}

/// Manages one-shot window placement capture and restore across an update.
pub struct WindowHandoff {
    pending_raw: Mutex<Option<String>>,
    started_after_update: bool,
}

impl WindowHandoff {
    /// Captures any incoming `NOXA_UPDATE_WINDOW` value at process launch.
    #[must_use]
    pub fn new(raw: Option<String>, started_after_update: bool) -> Self {
        Self {
            pending_raw: Mutex::new(raw.filter(|s| !s.is_empty())),
            started_after_update,
        }
    }

    /// Captures the current window placement for a child launch environment.
    ///
    /// Returns `None` on capture failure so a stale placement is never forwarded.
    #[must_use]
    pub fn prepare_for_child(backend: &dyn WindowPlacementBackend) -> Option<String> {
        let now = unix_now();
        match backend.capture() {
            Ok(Some(p)) => encode_update_window(p, now).ok(),
            Ok(None) => None,
            Err(err) => {
                tracing::debug!(error = %err, "update window capture failed");
                None
            }
        }
    }

    /// Restores the incoming placement at most once, and only if this process
    /// was launched by the updater. Always consumes/clears the stored value.
    pub fn restore_once(&self, backend: &dyn WindowPlacementBackend) -> Result<bool, Error> {
        let raw = {
            let mut guard = self.pending_raw.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if !self.started_after_update {
            return Ok(false);
        }
        let Some(raw) = raw else {
            return Ok(false);
        };
        let placement = decode_update_window(&raw, unix_now())?;
        backend.apply(placement)?;
        Ok(true)
    }
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
