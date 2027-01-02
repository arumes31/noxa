//! Virtualized Midnight Channel Chat, 2-Column Arctic DM View (`arctic-dm.css`),
//! and 5-Column Sortable File Browser (`files.css`).
//!
//! Features variable-height row virtualization, grouped transparent hover-only
//! channel messages, floating hover action pills + right-click context menus,
//! inline markdown/code blocks/`@mention` pills, proportional progress-bar
//! Polls, Voice Note waveform players, 2-column YouTube/Video/X preview cards,
//! slide-over Thread drawer, multi-line Shift+Enter composer, and 2-column
//! Arctic DM split with left/right chat bubbles and 3-dot typing indicator.

mod attachments;
mod body;
mod composer;
mod discussions;
mod dm;
mod files;
mod header;
mod lightbox;
mod link_preview;
mod message_row;
mod poll;
mod rich_text;
mod thread;
mod tools;

use egui::{Stroke, Ui, accesskit::Role};

use crate::animations::AnimationClock;
use crate::model::{CenterViewMode, ServerTabState, UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::named_region;
pub(crate) use body::publish_utc_offset;
use body::render_chat_body_and_composer;
use dm::render_arctic_dm_workspace;
use files::render_files_pane;
pub(crate) use header::render_announcement_banner;
use header::{
    render_channel_header, render_channel_tab_strip, render_inline_search_bar,
    render_recording_banner,
};
use thread::render_thread_drawer;
pub use thread::thread_root;
pub use tools::poll_options;
pub(crate) use tools::render_overlays;
pub(crate) use tools::texture;

/// Render the center chat / Arctic DM / 5-column files pane.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let compact = state.compact_mode;
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    named_region(ui, "chat-main", Role::Main, "Messages", |ui| {
        if srv.center_mode == CenterViewMode::DirectMessages {
            render_arctic_dm_workspace(ui, theme, srv, actions, anim, !compact);
            return;
        }

        // Channel header (`#chat-head`, 76px with painted bottom border)
        render_channel_header(ui, theme, srv, actions);

        // Midnight channel tabs (`#center-tabs`, 44px with 2px accent underline)
        render_channel_tab_strip(ui, theme, srv, actions);
        if !compact {
            render_announcement_banner(ui, theme, srv, actions);
        }

        // Optional inline search bar
        if srv.chat_search_open {
            render_inline_search_bar(ui, theme, srv, actions);
        }

        // Recording notice banner
        render_recording_banner(ui, theme, srv);

        // 5-Column File Browser vs Virtualized Channel Chat (+ optional slide-over Thread drawer)
        if srv.center_mode == CenterViewMode::ChannelFiles {
            render_files_pane(ui, theme, srv, actions);
            return;
        }

        let can_open_thread_drawer = ui.available_width() >= 480.0;
        let thread_open = srv.active_thread_msg_id.is_some() && can_open_thread_drawer;
        if thread_open {
            let drawer_w = 290.0_f32.min(ui.available_width() * 0.42);
            egui::Panel::right("noxa-thread-drawer")
                .exact_size(drawer_w)
                .frame(
                    egui::Frame::NONE
                        .fill(theme.colors.bg_raised)
                        .stroke(Stroke::new(1.0, theme.colors.border)),
                )
                .show(ui, |ui| {
                    render_thread_drawer(ui, theme, srv, actions);
                });
        }

        render_chat_body_and_composer(
            ui,
            theme,
            srv,
            actions,
            anim,
            false,
            false,
            can_open_thread_drawer,
        );
    });
}

/// Compact embedded chat log + composer used by Split Stage and Theater side panel (`views/stage.rs`).
pub(crate) fn render_embedded_chat_pane(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    render_chat_body_and_composer(ui, theme, srv, actions, anim, false, true, false);
}
