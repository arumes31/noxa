//! Full-screen & workspace overlays ported 1:1 from Go/Wails frontend:
//! - C04 Connect Splash (`connect-splash.css` + `connect-splash.js` + `logo-motion.js`)
//! - C20 Post-Update Intro (`update-intro.js` + `connect-splash.css`)
//! - Update Transition Blocker (`"Completing update…"`)
//! - Connection-Lost / Reconnecting Overlay (`connection-overlay.css`)
//! - 3-Step Call Connection Status (`call-connection.css`)

use egui::{
    Align2, Color32, CornerRadius, Id, Key, Pos2, Rect, ScrollArea, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, accesskit::Role, pos2, text::LayoutJob, vec2,
};

use crate::animations::{
    AnimationClock, CONNECT_QUIP_SWAP_SECS, CONNECT_SPLASH_IN_SECS, CONNECT_SPLASH_OUT_SECS,
    LogoChoreography, LogoPacketPart, UPDATE_INTRO_LETTER_DELAYS_SECS,
    UPDATE_INTRO_LETTER_DUR_SECS, UPDATE_INTRO_SLIDE_DELAY_SECS, UPDATE_INTRO_SLIDE_DUR_SECS,
    call_link_spin_angle, cubic_bezier, cubic_bezier_ease_out, logo_bar_meter, logo_comet_position,
    logo_geometry_cached, place_logo_packet,
};
use crate::model::{
    CallConnectionPhase, ConnectSplashState, ConnectionOverlayState, UiAction, UiState,
    UpdateIntroState, sanitize_display_text,
};
use crate::theme::{Theme, ThemeId, blend, rgb};
use crate::widgets::{ButtonVariant, Icon, button, inline_icon, named_region, paint_glow};

struct SplashPalette {
    bg_inner: Color32,
    bg_outer: Color32,
    text: Color32,
    ring: Color32,
    hi: Color32,
    lo: Color32,
    bar: Color32,
    comet: Color32,
}

fn splash_palette(id: ThemeId) -> SplashPalette {
    match id {
        ThemeId::Light => SplashPalette {
            bg_inner: rgb(0xe3f2f9),
            bg_outer: rgb(0xf6fafd),
            text: rgb(0x10202e),
            ring: rgb(0x0f8fa3),
            hi: rgb(0x19a9bd),
            lo: rgb(0x0b7f95),
            bar: rgb(0x138ea3),
            comet: rgb(0x0b7f95),
        },
        ThemeId::HighContrast => SplashPalette {
            bg_inner: Color32::BLACK,
            bg_outer: Color32::BLACK,
            text: Color32::WHITE,
            ring: Color32::WHITE,
            hi: Color32::WHITE,
            lo: Color32::WHITE,
            bar: Color32::WHITE,
            comet: rgb(0x9fe3ff),
        },
        _ => SplashPalette {
            bg_inner: rgb(0x0f2131),
            bg_outer: rgb(0x060e16),
            text: rgb(0xd6e4f0),
            ring: rgb(0x1fb0c4),
            hi: rgb(0x5fd7e6),
            lo: rgb(0x16a3b6),
            bar: rgb(0x4fd0e0),
            comet: rgb(0xe3f7ff),
        },
    }
}

/// Paint a smooth concentric radial gradient approximating CSS
/// `radial-gradient(circle at 50% 42%, bg_inner 0%, bg_outer 70%)`.
fn paint_radial_backdrop(
    painter: &egui::Painter,
    rect: Rect,
    inner: Color32,
    outer: Color32,
    alpha: f32,
) {
    painter.rect_filled(rect, CornerRadius::ZERO, outer.gamma_multiply(alpha));
    if inner == outer {
        return;
    }
    let center = pos2(rect.center().x, rect.top() + rect.height() * 0.42);
    let max_r = rect.width().hypot(rect.height()) * 0.55;
    const RINGS: usize = 48;
    for step in (0..RINGS).rev() {
        let frac = (step as f32 + 1.0) / (RINGS as f32);
        let col = blend(inner, outer, frac).gamma_multiply(alpha);
        painter.circle_filled(center, max_r * frac, col);
    }
}

/// Paint the packet-based 200x200 noXa mark (`logo-motion.js`) into `rect`.
#[allow(clippy::too_many_arguments)]
fn paint_logo_motion(
    ui: &Ui,
    rect: Rect,
    palette: &SplashPalette,
    choreography: LogoChoreography,
    t: f32,
    busy: bool,
    reduce_motion: bool,
    master_alpha: f32,
) {
    let painter = ui.painter();
    let packets = logo_geometry_cached();
    let scale = rect.width().min(rect.height()) / 200.0;
    let ox = rect.center().x - 100.0 * scale;
    let oy = rect.center().y - 100.0 * scale;
    let settle = choreography.settle_secs();
    let eval_t = if reduce_motion { settle + 10.0 } else { t };

    for pkt in packets {
        let (dx, dy, alpha) = if reduce_motion {
            (0.0, 0.0, 1.0)
        } else {
            let pl = place_logo_packet(pkt, choreography, eval_t);
            (pl.dx, pl.dy, pl.alpha)
        };
        let total_alpha = (alpha * master_alpha).clamp(0.0, 1.0);
        if total_alpha <= 0.005 {
            continue;
        }
        let base_col = match pkt.part {
            LogoPacketPart::Ring => palette.ring,
            LogoPacketPart::Bar => palette.bar,
            LogoPacketPart::X => {
                // Linear vertical gradient from y=40 (`hi`) to y=160 (`lo`)
                let gt = ((pkt.y - 40.0) / 120.0).clamp(0.0, 1.0);
                blend(palette.hi, palette.lo, gt)
            }
        };
        let col = base_col.gamma_multiply(total_alpha);
        let x = pkt.x + dx;
        let y = pkt.y + dy;
        if pkt.part == LogoPacketPart::Bar {
            let level = if busy && !reduce_motion && eval_t > settle {
                logo_bar_meter(pkt, eval_t)
            } else {
                1.0
            };
            let yy = 100.0 + (y - 100.0) * level;
            let side = pkt.size * scale;
            let center = pos2(ox + x * scale, oy + yy * scale);
            painter.rect_filled(
                Rect::from_center_size(center, Vec2::splat(side)),
                CornerRadius::ZERO,
                col,
            );
        } else {
            let center = pos2(ox + x * scale, oy + y * scale);
            painter.circle_filled(center, pkt.size * 0.5 * scale, col);
        }
    }

    // Orbiting comet for C04 `Trace` choreography
    if !reduce_motion
        && choreography == LogoChoreography::Trace
        && let Some((cx, cy)) = logo_comet_position(eval_t, busy)
    {
        let center = pos2(ox + cx * scale, oy + cy * scale);
        paint_glow(
            ui,
            center,
            6.0 * scale,
            14,
            palette.hi.gamma_multiply(master_alpha),
        );
        painter.circle_filled(
            center,
            6.0 * scale,
            palette.comet.gamma_multiply(master_alpha),
        );
    }
}

/// Intercept pointer/key dismissal for active Connect Splash / Post-Update Intro
/// BEFORE underlying workspace or login widgets process the event.
pub fn handle_fullscreen_overlay_dismiss_input(
    ctx: &egui::Context,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    reduce_motion: bool,
) {
    if state.update_transition_blocking {
        return;
    }
    let has_splash = state.connect_splash.is_some();
    let has_intro = state.update_intro.as_ref().is_some_and(|i| !i.leaving);
    if !has_splash && !has_intro {
        return;
    }

    let dismissed = ctx.input_mut(|i| {
        let hit = i.pointer.any_pressed()
            || i.events
                .iter()
                .any(|ev| matches!(ev, egui::Event::Key { pressed: true, .. }));
        if hit {
            // Strip key/pointer-press events so the dismissing gesture cannot accidentally
            // click a hidden button or type into an underlying input.
            i.events.retain(|ev| {
                !matches!(
                    ev,
                    egui::Event::Key { pressed: true, .. }
                        | egui::Event::Text(_)
                        | egui::Event::PointerButton { pressed: true, .. }
                )
            });
        }
        hit
    });
    if !dismissed {
        return;
    }

    if has_intro {
        if reduce_motion {
            state.update_intro = None;
            actions.push(UiAction::DismissUpdateIntro);
        } else if let Some(intro_mut) = state.update_intro.as_mut() {
            intro_mut.begin_leave();
        }
    }
    if has_splash {
        state.connect_splash = None;
    }
}

/// Render the C04 full-screen Connect Splash (`connect-splash.js` / `.css`).
pub fn render_connect_splash(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    anim: &AnimationClock,
) {
    let Some(splash) = state.connect_splash.as_ref() else {
        return;
    };

    let palette = splash_palette(theme.id);
    let reduce = anim.reduce_motion();
    let alpha = splash_opacity(splash, reduce);
    let screen = ctx.content_rect();

    egui::Area::new(Id::unique("noxa-connect-splash"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(false)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            paint_radial_backdrop(
                ui.painter(),
                screen,
                palette.bg_inner,
                palette.bg_outer,
                alpha,
            );

            named_region(
                ui,
                "connect-splash",
                Role::Status,
                "Connecting to server",
                |ui| {
                    let center = screen.center();
                    let logo_rect =
                        Rect::from_center_size(pos2(center.x, center.y - 42.0), vec2(200.0, 200.0));
                    paint_logo_motion(
                        ui,
                        logo_rect,
                        &palette,
                        LogoChoreography::Trace,
                        splash.elapsed_secs,
                        !splash.settled,
                        reduce,
                        alpha,
                    );

                    // Wrapped "Connecting to <host>" (17px semibold, max-width min(90vw, 560px))
                    let safe_host = sanitize_display_text(&splash.host);
                    let title = if splash.german {
                        format!("Verbinde mit {safe_host}")
                    } else {
                        format!("Connecting to {safe_host}")
                    };
                    let title_max_w = (screen.width() * 0.9).clamp(160.0, 560.0);
                    let title_col = palette.text.gamma_multiply(alpha);
                    let mut title_job = LayoutJob::single_section(
                        title,
                        egui::TextFormat::simple(theme.typography.semibold_font(17.0), title_col),
                    );
                    title_job.halign = egui::Align::Center;
                    title_job.wrap.max_width = title_max_w;
                    title_job.wrap.max_rows = 2;
                    title_job.wrap.break_anywhere = true;
                    let title_galley = ui.painter().layout_job(title_job);
                    let title_y = logo_rect.bottom() + 14.0;
                    // `LayoutJob` with `halign = Align::Center` already centers lines around
                    // galley-local x = 0, so anchor directly at `center.x`.
                    ui.painter()
                        .galley(pos2(center.x, title_y), title_galley.clone(), title_col);

                    // Wrapped rotating playful quip (14px, 68% alpha, 320ms CSS ease-out translateY(6px -> 0))
                    let quip = splash.current_quip();
                    let (quip_alpha, quip_dy) = if reduce {
                        (1.0, 0.0)
                    } else {
                        let t = (splash.quip_swap_elapsed / CONNECT_QUIP_SWAP_SECS).clamp(0.0, 1.0);
                        let eased = cubic_bezier_ease_out(f64::from(t));
                        (eased, 6.0 * (1.0 - eased))
                    };
                    let quip_max_w = (screen.width() * 0.9).clamp(160.0, 520.0);
                    let quip_col = palette.text.gamma_multiply(0.68 * alpha * quip_alpha);
                    let mut quip_job = LayoutJob::single_section(
                        quip.to_owned(),
                        egui::TextFormat::simple(theme.typography.body_font(14.0), quip_col),
                    );
                    quip_job.halign = egui::Align::Center;
                    quip_job.wrap.max_width = quip_max_w;
                    quip_job.wrap.max_rows = 2;
                    let quip_galley = ui.painter().layout_job(quip_job);
                    let quip_y = title_y + title_galley.size().y + 10.0 + quip_dy;
                    ui.painter()
                        .galley(pos2(center.x, quip_y), quip_galley.clone(), quip_col);

                    // Connection stage indicator (`CONN-019` / `START-009`)
                    let stage_text = if splash.settled {
                        if splash.german {
                            "Anmeldung abgeschlossen · Arbeitsbereich wird geladen…"
                        } else {
                            "Signed in · Loading workspace…"
                        }
                    } else if splash.elapsed_secs >= 0.8 {
                        if splash.german {
                            "Authentifizierung & verschlüsselte Sitzung werden vorbereitet…"
                        } else {
                            "Authenticating & preparing encrypted session…"
                        }
                    } else if splash.german {
                        "Server wird aufgelöst & TLS/QUIC-Verbindung wird aufgebaut…"
                    } else {
                        "Resolving server & establishing secure transport…"
                    };
                    let stage_col = palette.hi.gamma_multiply(0.75 * alpha);
                    let stage_galley = ui.painter().layout_no_wrap(
                        stage_text.to_owned(),
                        theme.typography.body_font(12.0),
                        stage_col,
                    );
                    let stage_y = quip_y + quip_galley.size().y + 16.0;
                    ui.painter().galley(
                        pos2(center.x - stage_galley.size().x * 0.5, stage_y),
                        stage_galley,
                        stage_col,
                    );
                },
            );
        });
}

fn splash_opacity(splash: &ConnectSplashState, reduce_motion: bool) -> f32 {
    if reduce_motion {
        return 1.0;
    }
    if splash.leaving {
        let p = (splash.leaving_elapsed_secs / CONNECT_SPLASH_OUT_SECS).clamp(0.0, 1.0);
        (1.0 - p * p).clamp(0.0, 1.0)
    } else {
        let p = (splash.elapsed_secs / CONNECT_SPLASH_IN_SECS).clamp(0.0, 1.0);
        (1.0 - (1.0 - p).powi(2)).clamp(0.0, 1.0)
    }
}

/// Render the C20 full-screen Post-Update Intro (`update-intro.js` / `connect-splash.css`).
pub fn render_update_intro(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    _actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let Some(intro) = state.update_intro.as_ref() else {
        return;
    };

    let palette = splash_palette(theme.id);
    let reduce = anim.reduce_motion();
    let alpha = intro_opacity(intro, reduce);
    let screen = ctx.content_rect();

    egui::Area::new(Id::unique("noxa-update-intro"))
        .order(egui::Order::Tooltip)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(false)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            paint_radial_backdrop(
                ui.painter(),
                screen,
                palette.bg_inner,
                palette.bg_outer,
                alpha,
            );

            named_region(ui, "update-intro", Role::Status, "noXa updated", |ui| {
                let stage_scale = if screen.width() <= 480.0 { 0.75 } else { 1.0 };
                let stage_w = 420.0 * stage_scale;
                let stage_h = 200.0 * stage_scale;
                let stage_min = pos2(
                    screen.center().x - stage_w * 0.5,
                    screen.center().y - stage_h * 0.5,
                );

                // Logo slide: 1300ms delay -> 700ms cubic-bezier(0.6, 0, 0.2, 1) -> translateX(-110px) scale(0.7)
                let slide_p = if reduce {
                    1.0
                } else {
                    let raw = ((intro.elapsed_secs - UPDATE_INTRO_SLIDE_DELAY_SECS)
                        / UPDATE_INTRO_SLIDE_DUR_SECS)
                        .clamp(0.0, 1.0);
                    cubic_bezier(0.6, 0.0, 0.2, 1.0, f64::from(raw))
                };
                let logo_scale = 1.0 - 0.3 * slide_p;
                let logo_center_x = stage_min.x + (210.0 - 110.0 * slide_p) * stage_scale;
                let logo_center_y = stage_min.y + 100.0 * stage_scale;
                let logo_side = 200.0 * logo_scale * stage_scale;
                let logo_rect = Rect::from_center_size(
                    pos2(logo_center_x, logo_center_y),
                    Vec2::splat(logo_side),
                );

                paint_logo_motion(
                    ui,
                    logo_rect,
                    &palette,
                    LogoChoreography::Converge,
                    intro.elapsed_secs,
                    false,
                    reduce,
                    alpha,
                );

                // Staggered Sora Bold 64px wordmark: n, o, X (accent), a
                let letters = ["n", "o", "X", "a"];
                let font = theme.typography.display_bold_font(64.0 * stage_scale);
                let mut cursor_x = stage_min.x + 190.0 * stage_scale;
                let word_center_y = stage_min.y + 100.0 * stage_scale;
                for (idx, glyph) in letters.into_iter().enumerate() {
                    let delay = UPDATE_INTRO_LETTER_DELAYS_SECS[idx];
                    let lp = if reduce {
                        1.0
                    } else {
                        let raw = ((intro.elapsed_secs - delay) / UPDATE_INTRO_LETTER_DUR_SECS)
                            .clamp(0.0, 1.0);
                        cubic_bezier(0.2, 0.8, 0.2, 1.0, f64::from(raw))
                    };
                    let col = if idx == 2 { palette.hi } else { palette.text };
                    let galley = ui.painter().layout_no_wrap(
                        glyph.to_owned(),
                        font.clone(),
                        col.gamma_multiply(alpha * lp),
                    );
                    let advance = galley.size().x + 1.0 * stage_scale;
                    if lp > 0.005 {
                        let dx = -14.0 * (1.0 - lp) * stage_scale;
                        let word_y = word_center_y - galley.size().y * 0.52;
                        ui.painter().galley(
                            pos2(cursor_x + dx, word_y),
                            galley,
                            col.gamma_multiply(alpha * lp),
                        );
                    }
                    cursor_x += advance;
                }
            });
        });
}

fn intro_opacity(intro: &UpdateIntroState, reduce_motion: bool) -> f32 {
    if reduce_motion {
        return 1.0;
    }
    if intro.leaving {
        let p = (intro.leaving_elapsed_secs / CONNECT_SPLASH_OUT_SECS).clamp(0.0, 1.0);
        (1.0 - p * p).clamp(0.0, 1.0)
    } else {
        let p = (intro.elapsed_secs / CONNECT_SPLASH_IN_SECS).clamp(0.0, 1.0);
        (1.0 - (1.0 - p).powi(2)).clamp(0.0, 1.0)
    }
}

/// Render the `"Completing update…"` transition blocker suppressing user interaction
/// during post-restart update handoff.
pub fn render_update_transition_blocker(
    ctx: &egui::Context,
    theme: &Theme,
    state: &UiState,
    anim: &AnimationClock,
) {
    if !state.update_transition_blocking {
        return;
    }
    let c = &theme.colors;
    let screen = ctx.content_rect();
    // Consume Escape / keyboard navigation while update transition completes.
    ctx.input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, Key::Escape);
    });
    egui::Area::new(Id::unique("noxa-update-transition-blocker"))
        .order(egui::Order::Tooltip)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            let _ = ui.allocate_rect(screen, Sense::click_and_drag());
            ui.painter()
                .rect_filled(screen, CornerRadius::ZERO, c.overlay_scrim);
            let card = Rect::from_center_size(screen.center(), vec2(320.0, 128.0));
            ui.painter().rect(
                card,
                CornerRadius::same(14),
                c.bg_raised,
                c.border_stroke(),
                StrokeKind::Inside,
            );
            named_region(
                ui,
                "update-transition-blocker",
                Role::Dialog,
                "Completing update",
                |ui| {
                    let spin_center = pos2(card.center().x, card.top() + 44.0);
                    let angle = call_link_spin_angle(anim.elapsed_secs(), anim.reduce_motion());
                    paint_spinning_ring(ui, spin_center, 14.0, 2.5, c.accent, angle);
                    ui.painter().text(
                        pos2(card.center().x, card.bottom() - 36.0),
                        Align2::CENTER_CENTER,
                        "Completing update…",
                        theme.typography.semibold_font(theme.typography.md),
                        c.text,
                    );
                },
            );
        });
}

/// Render `#channel-connection-overlay` (`connection-overlay.css`) centered over
/// `sidebar_rect` while the server connection is unavailable or reconnecting.
pub fn render_connection_overlay(
    ui: &mut Ui,
    theme: &Theme,
    overlay: &ConnectionOverlayState,
    rect: Rect,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let card_area = rect.shrink(8.0);
    if card_area.width() < 40.0 || card_area.height() < 40.0 {
        return;
    }

    ui.painter().rect(
        card_area,
        CornerRadius::same(8),
        c.bg_panel.gamma_multiply(0.94),
        c.border_stroke(),
        StrokeKind::Inside,
    );

    let inner = card_area.shrink(12.0);
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        ui.set_clip_rect(inner);
        ScrollArea::vertical()
            .id_salt("connection-overlay-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                named_region(
                    ui,
                    "channel-connection-overlay",
                    Role::Status,
                    "Connection status",
                    |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                            ui.add_space(((inner.height() - 170.0) * 0.35).max(4.0));

                            let (stage_idx, title, body, countdown, reason, show_stop) = match overlay {
                                ConnectionOverlayState::Checking => (
                                    0u8,
                                    "Checking connection…",
                                    Some("Verifying server reachability before reconnecting."),
                                    None,
                                    None,
                                    false,
                                ),
                                ConnectionOverlayState::Reconnecting {
                                    attempt,
                                    next_retry_secs,
                                } => {
                                    let cd = next_retry_secs.filter(|s| s.is_finite()).map(|s| {
                                        format!(
                                            "Retrying in {:.0}s (attempt {})",
                                            s.ceil().max(0.0),
                                            attempt.max(&1)
                                        )
                                    });
                                    (
                                        1u8,
                                        "Reconnecting…",
                                        Some("Trying to restore the server session automatically."),
                                        cd,
                                        None,
                                        true,
                                    )
                                }
                                ConnectionOverlayState::Disconnected { reason } => (
                                    2u8,
                                    "Server disconnected",
                                    Some("Loaded chat messages remain readable while offline."),
                                    None,
                                    reason.as_deref(),
                                    false,
                                ),
                            };

                            // Compact 3-stage connection progress strip (`Checking` -> `Reconnecting` -> `Offline`)
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                for (idx, label) in [(0u8, "Check"), (1u8, "Reconnect"), (2u8, "Offline")] {
                                    let active = idx == stage_idx;
                                    let tone_col = if active {
                                        match idx {
                                            0 => c.accent,
                                            1 => c.warn,
                                            _ => c.danger,
                                        }
                                    } else {
                                        c.text_faint
                                    };
                                    egui::Frame::NONE
                                        .fill(if active {
                                            tone_col.gamma_multiply(0.16)
                                        } else {
                                            Color32::TRANSPARENT
                                        })
                                        .stroke(Stroke::new(
                                            1.0,
                                            if active { tone_col } else { c.border },
                                        ))
                                        .corner_radius(CornerRadius::same(99))
                                        .inner_margin(egui::Margin::symmetric(7, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(label)
                                                    .size(theme.typography.xs)
                                                    .color(tone_col),
                                            );
                                        });
                                }
                            });
                            ui.add_space(8.0);

                            ui.label(
                                egui::RichText::new(title)
                                    .font(theme.typography.semibold_font(theme.typography.md))
                                    .color(c.text),
                            );
                            ui.add_space(6.0);
                            if let Some(desc) = body {
                                ui.label(
                                    egui::RichText::new(desc)
                                        .size(theme.typography.sm)
                                        .color(c.text_dim),
                                );
                            }
                            if let Some(cd) = countdown {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(cd)
                                        .font(theme.typography.mono_font(theme.typography.sm))
                                        .color(c.accent),
                                );
                            }
                            if let Some(reason_text) = reason.filter(|r| !r.trim().is_empty()) {
                                ui.add_space(6.0);
                                let classified =
                                    crate::views::login::classify_login_error(reason_text);
                                ui.label(
                                    egui::RichText::new(&classified.summary)
                                        .size(theme.typography.sm)
                                        .color(c.text),
                                );
                                if let Some(tech) = classified
                                    .technical_details
                                    .filter(|t| t != &classified.summary)
                                {
                                    ui.add_space(4.0);
                                    let exp_id = Id::unique("conn-overlay-tech-expanded");
                                    let expanded = ui
                                        .ctx()
                                        .data(|d| d.get_temp::<bool>(exp_id).unwrap_or(false));
                                    let toggle_lbl = if expanded {
                                        "Hide technical details"
                                    } else {
                                        "Technical details"
                                    };
                                    if button(ui, theme, toggle_lbl, ButtonVariant::Ghost).clicked()
                                    {
                                        ui.ctx().data_mut(|d| d.insert_temp(exp_id, !expanded));
                                    }
                                    if expanded {
                                        ui.label(
                                            egui::RichText::new(tech)
                                                .font(theme.typography.mono_font(theme.typography.xs))
                                                .color(c.text_faint),
                                        );
                                    }
                                }
                            }

                            ui.add_space(12.0);
                            ui.horizontal_wrapped(|ui| {
                                let checking = matches!(overlay, ConnectionOverlayState::Checking);
                                if crate::widgets::button_enabled(
                                    ui,
                                    theme,
                                    "Retry now",
                                    ButtonVariant::Secondary,
                                    !checking,
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::RetryTabConnection);
                                }
                                if button(
                                    ui,
                                    theme,
                                    "Connection settings",
                                    ButtonVariant::Secondary,
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::OpenTabConnectionSettings);
                                }
                                if show_stop
                                    && button(ui, theme, "Stop retrying", ButtonVariant::Secondary)
                                        .clicked()
                                {
                                    actions.push(UiAction::StopTabReconnect);
                                }
                            });
                        });
                    },
                );
            });
    });
}

/// Render the 3-step call connection status line (`call-connection.css` #141):
/// `connecting` (spinning 1.4s link icon) -> `connected` -> `media`.
pub fn render_call_connection_status(
    ui: &mut Ui,
    theme: &Theme,
    phase: CallConnectionPhase,
    media_direction: &str,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let color = match phase {
        CallConnectionPhase::Media => c.text,
        CallConnectionPhase::Connected | CallConnectionPhase::Connecting => c.text_dim,
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        match phase {
            CallConnectionPhase::Connecting => {
                let (rect, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                let angle = call_link_spin_angle(anim.elapsed_secs(), anim.reduce_motion());
                paint_spinning_ring(ui, rect.center(), 5.5, 1.6, c.accent, angle);
            }
            CallConnectionPhase::Connected => {
                inline_icon(ui, Icon::Signal, 13.0, c.warn);
            }
            CallConnectionPhase::Media => {
                inline_icon(ui, Icon::Signal, 13.0, c.online);
            }
        }
        let label = if phase == CallConnectionPhase::Media && !media_direction.trim().is_empty() {
            format!(
                "{} · {}",
                phase.label(),
                sanitize_display_text(media_direction)
            )
        } else {
            phase.label().to_owned()
        };
        ui.label(
            egui::RichText::new(label)
                .size(theme.typography.xs)
                .color(color),
        );
    });
}

/// Paint a crisp 270-degree spinning arc ring (`call-link-spin` & member key spinner).
pub fn paint_spinning_ring(
    ui: &Ui,
    center: Pos2,
    radius: f32,
    stroke_width: f32,
    color: Color32,
    angle_rad: f32,
) {
    let p = ui.painter();
    p.circle_stroke(
        center,
        radius,
        Stroke::new(stroke_width, color.gamma_multiply(0.22)),
    );
    const SEGMENTS: usize = 18;
    let arc_len = std::f32::consts::TAU * 0.72;
    let pts: Vec<Pos2> = (0..=SEGMENTS)
        .map(|i| {
            let a = angle_rad + (i as f32 / SEGMENTS as f32) * arc_len;
            pos2(center.x + a.cos() * radius, center.y + a.sin() * radius)
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new(stroke_width, color)));
}
