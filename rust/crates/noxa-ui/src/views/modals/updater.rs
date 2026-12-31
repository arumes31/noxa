//! Updater dialog.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    Vec2, pos2, vec2,
};

use crate::animations::{
    AnimationClock, LogoPacketPart, UPDATE_BLOOM_SECS, cubic_bezier, update_logo_packets_cached,
    update_packet_state,
};
use crate::model::{
    DialogState, UiAction, UiState, UpdaterPhase, sanitize_display_text, sanitize_multiline_text,
};
use crate::theme::{Theme, ThemeId, blend, rgb};
use crate::widgets::{modal_frame_custom, paint_noxa_logo_mark};

struct UpdaterPalette {
    bg: Color32,
    low: Color32,
    up: Color32,
    text: Color32,
    muted: Color32,
    line: Color32,
    accent: Color32,
    on: Color32,
    track: Color32,
    ghost: Color32,
    logo_ring: Color32,
    logo_hi: Color32,
    logo_lo: Color32,
    logo_bar: Color32,
}

fn updater_palette(id: ThemeId) -> UpdaterPalette {
    match id {
        ThemeId::ConsoleDark => UpdaterPalette {
            bg: rgb(0x141524),
            low: rgb(0x0c0e1b),
            up: rgb(0x27223d),
            text: rgb(0xf2ecff),
            muted: rgb(0xb2a8c9),
            line: rgb(0x443a5c),
            accent: rgb(0xc3a4ff),
            on: rgb(0x201332),
            track: rgb(0x332c48),
            ghost: Color32::from_rgba_unmultiplied(195, 164, 255, 31),
            logo_ring: rgb(0x1fb0c4),
            logo_hi: rgb(0x5fd7e6),
            logo_lo: rgb(0x16a3b6),
            logo_bar: rgb(0x4fd0e0),
        },
        ThemeId::Light => UpdaterPalette {
            bg: rgb(0xf6fafd),
            low: rgb(0xeaf2f8),
            up: rgb(0xe3f2f9),
            text: rgb(0x10202e),
            muted: rgb(0x4f6476),
            line: rgb(0xcfdde8),
            accent: rgb(0x0b7f95),
            on: Color32::WHITE,
            track: rgb(0xd6e4ee),
            ghost: Color32::from_rgba_unmultiplied(11, 127, 149, 31),
            logo_ring: rgb(0x0f8fa3),
            logo_hi: rgb(0x19a9bd),
            logo_lo: rgb(0x0b7f95),
            logo_bar: rgb(0x138ea3),
        },
        ThemeId::HighContrast => UpdaterPalette {
            bg: Color32::BLACK,
            low: Color32::BLACK,
            up: rgb(0x151515),
            text: Color32::WHITE,
            muted: Color32::WHITE,
            line: Color32::WHITE,
            accent: rgb(0x9fe3ff),
            on: Color32::BLACK,
            track: rgb(0x555555),
            ghost: Color32::from_rgba_unmultiplied(255, 255, 255, 56),
            logo_ring: Color32::WHITE,
            logo_hi: Color32::WHITE,
            logo_lo: Color32::WHITE,
            logo_bar: Color32::WHITE,
        },
        // Arctic Night (`updater.css` default look for Midnight & ArcticDark)
        ThemeId::Midnight | ThemeId::ArcticDark => UpdaterPalette {
            bg: rgb(0x101c2b),
            low: rgb(0x0b1520),
            up: rgb(0x162434),
            text: rgb(0xeef6fc),
            muted: rgb(0x9db2c5),
            line: rgb(0x233243),
            accent: rgb(0x9fe3ff),
            on: rgb(0x04121c),
            track: rgb(0x1d2d3e),
            ghost: Color32::from_rgba_unmultiplied(159, 227, 255, 26),
            logo_ring: rgb(0x1fb0c4),
            logo_hi: rgb(0x5fd7e6),
            logo_lo: rgb(0x16a3b6),
            logo_bar: rgb(0x4fd0e0),
        },
    }
}

pub(super) fn format_bytes_human(bytes: f64) -> String {
    if !bytes.is_finite() || bytes < 0.0 {
        return "—".to_owned();
    }
    if bytes >= 1024.0 * 1024.0 {
        format!("{:.1} MB", bytes / (1024.0 * 1024.0))
    } else if bytes >= 1024.0 {
        format!("{:.1} KB", bytes / 1024.0)
    } else {
        format!("{:.0} B", bytes)
    }
}

fn paint_l04_update_logo_stage(
    ui: &mut Ui,
    rect: Rect,
    pal: &UpdaterPalette,
    ratio: Option<f32>,
    is_error: bool,
    bloom_alpha: f32,
) {
    let p = ui.painter().with_clip_rect(rect);
    let stage_alpha = if is_error {
        0.6 * bloom_alpha
    } else {
        bloom_alpha
    };
    // Radial backdrop matching `updater.css .upd-stage` (clipped to stage rect!)
    p.rect_filled(rect, CornerRadius::ZERO, pal.low);
    let inner_col = blend(pal.low, pal.accent, 0.09);
    let center = rect.center();
    let max_r = rect.width().max(rect.height()) * 0.45;
    for step in (0..24).rev() {
        let frac = (step as f32 + 1.0) / 24.0;
        p.circle_filled(center, max_r * frac, blend(inner_col, pal.low, frac));
    }
    p.hline(
        rect.left()..=rect.right(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, pal.line),
    );

    let packets = update_logo_packets_cached();
    let scale = rect.width().min(rect.height()) / 200.0 * 0.94;
    let ox = center.x - 100.0 * scale;
    let oy = center.y - 100.0 * scale;

    // 1. Ghost mark
    let ghost = pal.ghost.gamma_multiply(stage_alpha);
    for pkt in packets {
        let pos = pos2(ox + pkt.x * scale, oy + pkt.y * scale);
        if pkt.part == LogoPacketPart::Bar {
            p.rect_filled(
                Rect::from_center_size(pos, Vec2::splat(pkt.size * scale)),
                CornerRadius::ZERO,
                ghost,
            );
        } else {
            p.circle_filled(pos, pkt.size * 0.5 * scale, ghost);
        }
    }

    // 2. Voice-first assembled packets
    for pkt in packets {
        let st = update_packet_state(pkt, ratio);
        if st.alpha <= 0.005 {
            continue;
        }
        let base_col = match pkt.part {
            LogoPacketPart::Ring => pal.logo_ring,
            LogoPacketPart::Bar => pal.logo_bar,
            LogoPacketPart::X => {
                let gt = ((pkt.y - 40.0) / 120.0).clamp(0.0, 1.0);
                blend(pal.logo_hi, pal.logo_lo, gt)
            }
        };
        let col = if is_error {
            let [r, g, b, _] = base_col.to_srgba_unmultiplied();
            let luma = (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b))
                .round() as u8;
            let gray = Color32::from_rgb(luma, luma, luma);
            blend(base_col, gray, 0.7)
        } else {
            base_col
        };
        let final_col = col.gamma_multiply(st.alpha * stage_alpha);
        let pos = pos2(ox + st.x * scale, oy + st.y * scale);
        if pkt.part == LogoPacketPart::Bar {
            p.rect_filled(
                Rect::from_center_size(pos, Vec2::splat(pkt.size * scale)),
                CornerRadius::ZERO,
                final_col,
            );
        } else {
            p.circle_filled(pos, pkt.size * 0.5 * scale, final_col);
        }
    }
}

fn updater_action_button(
    ui: &mut Ui,
    theme: &Theme,
    pal: &UpdaterPalette,
    label: &str,
    primary: bool,
    enabled: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let font = if primary {
        theme.typography.semibold_font(13.0)
    } else {
        theme.typography.body_font(13.0)
    };
    let fg = if primary { pal.on } else { pal.text };
    let fg_eff = if enabled { fg } else { fg.gamma_multiply(0.55) };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, fg_eff);
    let desired = vec2((galley.size().x + 28.0).max(84.0), 40.0);
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let fill = if primary {
            if !enabled {
                pal.accent.gamma_multiply(0.55)
            } else if resp.hovered() {
                pal.accent.lerp_to_gamma(Color32::WHITE, 0.16)
            } else {
                pal.accent
            }
        } else if resp.hovered() && enabled {
            pal.up
        } else {
            Color32::TRANSPARENT
        };
        let border = if primary || (resp.hovered() && enabled) {
            pal.accent
        } else {
            pal.line
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(9),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(3.0),
                CornerRadius::same(11),
                Stroke::new(2.0, pal.accent),
                StrokeKind::Outside,
            );
        }
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, fg_eff);
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 1:1 port of `updater.css` + `updater.js` + `update-logo.js` (L04 packet-assembly updater modal).
pub(super) fn render_updater_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let pal = updater_palette(theme.id);
    let locked = state.updater.phase.locks_modal_close();
    let is_error = state.updater.phase == UpdaterPhase::Error;
    let is_download_view = state.updater.phase.is_download_view()
        || (is_error && state.updater.shown_progress_ratio.is_some());
    let is_downloading = state.updater.phase == UpdaterPhase::Downloading;

    let bloom_t = if anim.reduce_motion() || !is_download_view {
        1.0
    } else {
        let raw = (state.updater.download_bloom_elapsed / UPDATE_BLOOM_SECS).clamp(0.0, 1.0);
        cubic_bezier(0.2, 0.7, 0.2, 1.0, f64::from(raw)).clamp(0.15, 1.0)
    };

    let screen = ctx.content_rect();
    let modal_max_h = 680.0_f32.min((screen.height() - 32.0).max(320.0));
    let mut close_requested = false;
    let backdrop_dismissed = modal_frame_custom(
        ctx,
        theme,
        "updater-modal",
        "Check for Updates",
        vec2(590.0, modal_max_h),
        pal.bg,
        Stroke::new(1.0, pal.line),
        CornerRadius::same(22),
        !locked,
        anim.reduce_motion(),
        |ui| {
            let cur_ver = {
                let v = sanitize_display_text(&state.updater.current_version);
                if v.is_empty() { "dev".to_owned() } else { v }
            };
            let target_ver = {
                let v = sanitize_display_text(&state.updater.target_version);
                if v.is_empty() { "—".to_owned() } else { v }
            };

            // 1. Header (`padding: 22px 25px 18px`, centered 43x43 logo + "noXa" + "CHECK FOR UPDATES")
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 25,
                    right: 25,
                    top: 22,
                    bottom: 18,
                })
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        let logo_sz = 43.0_f32;
                        let brand_font = theme.typography.display_semibold_font(24.0);
                        let brand_g =
                            ui.painter()
                                .layout_no_wrap("noXa".to_owned(), brand_font, pal.text);
                        let gap = 10.0;
                        let total_w = logo_sz + gap + brand_g.size().x;
                        let total_h = logo_sz.max(brand_g.size().y);
                        let (row_r, _) =
                            ui.allocate_exact_size(vec2(total_w, total_h), Sense::hover());
                        if ui.is_rect_visible(row_r) {
                            let lr = Rect::from_min_size(
                                pos2(row_r.left(), row_r.center().y - logo_sz * 0.5),
                                Vec2::splat(logo_sz),
                            );
                            paint_noxa_logo_mark(ui.painter(), lr, pal.logo_hi);
                            ui.painter().galley(
                                pos2(lr.right() + gap, row_r.center().y - brand_g.size().y * 0.52),
                                brand_g,
                                pal.text,
                            );
                        }

                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new("CHECK FOR UPDATES")
                                .font(theme.typography.semibold_font(10.0))
                                .extra_letter_spacing(1.6)
                                .color(pal.muted),
                        );

                        if is_download_view {
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                let route_text = format!("{cur_ver}  →  ");
                                let r1 = ui.painter().layout_no_wrap(
                                    route_text,
                                    theme.typography.mono_font(14.0),
                                    pal.muted,
                                );
                                let r2 = ui.painter().layout_no_wrap(
                                    target_ver.clone(),
                                    theme.typography.mono_font(14.0),
                                    pal.accent,
                                );
                                let w = r1.size().x + r2.size().x;
                                let h = r1.size().y.max(r2.size().y);
                                let pad_l = ((ui.available_width() - w) * 0.5).max(0.0);
                                ui.add_space(pad_l);
                                let (rr, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
                                if ui.is_rect_visible(rr) {
                                    let x1 = rr.left();
                                    let w1 = r1.size().x;
                                    ui.painter().galley(pos2(x1, rr.top()), r1, pal.muted);
                                    ui.painter().galley(pos2(x1 + w1, rr.top()), r2, pal.accent);
                                }
                            });
                        }
                    });
                });

            // Header divider
            let (hd_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(
                hd_r.left()..=hd_r.right(),
                hd_r.center().y,
                Stroke::new(1.0, pal.line),
            );

            // Scrollable middle region (stage + body) so footer stays pinned and never clips.
            let scroll_max_h = (modal_max_h - 196.0).max(160.0);
            ScrollArea::vertical()
                .id_salt("updater-l04-scroll")
                .max_height(scroll_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    // 2. L04 packet-assembly stage (full-bleed 230px height when in download view)
                    if is_download_view {
                        let stage_h = if ui.available_width() <= 480.0 {
                            190.0
                        } else {
                            230.0
                        };
                        let (stage_rect, _) = ui.allocate_exact_size(
                            vec2(ui.available_width(), stage_h),
                            Sense::hover(),
                        );
                        if ui.is_rect_visible(stage_rect) {
                            paint_l04_update_logo_stage(
                                ui,
                                stage_rect,
                                &pal,
                                state.updater.shown_progress_ratio,
                                is_error,
                                bloom_t,
                            );
                        }
                    }

                    // 3. Body (`padding: 24px 25px 22px`)
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 25,
                            right: 25,
                            top: if is_download_view { 18 } else { 28 },
                            bottom: 22,
                        })
                        .show(ui, |ui| {
                            let body_w = ui.available_width();
                            let upd = &state.updater;

                            // Offer version cards (only shown in offer view when update is available)
                            if !is_download_view && upd.phase == UpdaterPhase::Available {
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new("A new version is available")
                                            .font(theme.typography.semibold_font(27.0))
                                            .color(pal.text),
                                    );
                                });
                                ui.add_space(22.0);

                                let arrow_w = 28.0;
                                let card_w = ((body_w - arrow_w - 24.0) * 0.5).max(110.0);
                                ui.horizontal(|ui| {
                                    egui::Frame::NONE
                                        .fill(pal.low)
                                        .stroke(Stroke::new(1.0, pal.line))
                                        .corner_radius(CornerRadius::same(12))
                                        .inner_margin(egui::Margin::symmetric(14, 17))
                                        .show(ui, |ui| {
                                            ui.set_width((card_w - 28.0).max(80.0));
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    egui::RichText::new("Current")
                                                        .size(11.0)
                                                        .color(pal.muted),
                                                );
                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new(&cur_ver)
                                                        .font(theme.typography.mono_font(21.0))
                                                        .color(pal.text),
                                                );
                                            });
                                        });

                                    ui.allocate_ui(vec2(arrow_w, 64.0), |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.label(
                                                egui::RichText::new("→")
                                                    .size(18.0)
                                                    .color(pal.muted),
                                            );
                                        });
                                    });

                                    egui::Frame::NONE
                                        .fill(pal.up)
                                        .stroke(Stroke::new(1.0, pal.line))
                                        .corner_radius(CornerRadius::same(12))
                                        .inner_margin(egui::Margin::symmetric(14, 17))
                                        .show(ui, |ui| {
                                            ui.set_width((card_w - 28.0).max(80.0));
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    egui::RichText::new("New")
                                                        .size(11.0)
                                                        .color(pal.muted),
                                                );
                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new(&target_ver)
                                                        .font(theme.typography.mono_font(21.0))
                                                        .color(pal.accent),
                                                );
                                            });
                                        });
                                });
                                ui.add_space(20.0);
                            }

                            // Centered status line (`.upd-status`)
                            let status_text = match upd.phase {
                                UpdaterPhase::Idle => format!("You are up to date ({cur_ver})."),
                                UpdaterPhase::Checking => "Checking for updates…".to_owned(),
                                UpdaterPhase::Available => {
                                    let size_label = if upd.total_bytes > 0 {
                                        format!(
                                            "{:.1} MiB",
                                            (upd.total_bytes as f64) / (1024.0 * 1024.0)
                                        )
                                    } else {
                                        "unknown size".to_owned()
                                    };
                                    format!("Update available: {target_ver} ({size_label})")
                                }
                                UpdaterPhase::Downloading => {
                                    if upd.is_patch && upd.patch_size_bytes > 0 {
                                        format!(
                                            "Downloading delta patch ({})…",
                                            format_bytes_human(upd.patch_size_bytes as f64)
                                        )
                                    } else {
                                        "Downloading update…".to_owned()
                                    }
                                }
                                UpdaterPhase::Verifying => {
                                    "Verifying cryptographic signature…".to_owned()
                                }
                                UpdaterPhase::Installing => "Installing update package…".to_owned(),
                                UpdaterPhase::ReadyToRestart => match &upd.error_message {
                                    Some(err) => sanitize_display_text(err),
                                    None if upd.restart_waits_for_call => {
                                        "Update installed. noXa restarts after you leave the call."
                                            .to_owned()
                                    }
                                    None => "Update installed. Restart noXa to finish.".to_owned(),
                                },
                                UpdaterPhase::Error => upd
                                    .error_message
                                    .as_deref()
                                    .map(sanitize_display_text)
                                    .unwrap_or_else(|| "Update failed.".to_owned()),
                            };
                            let status_col = if is_error {
                                theme.colors.warn
                            } else {
                                pal.muted
                            };
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(status_text)
                                        .size(12.0)
                                        .color(status_col.gamma_multiply(bloom_t)),
                                );
                            });

                            // Live L04 download telemetry (`updater.css .upd-progress`)
                            if is_downloading {
                                ui.add_space(18.0);
                                let ratio = upd.measured_ratio();
                                let pct_str = match ratio {
                                    Some(r) => format!("{}%", (r * 100.0).floor() as u32),
                                    None => "—".to_owned(),
                                };
                                let speed_str = if upd.speed_bps > 0 {
                                    format!("{}/s", format_bytes_human(upd.speed_bps as f64))
                                } else {
                                    "—".to_owned()
                                };
                                let mbit_str = if upd.speed_bps > 0 {
                                    format!(
                                        "{:.2} Mbit/s",
                                        (upd.speed_bps as f64 * 8.0) / 1_000_000.0
                                    )
                                } else {
                                    "— Mbit/s".to_owned()
                                };

                                let metric_font_sz = if body_w < 360.0 { 22.0 } else { 30.0 };

                                // Top metrics row: Speed (left) + Percentage (right)
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("DOWNLOAD SPEED")
                                                .size(10.0)
                                                .color(pal.muted),
                                        );
                                        ui.label(
                                            egui::RichText::new(speed_str)
                                                .font(theme.typography.mono_font(metric_font_sz))
                                                .color(pal.accent),
                                        );
                                        ui.label(
                                            egui::RichText::new(mbit_str)
                                                .font(theme.typography.mono_font(11.0))
                                                .color(pal.muted),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(pct_str)
                                                    .font(
                                                        theme.typography.mono_font(metric_font_sz),
                                                    )
                                                    .color(pal.text),
                                            );
                                        },
                                    );
                                });

                                ui.add_space(14.0);

                                // Details row: Downloaded bytes (left) + N / 80 blocks (right)
                                let bytes_str = if upd.downloaded_bytes > 0 || upd.total_bytes > 0 {
                                    let dl = format_bytes_human(upd.downloaded_bytes as f64);
                                    let tot = if upd.total_bytes > 0 {
                                        format_bytes_human(upd.total_bytes as f64)
                                    } else {
                                        "—".to_owned()
                                    };
                                    format!("{dl} / {tot}")
                                } else {
                                    "—".to_owned()
                                };
                                let blocks_str = match ratio {
                                    Some(r) => format!("{} / 80 blocks", (r * 80.0).floor() as u32),
                                    None => "— / 80 blocks".to_owned(),
                                };

                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("DOWNLOADED")
                                                .size(10.0)
                                                .color(pal.muted),
                                        );
                                        ui.label(
                                            egui::RichText::new(bytes_str)
                                                .font(theme.typography.mono_font(15.0))
                                                .color(pal.text),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(blocks_str)
                                                    .font(theme.typography.mono_font(11.0))
                                                    .color(pal.muted),
                                            );
                                        },
                                    );
                                });

                                ui.add_space(16.0);

                                // 3px progress bar (`updater.css .upd-bar`)
                                let (bar_r, _) =
                                    ui.allocate_exact_size(vec2(body_w, 3.0), Sense::hover());
                                if ui.is_rect_visible(bar_r) {
                                    ui.painter().rect_filled(
                                        bar_r,
                                        CornerRadius::same(2),
                                        pal.track,
                                    );
                                    let fill_frac = ratio.unwrap_or(0.0).clamp(0.0, 1.0);
                                    if fill_frac > 0.0 {
                                        let fill_r = Rect::from_min_size(
                                            bar_r.min,
                                            vec2(bar_r.width() * fill_frac, bar_r.height()),
                                        );
                                        ui.painter().rect_filled(
                                            fill_r,
                                            CornerRadius::same(2),
                                            pal.accent,
                                        );
                                    }
                                }
                            }

                            // Release notes (only in Available offer view if present)
                            if !is_download_view
                                && upd.phase == UpdaterPhase::Available
                                && !upd.release_notes.trim().is_empty()
                            {
                                ui.add_space(12.0);
                                ScrollArea::vertical()
                                    .id_salt("updater-notes")
                                    .max_height(110.0)
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(sanitize_multiline_text(
                                                &upd.release_notes,
                                            ))
                                            .size(12.0)
                                            .color(pal.muted),
                                        );
                                    });
                            }

                            // Auto-install or restart countdown (`updater.css .upd-countdown`)
                            if let Some(secs) =
                                upd.auto_install_secs.filter(|s| s.is_finite() && *s > 0.0)
                                && upd.phase == UpdaterPhase::Available
                            {
                                ui.add_space(16.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Starting automatic update in {:.0}s…",
                                            secs.ceil()
                                        ))
                                        .size(14.0)
                                        .color(pal.accent),
                                    );
                                });
                            } else if let Some(secs) =
                                upd.countdown_secs.filter(|s| s.is_finite() && *s > 0.0)
                                && upd.phase == UpdaterPhase::ReadyToRestart
                            {
                                ui.add_space(16.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Restarting automatically in {:.0}s…",
                                            secs.ceil()
                                        ))
                                        .size(14.0)
                                        .color(pal.accent),
                                    );
                                });
                            }
                        });
                });

            // Footer divider
            let (fd_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(
                fd_r.left()..=fd_r.right(),
                fd_r.center().y,
                Stroke::new(1.0, pal.line),
            );

            // 4. Footer (`padding: 17px 25px`: left "One block ≈ X KB" during download + action buttons)
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(25, 17))
                .show(ui, |ui| {
                    let phase = state.updater.phase;
                    let total_bytes = state.updater.total_bytes;
                    let cancelling = state.updater.cancelling;

                    ui.horizontal(|ui| {
                        if is_downloading {
                            let block_txt = if total_bytes > 0 {
                                format!(
                                    "One block ≈ {}",
                                    format_bytes_human((total_bytes as f64) / 80.0)
                                )
                            } else {
                                "Unknown size".to_owned()
                            };
                            ui.label(egui::RichText::new(block_txt).size(10.0).color(pal.muted));
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 9.0;
                            match phase {
                                UpdaterPhase::Available => {
                                    if updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        "Update now",
                                        true,
                                        true,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::StartUpdateDownload);
                                    }
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                                UpdaterPhase::Downloading => {
                                    let cancel_lbl = if cancelling {
                                        "Cancelling…"
                                    } else {
                                        "Cancel download"
                                    };
                                    if updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        cancel_lbl,
                                        false,
                                        !cancelling,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::CancelUpdateDownload);
                                    }
                                }
                                UpdaterPhase::Verifying | UpdaterPhase::Installing => {
                                    let _ = updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        "Processing…",
                                        false,
                                        false,
                                    );
                                }
                                UpdaterPhase::ReadyToRestart => {
                                    if updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        "Restart now",
                                        true,
                                        true,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::RestartToApplyUpdate);
                                    }
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                                UpdaterPhase::Idle | UpdaterPhase::Error => {
                                    let retry_lbl = if phase == UpdaterPhase::Error {
                                        "Retry"
                                    } else {
                                        "Check again"
                                    };
                                    if updater_action_button(ui, theme, &pal, retry_lbl, true, true)
                                        .clicked()
                                    {
                                        actions.push(UiAction::CheckForUpdates);
                                    }
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                                UpdaterPhase::Checking => {
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                            }
                        });
                    });
                });
        },
    );

    if !locked && (close_requested || backdrop_dismissed) {
        state.updater.auto_install_secs = None;
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
