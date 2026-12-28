//! Media-key targeting and call-state caching for end-to-end encrypted private
//! calls (port of `client/call_media_e2ee.go`).

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use noxa_netproto::{CallRequest, CallResult, CallSession};

use super::media_e2ee::MediaKeyRequest;

/// Control scope type for encrypted private calls (`callMediaScopeType`).
pub const CALL_MEDIA_SCOPE_TYPE: &str = "call-media";

/// How long one fetched call state answers target checks (`callMediaStateTTL`).
pub const CALL_MEDIA_STATE_TTL: Duration = Duration::from_secs(2);

/// Error when a call media-key scope is not the session's current live call
/// (`errCallMediaScope`).
pub const ERR_CALL_MEDIA_SCOPE: &str = "media key scope is not your current private call";

/// Error when a call media-key target is not an accepted peer device of the
/// call (`errCallMediaTarget`).
pub const ERR_CALL_MEDIA_TARGET: &str =
    "media key target is not an accepted device of your private call";

/// Reports whether `s` is a canonical lowercase RFC 4122 UUID string
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`), matching Go's
/// `parsed, err := uuid.Parse(s); err == nil && parsed.String() == s`.
#[must_use]
pub fn is_canonical_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !matches!(c, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

struct CachedCallState {
    id: String,
    call: CallSession,
    fetched: Option<Instant>,
    epoch: u64,
}

/// Short-lived cache of the active private call's server state
/// (`callMediaStateCache`).
pub struct CallMediaStateCache {
    inner: Mutex<CachedCallState>,
}

impl Default for CallMediaStateCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CallMediaStateCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CachedCallState {
                id: String::new(),
                call: CallSession::default(),
                fetched: None,
                epoch: 0,
            }),
        }
    }

    /// Clears any cached call state and bumps the epoch so in-flight fetches
    /// from a previous session cannot repopulate the cache (e.g. on disconnect).
    pub fn clear(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.id.clear();
        st.call = CallSession::default();
        st.fetched = None;
        st.epoch = st.epoch.wrapping_add(1);
    }

    /// Returns `(call, from_cache)` for `id`, reusing a state fetched within
    /// [`CALL_MEDIA_STATE_TTL`] unless `fresh` is true (`callMediaState`).
    pub fn fetch<F>(
        &self,
        id: &str,
        fresh: bool,
        now: Instant,
        mut request_call: F,
    ) -> Result<(CallSession, bool), String>
    where
        F: FnMut(CallRequest) -> Result<CallResult, String>,
    {
        let epoch = {
            let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if !fresh
                && st.id == id
                && st
                    .fetched
                    .is_some_and(|t| now.saturating_duration_since(t) < CALL_MEDIA_STATE_TTL)
            {
                return Ok((st.call.clone(), true));
            }
            st.epoch
        };
        let result = request_call(CallRequest {
            action: "get".to_owned(),
            id: id.to_owned(),
            ..Default::default()
        })
        .map_err(|_| ERR_CALL_MEDIA_SCOPE.to_owned())?;
        let call = result.call.ok_or_else(|| ERR_CALL_MEDIA_SCOPE.to_owned())?;
        let fetched_at = Instant::now().max(now);
        {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if st.epoch == epoch {
                st.id = id.to_owned();
                st.call = call.clone();
                st.fetched = Some(fetched_at);
            }
        }
        Ok((call, false))
    }
}

/// Pure check behind [`check_call_media_key_target`] (`callMediaTargetAllowed`).
pub fn call_media_target_allowed(
    call: &CallSession,
    uid: &str,
    client_id: &str,
    device_id: &str,
    principal: &str,
    device: &str,
) -> Result<(), String> {
    if call.ended_at != 0 {
        return Err(ERR_CALL_MEDIA_SCOPE.to_owned());
    }
    let Some(self_p) = call.participant(uid) else {
        return Err(ERR_CALL_MEDIA_SCOPE.to_owned());
    };
    if self_p.state != "accepted"
        || self_p.client_id != client_id
        || (!self_p.device_id.is_empty() && self_p.device_id != device_id)
    {
        return Err(ERR_CALL_MEDIA_SCOPE.to_owned());
    }
    if principal == uid {
        return Err(ERR_CALL_MEDIA_TARGET.to_owned());
    }
    let Some(target) = call.participant(principal) else {
        return Err(ERR_CALL_MEDIA_TARGET.to_owned());
    };
    if target.state != "accepted"
        || target.client_id.is_empty()
        || target.device_id.is_empty()
        || target.device_id != device
    {
        return Err(ERR_CALL_MEDIA_TARGET.to_owned());
    }
    Ok(())
}

/// Allows a call media key only within a live call in which this session
/// answered and only to another participant's answering device, refreshing a
/// stale cache once before failing closed (`checkCallMediaKeyTarget`).
#[allow(clippy::too_many_arguments)]
pub fn check_call_media_key_target<F>(
    cache: &CallMediaStateCache,
    uid: &str,
    client_id: &str,
    device_id: &str,
    req: &MediaKeyRequest,
    now: Instant,
    mut request_call: F,
) -> Result<(), String>
where
    F: FnMut(CallRequest) -> Result<CallResult, String>,
{
    if !is_canonical_uuid(&req.scope.id) {
        return Err(ERR_CALL_MEDIA_SCOPE.to_owned());
    }
    if req.principal.is_empty() || req.device.is_empty() {
        return Err(ERR_CALL_MEDIA_TARGET.to_owned());
    }
    if uid.is_empty() || client_id.is_empty() || device_id.is_empty() || req.device == device_id {
        return Err(ERR_CALL_MEDIA_TARGET.to_owned());
    }
    let (call, cached) = cache.fetch(&req.scope.id, false, now, &mut request_call)?;
    let res = call_media_target_allowed(
        &call,
        uid,
        client_id,
        device_id,
        &req.principal,
        &req.device,
    );
    if res.is_err() && cached {
        let (fresh_call, _) = cache.fetch(&req.scope.id, true, now, &mut request_call)?;
        return call_media_target_allowed(
            &fresh_call,
            uid,
            client_id,
            device_id,
            &req.principal,
            &req.device,
        );
    }
    res
}
