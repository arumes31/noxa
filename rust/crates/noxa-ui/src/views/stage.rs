//! Voice, video, screen-share, and private-call stage view (`arctic-stage.css`).
//!
//! Renders adaptive multiview video grids (`Grid`, `Focus`, `Stack`, `Theater`),
//! stream quality selectors, E2EE safety-number badges, recording notices, and
//! live call controls.

use egui::{CornerRadius, ScrollArea, Sense, Stroke, Ui, accesskit::Role, vec2};

use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, StageLayout, StreamQuality, UiAction, UiState, VideoTileKind, VideoTileState,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button_sized, named_region,
};

/// Render the active voice/video/screen-share & private-call stage.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    named_region(
        ui,
        "stream-stage",
        Role::Main,
        "Voice and Video Stage",
        |ui| {
            // Incoming private call banner
            if let Some(call) = srv.active_call.clone()
                && call.incoming_ringing
            {
                let safe_caller = sanitize_display_text(&call.label);
                egui::Frame::NONE
                    .fill(c.accent_dim)
                    .stroke(c.accent_stroke())
                    .corner_radius(CornerRadius::same(theme.radius.lg))
                    .outer_margin(egui::Margin::symmetric(16, 10))
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let pulse = anim.unread_pulse();
                            let dot_color = c.online.gamma_multiply(0.5 + 0.5 * pulse.factor);
                            let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 5.0, dot_color);
                            ui.label(
                                egui::RichText::new(format!(
                                    "Incoming private call from {safe_caller}"
                                ))
                                .size(theme.typography.md)
                                .strong()
                                .color(c.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if button(ui, theme, "Decline", ButtonVariant::Danger).clicked()
                                    {
                                        actions.push(UiAction::DeclinePrivateCall(
                                            call.call_id.clone(),
                                        ));
                                    }
                                    if button(ui, theme, "Accept Call", ButtonVariant::Primary)
                                        .clicked()
                                    {
                                        actions.push(UiAction::AcceptPrivateCall(
                                            call.call_id.clone(),
                                        ));
                                    }
                                },
                            );
                        });
                    });
            }

            // Stage header bar (Back to Chat, layout switcher, theater/fullscreen, E2EE safety badge)
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 10))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if button(ui, theme, "Back to Chat", ButtonVariant::Secondary).clicked() {
                            srv.center_mode = CenterViewMode::ChannelChat;
                        }

                        let heading = srv
                            .active_call
                            .as_ref()
                            .map(|call| sanitize_display_text(&call.label))
                            .unwrap_or_else(|| "Stage".to_owned());
                        ui.label(
                            egui::RichText::new(heading)
                                .size(theme.typography.lg)
                                .strong()
                                .color(c.text),
                        );
                        ui.label(
                            egui::RichText::new(format!("{} streams", srv.video_tiles.len()))
                                .size(theme.typography.sm)
                                .color(c.text_faint),
                        );

                        // E2EE safety-number badge
                        if let Some(call) = &srv.active_call
                            && let Some(sn) = &call.safety_number
                        {
                            let safe_sn = sanitize_display_text(sn);
                            let badge_text = if call.e2ee_verified {
                                format!("E2EE Verified · {safe_sn}")
                            } else {
                                format!("Safety # {safe_sn}")
                            };
                            badge_pill(
                                ui,
                                theme,
                                &badge_text,
                                if call.e2ee_verified {
                                    BadgeTone::Accent
                                } else {
                                    BadgeTone::Success
                                },
                            );
                            if !call.e2ee_verified
                                && button(ui, theme, "Verify", ButtonVariant::Ghost).clicked()
                            {
                                actions.push(UiAction::VerifyCallSafetyNumber);
                            }
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let fs_label = if srv.stage_fullscreen {
                                "Exit Fullscreen"
                            } else {
                                "Fullscreen"
                            };
                            if button(ui, theme, fs_label, ButtonVariant::Secondary).clicked() {
                                srv.stage_fullscreen = !srv.stage_fullscreen;
                                actions.push(UiAction::ToggleStageFullscreen);
                            }

                            for (layout, name) in [
                                (StageLayout::Theater, "Theater"),
                                (StageLayout::Stack, "Stack"),
                                (StageLayout::Focus, "Focus"),
                                (StageLayout::Grid, "Grid"),
                            ] {
                                let selected = srv.stage_layout == layout;
                                if button(
                                    ui,
                                    theme,
                                    name,
                                    if selected {
                                        ButtonVariant::Primary
                                    } else {
                                        ButtonVariant::Ghost
                                    },
                                )
                                .clicked()
                                {
                                    srv.stage_layout = layout;
                                    actions.push(UiAction::SetStageLayout(layout));
                                }
                            }
                        });
                    });
                });

            // Recording notice banner
            if srv.active_call.as_ref().is_some_and(|c| c.recording_active) {
                egui::Frame::NONE
                    .fill(c.danger.gamma_multiply(0.14))
                    .inner_margin(egui::Margin::symmetric(16, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            badge_pill(ui, theme, "RECORDING ACTIVE", BadgeTone::Danger);
                            ui.label(
                                egui::RichText::new("Audio/video in this room is being recorded.")
                                    .size(theme.typography.sm)
                                    .color(c.danger),
                            );
                        });
                    });
            }

            ui.separator();

            // Adaptive video tile area
            let controls_h = 68.0;
            let stage_h = (ui.available_height() - controls_h).max(160.0);

            ScrollArea::vertical()
                .id_salt("stage-grid-scroll")
                .max_height(stage_h)
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::same(16))
                        .show(ui, |ui| {
                            if srv.video_tiles.is_empty() {
                                ui.vertical_centered(|ui| {
                                    ui.add_space(40.0);
                                    ui.label(
                                        egui::RichText::new("No active video or screen shares.")
                                            .size(theme.typography.md)
                                            .color(c.text_dim),
                                    );
                                    ui.label(
                                        egui::RichText::new(
                                            "Turn on your camera or start sharing your screen from the controls below.",
                                        )
                                        .size(theme.typography.sm)
                                        .color(c.text_faint),
                                    );
                                });
                                return;
                            }

                            let available_w = ui.available_width().max(220.0);
                            let gap = 12.0;
                            let min_tile_w = 220.0;
                            let max_fitting_cols =
                                ((available_w + gap) / (min_tile_w + gap)).floor().max(1.0)
                                    as usize;

                            let desired_cols = match srv.stage_layout {
                                StageLayout::Stack | StageLayout::Theater | StageLayout::Focus => {
                                    1usize
                                }
                                StageLayout::Grid => {
                                    if srv.video_tiles.len() <= 1 {
                                        1
                                    } else if srv.video_tiles.len() <= 4 {
                                        2
                                    } else {
                                        3
                                    }
                                }
                            };
                            let cols = desired_cols.min(max_fitting_cols).max(1);
                            let tile_w = ((available_w - gap * (cols.saturating_sub(1) as f32))
                                / cols as f32)
                                .clamp(160.0, available_w);

                            let mut focus_tile_id = None;
                            let mut quality_change = None;
                            let mut audio_src = None;

                            if srv.stage_layout == StageLayout::Focus {
                                // Focused primary tile on top + filmstrip below
                                let focused_idx = srv
                                    .video_tiles
                                    .iter()
                                    .position(|t| t.focused)
                                    .unwrap_or(0);
                                if let Some(tile) = srv.video_tiles.get(focused_idx) {
                                    render_video_tile(
                                        ui,
                                        theme,
                                        tile,
                                        available_w,
                                        (available_w * 9.0 / 16.0).clamp(180.0, 360.0),
                                        &mut focus_tile_id,
                                        &mut quality_change,
                                        &mut audio_src,
                                    );
                                }
                                if srv.video_tiles.len() > 1 {
                                    ui.add_space(10.0);
                                    ui.horizontal_wrapped(|ui| {
                                        for (i, tile) in srv.video_tiles.iter().enumerate() {
                                            if i == focused_idx {
                                                continue;
                                            }
                                            render_video_tile(
                                                ui,
                                                theme,
                                                tile,
                                                200.0_f32.min(available_w),
                                                124.0,
                                                &mut focus_tile_id,
                                                &mut quality_change,
                                                &mut audio_src,
                                            );
                                        }
                                    });
                                }
                            } else {
                                let tile_h = (tile_w * 9.0 / 16.0).clamp(150.0, 340.0);
                                for row in srv.video_tiles.chunks(cols) {
                                    ui.horizontal(|ui| {
                                        for tile in row {
                                            render_video_tile(
                                                ui,
                                                theme,
                                                tile,
                                                tile_w,
                                                tile_h,
                                                &mut focus_tile_id,
                                                &mut quality_change,
                                                &mut audio_src,
                                            );
                                        }
                                    });
                                    ui.add_space(gap);
                                }
                            }

                            if let Some(id) = focus_tile_id {
                                for tile in &mut srv.video_tiles {
                                    tile.focused = tile.id == id;
                                }
                                actions.push(UiAction::FocusVideoTile(id));
                            }
                            if let Some((tile_id, quality)) = quality_change {
                                if let Some(tile) =
                                    srv.video_tiles.iter_mut().find(|t| t.id == tile_id)
                                {
                                    tile.quality = quality;
                                }
                                actions.push(UiAction::SetVideoTileQuality { tile_id, quality });
                            }
                            if let Some(id) = audio_src {
                                for tile in &mut srv.video_tiles {
                                    tile.audio_source = tile.id == id;
                                }
                                actions.push(UiAction::SelectStageAudioSource(id));
                            }
                        });
                });

            // Bottom call controls bar
            ui.separator();
            render_stage_controls(ui, theme, srv, actions);
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_video_tile(
    ui: &mut Ui,
    theme: &Theme,
    tile: &VideoTileState,
    width: f32,
    height: f32,
    focus_tile_id: &mut Option<String>,
    quality_change: &mut Option<(String, StreamQuality)>,
    audio_src: &mut Option<String>,
) {
    let c = &theme.colors;
    let border = if tile.focused {
        c.border_accent
    } else {
        c.border
    };
    let safe_owner = sanitize_display_text(&tile.owner_name);
    let inner_w = (width - 20.0).max(120.0);
    let inner_h = (height - 20.0).max(96.0);

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_size(vec2(inner_w, inner_h));
            ui.set_max_size(vec2(inner_w, inner_h));
            ui.vertical(|ui| {
                // Top row: LIVE badge + owner + quality selector
                ui.horizontal(|ui| {
                    if tile.is_live {
                        badge_pill(ui, theme, "LIVE", BadgeTone::Live);
                    }
                    let kind_txt = match tile.kind {
                        VideoTileKind::Camera => "Camera",
                        VideoTileKind::ScreenShare => "Screen",
                    };
                    badge_pill(ui, theme, kind_txt, BadgeTone::Neutral);
                    ui.label(egui::RichText::new(&safe_owner).strong().color(c.text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut q = tile.quality;
                        egui::ComboBox::from_id_salt(("tile-quality", &tile.id))
                            .selected_text(q.label())
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                for &opt in StreamQuality::ALL {
                                    if ui.selectable_label(q == opt, opt.label()).clicked() {
                                        q = opt;
                                        *quality_change = Some((tile.id.clone(), opt));
                                    }
                                }
                            });
                    });
                });

                // Reserve bottom toolbar height (32px) BEFORE centered surface so
                // Focus and Audio Source buttons always stay inside tile bounds.
                let body_h = (ui.available_height() - 32.0).max(20.0);
                let stats = tile.stats_summary();
                ui.allocate_ui(vec2(inner_w, body_h), |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new(if stats.is_empty() {
                                format!("{safe_owner} stream active")
                            } else {
                                stats
                            })
                            .font(theme.typography.mono_font(theme.typography.sm))
                            .color(c.text_dim),
                        );
                    });
                });

                // Bottom tile actions strictly inside tile bounds
                ui.horizontal(|ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Pin,
                        "Focus stream tile",
                        vec2(26.0, 26.0),
                        tile.focused,
                        false,
                    )
                    .clicked()
                    {
                        *focus_tile_id = Some(tile.id.clone());
                    }
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Speaker,
                        "Use as stage audio source",
                        vec2(26.0, 26.0),
                        tile.audio_source,
                        false,
                    )
                    .clicked()
                    {
                        *audio_src = Some(tile.id.clone());
                    }
                });
            });
        });
}

fn render_stage_controls(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut crate::model::ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let (mic_muted, deafened, camera_on, sharing, low_bw) = match &srv.active_call {
        Some(call) => (
            call.mic_muted,
            call.deafened,
            call.camera_on,
            call.screen_sharing,
            call.low_bandwidth,
        ),
        None => (false, false, false, false, false),
    };

    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if button(
                    ui,
                    theme,
                    if mic_muted { "Unmute" } else { "Mute" },
                    if mic_muted {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Secondary
                    },
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.mic_muted = !call.mic_muted;
                    }
                    actions.push(UiAction::ToggleMicMute);
                }

                if button(
                    ui,
                    theme,
                    if deafened { "Undeafen" } else { "Deafen" },
                    if deafened {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Secondary
                    },
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.deafened = !call.deafened;
                    }
                    actions.push(UiAction::ToggleDeafen);
                }

                if button(
                    ui,
                    theme,
                    if camera_on { "Camera On" } else { "Camera Off" },
                    if camera_on {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.camera_on = !call.camera_on;
                    }
                    actions.push(UiAction::ToggleCamera);
                }

                if button(
                    ui,
                    theme,
                    if sharing {
                        "Stop Share"
                    } else {
                        "Share Screen"
                    },
                    if sharing {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.screen_sharing = !call.screen_sharing;
                    }
                    actions.push(UiAction::ToggleScreenShare);
                }

                if button(
                    ui,
                    theme,
                    if low_bw {
                        "Low Bandwidth: On"
                    } else {
                        "Low Bandwidth"
                    },
                    if low_bw {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Ghost
                    },
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.low_bandwidth = !call.low_bandwidth;
                    }
                    actions.push(UiAction::ToggleLowBandwidth);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, "Leave Voice", ButtonVariant::Danger).clicked() {
                        actions.push(UiAction::DisconnectVoice);
                    }
                });
            });
        });
}
