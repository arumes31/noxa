//! Carries the signed-in session across a restart into an update.
//!
//! The bridge decides when: capture right before the restart, restore once the
//! previous version has closed. What is captured and how it is restored belongs
//! to the [`UpdateSession`] given to [`ClientUiBridge::set_update_session`].

use std::collections::HashMap;
use std::sync::Arc;

use noxa_client::desktop::SINGLE_INSTANCE_ADOPT_RETRY;
use noxa_client_updater::{
    AudioPrivacyState, ReconnectBackend, RestoreConnectionResult, SecretProtector,
};

use super::ClientUiBridge;

/// Session access for the updater.
pub trait UpdateSession: Send + Sync {
    /// Reads and restores the connection.
    fn backend(&self) -> &dyn ReconnectBackend;
    /// Protects the captured session for this Windows user.
    fn protector(&self) -> &dyn SecretProtector;
    /// Receives the outcome of the restoration after an update start.
    fn restored(&self, result: RestoreConnectionResult);
    /// Takes the mute of all tabs, right before the backend captures them.
    fn capture_audio(&self, tabs: HashMap<String, AudioPrivacyState>);
    /// Voice channel and mute per tab of the previous version when it closed;
    /// they count more than the capture before the start.
    fn changed_since_capture(&self, _tabs: HashMap<String, (i64, AudioPrivacyState)>) {}
}

impl ClientUiBridge {
    /// Enables keeping the session across an update. Call it once, right after
    /// the bridge is built.
    pub fn set_update_session(&mut self, session: Arc<dyn UpdateSession>) {
        self.update_session = Some(session);
    }

    /// Reports whether the previous version still owns the data directory.
    #[must_use]
    pub fn update_startup_pending(&self) -> bool {
        self.updater
            .as_ref()
            .is_some_and(|updater| updater.transition().is_startup_pending())
    }

    /// Mirrors the hand-over state and restores the session once it is over.
    pub(super) fn poll_update_startup(&mut self) {
        let pending = self.update_startup_pending();
        self.ui_state.update_transition_blocking = pending;
        if pending {
            // Nobody hears the user meanwhile, and nothing else draws a frame.
            let ctx = self.repaint_ctx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ctx) = ctx.as_ref() {
                ctx.request_repaint_after(SINGLE_INSTANCE_ADOPT_RETRY);
            }
            return;
        }
        if self.update_session_restored {
            return;
        }
        let (Some(updater), Some(session)) = (self.updater.clone(), self.update_session.clone())
        else {
            return;
        };
        self.update_views = self.read_update_views(session.protector());
        session.changed_since_capture(self.take_last_audio_and_channels());
        let coordinator = Arc::clone(&self.reconnect_coordinator);
        self.update_session_restored = self.spawn_task(async move {
            let result = coordinator
                .restore_update_connection(
                    updater.transition(),
                    session.backend(),
                    session.protector(),
                    None,
                    None,
                )
                .await;
            session.restored(result);
        });
    }

    /// Captures the session for the next start and reports whether there was
    /// one. An error means the restart would sign the user out, so the caller
    /// must not go on by itself.
    pub(super) fn capture_session_for_update(&self) -> Result<bool, String> {
        let (Some(updater), Some(session)) = (&self.updater, &self.update_session) else {
            return Ok(false);
        };
        self.save_update_views()?;
        session.capture_audio(self.audio_by_tab());
        updater
            .prepare_update_reconnect(
                &self.reconnect_coordinator,
                false,
                false,
                false,
                session.backend(),
                session.protector(),
            )
            .map_err(|e| e.to_string())?;
        Ok(self.reconnect_coordinator.has_prepared())
    }
}
