//! New secure-message keys for this device, on the user's request
//! (`client/ratchet_recovery.go`).

use crate::ratchet::{RatchetConsumer, RatchetError, recovery_failure_text};

use super::App;

impl App {
    /// Gives this device new secure-message keys after a restored backup or a
    /// lost store. Only on request (`RecoverSecureMessagingForTab`).
    pub async fn recover_secure_messaging_for_tab(&self, tab_id: &str) -> Result<(), String> {
        self.with_consumer(tab_id, |c| c.recover_account("restored"))
            .await
    }

    /// Ends a recovery that waits for the server: `"completed"` when the server
    /// had applied it, else `"cancelled"` (`CancelSecureMessagingRecoveryForTab`).
    pub async fn cancel_secure_recovery_for_tab(&self, tab_id: &str) -> Result<String, String> {
        self.with_consumer(tab_id, RatchetConsumer::cancel_recovery)
            .await
    }

    async fn with_consumer<T: Send + 'static>(
        &self,
        tab_id: &str,
        work: impl FnOnce(&RatchetConsumer) -> Result<T, RatchetError> + Send + 'static,
    ) -> Result<T, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let consumer = self.ratchet_hook.as_ref().and_then(|h| h.consumer(&cm));
        let consumer = consumer
            .ok_or_else(|| "secure messaging is not active on this connection".to_owned())?;
        tokio::task::spawn_blocking(move || work(&consumer))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| recovery_failure_text(&e))
    }
}
