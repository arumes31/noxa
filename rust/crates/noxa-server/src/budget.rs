//! Per-session request rate budgets (`request_budget.go`) and pre-authentication
//! connection admission caps with RAII guards (`preauth_admission.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use noxa_gocompat_time::Time;
use noxa_netproto::{
    MSG_AUDIO_STATE_SET, MSG_AVATAR_SET, MSG_CHANNEL_ICON_SET, MSG_CHAT_HISTORY,
    MSG_DISPLAY_NAME_SET, MSG_EMOJI_UPLOAD, MSG_FILE_LIST, MSG_FILE_TRANSFER_INIT,
    MSG_ICE_CANDIDATE, MSG_JOIN_CHANNEL, MSG_LINK_PREVIEW_REQUEST, MSG_OLM_ADMISSION_REQUEST,
    MSG_OLM_DIRECTORY_REQUEST, MSG_PING, MSG_SET_STATUS, MSG_SPOKEN_NAME_GET,
    MSG_VIDEO_STREAM_CONTROL, MSG_VOICE_QUEUE_REQUEST, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER,
    MessageType,
};

/// Global pre-authentication handshake cap (2048).
pub const MAX_PREAUTH_CONNECTIONS: usize = 2048;

/// Per-source (IPv4 or IPv6 /64) pre-authentication handshake cap (16).
pub const MAX_PREAUTH_PER_IP: usize = 16;

/// Maximum control frame size before authentication (32 KiB).
pub const PREAUTH_FRAME_LIMIT: u32 = 32 << 10;

/// Default guest sessions allowed per source address (mirrors `web.ws_connections_per_ip`).
pub const DEFAULT_GUEST_SESSIONS_PER_ADDRESS: usize = 8;

/// Maximum unauthenticated login/signature/device frames per connection.
pub const MAX_PREAUTH_AUTH_REQUESTS: usize = 16;

// --- Session Request Budget (request_budget.go) ---

#[derive(Debug, Clone, Copy, Default)]
struct RequestBucket {
    tokens: f64,
    updated: Option<Time>,
}

/// Fixed 12-class per-session token-bucket rate limiter matching Go's
/// `sessionRequestBudget`.
#[derive(Debug)]
pub struct SessionRequestBudget {
    buckets: Mutex<[RequestBucket; 12]>,
}

impl Default for SessionRequestBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRequestBudget {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buckets: Mutex::new([RequestBucket::default(); 12]),
        }
    }

    /// Maps `msg_type` to `(class_index, burst, rate_per_sec)`.
    #[must_use]
    pub fn classify(msg_type: MessageType) -> (usize, f64, f64) {
        match msg_type {
            MSG_LINK_PREVIEW_REQUEST | MSG_OLM_DIRECTORY_REQUEST => (3, 12.0, 2.0),
            MSG_OLM_ADMISSION_REQUEST => (4, 400.0, 16.0),
            MSG_CHAT_HISTORY | MSG_FILE_LIST | MSG_FILE_TRANSFER_INIT | MSG_JOIN_CHANNEL => {
                (1, 24.0, 4.0)
            }
            MSG_ICE_CANDIDATE | MSG_WEBRTC_ANSWER => (2, 256.0, 64.0),
            MSG_WEBRTC_OFFER => (6, 64.0, 8.0),
            MSG_SPOKEN_NAME_GET => (7, 40.0, 1.0),
            MSG_AUDIO_STATE_SET => (9, 20.0, 4.0),
            MSG_VOICE_QUEUE_REQUEST => (8, 20.0, 4.0),
            MSG_SET_STATUS | MSG_DISPLAY_NAME_SET => (5, 5.0, 0.5),
            MSG_AVATAR_SET | MSG_EMOJI_UPLOAD | MSG_CHANNEL_ICON_SET => (10, 4.0, 0.2),
            MSG_VIDEO_STREAM_CONTROL => (11, 30.0, 10.0),
            _ => (0, 120.0, 60.0),
        }
    }

    /// Reports whether `msg_type` is within budget at `now`. `MSG_PING` is always allowed.
    pub fn allow(&self, msg_type: MessageType, now: Time) -> bool {
        if msg_type == MSG_PING {
            return true;
        }
        let (class, burst, rate) = Self::classify(msg_type);
        self.take(class, burst, rate, now)
    }

    fn take(&self, class: usize, burst: f64, rate: f64, now: Time) -> bool {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = &mut buckets[class];
        match bucket.updated {
            None => {
                bucket.tokens = burst;
            }
            Some(prev) => {
                let elapsed_secs = (now.sub(prev) as f64 / 1e9).max(0.0);
                bucket.tokens = burst.min(bucket.tokens + elapsed_secs * rate);
            }
        }
        bucket.updated = Some(now);
        if bucket.tokens < 1.0 {
            return false;
        }
        bucket.tokens -= 1.0;
        true
    }
}

// --- Pre-auth Admission Tracker with RAII Guard (preauth_admission.go) ---

#[derive(Debug, Default)]
struct PreauthInner {
    total: usize,
    by_ip: HashMap<String, usize>,
}

/// Tracks pending pre-authentication connections globally and per normalized
/// source address (`/64` for IPv6, exact IP for IPv4).
#[derive(Debug)]
pub struct PreauthAdmission {
    max_total: usize,
    max_per_ip: usize,
    inner: Mutex<PreauthInner>,
}

/// RAII permit releasing a pre-auth slot on drop (or explicit `release()`).
/// Idempotent: calling `release()` after authentication prevents double-decrement on drop.
#[derive(Debug)]
pub struct PreauthPermit {
    admission: Arc<PreauthAdmission>,
    source_key: Option<String>,
}

impl PreauthPermit {
    /// Releases the pre-auth slot early (e.g., immediately upon authentication).
    pub fn release(&mut self) {
        if let Some(key) = self.source_key.take() {
            self.admission.release_key(&key);
        }
    }

    /// Returns the normalized source address key if still held.
    #[must_use]
    pub fn source_key(&self) -> Option<&str> {
        self.source_key.as_deref()
    }
}

impl Drop for PreauthPermit {
    fn drop(&mut self) {
        self.release();
    }
}

impl Default for PreauthAdmission {
    fn default() -> Self {
        Self::new(MAX_PREAUTH_CONNECTIONS, MAX_PREAUTH_PER_IP)
    }
}

impl PreauthAdmission {
    #[must_use]
    pub fn new(max_total: usize, max_per_ip: usize) -> Self {
        Self {
            max_total,
            max_per_ip,
            inner: Mutex::new(PreauthInner::default()),
        }
    }

    /// Attempts to reserve one pre-auth slot for normalized source key `source_key`.
    pub fn try_acquire(self: &Arc<Self>, source_key: impl Into<String>) -> Option<PreauthPermit> {
        let key = source_key.into();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ip_count = inner.by_ip.get(&key).copied().unwrap_or(0);
        if inner.total >= self.max_total || ip_count >= self.max_per_ip {
            return None;
        }
        inner.total += 1;
        *inner.by_ip.entry(key.clone()).or_insert(0) += 1;
        Some(PreauthPermit {
            admission: Arc::clone(self),
            source_key: Some(key),
        })
    }

    fn release_key(&self, key: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = inner.by_ip.get_mut(key) {
            if *count <= 1 {
                inner.by_ip.remove(key);
            } else {
                *count -= 1;
            }
            inner.total = inner.total.saturating_sub(1);
        }
    }

    /// Current total pending pre-auth connections.
    #[must_use]
    pub fn total(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).total
    }

    /// Current pending pre-auth connections for `source_key`.
    #[must_use]
    pub fn count_for(&self, source_key: &str) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_ip
            .get(source_key)
            .copied()
            .unwrap_or(0)
    }
}
