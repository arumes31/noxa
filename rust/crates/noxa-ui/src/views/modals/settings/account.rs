//! Settings page: account and identity.

use egui::{CornerRadius, Ui};

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, dropdown, text_input_with_width, toggle_switch,
};

/// Supported identity key protection modes (`OPT-136`).
const KEY_PROTECTION_MODES: &[&str] = &["auto", "off"];

fn key_protection_label(mode: &str) -> &'static str {
    if mode.eq_ignore_ascii_case("off") {
        "Off (unprotected local file)"
    } else {
        "Auto (OS account protection / DPAPI)"
    }
}

/// Resets the settings owned by this page to their defaults while keeping the
/// user's chosen `display_name` intact (`INTERFACE-GAPS.md` #54).
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.auto_away_minutes = def.auto_away_minutes;
    s.auto_away_message = def.auto_away_message;
    s.hide_lobby_presence = def.hide_lobby_presence;
    if SETTINGS_FEATURES.download_folder {
        s.download_folder = def.download_folder;
    }
    s.identity_key_protection = def.identity_key_protection;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let mut open_blocked_people = false;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Display name",
        "Shown alongside your nickname.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "set-display-name",
                &mut s.display_name,
                "Optional display name",
                false,
                "Display name",
                220.0,
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Active identity UID",
        "Ed25519 fingerprint for this profile.",
        |ui| {
            let uid = if draft.identity_uid.is_empty() {
                "Local identity not loaded".to_owned()
            } else {
                sanitize_display_text(&draft.identity_uid)
            };
            ui.label(
                egui::RichText::new(uid)
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.accent),
            );
        },
    );
    setting_row(
        ui,
        theme,
        "Identity key protection",
        "Protect private identity keys on disk with your OS user account (applied immediately to local keys when saved).",
        |ui| {
            let mut mode = if s.identity_key_protection.eq_ignore_ascii_case("off") {
                "off"
            } else {
                "auto"
            };
            if dropdown(
                ui,
                theme,
                "set-identity-key-protection",
                &mut mode,
                KEY_PROTECTION_MODES,
                key_protection_label,
            ) {
                s.identity_key_protection = if mode == "auto" {
                    String::new()
                } else {
                    mode.to_owned()
                };
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Hide my presence in the lobby",
        "Hidden from other members while in the lobby. Voice channels stay visible. Server administrators can still see your connection.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.hide_lobby_presence,
                "Hide my presence in the lobby",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Blocked people",
        "Hide messages and mute voice locally from people you block.",
        |ui| {
            if button(ui, theme, "Blocked people", ButtonVariant::Secondary).clicked() {
                open_blocked_people = true;
            }
            if !s.blocked_users.is_empty() {
                badge_pill(
                    ui,
                    theme,
                    &format!("{} blocked", s.blocked_users.len()),
                    BadgeTone::Neutral,
                );
            }
        },
    );
    if draft.start_with_windows_supported {
        let mut autostart = draft.start_with_windows;
        let autostart_err = draft.start_with_windows_error.clone();
        setting_row(
            ui,
            theme,
            "Start with Windows",
            "Launch noXa automatically when you sign in to Windows.",
            |ui| {
                ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                    if toggle_switch(ui, theme, &mut autostart, "Start with Windows").changed() {
                        draft.start_with_windows = autostart;
                        draft.start_with_windows_error = None;
                        actions.push(UiAction::SetStartWithWindows(autostart));
                    }
                    if let Some(err) = autostart_err
                        && !err.trim().is_empty()
                    {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&err))
                                .size(theme.typography.xs)
                                .color(c.danger),
                        );
                    }
                });
            },
        );
    }
    setting_row_gated(
        ui,
        theme,
        "Download folder",
        "Files you save land here without asking. Leave it unset to be asked for a place each time.",
        SETTINGS_FEATURES.download_folder,
        |ui| {
            ui.horizontal(|ui| {
                let folder = if s.download_folder.is_empty() {
                    "Ask each time".to_owned()
                } else {
                    sanitize_display_text(&s.download_folder)
                };
                ui.scope(|ui| {
                    ui.set_max_width(200.0);
                    ui.add(egui::Label::new(&folder).truncate())
                        .on_hover_text(&folder);
                });
                if button(ui, theme, "Browse…", ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::PickDownloadFolder);
                }
                if !s.download_folder.is_empty()
                    && button(ui, theme, "Clear", ButtonVariant::Ghost).clicked()
                {
                    s.download_folder.clear();
                    draft.folder_request = None;
                    draft.dirty = true;
                }
            });
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Auto-away (minutes)",
        "0 disables automatic away status (0-240 min).",
        SETTINGS_FEATURES.auto_away,
        |ui| {
            if labeled_slider(
                ui,
                &mut s.auto_away_minutes,
                0..=240,
                "Auto-away minutes",
                Some(" min"),
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Auto-away status message",
        "Status line shown to others while automatically away.",
        SETTINGS_FEATURES.auto_away,
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "set-auto-away-message",
                &mut s.auto_away_message,
                noxa_client::DEFAULT_AUTO_AWAY_MESSAGE,
                false,
                "Auto-away status message",
                220.0,
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Export identity backup",
        "Enter a backup passphrase to save a unique, encrypted .noxaid backup file.",
        |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.export_passphrase)
                            .password(true)
                            .desired_width(180.0)
                            .hint_text("Backup passphrase"),
                    );
                    if button(ui, theme, "Export Identity", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::ExportIdentity);
                    }
                });
                if let Some(exported_path) = draft.last_exported_backup_path.clone() {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if button(ui, theme, "Show in folder", ButtonVariant::Ghost).clicked() {
                            actions.push(UiAction::OpenIdentityBackupFolder);
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(sanitize_display_text(&exported_path))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                            )
                            .wrap(),
                        );
                    });
                }
            });
        },
    );
    setting_row(
        ui,
        theme,
        "Restore encrypted backup",
        "Pick a local .noxaid backup below or enter its path, then enter the passphrase.",
        |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                if !draft.backup_files.is_empty() {
                    for backup in draft.backup_files.iter().take(6) {
                        let selected = draft.restore_path.trim() == backup.path;
                        let label = if backup.modified.is_empty() {
                            sanitize_display_text(&backup.filename)
                        } else {
                            format!(
                                "{} ({})",
                                sanitize_display_text(&backup.filename),
                                sanitize_display_text(&backup.modified)
                            )
                        };
                        if ui.selectable_label(selected, label).clicked() {
                            draft.restore_path = backup.path.clone();
                        }
                    }
                    ui.add_space(4.0);
                }
                ui.horizontal(|ui| {
                    text_input_with_width(
                        ui,
                        theme,
                        "set-restore-path",
                        &mut draft.restore_path,
                        "Path to .noxaid backup",
                        false,
                        "Encrypted backup path",
                        190.0,
                    );
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.restore_passphrase)
                            .password(true)
                            .desired_width(160.0)
                            .hint_text("Backup passphrase"),
                    );
                    if button(ui, theme, "Restore Backup", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::RestoreIdentityEncrypted);
                    }
                });
            });
        },
    );

    // Local identity profiles (`INTERFACE-GAPS.md` #58): list, switch, create, rename, delete.
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(format!("Local Identities ({})", draft.identities.len()))
            .strong()
            .color(c.text),
    );
    ui.label(
        egui::RichText::new(
            "Switch between multiple Ed25519 profiles stored locally. Switching applies on your next connection.",
        )
        .size(theme.typography.xs)
        .color(c.text_faint),
    );
    ui.add_space(6.0);

    let can_delete_any = draft.identities.len() > 1;
    let mut pending_switch: Option<String> = None;
    let mut pending_rename_open: Option<(String, String)> = None;
    let mut pending_rename_save: Option<(String, String)> = None;
    let mut pending_rename_cancel = false;
    let mut pending_delete_prompt: Option<String> = None;
    let mut pending_delete_confirm: Option<(String, bool)> = None;
    let mut pending_delete_cancel = false;

    for item in &draft.identities {
        let is_renaming = draft.rename_identity_id.as_deref() == Some(item.id.as_str());
        let is_confirming_delete =
            draft.confirm_delete_identity_id.as_deref() == Some(item.id.as_str());
        egui::Frame::NONE
            .fill(if item.active {
                c.bg_panel.blend(c.accent.gamma_multiply(0.08))
            } else {
                c.bg_panel
            })
            .stroke(if item.active {
                c.accent_stroke()
            } else {
                c.border_stroke()
            })
            .corner_radius(CornerRadius::same(theme.radius.sm))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.push_id(("local-identity-card", &item.id), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&item.name))
                                .strong()
                                .color(c.text),
                        );
                        if item.active {
                            badge_pill(ui, theme, "Active", BadgeTone::Accent);
                        }
                        if item.protection.eq_ignore_ascii_case("dpapi") {
                            badge_pill(ui, theme, "OS Protected", BadgeTone::Success);
                        } else {
                            badge_pill(ui, theme, "Plaintext", BadgeTone::Neutral);
                        }
                        if item.exported_at.is_empty() {
                            badge_pill(ui, theme, "Not backed up", BadgeTone::Warn);
                        } else {
                            badge_pill(ui, theme, "Backed up", BadgeTone::Success);
                        }
                    });
                    if !item.unique_id.is_empty() {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&item.unique_id))
                                .font(theme.typography.mono_font(theme.typography.xs))
                                .color(c.text_dim),
                        );
                    }
                    if !item.error.is_empty() {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&item.error))
                                .size(theme.typography.xs)
                                .color(c.danger),
                        );
                    }
                    ui.add_space(4.0);
                    if is_renaming {
                        ui.horizontal(|ui| {
                            text_input_with_width(
                                ui,
                                theme,
                                "rename-identity-input",
                                &mut draft.rename_identity_draft,
                                "Identity label",
                                false,
                                "Identity label",
                                180.0,
                            );
                            if button(ui, theme, "Save", ButtonVariant::Primary).clicked() {
                                pending_rename_save = Some((
                                    item.id.clone(),
                                    draft.rename_identity_draft.trim().to_owned(),
                                ));
                            }
                            if button(ui, theme, "Cancel", ButtonVariant::Ghost).clicked() {
                                pending_rename_cancel = true;
                            }
                        });
                    } else if is_confirming_delete {
                        let safe_name = sanitize_display_text(&item.name);
                        let short_uid: String = item
                            .unique_id
                            .chars()
                            .filter(char::is_ascii_alphanumeric)
                            .take(10)
                            .collect();
                        let known_backup = (!short_uid.is_empty())
                            .then(|| {
                                draft
                                    .backup_files
                                    .iter()
                                    .find(|b| b.filename.contains(&short_uid))
                                    .map(|b| b.path.as_str())
                            })
                            .flatten();
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!(
                                    "Delete '{safe_name}'? This permanently erases the identity key and its local data on this device (queued and saved messages, tab layouts, and contact pins). Encrypted messages and account access cannot be recovered without your backup file and its passphrase, and a backup does not restore erased local data."
                                ))
                                .size(theme.typography.xs)
                                .color(c.danger),
                            )
                            .wrap(),
                        );
                        if item.exported_at.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "Warning: this identity has never been exported.",
                                )
                                .size(theme.typography.xs)
                                .strong()
                                .color(c.danger),
                            );
                        } else if let Some(backup_path) = known_backup {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!(
                                        "Known backup file: {}",
                                        sanitize_display_text(backup_path)
                                    ))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                                )
                                .wrap(),
                            );
                        } else {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(
                                        "Warning: this identity was exported before, but no matching backup file was found in the local backup folder.",
                                    )
                                    .size(theme.typography.xs)
                                    .strong()
                                    .color(c.danger),
                                )
                                .wrap(),
                            );
                        }
                        ui.horizontal(|ui| {
                            if button(ui, theme, "Confirm Delete", ButtonVariant::Danger).clicked()
                            {
                                pending_delete_confirm =
                                    Some((item.id.clone(), item.exported_at.is_empty()));
                            }
                            if button(ui, theme, "Cancel", ButtonVariant::Ghost).clicked() {
                                pending_delete_cancel = true;
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            if !item.active
                                && item.error.is_empty()
                                && button(ui, theme, "Use", ButtonVariant::Secondary).clicked()
                            {
                                pending_switch = Some(item.id.clone());
                            }
                            if item.error.is_empty()
                                && button(ui, theme, "Rename", ButtonVariant::Ghost).clicked()
                            {
                                pending_rename_open = Some((item.id.clone(), item.name.clone()));
                            }
                            if can_delete_any
                                && button(ui, theme, "Delete", ButtonVariant::Danger).clicked()
                            {
                                pending_delete_prompt = Some(item.id.clone());
                            }
                        });
                    }
                });
            });
        ui.add_space(6.0);
    }

    if let Some(id) = pending_switch {
        draft.confirm_delete_identity_id = None;
        actions.push(UiAction::SwitchIdentity(id));
    }
    if let Some((id, name)) = pending_rename_open {
        draft.rename_identity_id = Some(id);
        draft.rename_identity_draft = name;
        draft.confirm_delete_identity_id = None;
    }
    if let Some((id, name)) = pending_rename_save
        && !name.is_empty()
    {
        actions.push(UiAction::RenameIdentity { id, name });
        draft.rename_identity_id = None;
        draft.rename_identity_draft.clear();
    }
    if pending_rename_cancel {
        draft.rename_identity_id = None;
        draft.rename_identity_draft.clear();
    }
    if let Some(id) = pending_delete_prompt {
        draft.confirm_delete_identity_id = Some(id);
        draft.rename_identity_id = None;
    }
    if let Some((id, confirm_unexported)) = pending_delete_confirm {
        draft.confirm_delete_identity_id = None;
        actions.push(UiAction::DeleteIdentity {
            id,
            confirm_unexported,
        });
    }
    if pending_delete_cancel {
        draft.confirm_delete_identity_id = None;
    }

    ui.horizontal(|ui| {
        text_input_with_width(
            ui,
            theme,
            "new-identity-name",
            &mut draft.new_identity_name,
            "New identity label (e.g. Work)",
            false,
            "New identity label",
            220.0,
        );
        if button(ui, theme, "Create Identity", ButtonVariant::Secondary).clicked() {
            let trimmed = draft.new_identity_name.trim().to_owned();
            if !trimmed.is_empty() {
                draft.new_identity_name.clear();
                actions.push(UiAction::CreateIdentity(trimmed));
            }
        }
    });
    if open_blocked_people {
        state.blocked_people_return_to_settings = true;
        actions.push(UiAction::OpenBlockedPeople);
    }
}
