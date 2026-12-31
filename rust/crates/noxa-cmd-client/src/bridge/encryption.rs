//! The encryption dialog of a conversation.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_client::e2ee::E2eeDiagnostics;
use noxa_ui::{DialogState, EncryptionDetails, EncryptionDialog, ToastTone};

use super::ClientUiBridge;
use super::chat_tools::ChatOutcome;
use super::files::decode_image;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

/// What a request of the encryption dialog brought.
pub enum EncryptionAnswer {
    Details(Result<Box<E2eeDiagnostics>, String>),
    Verified(Result<(), String>),
}

impl ClientUiBridge {
    pub(super) fn action_open_encryption_details(&mut self) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        // Only a chat with one person has a safety number.
        let person = srv.active_dm().filter(|dm| {
            srv.center_mode == noxa_ui::CenterViewMode::DirectMessages && !dm.is_group
        });
        let (peer_uid, peer_name) = person.map_or_else(Default::default, |dm| {
            let uid = if dm.peer_uid.is_empty() {
                &dm.id
            } else {
                &dm.peer_uid
            };
            (uid.clone(), dm.title.clone())
        });
        let tab_id = srv.tab_id.clone();
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        self.ui_state.safety_qr = None;
        self.ui_state.dialog = DialogState::Encryption(EncryptionDialog {
            request,
            tab_id: tab_id.clone(),
            peer_uid: peer_uid.clone(),
            peer_name,
            details: EncryptionDetails::Loading,
        });
        let (app, reporter) = (Arc::clone(&self.app), self.reporter());
        tokio::spawn(async move {
            let found = app.e2ee_diagnostics_for_tab(&tab_id, &peer_uid).await;
            let answer = EncryptionAnswer::Details(found.map(Box::new));
            reporter
                .send(ChatOutcome::Encryption { request, answer })
                .await;
        });
    }

    /// Marks the number that is on screen as compared.
    pub(super) fn action_verify_safety_number(&mut self) {
        let DialogState::Encryption(EncryptionDialog {
            request,
            tab_id,
            peer_uid,
            details: EncryptionDetails::Loaded(found, _),
            ..
        }) = &self.ui_state.dialog
        else {
            return;
        };
        let (request, tab_id, peer_uid) = (*request, tab_id.clone(), peer_uid.clone());
        let shown = found.safety_number.clone();
        let (app, reporter) = (Arc::clone(&self.app), self.reporter());
        tokio::spawn(async move {
            let result = app.verify_contact_for_tab(&tab_id, &peer_uid, &shown).await;
            reporter
                .send(ChatOutcome::Encryption {
                    request,
                    answer: EncryptionAnswer::Verified(result),
                })
                .await;
        });
    }

    /// Answers for a dialog that was closed or opened again are dropped.
    pub(super) fn outcome_encryption(&mut self, request: u64, answer: EncryptionAnswer) {
        let DialogState::Encryption(dialog) = &mut self.ui_state.dialog else {
            return;
        };
        if dialog.request != request {
            return;
        }
        match answer {
            EncryptionAnswer::Details(Ok(found)) => {
                let verification = self.app.contact_verification(&found);
                self.ui_state.safety_qr = found
                    .safety_qr
                    .strip_prefix("data:image/png;base64,")
                    .and_then(|code| STANDARD.decode(code).ok())
                    .and_then(|png| decode_image(&png, 1024).ok())
                    .map(Arc::new);
                dialog.details = EncryptionDetails::Loaded(found, verification);
            }
            EncryptionAnswer::Verified(Ok(())) => {
                self.ui_state.dialog = DialogState::None;
                self.ui_state.safety_qr = None;
                self.push_toast("Encryption", "Safety number verified", ToastTone::Success);
            }
            // Never an old number next to an error.
            EncryptionAnswer::Details(Err(error)) | EncryptionAnswer::Verified(Err(error)) => {
                self.ui_state.safety_qr = None;
                dialog.details = EncryptionDetails::Failed(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;

    #[tokio::test]
    async fn an_answer_to_an_earlier_opening_is_dropped() {
        let host = Arc::new(HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(host));
        bridge.ui_state.dialog = DialogState::Encryption(EncryptionDialog {
            request: 2,
            tab_id: "t".to_owned(),
            peer_uid: "bob".to_owned(),
            peer_name: "Bob".to_owned(),
            details: EncryptionDetails::Loading,
        });
        let loading = bridge.ui_state.dialog.clone();
        bridge.outcome_encryption(1, EncryptionAnswer::Details(Err("late".to_owned())));
        bridge.outcome_encryption(1, EncryptionAnswer::Verified(Ok(())));
        assert_eq!(bridge.ui_state.dialog, loading);
        bridge.outcome_encryption(2, EncryptionAnswer::Verified(Ok(())));
        assert_eq!(bridge.ui_state.dialog, DialogState::None);
    }
}
