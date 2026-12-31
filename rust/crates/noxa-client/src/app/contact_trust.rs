//! Comparing safety numbers with a contact, and remembering which number was
//! compared (`E2EEDiagnosticsForTab` in `client/e2e.go`, the safety-number
//! dialog in `chat-ui-views.js`).

use serde::{Deserialize, Serialize};

use crate::e2ee::E2eeDiagnostics;
use crate::security::safety_qr::{
    SAFETY_QR_SCHEME_ACCOUNT, SAFETY_QR_SCHEME_PAIRWISE, SafetyScan, SafetyScanExpect,
    check_safety_scan,
};

use super::App;

/// What the user's last comparison says about a contact's current key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContactVerification {
    /// Never compared.
    Unverified,
    /// The compared number is the current one.
    Verified,
    /// A number was compared, but it is not the current one.
    Changed,
    /// The contact's key is not known right now, so nothing can be said.
    Unavailable,
}

impl App {
    /// The encryption state of a tab and, with `peer`, the safety number and
    /// QR code to compare with that contact.
    pub async fn e2ee_diagnostics_for_tab(
        &self,
        tab_id: &str,
        peer: &str,
    ) -> Result<E2eeDiagnostics, String> {
        let cm = self.require_tab_cm(tab_id)?;
        match &self.e2ee_hook {
            Some(hook) => hook.diagnostics(&cm, peer).await,
            None => Err("secure messaging is not active on this connection".to_owned()),
        }
    }

    /// Whether the user compared the number `diagnostics` shows.
    #[must_use]
    pub fn contact_verification(&self, diagnostics: &E2eeDiagnostics) -> ContactVerification {
        if !diagnostics.peer_key_available || diagnostics.safety_number.is_empty() {
            return ContactVerification::Unavailable;
        }
        let settings = self.get_settings();
        match settings.e2ee_verified.get(&diagnostics.peer_unique_id) {
            None => ContactVerification::Unverified,
            Some(number) if *number == diagnostics.safety_number => ContactVerification::Verified,
            Some(_) => ContactVerification::Changed,
        }
    }

    /// Remembers that the user compared `shown_number` with `peer`. Refused
    /// when the contact's key changed since the number was shown.
    pub async fn verify_contact_for_tab(
        &self,
        tab_id: &str,
        peer: &str,
        shown_number: &str,
    ) -> Result<(), String> {
        let now = self.e2ee_diagnostics_for_tab(tab_id, peer).await?;
        if peer.is_empty() || shown_number.is_empty() || now.safety_number != shown_number {
            return Err("the safety number changed; compare it again".to_owned());
        }
        self.update_settings(|s| {
            s.e2ee_verified.insert(peer.to_owned(), now.safety_number);
        })
        .map(|_| ())
    }

    /// Checks the text of a scanned QR code against `peer` and remembers the
    /// contact as compared when it matches.
    pub async fn verify_contact_scan_for_tab(
        &self,
        tab_id: &str,
        peer: &str,
        scanned: &str,
    ) -> Result<SafetyScan, String> {
        let d = self.e2ee_diagnostics_for_tab(tab_id, peer).await?;
        if d.safety_number.is_empty() {
            return Err("the contact's key is not available".to_owned());
        }
        let expect = |scheme, digest| SafetyScanExpect {
            scheme,
            me: &d.own_unique_id,
            peer,
            digest,
        };
        let mut result = check_safety_scan(
            scanned,
            &expect(SAFETY_QR_SCHEME_PAIRWISE, &d.safety_digest),
        );
        // Every current app shows the account code; the pairwise one is older.
        if result == SafetyScan::OtherScheme && !d.safety_account_digest.is_empty() {
            result = check_safety_scan(
                scanned,
                &expect(SAFETY_QR_SCHEME_ACCOUNT, &d.safety_account_digest),
            );
        }
        if result == SafetyScan::Match {
            self.verify_contact_for_tab(tab_id, peer, &d.safety_number)
                .await?;
        }
        Ok(result)
    }
}
