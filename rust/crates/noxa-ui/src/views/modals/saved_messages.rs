//! Bookmarked messages of a server (`openSavedMessages` in `message-tools.js`).

use std::collections::BTreeSet;

use egui::{ComboBox, Id, ScrollArea, TextEdit, vec2};

use crate::model::{DialogState, UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame};

const MAX_COLLECTION_CHARS: usize = 60;

pub(super) fn render_saved_messages_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut collection: Option<String>,
    actions: &mut Vec<UiAction>,
) {
    let hint = |text: &str| {
        egui::RichText::new(text)
            .size(theme.typography.sm)
            .color(theme.colors.text_dim)
    };
    let title_of = |name: &str| {
        if name.is_empty() {
            "Unfiled".to_owned()
        } else {
            name.to_owned()
        }
    };
    let closed = modal_frame(
        ctx,
        theme,
        "saved-messages-modal",
        "Saved messages",
        vec2(560.0, 480.0),
        |ui| {
            ui.label(hint(
                "Private bookmarks on this device. Only message references and collection names \
                 are saved; access is checked when you open them.",
            ));
            ui.add_space(8.0);
            let names: BTreeSet<&str> = state
                .saved_messages
                .iter()
                .map(|(_, r)| r.collection.as_str())
                .collect();
            if collection
                .as_deref()
                .is_some_and(|name| !names.contains(name))
            {
                collection = None;
            }
            let picked = collection
                .as_deref()
                .map_or_else(|| "All collections".to_owned(), title_of);
            ComboBox::from_label("Collection")
                .selected_text(picked)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut collection, None, "All collections");
                    for name in &names {
                        ui.selectable_value(
                            &mut collection,
                            Some((*name).to_owned()),
                            title_of(name),
                        );
                    }
                });
            ui.add_space(8.0);
            if state.saved_messages.is_empty() {
                ui.label(hint("Nothing here yet"));
                return;
            }
            ScrollArea::vertical()
                .id_salt("saved-messages-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, reference) in &state.saved_messages {
                        if collection
                            .as_ref()
                            .is_some_and(|c| *c != reference.collection)
                        {
                            continue;
                        }
                        ui.push_id(name, |ui| {
                            if button(ui, theme, name, ButtonVariant::Ghost).clicked() {
                                actions.push(UiAction::OpenSavedMessage(reference.clone()));
                            }
                            ui.horizontal(|ui| {
                                let edit_id = Id::unique(("saved-collection", name.as_str()));
                                let mut target = ui
                                    .data(|d| d.get_temp::<String>(edit_id))
                                    .unwrap_or_else(|| reference.collection.clone());
                                let field = ui.add(
                                    TextEdit::singleline(&mut target)
                                        .char_limit(MAX_COLLECTION_CHARS)
                                        .hint_text("Collection")
                                        .desired_width(200.0),
                                );
                                field.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::accesskit::Role::TextInput,
                                        true,
                                        "Collection of this message",
                                    )
                                });
                                if button(ui, theme, "Move", ButtonVariant::Secondary).clicked() {
                                    let mut moved = reference.clone();
                                    moved.collection = target.trim().to_owned();
                                    actions.push(UiAction::MoveSavedMessage(moved));
                                }
                                if button(ui, theme, "Remove", ButtonVariant::Secondary).clicked() {
                                    actions.push(UiAction::RemoveSavedMessage(reference.clone()));
                                }
                                ui.data_mut(|d| d.insert_temp(edit_id, target));
                            });
                            ui.add_space(8.0);
                        });
                    }
                });
        },
    );
    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    } else if matches!(state.dialog, DialogState::SavedMessages { .. }) {
        state.dialog = DialogState::SavedMessages { collection };
    }
}
