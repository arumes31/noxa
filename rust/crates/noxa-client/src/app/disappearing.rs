//! Removes disappearing private messages when their time is up (port of the
//! sweeper in `client/dm_disappearing.go`).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tracing::warn;

use super::App;
use crate::e2ee::{
    DmDisappearState, DmExpiredMessage, DmExpiry, DmHistoryHost as _, DmHistoryStore,
};
use crate::identity::load_identity_at_strict;

/// A clock that gains more than this on the time that really passed is wrong,
/// or was wrong before.
const CLOCK_JUMP: Duration = Duration::from_secs(5 * 60);

/// After such a jump nothing is deleted for this long: a wrong clock is usually
/// set right again by then.
const CLOCK_WAIT: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(super) struct Disappearing {
    state: DmDisappearState,
    clock: Mutex<Clock>,
    /// Tab switches can select another identity without changing the manager.
    owner: Mutex<Option<(u64, Option<String>)>>,
}

#[derive(Default)]
struct Clock {
    last: Option<(i64, Instant)>,
    wait_until: Option<Instant>,
}

impl Clock {
    fn is_sane(&mut self, now: i64, at: Instant, state: &DmDisappearState) -> bool {
        if let Some((last, last_at)) = self.last.replace((now, at)) {
            let passed = at.saturating_duration_since(last_at).as_secs() as i64;
            let gained = now.saturating_sub(last).saturating_sub(passed);
            let jump = CLOCK_JUMP.as_secs() as i64;
            if gained > jump {
                warn!("disappearing messages: the clock jumped ahead, nothing is deleted for now");
                self.wait_until = Some(at + CLOCK_WAIT);
            } else if gained < -jump {
                self.wait_until = None;
                // What was started with the wrong time would stay too long.
                state.rescan();
            }
        }
        if self.wait_until.is_some_and(|until| at < until) {
            return false;
        }
        self.wait_until = None;
        true
    }
}

impl App {
    /// Deletes what is due at `now` (Unix seconds) from the local logs and from
    /// the archives of the connected servers (`sweepDisappearing`). `at` is the
    /// same moment on a clock that nobody can set.
    pub fn sweep_disappearing(
        &self,
        now: i64,
        at: Instant,
        on_expired: impl FnMut(&str, &[DmExpiredMessage]),
    ) {
        let generation = self
            .identity_manager
            .as_ref()
            .map_or(0, |manager| manager.generation());
        let state = &self.disappearing.state;
        let active = self.cm_load();
        let key = active
            .as_ref()
            .and_then(|cm| cm.identity().ok())
            .map(|id| id.public_key.clone());
        let mut owner = self
            .disappearing
            .owner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = (generation, key);
        if owner.as_ref() != Some(&current) {
            *owner = Some(current);
            state.rescan();
        }
        drop(owner);
        if !self.clock_is_sane(now, at) || !state.is_due(now, at) {
            return;
        }
        let store = match self.disappearing_store(active.as_deref()) {
            Ok(Some(store)) => store,
            Ok(None) => return,
            Err(err) => {
                warn!(error = %err, "disappearing messages: no local log");
                return;
            }
        };
        let managers: Vec<_> = self
            .all_tab_managers()
            .into_iter()
            .filter(|cm| cm.identity().is_ok_and(|id| store.belongs_to(&id)))
            .collect();
        let consumers: Vec<_> = managers
            .iter()
            .filter_map(|cm| self.ratchet_hook.as_ref()?.consumer(cm))
            .collect();
        state.sweep(
            self.dm_guard.dm_mutex(),
            &store,
            &consumers,
            consumers.len() == managers.len(),
            now,
            at,
            on_expired,
        );
    }

    /// Starts the time of the received messages from `peer` that are on screen
    /// (`StartDirectDisappearingForTab`). `seen` has their semantic keys: those
    /// of another server may not be shown yet.
    pub fn start_disappearing_for_tab(
        &self,
        tab_id: &str,
        peer: &str,
        seen: &BTreeSet<String>,
        now: i64,
        at: Instant,
    ) -> Result<Vec<DmExpiry>, String> {
        if !self.clock_is_sane(now, at) {
            return Err("the clock has just been changed".to_owned());
        }
        let cm = self
            .tab_cm_by_id(tab_id)
            .ok_or_else(|| "the server is not open".to_owned())?;
        let store = DmHistoryStore::for_identity(
            self.dm_history_dir()?,
            &cm.identity()?,
            Arc::clone(&self.deletion_fence),
        )?;
        self.disappearing.state.start_disappearing_with(
            self.dm_guard.dm_mutex(),
            &store,
            peer,
            seen,
            now,
        )
    }

    pub(super) fn disappearing(&self) -> &DmDisappearState {
        &self.disappearing.state
    }

    fn clock_is_sane(&self, now: i64, at: Instant) -> bool {
        self.disappearing
            .clock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_sane(now, at, &self.disappearing.state)
    }

    /// The logs of the active identity. This runs at the start as well, so it
    /// never creates an identity (`disappearingStore`).
    fn disappearing_store(
        &self,
        active: Option<&crate::runtime::ConnManager>,
    ) -> Result<Option<DmHistoryStore>, String> {
        let dir = self.dm_history_dir()?;
        let identity = if let Some(cm) = active {
            cm.identity()?
        } else {
            let _guard = self
                .identity_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(manager) = &self.identity_manager else {
                return Ok(None);
            };
            let (_, path) = manager.resolve_active();
            if !path.exists() {
                return Ok(None);
            }
            load_identity_at_strict(&path, manager.protector())?
        };
        DmHistoryStore::for_identity(dir, &identity, Arc::clone(&self.deletion_fence)).map(Some)
    }
}
