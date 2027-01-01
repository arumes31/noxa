//! Identity export and linked devices.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use noxa_client::app::DeviceList;
use noxa_client::e2ee::{DeviceView, HIDDEN_ROW, device_label};
use noxa_netproto::DeviceInfo;
use noxa_ui::{
    ConfirmDialogState, DialogState, LinkedDeviceEntry, ToastTone, sanitize_display_text,
};
use zeroize::Zeroizing;

use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::current_unix_ms;
use super::{ClientUiBridge, PendingConfirmAction};

/// After how many seconds a warning about a device is told once more.
const TELL_DEVICES_AGAIN: i64 = 7 * 24 * 60 * 60;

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

    /// Loads the account's devices for the settings page of `tab_id`.
    pub(super) fn load_linked_devices(&mut self, tab_id: String) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app.list_devices_for_tab(&tab_id).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::DevicesLoaded { tab_id, result },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        });
    }

    /// Checks the devices after signing in: a warning must not wait until the
    /// user opens the page. Errors show there.
    pub(super) fn check_linked_devices(&mut self, tab_id: String) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let Ok(list) = app.list_devices_for_tab(&tab_id).await else {
                return;
            };
            let result = Ok(list);
            let outcome = BridgeAsyncOutcome::DevicesLoaded { tab_id, result };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint_ctx);
        });
    }

    /// One message for the warnings that are new or were last told a week ago.
    fn tell_new_device_warnings(&mut self, tab_id: &str, result: &Result<DeviceList, String>) {
        let views = result.iter().flat_map(|list| &list.devices);
        let addr = self
            .app
            .tab_cm_by_id(tab_id)
            .map(|cm| cm.session_snapshot().addr)
            .unwrap_or_default();
        let now = current_unix_ms() / 1000;
        let told = self.app.get_settings().told_device_warnings;
        let new: Vec<String> = views
            .filter_map(|v| Some(format!("{addr} {} {:?}", v.number, v.warning?)))
            // A time in the future comes from a clock that was wrong.
            .filter(|key| {
                told.get(key)
                    .is_none_or(|at| !(0..TELL_DEVICES_AGAIN).contains(&(now - at)))
            })
            .collect();
        if !new.is_empty() {
            self.change_settings(|s| {
                let recent = |at: &i64| (0..TELL_DEVICES_AGAIN).contains(&(now - at));
                s.told_device_warnings.retain(|_, at| recent(at));
                let keys = new.iter().map(|key| (key.clone(), now));
                s.told_device_warnings.extend(keys);
            });
            self.push_toast(
                "Check your devices",
                "The server does not list a confirmed device of your account as it should. See the \
                 warning in Settings → Devices & E2EE Trust.",
                ToastTone::Warn,
            );
        }
    }

    /// The device behind a row of the page. A hidden one is found only among
    /// the hidden ones, whatever IDs the server lists.
    fn shown_device(&self, tab_id: &str, row: &str) -> Option<DeviceView> {
        if tab_id.is_empty() || self.device_views.0 != tab_id {
            return None;
        }
        let hidden = row.strip_prefix(HIDDEN_ROW);
        let mut views = self.device_views.1.iter();
        views
            .find(|v| match hidden {
                Some(number) => v.is_hidden() && v.number == number,
                None => !v.is_hidden() && v.info.device_id == row,
            })
            .cloned()
    }

    pub(super) fn outcome_devices_loaded(
        &mut self,
        tab_id: String,
        result: Result<DeviceList, String>,
    ) {
        self.tell_new_device_warnings(&tab_id, &result);
        let is_active = self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id);
        if !is_active {
            return;
        }
        match result {
            Ok(DeviceList {
                mut devices,
                own_number,
                own_key_differs,
                hidden_unknown,
            }) => {
                let all = devices.len();
                devices.retain(|v| v.is_hidden() || !v.info.device_id.starts_with(HIDDEN_ROW));
                if devices.len() < all {
                    self.push_toast(
                        "Linked devices",
                        "The server lists a device with a forged ID. It is not shown. Do not trust \
                         the device list of this server.",
                        ToastTone::Error,
                    );
                }
                self.ui_state.settings_draft.hidden_devices_unknown = hidden_unknown;
                self.ui_state.settings_draft.own_key_warning =
                    own_key_differs.then(|| own_number.clone());
                self.ui_state.settings_draft.own_device_number = own_number;
                self.ui_state.settings_draft.linked_devices = devices
                    .iter()
                    .map(|view| {
                        let DeviceView {
                            info: d,
                            number,
                            trusted,
                            warning,
                            ..
                        } = view;
                        LinkedDeviceEntry {
                            device_id: view.row_id(),
                            label: if view.is_hidden() {
                                "Device missing from the server's list".to_owned()
                            } else {
                                device_label(if d.name.is_empty() { &d.kind } else { &d.name })
                            },
                            // This device's own number stands above the list,
                            // apart from everything the server says.
                            fingerprint: if d.current {
                                String::new()
                            } else {
                                number.clone()
                            },
                            last_seen: if d.last_seen_at > 0 {
                                d.last_seen_at.to_string()
                            } else {
                                String::new()
                            },
                            is_current: d.current,
                            warning: *warning,
                            verified: *trusted && !(d.current && own_key_differs),
                        }
                    })
                    .collect();
                self.device_views = (tab_id, devices);
            }
            Err(err) => {
                self.ui_state.settings_draft.clear_linked_devices();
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
                    &match device_id.strip_prefix(HIDDEN_ROW) {
                        Some(number) => format!("Revoked the device with the number {number}"),
                        None => format!("Revoked linked device {device_id}"),
                    },
                    ToastTone::Success,
                );
            }
            Err(err) => {
                self.push_toast("Device revocation failed", &err, ToastTone::Error);
                if self.app.connected()
                    && self
                        .ui_state
                        .active_server()
                        .is_some_and(|s| s.tab_id == tab_id)
                {
                    self.load_linked_devices(tab_id);
                }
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

    /// Confirms a device the user compared: this device signs the keys behind
    /// `fingerprint`. The device shows as verified only once the reloaded list
    /// carries that signature.
    pub(super) fn action_verify_device_safety_number(
        &mut self,
        device_id: String,
        fingerprint: String,
    ) {
        let tab_id = self
            .ui_state
            .active_server()
            .filter(|s| s.connected)
            .map(|s| s.tab_id.clone())
            .unwrap_or_default();
        let view = self.shown_device(&tab_id, &device_id);
        let refused = match &view {
            _ if self.ui_state.settings_draft.own_key_warning.is_some() => Some(
                "The server lists a wrong key for this device. See the warning above the list.",
            ),
            None => Some("Open the device list again, then compare the number once more."),
            Some(v) if v.trusted || v.warning.is_some() => {
                Some("This device is already confirmed.")
            }
            Some(v) if fingerprint.is_empty() || v.number != fingerprint => {
                Some("The device's key changed since its number was shown. Compare it again.")
            }
            Some(v) if !v.needs_confirm => Some(
                "This device cannot confirm others yet. Use a device that is already confirmed.",
            ),
            Some(_) => None,
        };
        if let Some(reason) = refused {
            self.push_toast("Device not confirmed", reason, ToastTone::Warn);
            return;
        }
        let Some(DeviceView { info, .. }) = view else {
            return;
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .confirm_device_for_tab(
                    &tab_id,
                    &device_id,
                    &info.ed25519_public,
                    &info.x25519_public,
                )
                .await
                .map(|_| ());
            let devices = app.list_devices_for_tab(&tab_id).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::DeviceConfirmCompleted {
                        tab_id,
                        device: Box::new(info),
                        result,
                        devices,
                    },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        });
    }

    /// Reports a confirmation. The server's answer alone proves nothing: only a
    /// new list that carries the signature over exactly these keys does.
    pub(super) fn outcome_device_confirm_completed(
        &mut self,
        tab_id: String,
        device: &DeviceInfo,
        result: Result<(), String>,
        devices: Result<DeviceList, String>,
    ) {
        let proven = devices.as_ref().is_ok_and(|list| {
            !list.own_key_differs
                && list.devices.iter().any(|v| {
                    v.trusted
                        && v.info.device_id == device.device_id
                        && v.info.ed25519_public == device.ed25519_public
                        && v.info.x25519_public == device.x25519_public
                })
        });
        match result {
            Ok(()) if proven => self.push_toast(
                "Device confirmed",
                &format!("{} is confirmed for direct messages.", device.name),
                ToastTone::Success,
            ),
            Ok(()) => self.push_toast(
                "Device not confirmed",
                "The server took the confirmation, but its device list does not prove it. Open the \
                 list again; if the device is still not verified, compare its number once more.",
                ToastTone::Warn,
            ),
            Err(err) => self.push_toast("Device not confirmed", &err, ToastTone::Error),
        }
        self.outcome_devices_loaded(tab_id, devices);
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

    pub(super) fn action_copy_history(&mut self, device_id: String, days: i64) {
        // Two copies at once would mix their parts on the server.
        if self.ui_state.history_copy.is_some() {
            return;
        }
        let tab_id = self.active_tab_id();
        let devices = &self.ui_state.settings_draft.linked_devices;
        let name = devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map_or_else(|| "the device".to_owned(), |d| d.label.clone());
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let target = device_id.clone();
        let started = self.spawn_task(async move {
            let (progress, repaint) = (tx.clone(), Arc::clone(&repaint_ctx));
            let id = target.clone();
            let result = app
                .copy_history_to_device_for_tab(&tab_id, &target, days, move |sent, total| {
                    // A full queue only skips one step of the display.
                    let _ = progress.try_send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::HistoryCopyProgress {
                            device_id: id.clone(),
                            sent,
                            total,
                        },
                    ));
                    wake_repaint(&repaint);
                })
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::HistoryCopied { name, result },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        });
        if started {
            self.ui_state.history_copy = Some((device_id, 0, 0));
        }
    }

    pub(super) fn outcome_history_copied(&mut self, name: &str, result: Result<usize, String>) {
        self.ui_state.history_copy = None;
        let (text, tone) = match result {
            Ok(0) => ("There are no messages to copy.".to_owned(), ToastTone::Info),
            Ok(count) => (
                format!("Copied {count} messages to {name}."),
                ToastTone::Success,
            ),
            Err(err) => (
                format!("History copy failed: {}", sanitize_display_text(&err)),
                ToastTone::Error,
            ),
        };
        self.push_answer_toast("Copy history", &text, tone);
    }

    pub(super) fn action_rename_device(&mut self, device_id: String, name: &str) {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() || name.chars().count() > 64 {
            self.push_answer_toast(
                "Rename device",
                "Enter a name of 1 to 64 characters.",
                ToastTone::Warn,
            );
            return;
        }
        let tab_id = self.active_tab_id();
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app.rename_device_for_tab(&tab_id, &device_id, &name).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::DeviceRenamed {
                        tab_id,
                        device_id,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        });
    }

    pub(super) fn outcome_device_renamed(
        &mut self,
        tab_id: &str,
        device_id: &str,
        result: Result<String, String>,
    ) {
        let name = match result {
            Ok(name) => device_label(&name),
            Err(err) => {
                let text = format!(
                    "The device was not renamed: {}",
                    sanitize_display_text(&err)
                );
                self.push_answer_toast("Rename device", &text, ToastTone::Error);
                return;
            }
        };
        if self.device_views.0 == tab_id
            && let Some(view) = self
                .device_views
                .1
                .iter_mut()
                .find(|v| v.info.device_id == device_id)
        {
            view.info.name.clone_from(&name);
        }
        if self.active_tab_id() == tab_id {
            let draft = &mut self.ui_state.settings_draft;
            let mut rows = draft.linked_devices.iter_mut();
            if let Some(row) = rows.find(|d| d.device_id == device_id) {
                row.label.clone_from(&name);
            }
            draft.device_rename.take_if(|(id, _)| *id == device_id);
        }
        let text = format!("Device renamed to {name}.");
        self.push_answer_toast("Rename device", &text, ToastTone::Success);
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
        let shown = self.shown_device(&tab_id, &device_id);
        let server_id = shown
            .as_ref()
            .map_or_else(|| device_id.clone(), |v| v.info.device_id.clone());
        let dev_for_task = device_id.clone();
        let tab_for_task = tab_id.clone();
        let _ = self.spawn_task(async move {
            let result = app
                .revoke_device_for_tab(&tab_for_task, &server_id, shown.as_ref())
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
