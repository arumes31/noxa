//! Preview cards, pictures and the inline video below channel messages, and the card that
//! appears while the pointer rests on a link.
//!
//! Every card has its final size before anything is loaded, so the message log never jumps.

use std::sync::Arc;
use std::time::Instant;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Galley, Rect, Response, Sense, Stroke, StrokeKind,
    Ui, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::model::{
    ChatMessageItem, LinkPreviews, PlayerArea, PreviewContent, PreviewEntry, PreviewKey,
    PreviewProvider, PreviewState, PreviewTarget, UiAction, VideoPlayer, is_youtube_id, link_host,
    message_previews, sanitize_display_text, sanitize_multiline_text,
};
use crate::theme::{Theme, rgb};
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button};

const CARD_GAP: f32 = 10.0;
/// Below this width the picture sits above the text.
const STACK_BELOW: f32 = 340.0;
const VIDEO_CARD_H: f32 = 140.0;
const POST_CARD_H: f32 = 164.0;
/// YouTube requires at least 200 × 200 for an embedded player.
const PLAYER_MIN_H: f32 = 200.0;
const PLAYER_BAR_H: f32 = 40.0;
const IMAGE_MAX: egui::Vec2 = vec2(320.0, 200.0);

/// What link widgets of one channel message need to load previews. Private messages have
/// none, so nothing about them can reach the server.
pub(super) struct LinkContext<'a> {
    pub tab_id: &'a str,
    pub message_id: u64,
    pub previews: &'a mut LinkPreviews,
}

impl LinkContext<'_> {
    fn load(&mut self, key: &PreviewKey, actions: &mut Vec<UiAction>) {
        if !self.previews.begin_load(key) {
            return;
        }
        actions.push(UiAction::LoadLinkPreview {
            tab_id: self.tab_id.to_owned(),
            message_id: self.message_id,
            key: key.clone(),
        });
    }

    fn load_if_needed(&mut self, ui: &Ui, key: &PreviewKey, actions: &mut Vec<UiAction>) {
        let now = Instant::now();
        if self.previews.needs_load(key, now) {
            self.load(key, actions);
        } else if let Some(entry) = self.previews.entries.get(key)
            && entry.state == PreviewState::Failed
            && let Some(at) = entry.expires
        {
            // Only failures are tried again; anything else would repaint for ever.
            ui.ctx()
                .request_repaint_after(at.saturating_duration_since(now));
        }
    }

    fn content(&self, key: &PreviewKey) -> Option<&PreviewContent> {
        match &self.previews.entries.get(key)?.state {
            PreviewState::Ready(content) => Some(content),
            _ => None,
        }
    }
}

/// Space the cards of a channel message take before it was ever drawn.
pub(super) fn estimated_height(msg: &ChatMessageItem, available: f32) -> f32 {
    if msg.is_system || !msg.text.contains("://") {
        return 0.0;
    }
    message_previews(&sanitize_multiline_text(&msg.text))
        .iter()
        .map(|card| {
            CARD_GAP
                + match card.key.provider {
                    PreviewProvider::Image => 32.0,
                    PreviewProvider::XPost => POST_CARD_H,
                    _ => video_card_height(card_width(available)),
                }
        })
        .sum()
}

fn texture(ctx: &egui::Context, entry: Option<&mut PreviewEntry>) -> Option<egui::TextureHandle> {
    entry?.texture(ctx)
}

/// Texture coordinates that fill `rect` without distortion (`object-fit: cover`).
fn cover_uv(image: egui::Vec2, rect: Rect) -> Rect {
    let (ia, ra) = (
        image.x / image.y.max(1.0),
        rect.width() / rect.height().max(1.0),
    );
    let size = if ia > ra {
        vec2(ra / ia, 1.0)
    } else {
        vec2(1.0, ia / ra)
    };
    Rect::from_center_size(pos2(0.5, 0.5), size)
}

fn layout(
    ui: &Ui,
    text: &str,
    font: egui::FontId,
    color: Color32,
    width: f32,
    rows: usize,
) -> Arc<Galley> {
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, color, width);
    job.wrap.max_rows = rows;
    job.wrap.overflow_character = Some('…');
    ui.fonts_mut(|f| f.layout_job(job))
}

/// Cards and pictures below a channel message.
pub(super) fn render_message_previews(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    link: &mut LinkContext<'_>,
    actions: &mut Vec<UiAction>,
) {
    if !link.previews.enabled || !msg.text.contains("://") {
        return;
    }
    for card in message_previews(&sanitize_multiline_text(&msg.text)) {
        ui.add_space(CARD_GAP);
        match card.key.provider {
            PreviewProvider::Image => render_image(ui, theme, &card, link, actions),
            provider => {
                link.load_if_needed(ui, &card.key, actions);
                if provider == PreviewProvider::XPost {
                    render_post(ui, theme, &card, link, actions);
                } else if link.previews.player.as_ref().is_some_and(|p| {
                    p.message_id == msg.id
                        && provider == PreviewProvider::YouTube
                        && p.video_id == card.key.resource
                }) {
                    render_player(ui, theme, &card, link, actions);
                } else {
                    render_video(ui, theme, &card, link, actions);
                }
            }
        }
    }
}

fn card_width(available: f32) -> f32 {
    (available * 0.8).clamp(available.min(260.0), 544.0)
}

/// Height of the picture above the text on narrow cards.
fn stacked_visual_height(width: f32) -> f32 {
    (width * 9.0 / 16.0).min(230.0)
}

fn video_card_height(width: f32) -> f32 {
    if width < STACK_BELOW {
        stacked_visual_height(width) + VIDEO_CARD_H
    } else {
        VIDEO_CARD_H
    }
}

fn paint_card(ui: &Ui, theme: &Theme, rect: Rect, active: bool, focused: bool) {
    let c = &theme.colors;
    let stroke = if active {
        Stroke::new(1.0, c.accent)
    } else {
        c.border_stroke()
    };
    let radius = CornerRadius::same(12);
    ui.painter()
        .rect_stroke(rect, radius, stroke, StrokeKind::Inside);
    if focused {
        ui.painter().rect_stroke(
            rect.expand(3.0),
            radius,
            Stroke::new(2.0, c.accent),
            StrokeKind::Outside,
        );
    }
}

/// A clickable part of a card with an accessible name.
fn hot_area(ui: &Ui, rect: Rect, id: (&str, u64, &PreviewKey), name: &str, role: Role) -> Response {
    let resp = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    resp.widget_info(|| WidgetInfo::labeled(role, true, name));
    resp
}

fn provider_color(provider: PreviewProvider) -> Color32 {
    rgb(match provider {
        PreviewProvider::YouTube => 0xff5262,
        PreviewProvider::Twitch => 0xb492ff,
        PreviewProvider::Vimeo => 0x5ac6ee,
        PreviewProvider::Dailymotion => 0x85a9ff,
        PreviewProvider::Whatnot => 0xffe04a,
        _ => 0x70b7f5,
    })
}

fn blocked_help(host: &str) -> String {
    let host = if host.is_empty() {
        "an external host"
    } else {
        host
    };
    format!(
        "noXa loads preview images only through the connected server. This image would have been fetched directly from {host}, so it was not loaded."
    )
}

/// Paints the picture side of a video card.
fn paint_visual(
    ui: &mut Ui,
    theme: &Theme,
    rect: Rect,
    rounding: CornerRadius,
    card: &PreviewTarget,
    link: &mut LinkContext<'_>,
) {
    let c = &theme.colors;
    let provider = card.key.provider;
    let blocked = link
        .content(&card.key)
        .filter(|content| content.image_blocked)
        .map(|content| content.blocked_host.clone());
    match texture(ui.ctx(), link.previews.entries.get_mut(&card.key)) {
        Some(texture) => {
            ui.painter().add(
                egui::epaint::RectShape::filled(rect, rounding, Color32::WHITE)
                    .with_texture(texture.id(), cover_uv(texture.resolution_vec2(), rect)),
            );
        }
        None => {
            let fill = if provider.is_portal() {
                c.bg_hover
            } else {
                rgb(0x02_0405)
            };
            ui.painter().rect_filled(rect, rounding, fill);
            if provider.is_portal() && blocked.is_none() {
                ui.painter().text(
                    rect.center() - vec2(0.0, 34.0),
                    Align2::CENTER_CENTER,
                    provider.label(),
                    theme.typography.semibold_font(14.0),
                    provider_color(provider),
                );
            }
        }
    }
    if let Some(host) = blocked {
        let pill = Rect::from_center_size(
            rect.center() - vec2(0.0, 36.0),
            vec2(rect.width() - 16.0, 24.0),
        );
        let mut pill_ui = ui.new_child(egui::UiBuilder::new().max_rect(pill).layout(
            egui::Layout::centered_and_justified(egui::Direction::TopDown),
        ));
        badge_pill(&mut pill_ui, theme, "Preview blocked", BadgeTone::Warn)
            .on_hover_text(blocked_help(&host));
    }
}

fn paint_play(ui: &Ui, rect: Rect, hot: bool) {
    let center = rect.center();
    let fill = Color32::from_black_alpha(if hot { 230 } else { 170 });
    ui.painter().circle(
        center,
        18.0,
        fill,
        Stroke::new(1.0, Color32::from_white_alpha(160)),
    );
    ui.painter().add(egui::Shape::convex_polygon(
        vec![
            center + vec2(-5.0, -8.0),
            center + vec2(8.0, 0.0),
            center + vec2(-5.0, 8.0),
        ],
        Color32::WHITE,
        Stroke::NONE,
    ));
}

/// YouTube and video-portal card. For YouTube the picture plays the video in place;
/// everything else opens the browser.
fn render_video(
    ui: &mut Ui,
    theme: &Theme,
    card: &PreviewTarget,
    link: &mut LinkContext<'_>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let provider = card.key.provider;
    let name = provider.label();
    let youtube = provider == PreviewProvider::YouTube;
    let width = card_width(ui.available_width());
    let stacked = width < STACK_BELOW;
    let (rect, _) = ui.allocate_exact_size(vec2(width, video_card_height(width)), Sense::hover());
    let (visual, info, rounding) = if stacked {
        let (a, b) = rect.split_top_bottom_at_y(rect.top() + stacked_visual_height(width));
        let rounding = CornerRadius {
            nw: 12,
            ne: 12,
            ..CornerRadius::ZERO
        };
        (a, b, rounding)
    } else {
        let (a, b) = rect.split_left_right_at_fraction(0.42);
        let rounding = CornerRadius {
            nw: 12,
            sw: 12,
            ..CornerRadius::ZERO
        };
        (a, b, rounding)
    };

    let content = link.content(&card.key).cloned();
    let failed = link
        .previews
        .entries
        .get(&card.key)
        .is_some_and(|e| e.state == PreviewState::Failed);
    let content = content.unwrap_or_default();
    let title = if content.title.is_empty() {
        format!("{name} video")
    } else {
        content.title.clone()
    };
    let subtitle = if !content.author.is_empty() {
        content.author.clone()
    } else if !content.text.is_empty() {
        content.text.clone()
    } else if failed && !youtube {
        format!("Preview unavailable. Open on {name}.")
    } else {
        format!("Watch on {name}")
    };

    let id = |part| (part, link.message_id, &card.key);
    let open_name = format!("Watch {title} on {name}");
    let (open, play) = if youtube {
        (
            hot_area(ui, info, id("preview-open"), &open_name, Role::Link),
            Some(hot_area(
                ui,
                visual,
                id("preview-play"),
                &format!("Play {title}"),
                Role::Button,
            )),
        )
    } else {
        (
            hot_area(ui, rect, id("preview-open"), &open_name, Role::Link),
            None,
        )
    };

    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(12), c.bg_panel);
        paint_visual(ui, theme, visual, rounding, card, link);
        let play_hot = play
            .as_ref()
            .unwrap_or(&open)
            .clone()
            .union(open.clone())
            .hovered();
        paint_play(ui, visual, play_hot);

        let text = info.shrink(12.0);
        let small = theme.typography.body_font(11.0);
        let mut y = text.top();
        let mut line = |galley: Arc<Galley>, gap: f32| {
            let h = galley.size().y;
            ui.painter()
                .galley(pos2(text.left(), y), galley, Color32::PLACEHOLDER);
            y += h + gap;
        };
        let w = text.width();
        line(
            layout(
                ui,
                &format!("▶ {name}"),
                small.clone(),
                provider_color(provider),
                w,
                1,
            ),
            5.0,
        );
        line(
            layout(
                ui,
                &title,
                theme.typography.semibold_font(14.0),
                c.text,
                w,
                2,
            ),
            4.0,
        );
        let subtitle_rows = if content.broadcast.is_empty() { 2 } else { 1 };
        line(
            layout(
                ui,
                &subtitle,
                theme.typography.body_font(12.0),
                c.text_dim,
                w,
                subtitle_rows,
            ),
            3.0,
        );
        if !content.broadcast.is_empty() {
            let color = if content.live { c.danger } else { c.text_dim };
            line(
                layout(ui, &content.broadcast, small.clone(), color, w, 1),
                3.0,
            );
        }
        let domain = if youtube {
            "youtube.com · Open in browser".to_owned()
        } else {
            link_host(&card.url)
        };
        let domain = layout(ui, &domain, small, c.text_faint, w, 1);
        ui.painter().galley(
            pos2(text.left(), text.bottom() - domain.size().y),
            domain,
            Color32::PLACEHOLDER,
        );
        let focused = open.has_focus() || play.as_ref().is_some_and(Response::has_focus);
        paint_card(
            ui,
            theme,
            rect,
            play_hot || focused,
            open.has_focus() && !youtube,
        );
        for part in [Some(&open), play.as_ref()].into_iter().flatten() {
            if youtube && part.has_focus() {
                ui.painter().rect_stroke(
                    part.rect.shrink(3.0),
                    CornerRadius::same(9),
                    Stroke::new(2.0, c.accent),
                    StrokeKind::Inside,
                );
            }
        }
    }
    if open.clicked() {
        actions.push(UiAction::OpenLinkUrl(card.url.clone()));
    }
    if play.is_some_and(|p| p.clicked()) && is_youtube_id(&card.key.resource) {
        // Replaces a video that is already playing: there is only ever one.
        link.previews.player = Some(VideoPlayer {
            message_id: link.message_id,
            video_id: card.key.resource.clone(),
            url: card.url.clone(),
        });
        ui.ctx().request_repaint();
    }
}

/// The place of the running video with its controls. The host puts the video window here.
fn render_player(
    ui: &mut Ui,
    theme: &Theme,
    card: &PreviewTarget,
    link: &mut LinkContext<'_>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let width = ui.available_width().min(640.0);
    let video_h = (width * 9.0 / 16.0).max(PLAYER_MIN_H);
    let (rect, _) = ui.allocate_exact_size(vec2(width, video_h + PLAYER_BAR_H), Sense::hover());
    let (video, bar) = rect.split_top_bottom_at_y(rect.top() + video_h);
    ui.painter()
        .rect_filled(rect, CornerRadius::same(12), c.bg_panel);
    ui.painter().rect_filled(video, 0, Color32::BLACK);
    ui.painter().text(
        video.center(),
        Align2::CENTER_CENTER,
        "Video player",
        theme.typography.body_font(13.0),
        c.text_faint,
    );
    link.previews.player_area = Some(PlayerArea {
        rect: video,
        clip: video.intersect(ui.clip_rect()),
        layer: ui.layer_id(),
    });

    let title = link
        .content(&card.key)
        .map(|content| content.title.clone())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "YouTube video".to_owned());
    let mut bar_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("player-bar", link.message_id))
            .max_rect(bar.shrink2(vec2(10.0, 4.0)))
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    if button(&mut bar_ui, theme, "Stop video", ButtonVariant::Secondary).clicked() {
        link.previews.player = None;
        link.previews.player_area = None;
    }
    if button(&mut bar_ui, theme, "Open in browser", ButtonVariant::Ghost).clicked() {
        link.previews.player = None;
        link.previews.player_area = None;
        actions.push(UiAction::OpenLinkUrl(card.url.clone()));
    }
    bar_ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.add(
            egui::Label::new(
                egui::RichText::new(title)
                    .font(theme.typography.semibold_font(13.0))
                    .color(c.text),
            )
            .truncate(),
        );
    });
    paint_card(ui, theme, rect, false, false);
}

/// X post card (`.x-post-preview`).
fn render_post(
    ui: &mut Ui,
    theme: &Theme,
    card: &PreviewTarget,
    link: &mut LinkContext<'_>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let (rect, _) = ui.allocate_exact_size(
        vec2(card_width(ui.available_width()), POST_CARD_H),
        Sense::hover(),
    );
    let loading = link
        .previews
        .entries
        .get(&card.key)
        .is_some_and(|e| e.state == PreviewState::Loading);
    let content = link.content(&card.key).cloned().unwrap_or_default();
    let author = if content.author.is_empty() {
        "X post".to_owned()
    } else {
        content.author
    };
    let text = if !content.text.is_empty() {
        content.text
    } else if loading {
        "Loading post…".to_owned()
    } else {
        "Preview unavailable. Open this post on X.".to_owned()
    };
    let resp = hot_area(
        ui,
        rect,
        ("preview-open", link.message_id, &card.key),
        &format!("Open post on X: {author}"),
        Role::Link,
    );
    let mut elided = false;
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(12), c.bg_panel);
        let inner = rect.shrink(14.0);
        ui.painter().text(
            inner.left_top(),
            Align2::LEFT_TOP,
            "X",
            theme.typography.display_bold_font(21.0),
            c.text,
        );
        let (x, w) = (inner.left() + 28.0, inner.width() - 28.0);
        let author = layout(ui, &author, theme.typography.bold_font(14.0), c.text, w, 1);
        let top = inner.top() + author.size().y + 8.0;
        ui.painter()
            .galley(pos2(x, inner.top()), author, Color32::PLACEHOLDER);
        let domain = layout(
            ui,
            "Open post on X",
            theme.typography.body_font(11.0),
            c.text_faint,
            w,
            1,
        );
        let bottom = inner.bottom() - domain.size().y;
        ui.painter()
            .galley(pos2(x, bottom), domain, Color32::PLACEHOLDER);
        let font = theme.typography.body_font(theme.typography.body);
        let row_h = ui.fonts_mut(|f| f.row_height(&font)).max(1.0);
        let rows = (((bottom - 6.0 - top) / row_h).floor() as usize).max(1);
        let body = layout(ui, &text, font, c.text, w, rows);
        elided = body.elided;
        ui.painter()
            .galley(pos2(x, top), body, Color32::PLACEHOLDER);
        paint_card(ui, theme, rect, resp.hovered(), resp.has_focus());
    }
    if resp.clicked() {
        actions.push(UiAction::OpenLinkUrl(card.url.clone()));
    }
    if elided {
        resp.on_hover_text(text);
    }
}

/// A picture linked in a message. It is fetched by the server, and only after a click.
fn render_image(
    ui: &mut Ui,
    theme: &Theme,
    card: &PreviewTarget,
    link: &mut LinkContext<'_>,
    actions: &mut Vec<UiAction>,
) {
    let alt = sanitize_display_text(&card.alt);
    let name = if alt.is_empty() {
        "image".to_owned()
    } else {
        alt.chars().take(60).collect()
    };
    if let Some(texture) = texture(ui.ctx(), link.previews.entries.get_mut(&card.key)) {
        let size = texture.resolution_vec2();
        let scale = (IMAGE_MAX.x.min(ui.available_width()) / size.x)
            .min(IMAGE_MAX.y / size.y)
            .min(1.0);
        let (rect, resp) = ui.allocate_exact_size(size * scale, Sense::click());
        resp.widget_info(|| {
            WidgetInfo::labeled(Role::Button, true, format!("Show {name} full size"))
        });
        ui.painter().add(
            egui::epaint::RectShape::filled(rect, CornerRadius::same(8), Color32::WHITE)
                .with_texture(texture.id(), cover_uv(size, rect)),
        );
        if resp.has_focus() {
            paint_card(ui, theme, rect, true, true);
        }
        if resp.on_hover_cursor(CursorIcon::ZoomIn).clicked() {
            link.previews.lightbox = Some(card.key.clone());
        }
        return;
    }
    let state = link.previews.entries.get(&card.key).map(|e| &e.state);
    if let Some(PreviewState::Ready(content)) = state
        && content.image_blocked
    {
        badge_pill(ui, theme, "Preview blocked", BadgeTone::Warn)
            .on_hover_text(blocked_help(&content.blocked_host));
        return;
    }
    let (label, enabled) = match state {
        Some(PreviewState::Loading) => (format!("Loading {name}…"), false),
        Some(_) => (format!("Could not load {name}. Try again"), true),
        None => (format!("Load {name}"), true),
    };
    let clicked =
        crate::widgets::button_enabled(ui, theme, &label, ButtonVariant::Secondary, enabled)
            .clicked();
    if clicked {
        link.load(&card.key, actions);
    }
}

/// Contents of the card shown while the pointer rests on a link (`chat-ui-link-cards.js`).
/// The last line is always the real target.
pub(super) fn link_hover_card(
    ui: &mut Ui,
    theme: &Theme,
    url: &str,
    link: &mut LinkContext<'_>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let key = PreviewKey {
        provider: PreviewProvider::Web,
        resource: url.to_owned(),
    };
    link.load_if_needed(ui, &key, actions);
    ui.set_max_width(280.0);
    let content = link.content(&key).cloned().unwrap_or_default();
    if let Some(texture) = texture(ui.ctx(), link.previews.entries.get_mut(&key)) {
        let size = texture.resolution_vec2();
        let h = (264.0 * size.y / size.x.max(1.0)).min(130.0);
        let (rect, _) = ui.allocate_exact_size(vec2(264.0, h), Sense::hover());
        ui.painter().add(
            egui::epaint::RectShape::filled(rect, CornerRadius::same(6), Color32::WHITE)
                .with_texture(texture.id(), cover_uv(size, rect)),
        );
    } else if content.image_blocked {
        badge_pill(ui, theme, "Preview blocked", BadgeTone::Warn);
        ui.label(
            egui::RichText::new(blocked_help(&content.blocked_host))
                .size(11.0)
                .color(c.text_faint),
        );
    }
    let title = if content.title.is_empty() {
        link_host(url)
    } else {
        content.title
    };
    let mut text = |text: &str, font, color, rows| {
        let galley = layout(ui, text, font, color, 264.0, rows);
        ui.add(egui::Label::new(galley));
    };
    text(&title, theme.typography.semibold_font(13.0), c.text, 3);
    if !content.text.is_empty() {
        text(
            &content.text,
            theme.typography.body_font(11.0),
            c.text_dim,
            3,
        );
    }
    let target = super::rich_text::link_target_text(url);
    text(&target, theme.typography.body_font(11.0), c.text_faint, 4);
}
