//! Identity export and linked devices.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use noxa_netproto::DeviceInfo;
use noxa_ui::{ConfirmDialogState, DialogState, LinkedDeviceEntry, ToastTone};
use zeroize::Zeroizing;

use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::shorten_uid;
use super::{ClientUiBridge, PendingConfirmAction};

impl ClientUiBridge {
    /// Exports an Argon2id + XSalsa20-Poly1305 encrypted backup of the active
    /// identity to `dest` (`0600` atomic write). Never writes plaintext private
    /// keys; fails closed if `passphrase` is empty or whitespace-only.
    pub fn export_identity_encrypted(
        &mut self,
        dest: &Path,
        passphrase: &str,
    ) -> Result<PathBuf, String> {
        let saved = self.app.export_identity_encrypted("", dest, passphrase)?;
        let msg = format!("Encrypted identity backup saved to {}", saved.display());
        self.ui_state.settings_draft.save_status = Some(msg.clone());
        self.push_toast("Identity exported", &msg, ToastTone::Success);
        Ok(saved)
    }

    pub(super) fn outcome_devices_loaded(
        &mut self,
        tab_id: String,
        result: Result<Vec<DeviceInfo>, String>,
    ) {
        let is_active = self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id);
        if !is_active {
            return;
        }
        match result {
            Ok(devices) => {
                self.ui_state.settings_draft.linked_devices = devices
                    .into_iter()
                    .map(|d| LinkedDeviceEntry {
                        device_id: d.device_id,
                        label: if d.name.is_empty() { d.kind } else { d.name },
                        fingerprint: shorten_uid(&d.ed25519_public),
                        last_seen: if d.last_seen_at > 0 {
                            d.last_seen_at.to_string()
                        } else {
                            String::new()
                        },
                        is_current: d.current,
                        verified: d.confirmed || d.first_device,
                    })
                    .collect();
            }
            Err(err) => {
                self.push_toast("Linked devices", &err, ToastTone::Warn);
            }
        }
    }

    pub(super) fn outcome_device_revoke_completed(
        &mut self,
        tab_id: String,
        device_id: String,
        result: Result<(), String>,
    ) {
        match result {
            Ok(()) => {
                if self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                {
                    self.ui_state
                        .settings_draft
                        .linked_devices
                        .retain(|d| d.device_id != device_id);
                }
                self.push_toast(
                    "Device revoked",
                    &format!("Revoked linked device {device_id}"),
                    ToastTone::Success,
                );
            }
            Err(err) => {
                self.push_toast("Device revocation failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn ask_secure_recovery(&mut self, cancel: bool) {
        let Some(tab_id) = self
            .ui_state
            .active_server()
            .filter(|s| s.connected)
            .map(|s| s.tab_id.clone())
        else {
            self.push_toast(
                "Secure messaging",
                "Connect to a server first.",
                ToastTone::Warn,
            );
            return;
        };
        let (title, body, confirm) = if cancel {
            (
                "Cancel pending recovery",
                "Cancel the pending secure-messaging recovery? This device keeps its previous keys \
                 and you can start a new recovery later.",
                "Cancel recovery",
            )
        } else {
            (
                "Recover secure messaging",
                "Create new secure-message keys for this device? Messages sent to the previous keys \
                 cannot be read afterwards.",
                "Recover",
            )
        };
        let id = format!("secure-recovery-{cancel}");
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id: id.clone(),
            title: title.to_owned(),
            body: body.to_owned(),
            confirm_label: confirm.to_owned(),
            danger: true,
            ..Default::default()
        });
        self.pending_confirm = Some((id, PendingConfirmAction::SecureRecovery { tab_id, cancel }));
    }

    pub(super) fn run_secure_recovery(&mut self, tab_id: String, cancel: bool) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let recovered = "Secure messaging recovered. New messages use the new keys.";
            let result = if cancel {
                let outcome = app.cancel_secure_recovery_for_tab(&tab_id).await;
                outcome.map(|outcome| match outcome.as_str() {
                    // The server had applied it already.
                    "completed" => recovered,
                    _ => {
                        "The pending recovery was cancelled. Sending uses this device's previous \
                         keys again."
                    }
                })
            } else {
                let done = app.recover_secure_messaging_for_tab(&tab_id).await;
                done.map(|()| recovered)
            };
            let outcome = BridgeAsyncOutcome::SecureRecovery(result);
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint_ctx);
        });
    }

    pub(super) fn outcome_identity_export_completed(&mut self, result: Result<PathBuf, String>) {
        match result {
            Ok(saved) => {
                let msg = format!("Encrypted identity backup saved to {}", saved.display());
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity exported", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Identity export failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_verify_device_safety_number(
        &mut self,
        device_id: String,
        fingerprint: String,
    ) {
        for dev in &mut self.ui_state.settings_draft.linked_devices {
            if dev.device_id == device_id {
                dev.verified = true;
            }
        }
        if !device_id.trim().is_empty() && !fingerprint.trim().is_empty() {
            let _ = self.app.update_settings(|s| {
                s.e2ee_verified
                    .insert(device_id.clone(), fingerprint.clone());
            });
            self.ui_state
                .settings_draft
                .settings
                .e2ee_verified
                .insert(device_id.clone(), fingerprint.clone());
            if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
                committed.e2ee_verified.insert(device_id, fingerprint);
            }
        }
        self.push_toast(
            "Device verified",
            "Linked device safety number marked verified.",
            ToastTone::Success,
        );
    }

    pub(super) fn action_export_identity(&mut self) {
        let passphrase = Zeroizing::new(std::mem::take(
            &mut self.ui_state.settings_draft.export_passphrase,
        ));
        if passphrase.trim().is_empty() {
            self.push_toast(
                "Export passphrase required",
                "Enter a backup passphrase before exporting your encrypted identity.",
                ToastTone::Error,
            );
            return;
        }
        let custom_path = self.ui_state.settings_draft.export_path.trim().to_owned();
        let dest = if !custom_path.is_empty() {
            let candidate = PathBuf::from(custom_path);
            if std::fs::symlink_metadata(&candidate).is_ok() {
                let err = format!(
                    "Refusing to overwrite existing backup file {} — choose a new file name.",
                    candidate.display()
                );
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Identity export refused", &err, ToastTone::Error);
                return;
            }
            candidate
        } else {
            match self.app.config_dir() {
                Ok(dir) => {
                    let uid = self.app.identity_uid();
                    super::settings::unique_identity_backup_path(&dir, &uid)
                }
                Err(err) => {
                    self.push_toast("Identity export failed", &err, ToastTone::Error);
                    return;
                }
            }
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let dest_for_task = dest.clone();
        let pass_for_task = passphrase.clone();
        if self.spawn_task(async move {
            let result = tokio::task::spawn_blocking(move || {
                app.export_identity_encrypted("", &dest_for_task, &pass_for_task)
            })
            .await
            .unwrap_or_else(|e| Err(format!("identity export task failed: {e}")));
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::IdentityExportCompleted { result },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        }) {
            self.ui_state.settings_draft.save_status_is_error = false;
            self.ui_state.settings_draft.save_status =
                Some("Encrypting identity backup...".to_owned());
        } else {
            match self.export_identity_encrypted(&dest, &passphrase) {
                Ok(saved) => {
                    self.ui_state.settings_draft.save_status_is_error = false;
                    self.ui_state.settings_draft.last_exported_backup_path =
                        Some(saved.to_string_lossy().into_owned());
                    self.refresh_local_identities();
                }
                Err(err) => {
                    self.ui_state.settings_draft.save_status_is_error = true;
                    self.ui_state.settings_draft.save_status = Some(err.clone());
                    self.push_toast("Identity export failed", &err, ToastTone::Error);
                }
            }
        }
    }

    pub(super) fn action_revoke_device(&mut self, device_id: String) {
        let tab_id = self
            .ui_state
            .active_server()
            .filter(|s| s.connected)
            .map(|s| s.tab_id.clone())
            .unwrap_or_default();
        if tab_id.is_empty() || !self.app.connected() {
            self.push_toast(
                "Device revocation failed",
                "Connect to a server before revoking a linked device.",
                ToastTone::Error,
            );
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let dev_for_task = device_id.clone();
        let tab_for_task = tab_id.clone();
        let _ = self.spawn_task(async move {
            let result = app
                .revoke_device_for_tab(&tab_for_task, &dev_for_task)
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::DeviceRevokeCompleted {
                        tab_id: tab_for_task,
                        device_id: dev_for_task,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        });
    }
}
