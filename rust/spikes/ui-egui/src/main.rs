//! noXa UI spike: the reference chat screen in egui/eframe.
//! Task and data: ../reference/README.md, tokens.md, icons.md, chat-data.json.
//!
//! Flags: --messages N (30 or 10000), --screenshot FILE.png, --scale F, --selftest.

mod selftest;

use std::sync::Arc;

use eframe::egui::{
    self, accesskit::Role, pos2, text::LayoutJob, vec2, Align, Align2, Color32, CornerRadius,
    FontData, FontDefinitions, FontFamily, FontId, Galley, Id, Key, Label, Margin, Pos2, Rect,
    Response, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, TextFormat, TextureHandle, Ui,
    UiBuilder, Vec2, ViewportCommand, WidgetInfo,
};
use serde::Deserialize;
use serde_json::Value;

// ---- colours (tokens.md, section 1) ----
const fn c(h: u32) -> Color32 {
    Color32::from_rgb((h >> 16) as u8, (h >> 8) as u8, h as u8)
}
const BG: Color32 = c(0x03070a);
const BG_RAISED: Color32 = c(0x070d12);
const BG_PANEL: Color32 = c(0x0c141c);
const BG_HOVER: Color32 = c(0x13222c);
const BORDER: Color32 = c(0x20313e);
const TEXT: Color32 = c(0xedf4f8);
const DIM: Color32 = c(0xb5c4d1);
const FAINT: Color32 = c(0x8a9dad);
const ACCENT: Color32 = c(0x34d9ef);
const ACCENT_DIM: Color32 = c(0x0b2833);
const WARN: Color32 = c(0xf2c078);
const DANGER: Color32 = c(0xff8294);
const ONLINE: Color32 = c(0x58d68d);
const LINE: Stroke = Stroke {
    width: 1.0,
    color: BORDER,
};

// ---- data (chat-data.json) ----
#[derive(Deserialize)]
struct Data {
    #[serde(rename = "self")]
    me: Me,
    open_channel_id: u32,
    ui_text: Value,
    connection: Value,
    channels: Vec<Channel>,
    members: Vec<Member>,
    messages: Vec<Msg>,
}
#[derive(Deserialize)]
struct Me {
    unique_id: String,
}
#[derive(Deserialize)]
struct Channel {
    id: u32,
    name: String,
    kind: String,
}
#[derive(Deserialize)]
struct Member {
    unique_id: String,
    name: String,
    voice_channel_id: u32,
    status: String,
    voice: String,
    avatar: Avatar,
}
#[derive(Deserialize)]
struct Avatar {
    text: String,
    colour: String,
}
#[derive(Deserialize, Clone)]
struct Msg {
    id: u64,
    author: String,
    sent_at: String,
    text: String,
    reactions: Option<serde_json::Map<String, Value>>,
    reply_to_id: Option<u64>,
    link_preview: Option<LinkPreview>,
}
#[derive(Deserialize, Clone)]
struct LinkPreview {
    provider_label: String,
    title: String,
    description: String,
    site: String,
}

/// The scaling rule from chat-data.json: N messages from the 30 base messages.
fn scale(base: &[Msg], n: usize) -> Vec<Msg> {
    (0..n)
        .map(|i| {
            let cycle = (i / base.len()) as i64;
            let mut m = base[i % base.len()].clone();
            m.id = i as u64 + 1;
            let t = chrono::DateTime::parse_from_rfc3339(&m.sent_at).expect("sent_at")
                + chrono::Duration::seconds(cycle * 3600);
            m.sent_at = t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
            m.reply_to_id = m.reply_to_id.map(|r| r + cycle as u64 * base.len() as u64);
            m
        })
        .collect()
}

// ---- small drawing helpers ----
fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(w, h))
}

/// Outfit at a size and weight. The weight is a variable font axis.
fn tf(size: f32, wght: f32, color: Color32) -> TextFormat {
    TextFormat {
        font_id: FontId::proportional(size),
        color,
        coords: egui::epaint::text::VariationCoords::new([(b"wght", wght)]),
        ..Default::default()
    }
}

/// Text symbols (arrows, box drawing) that Outfit does not have: Segoe UI Symbol.
fn symbol(size: f32, color: Color32) -> TextFormat {
    TextFormat {
        font_id: FontId::new(size, FontFamily::Name("symbols".into())),
        ..tf(size, 400.0, color)
    }
}

fn galley(ui: &Ui, text: &str, f: TextFormat) -> Arc<Galley> {
    ui.painter()
        .layout_job(LayoutJob::single_section(text.to_owned(), f))
}

/// A real Label widget (in the accessibility tree), aligned inside `rect`.
fn label(ui: &mut Ui, rect: Rect, align: Align2, text: &str, f: TextFormat) -> Rect {
    let g = galley(ui, text, f);
    let at = align.align_size_within_rect(g.size(), rect);
    ui.place(at, Label::new(g).selectable(false));
    at
}

/// Text that is only painted (letters on avatars, text inside buttons).
fn paint_text(ui: &Ui, rect: Rect, align: Align2, text: &str, f: TextFormat) -> Rect {
    let g = galley(ui, text, f);
    let at = align.align_size_within_rect(g.size(), rect);
    ui.painter().galley(at.min, g, TEXT);
    at
}

/// A clickable area that a screen reader sees as a button called `name`.
fn button(ui: &mut Ui, rect: Rect, name: &str) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with(name), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    resp
}

/// An app icon, ../reference/icons/<name>.svg, with its top left corner at `at`.
/// The SVG is rasterised at the exact pixel size; `color` tints the white strokes.
fn icon(ui: &Ui, name: &str, at: Pos2, size: f32, color: Color32) {
    egui::Image::new(format!("bytes://{name}.svg"))
        .tint(color)
        .paint_at(ui, Rect::from_min_size(at, Vec2::splat(size)));
}

/// Icon-only button: icon in the middle, button role, hover tooltip with its name.
/// The icon gets the hover colour while the pointer is over the button.
fn icon_button(
    ui: &mut Ui,
    rect: Rect,
    name: &str,
    svg: &str,
    size: f32,
    color: Color32,
    hover: Color32,
) -> Response {
    let resp = button(ui, rect, name).on_hover_text(name);
    let at = rect.center() - Vec2::splat(size / 2.0);
    icon(
        ui,
        svg,
        at,
        size,
        if resp.hovered() { hover } else { color },
    );
    resp
}

fn card(ui: &Ui, rect: Rect, radius: u8, fill: Color32, border: Color32) {
    ui.painter().rect(
        rect,
        radius,
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
}

fn avatar(ui: &Ui, center: Pos2, radius: f32, fill: Color32, letter: &str, f: TextFormat) {
    ui.painter().circle_filled(center, radius, fill);
    paint_text(
        ui,
        Rect::from_center_size(center, Vec2::ZERO),
        Align2::CENTER_CENTER,
        letter,
        f,
    );
}

/// A soft glow (CSS box-shadow with blur) around a round dot.
fn glow(ui: &Ui, center: Pos2, radius: f32, blur: u8, color: Color32) {
    let shadow = egui::epaint::Shadow {
        offset: [0, 0],
        blur,
        spread: 0,
        color,
    };
    ui.painter().add(shadow.as_shape(
        Rect::from_center_size(center, Vec2::splat(radius * 2.0)),
        radius as u8,
    ));
}

/// A named region for screen readers (navigation, list, list item ...).
fn region<R>(
    ui: &mut Ui,
    salt: impl egui::AsIdSalt,
    role: Role,
    name: &str,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let b = UiBuilder::new()
        .id_salt(salt)
        .max_rect(ui.max_rect())
        .accessibility_role(role)
        .accessibility_label(name);
    ui.scope_builder(b, add).inner
}

// ---- the app ----
struct App {
    d: Data,
    msgs: Vec<Msg>,
    /// offs[i] = top of row i inside the list; offs[len] = end of the last row.
    offs: Vec<f32>,
    draft: String,
    open_channel: u32,
    jump_to_end: bool,
    thumb: TextureHandle,
    logo: TextureHandle,
    screenshot: Option<String>,
    frame: u64,
    /// (11) the speaking animation of one member; toggled with the S key
    speaking: bool,
    reduce_motion: bool,
    /// Some(p): hold the animation at phase p (0..1), for the evidence screenshots
    phase: Option<f32>,
    frames: &'static std::sync::atomic::AtomicU64,
    // read back by the self test
    st: Option<selftest::State>,
    log_rect: Rect,
    scroll: (f32, f32), // offset, largest offset
    hovered: Option<u64>,
    visible: Vec<(u64, Rect)>, // message id, rect of its text
}

const ROW_GAP: f32 = 2.0; // collapsed 2px margins between rows
const TEXT_LH: f32 = 23.1;

impl App {
    fn member(&self, uid: &str) -> &Member {
        self.d
            .members
            .iter()
            .find(|m| m.unique_id == uid)
            .expect("author is a member")
    }

    fn send(&mut self) {
        let text = self.draft.trim();
        if !text.is_empty() {
            self.msgs.push(Msg {
                id: self.msgs.len() as u64 + 1,
                author: self.d.me.unique_id.clone(),
                // The reference shows UTC times, so new messages use UTC too.
                sent_at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                text: text.to_owned(),
                reactions: None,
                reply_to_id: None,
                link_preview: None,
            });
            self.jump_to_end = true;
        }
        self.draft.clear();
    }

    /// Message text as one wrapped paragraph: reply chip, text, links in accent colour.
    fn text_job(&self, m: &Msg, width: f32) -> LayoutJob {
        let mut job = LayoutJob::default();
        job.wrap.max_width = width;
        let body = TextFormat {
            line_height: Some(TEXT_LH),
            ..tf(14.0, 400.0, TEXT)
        };
        let mut lead = 0.0;
        if let Some(to) = m.reply_to_id.and_then(|id| self.msgs.get(id as usize - 1)) {
            let chip = TextFormat {
                line_height: Some(TEXT_LH),
                background: BG_PANEL,
                background_margin: Margin {
                    left: 8,
                    right: 6,
                    top: 2,
                    bottom: 2,
                },
                background_corner_radius: CornerRadius::same(3),
                ..symbol(12.0, DIM)
            };
            job.append(
                &format!("\u{21aa} {}:", self.member(&to.author).name),
                0.0,
                chip,
            );
            lead = 6.0;
        }
        let mut rest = m.text.as_str();
        while let Some(start) = rest.find("https://").or_else(|| rest.find("http://")) {
            let end = rest[start..]
                .find(char::is_whitespace)
                .map_or(rest.len(), |e| start + e);
            job.append(&rest[..start], lead, body.clone());
            let link = TextFormat {
                color: ACCENT,
                underline: Stroke::new(1.0, ACCENT),
                ..body.clone()
            };
            job.append(&rest[start..end], 0.0, link);
            (rest, lead) = (&rest[end..], 0.0);
        }
        job.append(rest, lead, body);
        job
    }

    /// Row heights from tokens.md: 11 + 18 + 6 + lines * 23.1 + 11, plus card or reactions.
    fn ensure_heights(&mut self, ui: &Ui, text_width: f32) {
        for i in self.offs.len() - 1..self.msgs.len() {
            let m = &self.msgs[i];
            // shortcut: short texts are not laid out, their line count is the number of
            // line breaks. Lay out every message if the text column can get narrower
            // than about 60 characters.
            let lines = if m.text.chars().count() < 60 && m.reply_to_id.is_none() {
                m.text.lines().count().max(1)
            } else {
                ui.painter()
                    .layout_job(self.text_job(m, text_width))
                    .rows
                    .len()
            };
            let mut h = 46.0 + lines as f32 * TEXT_LH;
            if m.link_preview.is_some() {
                h += 12.0 + 119.8 + 4.0;
            }
            if m.reactions.is_some() {
                h += 6.0 + 34.0;
            }
            self.offs.push(self.offs[i] + h + ROW_GAP);
        }
    }

    fn top_bar(&self, ui: &mut Ui, w: f32) {
        let p = ui.painter().clone();
        p.rect_filled(r(0.0, 0.0, w, 44.0), 0, BG_RAISED);
        p.hline(0.0..=w, 43.5, LINE);
        // (e) No OS title bar: the top bar moves the window. It is added first, so the
        // buttons added after it win the pointer.
        let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
        let bar = ui.interact(
            r(0.0, 0.0, w, 44.0),
            ui.scope_id().with("title-bar"),
            Sense::click_and_drag(),
        );
        if bar.double_clicked() {
            ui.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
        } else if bar.drag_started_by(egui::PointerButton::Primary) {
            ui.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        egui::Image::new(&self.logo).paint_at(ui, r(12.0, 10.5, 22.0, 22.0));
        label(
            ui,
            r(42.0, 12.5, 33.0, 18.0),
            Align2::LEFT_CENTER,
            "noXa",
            tf(14.0, 500.0, TEXT),
        );
        let t = &self.d.ui_text["top_bar"];
        let mut x = 94.8;
        for item in t["menu"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let g = galley(ui, item, tf(13.3, 400.0, DIM));
            let rect = r(x, 8.5, g.size().x + 20.4, 26.0);
            if button(ui, rect, item).hovered() {
                p.rect_filled(rect, 4, BG_HOVER);
            }
            p.galley(
                Align2::CENTER_CENTER
                    .align_size_within_rect(g.size(), rect)
                    .min,
                g,
                DIM,
            );
            x = rect.right() + 1.5;
        }
        p.vline(417.5, 0.0..=43.0, LINE);
        // server tab, its close button and "+"
        let tab = r(426.5, 6.5, 156.0, 31.0);
        let name = t["server_tab"].as_str().unwrap_or("");
        card(ui, tab, 7, BG_PANEL, ACCENT);
        p.circle_filled(pos2(440.5, 22.0), 3.5, ONLINE);
        paint_text(
            ui,
            tab.with_min_x(453.0),
            Align2::LEFT_CENTER,
            name,
            tf(13.0, 600.0, TEXT),
        );
        button(ui, tab.with_max_x(547.0), name);
        for (rect, name, text, size, color) in [
            (
                r(547.7, 7.5, 24.0, 28.0),
                "Disconnect and close",
                "\u{2715}",
                14.0,
                FAINT,
            ),
            (
                r(586.7, 5.5, 36.0, 32.0),
                "Connect to another server",
                "+",
                20.0,
                ACCENT,
            ),
        ] {
            let hov = button(ui, rect, name).on_hover_text(name).hovered();
            let f = if text == "+" {
                tf(size, 600.0, color)
            } else {
                symbol(size, if hov { TEXT } else { color })
            };
            paint_text(ui, rect, Align2::CENTER_CENTER, text, f);
        }
        // right end (tokens.md, section 8), anchored to the right edge
        let dx = w - 1280.0;
        let alpha = r(772.3 + dx, 11.5, 48.0, 20.0);
        p.rect_stroke(alpha, 10, LINE, StrokeKind::Inside);
        let f = TextFormat {
            extra_letter_spacing: 0.8,
            ..tf(9.0, 500.0, WARN)
        };
        label(
            ui,
            alpha,
            Align2::CENTER_CENTER,
            t["badge"].as_str().unwrap_or(""),
            f,
        );
        let search = r(829.3 + dx, 6.5, 202.7, 30.0);
        let text = t["search"].as_str().unwrap_or("");
        let hov = button(ui, search, text.trim_end_matches('\u{2026}')).hovered();
        card(ui, search, 8, BG_PANEL, if hov { ACCENT } else { BORDER });
        icon(ui, "search", pos2(839.3 + dx, 13.5), 16.0, DIM);
        paint_text(
            ui,
            search.with_min_x(863.3 + dx),
            Align2::LEFT_CENTER,
            text,
            tf(12.0, 500.0, DIM),
        );
        let cap = r(973.0 + dx, 12.5, 50.0, 18.0);
        card(ui, cap, 4, BG_HOVER, BORDER);
        let mono = |size, color| TextFormat {
            font_id: FontId::monospace(size),
            ..tf(size, 400.0, color)
        };
        paint_text(
            ui,
            cap,
            Align2::CENTER_CENTER,
            t["search_key"].as_str().unwrap_or(""),
            mono(10.5, DIM),
        );
        // latency button: 7px dot, 6px gap, text
        let latency = r(1041.0 + dx, 9.5, 63.0, 24.0);
        let ms = self.d.connection["latency_ms"].as_u64().unwrap_or(0);
        let (quality, dot) = match ms {
            0..100 => ("good", c(0x54dfac)),
            100..250 => ("fair", WARN),
            _ => ("poor", DANGER),
        };
        let tip = format!("Server round-trip latency {ms} ms, {quality}. Open server information.");
        if button(ui, latency, &tip).on_hover_text(&tip).hovered() {
            p.rect_filled(latency, 6, BG_HOVER);
        }
        let center = pos2(latency.min.x + 7.5, latency.center().y);
        if quality == "good" {
            glow(ui, center, 3.5, 8, dot.gamma_multiply(0.4));
        }
        p.circle_filled(center, 3.5, dot);
        paint_text(
            ui,
            latency.with_min_x(latency.min.x + 22.0),
            Align2::LEFT_CENTER,
            &format!("{ms} ms"),
            mono(12.0, DIM),
        );
        let bell = r(1113.0 + dx, 7.5, 28.0, 28.0);
        card(ui, bell, 4, BG_HOVER, BORDER);
        icon_button(ui, bell, "Notifications, 0 unread", "bell", 16.0, DIM, TEXT);
        // (e) minimize, maximize/restore, close
        let buttons = [
            (
                "Minimize",
                "window-minimise",
                ViewportCommand::Minimized(true),
            ),
            if maximized {
                (
                    "Restore",
                    "window-restore",
                    ViewportCommand::Maximized(false),
                )
            } else {
                (
                    "Maximize",
                    "window-maximise",
                    ViewportCommand::Maximized(true),
                )
            },
            ("Close", "window-close", ViewportCommand::Close),
        ];
        for (i, (name, svg, cmd)) in buttons.into_iter().enumerate() {
            let b = r(w - 126.0 + i as f32 * 42.0, 4.0, 42.0, 35.0);
            let resp = button(ui, b, name).on_hover_text(name);
            let close = name == "Close";
            if resp.hovered() {
                let down = resp.is_pointer_button_down_on();
                p.rect_filled(
                    b,
                    0,
                    if close {
                        c(0xc42b1c)
                    } else if down {
                        BORDER
                    } else {
                        BG_HOVER
                    },
                );
            }
            let color = if !resp.hovered() {
                DIM
            } else if close {
                Color32::WHITE
            } else {
                TEXT
            };
            icon(ui, svg, b.center() - vec2(6.0, 6.0), 12.0, color);
            if resp.clicked() {
                ui.send_viewport_cmd(cmd);
            }
        }
    }

    fn sidebar(&mut self, ui: &mut Ui, h: f32) {
        let p = ui.painter().clone();
        p.rect_filled(r(0.0, 44.0, 290.0, h - 44.0), 0, BG_RAISED);
        p.vline(289.5, 44.0..=h, LINE);
        let t = &self.d.ui_text;
        let s = |v: &Value| v.as_str().unwrap_or("").to_owned();
        // server header
        card(ui, r(14.0, 65.0, 34.0, 34.0), 8, BG_PANEL, BORDER);
        egui::Image::new(&self.logo).paint_at(ui, r(16.0, 67.0, 30.0, 30.0));
        label(
            ui,
            r(58.0, 58.5, 171.0, 25.0),
            Align2::LEFT_CENTER,
            &s(&t["sidebar_server_name"]),
            tf(15.4, 600.0, TEXT),
        );
        label(
            ui,
            r(58.0, 86.5, 171.0, 15.0),
            Align2::LEFT_CENTER,
            &s(&t["sidebar_server_summary"]),
            tf(12.0, 400.0, DIM),
        );
        icon_button(
            ui,
            r(241.0, 65.5, 32.0, 32.0),
            "Server menu",
            "chevron",
            16.0,
            DIM,
            TEXT,
        );
        p.hline(0.0..=289.0, 119.5, LINE);
        let heading = |ui: &mut Ui, y: f32, text: &str| {
            let f = TextFormat {
                extra_letter_spacing: 0.5,
                ..tf(11.0, 600.0, FAINT)
            };
            label(ui, r(14.0, y, 200.0, 14.0), Align2::LEFT_CENTER, text, f);
        };
        // Direct
        heading(ui, 134.0, "Direct");
        let row = r(8.0, 156.0, 273.0, 30.0);
        let hov = button(ui, row, "Messages").hovered();
        if hov {
            p.rect_filled(row, 6, BG_HOVER);
        }
        icon(ui, "messages", pos2(16.0, 163.0), 16.0, FAINT);
        paint_text(
            ui,
            row.with_min_x(40.0),
            Align2::LEFT_CENTER,
            &s(&t["sidebar_direct_row"]),
            tf(13.5, 500.0, if hov { TEXT } else { DIM }),
        );
        // Voice
        heading(ui, 212.0, "Voice");
        icon_button(
            ui,
            r(221.0, 207.0, 24.0, 24.0),
            "Find channels, groups or people",
            "search",
            14.0,
            FAINT,
            TEXT,
        );
        icon_button(
            ui,
            r(255.0, 207.0, 24.0, 24.0),
            "Create channel",
            "plus",
            14.0,
            FAINT,
            TEXT,
        );
        let mut y = 234.0;
        for ch in self.d.channels.iter().filter(|c| c.kind == "voice") {
            let mut inside: Vec<&Member> = self
                .d
                .members
                .iter()
                .filter(|m| m.voice_channel_id == ch.id)
                .collect();
            inside.sort_by(|a, b| a.name.cmp(&b.name));
            let row = r(8.0, y, 273.0, 30.0);
            if button(
                ui,
                row,
                &format!("Voice channel {}, {} members", ch.name, inside.len()),
            )
            .hovered()
            {
                p.rect_filled(row, 4, BG_HOVER);
            }
            icon(ui, "chevron", pos2(17.0, y + 9.0), 12.0, DIM);
            icon(ui, "speaker", pos2(36.0, y + 8.0), 14.0, FAINT);
            paint_text(
                ui,
                row.with_min_x(57.0),
                Align2::LEFT_CENTER,
                &ch.name,
                tf(14.0, 500.0, DIM),
            );
            paint_text(
                ui,
                row.with_max_x(273.0),
                Align2::RIGHT_CENTER,
                &inside.len().to_string(),
                tf(11.9, 400.0, DIM),
            );
            y += 34.0;
            p.vline(26.5, y..=y + inside.len() as f32 * 37.0 - 1.0, LINE);
            for (i, m) in inside.into_iter().enumerate() {
                let away = m.status == "away";
                let mut fill = Color32::from_hex(&m.avatar.colour).unwrap_or(FAINT);
                let speaking = self.speaking && i == 1; // the second member of the channel talks
                if speaking {
                    // speaking-avatar.css: filter brightness(1.12) saturate(1.04) to
                    // brightness(1.32) saturate(1.12), 1.1s ease-in-out infinite alternate.
                    // With "reduce motion" the CSS shows the static brightness(1.22) saturate(1.08).
                    let k = if self.reduce_motion {
                        0.5
                    } else {
                        ui.request_repaint(); // egui has no animation clock that does this for us
                        self.phase
                            .unwrap_or_else(|| alternate(ui.input(|i| i.time), 1.1))
                    };
                    fill = css_filter(fill, 1.12 + 0.20 * k, 1.04 + 0.08 * k);
                    // the ::after ring: outer glow, 1px ring, soft inner glow
                    glow(
                        ui,
                        pos2(53.0, y + 18.0),
                        13.0,
                        7,
                        ACCENT.gamma_multiply(0.6),
                    );
                }
                avatar(
                    ui,
                    pos2(53.0, y + 18.0),
                    13.0,
                    fill,
                    &m.avatar.text,
                    tf(10.0, 600.0, c(0x101820)),
                );
                if speaking {
                    p.circle_stroke(
                        pos2(53.0, y + 18.0),
                        11.0,
                        Stroke::new(3.0, ACCENT.gamma_multiply(0.18)),
                    );
                    p.circle_stroke(
                        pos2(53.0, y + 18.0),
                        12.5,
                        Stroke::new(1.0, ACCENT.lerp_to_gamma(Color32::WHITE, 0.15)),
                    );
                }
                p.circle_filled(pos2(63.0, y + 28.0), 5.0, BG_PANEL);
                p.circle_filled(pos2(63.0, y + 28.0), 3.0, if away { WARN } else { ONLINE });
                if away {
                    p.circle_filled(pos2(64.5, y + 26.5), 2.2, BG_PANEL); // the cut that makes a moon
                }
                let name = if speaking {
                    TEXT
                } else if away {
                    DIM.gamma_multiply(0.6)
                } else {
                    DIM
                };
                label(
                    ui,
                    r(80.0, y + 9.0, 123.0, 18.0),
                    Align2::LEFT_CENTER,
                    &m.name,
                    tf(14.0, 400.0, name),
                );
                // state marks, from the right: headphones, microphone, clock
                let mut x = 258.0;
                // headphonesOff has a red slash of its own, so its main colour is baked in
                // when the file is loaded and it is drawn without a tint.
                for (show, svg, tip, tint) in [
                    (
                        m.voice == "deafened",
                        "headphonesOff",
                        "Speakers and microphone muted",
                        Color32::WHITE,
                    ),
                    (m.voice != "idle", "micOff", "Microphone muted", DIM),
                ] {
                    if show {
                        icon(ui, svg, pos2(x, y + 10.0), 16.0, tint);
                        button(
                            ui,
                            r(x, y + 10.0, 16.0, 16.0),
                            &format!("{}: {tip}", m.name),
                        )
                        .on_hover_text(tip);
                        x -= 24.0;
                    }
                }
                if away {
                    paint_text(
                        ui,
                        r(x, y + 10.0, 16.0, 16.0),
                        Align2::CENTER_CENTER,
                        "\u{1f550}",
                        tf(11.0, 400.0, DIM),
                    );
                }
                y += 37.0;
            }
        }
        // Text
        heading(ui, 451.0, "Text");
        let mut y = 473.0;
        for i in 0..self.d.channels.len() {
            let ch = &self.d.channels[i];
            let (id, linked) = (ch.id, ch.kind == "voice"); // a voice channel has a linked chat
            let row = r(8.0, y, 273.0, 30.0);
            let selected = id == self.open_channel;
            let resp = ui.interact(
                row,
                ui.scope_id().with(("text-channel", id)),
                Sense::click(),
            );
            resp.widget_info(|| {
                WidgetInfo::selected(
                    Role::Tab,
                    true,
                    selected,
                    format!("Text channel {}", ch.name),
                )
            });
            if selected || resp.hovered() {
                p.rect_filled(row, 4, if selected { ACCENT_DIM } else { BG_HOVER });
            }
            icon(ui, "hash", pos2(16.0, y + 8.0), 14.0, FAINT);
            let col = if selected || resp.hovered() {
                TEXT
            } else {
                DIM
            };
            paint_text(
                ui,
                row.with_min_x(38.0),
                Align2::LEFT_CENTER,
                &ch.name,
                tf(13.5, 500.0, col),
            );
            if linked {
                icon(ui, "speaker", pos2(261.0, y + 9.0), 12.0, FAINT);
            }
            if resp.clicked() {
                self.open_channel = id;
            }
            y += 30.0;
        }
        // voice bar card, anchored to the bottom
        let top = h - 205.0;
        card(ui, r(10.0, top, 269.0, 195.0), 12, BG_PANEL, BORDER);
        let vb = &t["voice_bar"];
        avatar(
            ui,
            pos2(39.0, top + 29.0),
            16.0,
            c(0xbd905e),
            "D",
            tf(12.0, 700.0, Color32::WHITE),
        );
        label(
            ui,
            r(64.0, top + 13.0, 150.0, 32.0),
            Align2::LEFT_CENTER,
            &s(&vb["name"]),
            tf(14.6, 600.0, TEXT),
        );
        let mut job = LayoutJob::single_section(s(&vb["status_line"]), tf(11.0, 400.0, DIM));
        (
            job.wrap.max_width,
            job.wrap.max_rows,
            job.wrap.break_anywhere,
        ) = (186.0, 1, true);
        ui.place(
            r(23.0, top + 55.0, 186.0, 14.0),
            Label::new(job).selectable(false),
        );
        icon_button(
            ui,
            r(213.0, top + 50.0, 24.0, 24.0),
            "Server connected",
            "server",
            16.0,
            c(0x75d6a6),
            c(0x75d6a6),
        );
        icon_button(
            ui,
            r(242.0, top + 50.0, 24.0, 24.0),
            "Voice disconnected",
            "phoneOff",
            16.0,
            Color32::WHITE,
            Color32::WHITE,
        );
        label(
            ui,
            r(31.0, top + 86.0, 200.0, 14.0),
            Align2::LEFT_CENTER,
            &s(&vb["hint"]),
            tf(11.0, 500.0, TEXT),
        );
        let hold = r(23.0, top + 112.0, 243.0, 28.0);
        let name = s(&vb["button"]);
        let hov = button(ui, hold, &name).hovered();
        card(ui, hold, 4, if hov { BG_HOVER } else { BG_PANEL }, BORDER);
        paint_text(
            ui,
            hold,
            Align2::CENTER_CENTER,
            &name,
            tf(10.5, 500.0, TEXT),
        );
        for (x, w, name, svg, color) in [
            (23.0, 35.0, "Mute microphone", "mic", TEXT),
            (63.0, 51.0, "Deafen", "headphones", TEXT),
            (
                119.0,
                51.0,
                "Camera off, click to turn on",
                "cameraOff",
                TEXT.gamma_multiply(0.55),
            ),
            (175.0, 51.0, "Start sharing", "screen", TEXT),
            (231.0, 35.0, "More voice options", "settings", TEXT),
        ] {
            let b = r(x, top + 148.0, w, 34.0);
            card(ui, b, 4, BG_PANEL, BORDER);
            icon_button(ui, b, name, svg, 20.0, color, ACCENT);
        }
        paint_text(
            ui,
            r(256.0, top + 172.0, 8.0, 8.0),
            Align2::CENTER_CENTER,
            "\u{2304}",
            symbol(9.0, TEXT),
        );
    }

    fn center(&mut self, ui: &mut Ui, w: f32, h: f32) {
        let p = ui.painter().clone();
        let (x0, x1) = (290.0, w - 280.0);
        let t = self.d.ui_text.clone();
        let s = |k: &str| t[k].as_str().unwrap_or("").to_owned();
        // header
        label(
            ui,
            r(310.0, 58.5, 440.0, 25.0),
            Align2::LEFT_CENTER,
            &s("chat_header_title"),
            tf(19.6, 650.0, TEXT),
        );
        label(
            ui,
            r(310.0, 88.5, 440.0, 16.0),
            Align2::LEFT_CENTER,
            &s("chat_header_topic"),
            tf(13.0, 400.0, DIM),
        );
        label(
            ui,
            r(x1 - 300.0, 74.0, 113.0, 16.0),
            Align2::RIGHT_CENTER,
            &s("chat_header_right"),
            tf(12.0, 400.0, DIM),
        );
        icon_button(
            ui,
            r(x1 - 185.1, 65.5, 32.0, 32.0),
            "Search chat",
            "search",
            20.0,
            DIM,
            TEXT,
        );
        icon_button(
            ui,
            r(x1 - 151.1, 65.5, 32.0, 32.0),
            "More channel actions",
            "more",
            20.0,
            DIM,
            TEXT,
        );
        let inbox = r(x1 - 107.0, 66.0, 47.0, 32.0);
        card(ui, inbox, 4, BG_RAISED, BORDER);
        paint_text(
            ui,
            inbox,
            Align2::CENTER_CENTER,
            "Inbox",
            tf(12.0, 500.0, TEXT),
        );
        button(ui, inbox, "Inbox");
        let saved = r(x1 - 55.0, 66.0, 35.0, 32.0);
        card(ui, saved, 4, BG_RAISED, BORDER);
        icon_button(ui, saved, "Saved messages", "bookmark", 20.0, TEXT, ACCENT);
        p.hline(x0..=x1, 119.5, LINE);
        // Chat / Files tabs
        for (x, w, name, svg, selected) in [
            (308.0, 86.7, "Chat", "chat", true),
            (396.7, 84.0, "Files", "file", false),
        ] {
            let tab = r(x, 120.0, w, 43.0);
            let resp = ui.interact(tab, ui.scope_id().with(name), Sense::click());
            resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, name));
            let col = if selected {
                ACCENT
            } else if resp.hovered() {
                TEXT
            } else {
                DIM
            };
            icon(ui, svg, pos2(x + 14.0, 130.5), 20.0, col);
            paint_text(
                ui,
                tab.with_min_x(x + 42.0),
                Align2::LEFT_CENTER,
                name,
                tf(14.0, 500.0, col),
            );
            if selected {
                p.rect_filled(r(x, 161.0, w, 2.0), 0, ACCENT);
            }
        }
        icon_button(
            ui,
            r(x1 - 50.0, 125.5, 32.0, 32.0),
            "Open transfers",
            "transfer",
            20.0,
            DIM,
            TEXT,
        );
        p.hline(x0..=x1, 163.5, LINE);
        // conversation tab
        let conv = s("conversation_tab");
        let g = galley(ui, &conv, tf(12.0, 400.0, TEXT));
        let tab = r(312.5, 181.5, g.size().x + 38.0, 26.0);
        card(ui, tab, 7, BG_HOVER, ACCENT);
        p.galley(pos2(321.0, tab.center().y - g.size().y / 2.0), g, TEXT);
        button(ui, tab, &conv);
        let close = r(tab.right() - 21.0, 187.0, 13.0, 15.0);
        let hov = button(ui, close, "Close conversation")
            .on_hover_text("Close conversation")
            .hovered();
        paint_text(
            ui,
            close,
            Align2::CENTER_CENTER,
            "\u{2715}",
            symbol(11.0, if hov { TEXT } else { FAINT }),
        );
        let more = r(x1 - 43.0, 181.0, 29.0, 28.0);
        card(ui, more, 7, BG_PANEL, BORDER);
        icon_button(ui, more, "All chats", "chevron", 14.0, DIM, TEXT);
        // chat log and composer
        let log = Rect::from_min_max(pos2(x0, 218.0), pos2(x1, h - 85.6));
        self.chat_log(ui, log);
        self.composer(
            ui,
            Rect::from_min_max(pos2(x0 + 18.0, h - 73.6), pos2(x1 - 18.0, h - 18.0)),
            &s("composer_scope"),
            &s("composer_placeholder"),
        );
        // the "Room details" toggle on the edge to the right panel
        let toggle = r(x1 - 30.0, 406.0, 30.0, 32.0);
        p.rect_filled(
            toggle,
            CornerRadius {
                nw: 6,
                sw: 6,
                ne: 0,
                se: 0,
            },
            ACCENT_DIM,
        );
        icon_button(ui, toggle, "Room details", "users", 20.0, ACCENT, TEXT);
    }

    fn chat_log(&mut self, ui: &mut Ui, rect: Rect) {
        self.log_rect = rect;
        let row_w = rect.width() - 6.0 - 48.0; // scrollbar 6, padding 24 + 24
        self.ensure_heights(ui, row_w - 50.0);
        // 18.2, not 18: measured in the reference picture (last row ends 21.8px above the log end)
        let total = 18.0 + ROW_GAP + self.offs[self.msgs.len()] + 18.2;
        let builder = UiBuilder::new()
            .id_salt("chat-log")
            .max_rect(rect)
            .accessibility_role(Role::List)
            .accessibility_label("Messages");
        ui.scope_builder(builder, |ui| {
            // The 6px scrollbar from tokens.md, section 5.
            let scroll = &mut ui.spacing_mut().scroll;
            *scroll = egui::style::ScrollStyle::solid();
            (
                scroll.bar_width,
                scroll.handle_min_length,
                scroll.bar_inner_margin,
                scroll.bar_outer_margin,
            ) = (6.0, 28.0, 0.0, 0.0);
            let v = ui.visuals_mut();
            v.extreme_bg_color = Color32::TRANSPARENT; // track
            v.widgets.inactive.bg_fill = FAINT.gamma_multiply(0.35);
            v.widgets.hovered.bg_fill = FAINT.gamma_multiply(0.55);
            v.widgets.active.bg_fill = ACCENT;
            for w in [
                &mut v.widgets.inactive,
                &mut v.widgets.hovered,
                &mut v.widgets.active,
            ] {
                w.corner_radius = CornerRadius::same(3);
            }
            let mut hovered = None;
            let mut visible = Vec::new();
            let out = ScrollArea::vertical()
                .auto_shrink(false)
                .stick_to_bottom(true)
                .show_viewport(ui, |ui, view| {
                    ui.set_width(ui.available_width());
                    ui.set_height(total);
                    let origin = ui.max_rect().min + vec2(24.0, 18.0 + ROW_GAP);
                    // Only the rows in view are built: binary search in the row offsets.
                    let first = self
                        .offs
                        .partition_point(|&o| o + 18.0 + ROW_GAP < view.min.y)
                        .saturating_sub(1);
                    for i in first..self.msgs.len() {
                        if self.offs[i] > view.max.y {
                            break;
                        }
                        let row = Rect::from_min_size(
                            origin + vec2(0.0, self.offs[i]),
                            vec2(row_w, self.offs[i + 1] - self.offs[i] - ROW_GAP),
                        );
                        let (hov, text_rect) = self.row(ui, &self.msgs[i], row);
                        if hov {
                            hovered = Some(self.msgs[i].id);
                        }
                        visible.push((self.msgs[i].id, text_rect));
                    }
                    if self.jump_to_end {
                        let end = ui.max_rect().min.y + total;
                        ui.scroll_to_rect(
                            Rect::from_min_max(
                                pos2(origin.x, end - 1.0),
                                pos2(origin.x + 1.0, end),
                            ),
                            Some(Align::BOTTOM),
                        );
                    }
                });
            self.jump_to_end = false;
            self.scroll = (
                out.state.clamped_offset().y,
                (out.content_size.y - out.inner_rect.height()).max(0.0),
            );
            self.hovered = hovered;
            self.visible = visible;
        });
    }

    /// One message row. Returns (pointer is over the row, rect of the message text).
    fn row(&self, ui: &mut Ui, m: &Msg, row: Rect) -> (bool, Rect) {
        let author = self.member(&m.author);
        let time = &m.sent_at[11..16];
        let own = m.author == self.d.me.unique_id;
        let hov = ui.rect_contains_pointer(row);
        if hov {
            ui.painter().rect_filled(row, 8, BG_RAISED);
        }
        // Stable ids per message, and one list item per message for screen readers.
        let builder = UiBuilder::new()
            .id_salt(m.id)
            .max_rect(row)
            .accessibility_role(Role::ListItem)
            .accessibility_label(format!("{}, {time}: {}", author.name, m.text));
        let text_rect = ui
            .scope_builder(builder, |ui| {
                let p = ui.painter().clone();
                let fill = Color32::from_hex(&author.avatar.colour).unwrap_or(FAINT);
                avatar(
                    ui,
                    row.min + vec2(18.0, 27.0),
                    16.0,
                    fill,
                    &author.avatar.text,
                    tf(14.0, 600.0, c(0x101820)),
                );
                let (x, y) = (row.min.x + 48.0, row.min.y + 11.0);
                let name = tf(14.0, 600.0, if own { ACCENT } else { TEXT });
                let g = galley(ui, &format!("{}:", author.name), name);
                let at = Align2::LEFT_CENTER.align_size_within_rect(g.size(), r(x, y, 0.0, 18.0));
                let a = ui.place(at, Label::new(g)).rect;
                let g = galley(ui, time, tf(11.2, 400.0, FAINT));
                let at = Align2::LEFT_CENTER
                    .align_size_within_rect(g.size(), r(a.right() + 12.0, y + 1.0, 26.0, 16.0));
                let at = ui.place(at, Label::new(g)).rect;
                icon(
                    ui,
                    "shield",
                    pos2(at.right() + 6.0, y + 2.0),
                    14.0,
                    DIM.gamma_multiply(0.7),
                );
                // text
                let width = row.width() - 50.0;
                let g = ui.painter().layout_job(self.text_job(m, width));
                let text_rect = Rect::from_min_size(pos2(x, y + 24.0), g.size());
                ui.place(text_rect, Label::new(g));
                if m.reply_to_id.is_some() {
                    // left border of the reply chip; TextFormat can only draw a full outline
                    p.rect_filled(r(x, y + 24.0 + 1.65, 2.0, 19.8), 0, FAINT);
                }
                let mut y = text_rect.bottom();
                if let Some(lp) = &m.link_preview {
                    let cardr = r(x, y + 12.0, (width * 0.8).min(544.0), 119.8);
                    card(ui, cardr, 12, BG_PANEL, BORDER);
                    let pic = r(
                        cardr.min.x + 1.0,
                        cardr.min.y + 1.0,
                        cardr.width() * 0.42 - 0.8,
                        117.8,
                    );
                    // 16:9 picture cropped to the box ("cover"), rounded on the left like the card
                    let crop = (1.0 - (pic.height() / pic.width()) / (9.0 / 16.0)).max(0.0) / 2.0;
                    egui::Image::new(&self.thumb)
                        .uv(Rect::from_min_max(pos2(crop, 0.0), pos2(1.0 - crop, 1.0)))
                        .corner_radius(CornerRadius {
                            nw: 11,
                            sw: 11,
                            ne: 0,
                            se: 0,
                        })
                        .paint_at(ui, pic);
                    p.circle(
                        pic.center(),
                        18.0,
                        Color32::from_black_alpha(171),
                        Stroke::new(1.0, Color32::from_white_alpha(160)),
                    );
                    paint_text(
                        ui,
                        Rect::from_center_size(pic.center() + vec2(1.0, 0.0), Vec2::ZERO),
                        Align2::CENTER_CENTER,
                        "\u{25b6}",
                        symbol(16.0, Color32::WHITE),
                    );
                    let tx = pic.right() + 12.0;
                    let mut ty = cardr.min.y + 13.0;
                    // "▶ YouTube": the triangle is red in the picture (colour read from it)
                    let (mark, rest) = lp
                        .provider_label
                        .split_at(lp.provider_label.find(' ').unwrap_or(0));
                    let mut provider = LayoutJob::default();
                    provider.append(mark, 0.0, symbol(10.9, c(0xff5262)));
                    provider.append(rest, 0.0, tf(10.9, 400.0, DIM));
                    let lines = [
                        (ui.painter().layout_job(provider), 18.0),
                        (galley(ui, &lp.title, tf(14.6, 700.0, TEXT)), 19.7),
                        (galley(ui, &lp.description, tf(12.2, 400.0, DIM)), 20.1),
                        (galley(ui, &lp.site, tf(10.9, 400.0, FAINT)), 18.0),
                    ];
                    for (g, lh) in lines {
                        let at = Align2::LEFT_CENTER
                            .align_size_within_rect(g.size(), r(tx, ty, 256.0, lh));
                        ui.place(at, Label::new(g));
                        ty += lh + 6.0;
                    }
                    y = cardr.bottom() + 4.0;
                }
                if let Some(reactions) = &m.reactions {
                    let mut cx = x + 8.0;
                    for (emoji, count) in reactions {
                        let mut job = LayoutJob::default();
                        job.append(emoji, 0.0, tf(11.9, 400.0, TEXT));
                        job.append(&count.to_string(), 4.0, tf(11.9, 400.0, TEXT));
                        let g = ui.painter().layout_job(job);
                        let chip = r(cx, y + 9.0, g.size().x + 20.0, 28.0);
                        let resp = button(ui, chip, &format!("{emoji} {count}"));
                        card(
                            ui,
                            chip,
                            14,
                            if resp.hovered() { BG_HOVER } else { BG_PANEL },
                            BORDER,
                        );
                        p.galley(
                            Align2::CENTER_CENTER
                                .align_size_within_rect(g.size(), chip)
                                .min,
                            g,
                            TEXT,
                        );
                        cx = chip.right() + 6.0;
                    }
                }
                if hov {
                    // the small tool bar of chat-hover-1280x800.png
                    let bar = r(row.right() - 166.0, row.min.y - 10.0, 160.0, 28.0);
                    card(ui, bar, 7, BG_PANEL, BORDER);
                    for (i, (name, svg)) in [
                        ("Copy message", "copy"),
                        ("React", "smile"),
                        ("Reply", "reply"),
                        ("Save message", "pin"),
                        ("Start a thread", "thread"),
                        ("Pin", "pin"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        icon_button(
                            ui,
                            r(
                                bar.min.x + 4.0 + i as f32 * 26.0,
                                bar.min.y + 1.0,
                                26.0,
                                26.0,
                            ),
                            &format!("{name} {i}"),
                            svg,
                            16.0,
                            DIM,
                            TEXT,
                        );
                    }
                }
                text_rect
            })
            .inner;
        (hov, text_rect)
    }

    fn composer(&mut self, ui: &mut Ui, boxr: Rect, scope: &str, placeholder: &str) {
        card(ui, boxr, 12, BG_PANEL, BORDER);
        let y = boxr.min.y + 9.8;
        let select = r(boxr.min.x + 9.0, y, 121.0, 36.0);
        card(ui, select, 4, BG_PANEL, BORDER);
        paint_text(
            ui,
            select.with_min_x(select.min.x + 13.0),
            Align2::LEFT_CENTER,
            scope,
            tf(12.0, 400.0, TEXT),
        );
        // the arrow of the native select box
        let a = pos2(select.right() - 11.0, select.center().y);
        ui.painter().line(
            vec![
                a + vec2(-4.0, -2.0),
                a + vec2(0.0, 2.0),
                a + vec2(4.0, -2.0),
            ],
            Stroke::new(2.0, TEXT),
        );
        button(ui, select, &format!("Send to: {scope}"));
        let mut x = boxr.right() - 9.0;
        let mut send = false;
        // right to left; ☷ and ▥ are text symbols in the app, not SVG (icons.md, section 6)
        for (w, name, art) in [
            (32.0, "Send message", "send"),
            (32.0, "Open emoji picker", "smile"),
            (36.0, "Create poll", "\u{25a5}"),
            (36.0, "Threads and forum", "\u{2637}"),
            (36.0, "Record voice message", "mic"),
            (32.0, "Attach files", "attach"),
        ] {
            let b = r(x - w, y, w, 36.0);
            if w > 32.0 {
                card(ui, b, 4, BG_HOVER, BORDER);
            }
            if art.is_ascii() {
                let color = if name == "Send message" { ACCENT } else { DIM };
                send |= icon_button(ui, b, name, art, 20.0, color, TEXT).clicked()
                    && name == "Send message";
            } else {
                let hov = button(ui, b, name).on_hover_text(name).hovered();
                paint_text(
                    ui,
                    b,
                    Align2::CENTER_CENTER,
                    art,
                    symbol(15.0, if hov { TEXT } else { DIM }),
                );
            }
            x -= w + 4.0;
        }
        let field = Rect::from_min_max(
            pos2(select.right() + 13.0, boxr.min.y + 9.0),
            pos2(x - 8.0, boxr.max.y - 9.0),
        );
        if self.draft.is_empty() {
            // TextEdit::hint_text draws the hint dimmer than the colour it is given
            paint_text(
                ui,
                field,
                Align2::LEFT_CENTER,
                placeholder,
                tf(14.0, 400.0, FAINT),
            );
        }
        let edit = TextEdit::singleline(&mut self.draft)
            .id(Id::unique("composer"))
            .frame(egui::Frame::NONE)
            .font(FontId::proportional(14.0))
            .text_color(TEXT)
            .align(Align2::LEFT_CENTER)
            .desired_width(field.width());
        let resp = ui.place(field, edit);
        // the placeholder is painted by hand, so give the field its name for screen readers
        resp.widget_info(|| {
            let mut info = WidgetInfo::text_edit(true, &self.draft, &self.draft, placeholder);
            info.label = Some(placeholder.to_owned());
            info
        });
        if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            send = true;
            resp.request_focus();
        }
        if send {
            self.send();
        }
    }

    fn details(&self, ui: &mut Ui, w: f32, h: f32) {
        let p = ui.painter().clone();
        let x = w - 280.0; // panel left edge; contents start 17px in
        p.rect_filled(Rect::from_min_max(pos2(x, 44.0), pos2(w, h)), 0, BG_RAISED);
        p.vline(x + 0.5, 44.0..=h, LINE);
        let t = &self.d.ui_text["right_panel"];
        let s = |k: &str| t[k].as_str().unwrap_or("");
        label(
            ui,
            r(x + 17.0, 64.5, 150.0, 16.0),
            Align2::LEFT_CENTER,
            s("heading"),
            tf(13.3, 600.0, TEXT),
        );
        icon_button(
            ui,
            r(x + 222.0, 54.5, 36.0, 36.0),
            "Close details",
            "close",
            20.0,
            DIM,
            TEXT,
        );
        p.hline(x + 17.0..=x + 258.0, 101.5, LINE);
        // room picture (icons.md, section 6): sky gradient, moon, two mountain shapes
        let hero = r(x + 1.0, 102.0, 273.0, 110.0);
        let mut sky = egui::Mesh::default();
        for (pos, col) in [
            (hero.left_top(), 0x081224),
            (hero.right_top(), 0x081224),
            (hero.left_bottom(), 0x203347),
            (hero.right_bottom(), 0x203347),
        ] {
            sky.colored_vertex(pos, c(col));
        }
        sky.add_triangle(0, 1, 2);
        sky.add_triangle(1, 2, 3);
        p.add(sky);
        glow(
            ui,
            hero.min + vec2(205.0, 30.0),
            14.0,
            22,
            c(0xdcecf8).gamma_multiply(0.14),
        );
        p.circle_filled(hero.min + vec2(205.0, 30.0), 5.0, c(0xdcecf8));
        let b = hero.left_bottom();
        for (pts, col) in [
            (
                [
                    (0.0, -52.0),
                    (35.0, -66.0),
                    (75.0, -45.0),
                    (125.0, -82.0),
                    (165.0, -58.0),
                    (205.0, -76.0),
                    (273.0, -40.0),
                ],
                0x101d2b,
            ),
            (
                [
                    (0.0, -22.0),
                    (40.0, -44.0),
                    (80.0, -22.0),
                    (135.0, -55.0),
                    (185.0, -26.0),
                    (225.0, -46.0),
                    (273.0, -20.0),
                ],
                0x080f18,
            ),
        ] {
            // one four-sided piece per ridge segment; the whole shape is not convex
            for pair in pts.windows(2) {
                let quad = vec![
                    b + vec2(pair[0].0, 0.0),
                    b + vec2(pair[0].0, pair[0].1),
                    b + vec2(pair[1].0, pair[1].1),
                    b + vec2(pair[1].0, 0.0),
                ];
                p.add(egui::Shape::convex_polygon(quad, c(col), Stroke::NONE));
            }
        }
        let name = TextFormat {
            extra_letter_spacing: -0.5,
            ..tf(21.7, 700.0, TEXT)
        };
        label(
            ui,
            r(x + 17.0, 232.0, 241.0, 28.0),
            Align2::LEFT_CENTER,
            s("room_name"),
            name,
        );
        label(
            ui,
            r(x + 17.0, 268.0, 241.0, 18.5),
            Align2::LEFT_CENTER,
            s("room_topic"),
            tf(12.3, 400.0, DIM),
        );
        for (i, (name, svg)) in [
            ("Open chat", "chat"),
            ("Open files", "file"),
            ("Pinned messages", "pin"),
        ]
        .into_iter()
        .enumerate()
        {
            let b = r(x + 17.0 + i as f32 * 83.0, 302.5, 75.0, 38.0);
            card(ui, b, 9, BG_PANEL, BORDER);
            icon_button(ui, b, name, svg, 20.0, TEXT, ACCENT);
        }
        p.hline(x + 17.0..=x + 258.0, 360.5, LINE);
        let heading = tf(12.9, 700.0, TEXT);
        label(
            ui,
            r(x + 17.0, 379.5, 241.0, 16.0),
            Align2::LEFT_CENTER,
            t["sections"][0].as_str().unwrap_or(""),
            heading.clone(),
        );
        label(
            ui,
            r(x + 17.0, 425.0, 241.0, 16.0),
            Align2::LEFT_CENTER,
            t["sections"][1].as_str().unwrap_or(""),
            heading,
        );
        // voice members first, then the others (member_notes.right_panel_order)
        let mut list: Vec<&Member> = self.d.members.iter().collect();
        list.sort_by_key(|m| m.voice_channel_id == 0);
        for (i, m) in list.into_iter().enumerate() {
            let y = 453.5 + i as f32 * 51.0;
            let state = match m.voice.as_str() {
                "muted" => "Microphone muted",
                "deafened" => "Deafened",
                _ => "In voice",
            };
            region(
                ui,
                ("member", i),
                Role::ListItem,
                &format!("{}, {state}", m.name),
                |ui| {
                    let fill = Color32::from_hex(&m.avatar.colour).unwrap_or(FAINT);
                    avatar(
                        ui,
                        pos2(x + 34.0, y + 25.5),
                        17.0,
                        fill,
                        &m.avatar.text,
                        tf(10.0, 700.0, c(0x091016)),
                    );
                    ui.painter()
                        .circle_stroke(pos2(x + 34.0, y + 25.5), 16.5, LINE);
                    label(
                        ui,
                        r(x + 61.0, y + 8.0, 167.0, 18.0),
                        Align2::LEFT_CENTER,
                        &m.name,
                        tf(14.0, 600.0, TEXT),
                    );
                    label(
                        ui,
                        r(x + 61.0, y + 29.0, 167.0, 14.0),
                        Align2::LEFT_CENTER,
                        state,
                        tf(11.2, 400.0, FAINT),
                    );
                    icon(
                        ui,
                        if m.voice == "muted" { "micOff" } else { "mic" },
                        pos2(x + 238.0, y + 15.8),
                        20.0,
                        FAINT,
                    );
                },
            );
        }
        p.hline(x + 17.0..=x + 258.0, 779.5, LINE);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let started = std::time::Instant::now();
        self.frame += 1;
        self.frames
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.frame == 1 {
            // (e) An undecorated window has square corners on Windows 11. egui has no
            // setting for this, so ask winit directly.
            if let Some(window) = frame.winit_window() {
                use winit::platform::windows::{CornerPreference, WindowExtWindows};
                window.set_corner_preference(CornerPreference::Round);
            }
            #[cfg(feature = "wgpu")]
            if let Some(rs) = frame.wgpu_render_state() {
                let i = rs.adapter.get_info();
                println!(
                    "renderer: wgpu, {:?}, {} ({:?})",
                    i.backend, i.name, i.device_type
                );
            }
        }
        if ui.input(|i| i.key_pressed(Key::S)) && !ui.ctx().text_edit_focused() {
            self.speaking = !self.speaking;
        }
        let size = ui.max_rect().size();
        ui.painter().rect_filled(ui.max_rect(), 0, BG);
        resize_edges(ui);
        region(ui, "top", Role::Toolbar, "Top bar", |ui| {
            self.top_bar(ui, size.x)
        });
        region(ui, "side", Role::Navigation, "Channels", |ui| {
            self.sidebar(ui, size.y)
        });
        region(ui, "center", Role::Main, "Chat", |ui| {
            self.center(ui, size.x, size.y)
        });
        region(ui, "details", Role::Complementary, "Room details", |ui| {
            self.details(ui, size.x, size.y)
        });

        if let Some(st) = &mut self.st {
            st.ui_times.push(started.elapsed());
            ui.request_repaint(); // the self test is driven by frames
        }
        if self.frame == 20 {
            if let Some(path) = self.screenshot.take() {
                let ctx = ui.ctx().clone();
                ui.ctx().request_screenshot(move |img| {
                    let (w, h) = (img.width() as u32, img.height() as u32);
                    image::save_buffer(&path, img.as_raw(), w, h, image::ColorType::Rgba8)
                        .expect("save screenshot");
                    println!("screenshot {w}x{h} -> {path}");
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                });
            }
        }
        if self.frame < 22 && (self.screenshot.is_some() || self.frame > 19) {
            ui.request_repaint(); // only while a screenshot is pending
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        selftest::drive(self, ctx, raw);
    }

    fn output_hook(&mut self, _ctx: &egui::Context, out: &mut egui::FullOutput) {
        selftest::watch(self, out);
    }
}

/// CSS `animation-direction: alternate` with `ease-in-out`: 0 -> 1 -> 0, one way per `secs`.
fn alternate(time: f64, secs: f64) -> f32 {
    let t = (time / secs) % 2.0;
    let x = if t > 1.0 { 2.0 - t } else { t };
    // ease-in-out is cubic-bezier(0.42, 0, 0.58, 1): find the curve parameter for x, return y
    let bez = |a: f64, b: f64, u: f64| {
        3.0 * a * u * (1.0 - u).powi(2) + 3.0 * b * u * u * (1.0 - u) + u.powi(3)
    };
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if bez(0.42, 0.58, mid) < x {
            lo = mid
        } else {
            hi = mid
        }
    }
    bez(0.0, 1.0, (lo + hi) / 2.0) as f32
}

/// CSS `filter: brightness(b) saturate(s)` on one colour (the filter works on sRGB values).
fn css_filter(col: Color32, b: f32, s: f32) -> Color32 {
    let [r, g, bl] = [col.r(), col.g(), col.b()].map(|v| v as f32 * b);
    let grey = 0.2126 * r + 0.7152 * g + 0.0722 * bl;
    let f = |v: f32| (grey + (v - grey) * s).clamp(0.0, 255.0) as u8;
    Color32::from_rgb(f(r), f(g), f(bl))
}

/// The Windows setting "Animation effects" (off = reduce motion). egui does not read it.
fn os_reduce_motion() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(
            action: u32,
            param: u32,
            value: *mut core::ffi::c_void,
            flags: u32,
        ) -> i32;
    }
    let mut on: i32 = 1;
    // SAFETY: SPI_GETCLIENTAREAANIMATION (0x1042) writes one BOOL to `value`.
    let ok = unsafe { SystemParametersInfoW(0x1042, 0, (&mut on as *mut i32).cast(), 0) };
    ok != 0 && on == 0
}

/// (e) A window without OS decorations has no resize border in winit, so the app starts
/// the resize itself when the pointer is pressed within 5px of a window edge.
fn resize_edges(ui: &Ui) {
    use egui::{CursorIcon as C, ResizeDirection as D};
    let rect = ui.max_rect();
    let Some(pos) = ui.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    if ui.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }
    let (l, r, t, b) = (
        pos.x < 5.0,
        pos.x > rect.right() - 5.0,
        pos.y < 5.0,
        pos.y > rect.bottom() - 5.0,
    );
    let (dir, cursor) = match (l, r, t, b) {
        (true, _, true, _) => (D::NorthWest, C::ResizeNorthWest),
        (_, true, true, _) => (D::NorthEast, C::ResizeNorthEast),
        (true, _, _, true) => (D::SouthWest, C::ResizeSouthWest),
        (_, true, _, true) => (D::SouthEast, C::ResizeSouthEast),
        (true, ..) => (D::West, C::ResizeWest),
        (_, true, ..) => (D::East, C::ResizeEast),
        (_, _, true, _) => (D::North, C::ResizeNorth),
        (_, _, _, true) => (D::South, C::ResizeSouth),
        _ => return,
    };
    ui.set_cursor_icon(cursor);
    if ui.input(|i| i.pointer.primary_pressed()) {
        ui.send_viewport_cmd(ViewportCommand::BeginResize(dir));
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut defs = FontDefinitions::empty();
    let mut add =
        |name: &str, data: FontData| defs.font_data.insert(name.to_owned(), Arc::new(data));
    // Converted from the WOFF2 files named in tokens.md (egui reads TTF/OTF, not WOFF2).
    add(
        "outfit",
        FontData::from_static(include_bytes!("../fonts/Outfit-latin-wght.ttf")),
    );
    add(
        "outfit-ext",
        FontData::from_static(include_bytes!("../fonts/Outfit-latin-ext-wght.ttf")),
    );
    add(
        "mono",
        FontData::from_static(include_bytes!("../fonts/JetBrainsMono-latin-wght.ttf")),
    );
    // Emoji and symbols come from the Windows system fonts, like in the reference. Not bundled.
    let mut system = Vec::new();
    for (name, file) in [("emoji", "seguiemj.ttf"), ("symbol", "seguisym.ttf")] {
        match std::fs::read(format!("C:/Windows/Fonts/{file}")) {
            Ok(bytes) => {
                add(name, FontData::from_owned(bytes));
                system.push(name);
            }
            Err(e) => eprintln!("font {file} not loaded: {e}"),
        }
    }
    let list = |names: &[&str]| {
        names
            .iter()
            .filter(|n| !["emoji", "symbol"].contains(n) || system.contains(n))
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
    };
    defs.families.insert(
        FontFamily::Proportional,
        list(&["outfit", "outfit-ext", "emoji", "symbol"]),
    );
    defs.families
        .insert(FontFamily::Monospace, list(&["mono", "outfit", "symbol"]));
    // Text symbols such as the reply arrow: Segoe UI Symbol before the colour emoji font.
    defs.families.insert(
        FontFamily::Name("symbols".into()),
        list(&["outfit", "outfit-ext", "symbol", "emoji"]),
    );
    ctx.set_fonts(defs);
}

/// Registers every ../reference/icons/*.svg as `bytes://<name>.svg`.
fn install_icons(ctx: &egui::Context, dir: &str) {
    egui_extras::install_image_loaders(ctx);
    for entry in std::fs::read_dir(format!("{dir}/icons"))
        .expect("read ../reference/icons")
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "svg") {
            let svg = std::fs::read_to_string(&path).expect("read icon");
            // The strokes are `currentColor`. Make them white, so Image::tint gives any colour.
            // Icons with a second fixed colour (the red slash) cannot be tinted: bake #b5c4d1.
            let main = if svg.contains("stroke=\"#") {
                "#b5c4d1"
            } else {
                "#ffffff"
            };
            let name = path
                .file_stem()
                .expect("file name")
                .to_string_lossy()
                .into_owned();
            ctx.include_bytes(
                format!("bytes://{name}.svg"),
                svg.replace("currentColor", main).into_bytes(),
            );
        }
    }
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let n: usize = value("--messages").map_or(30, |v| v.parse().expect("--messages N"));
    assert!(n > 0, "--messages must be at least 1");
    // --scale 1.5 draws the same 1280x800 layout on 1920x1200 pixels (to check sharpness)
    let zoom: f32 = value("--scale").map_or(1.0, |v| v.parse().expect("--scale F"));

    // The data is read at run time, relative to the spike folder (or the current folder).
    let dir = [
        "../reference",
        concat!(env!("CARGO_MANIFEST_DIR"), "/../reference"),
    ]
    .into_iter()
    .find(|d| std::path::Path::new(d).join("chat-data.json").exists())
    .expect("../reference/chat-data.json not found");
    let d: Data = serde_json::from_str(
        &std::fs::read_to_string(format!("{dir}/chat-data.json")).expect("read chat-data.json"),
    )
    .expect("parse chat-data.json");
    let msgs = scale(&d.messages, n);
    let screenshot = value("--screenshot");
    let selftest = args.iter().any(|a| a == "--selftest");
    // --speaking starts with the animation on (the S key toggles it); --phase P holds it
    let speaking = args.iter().any(|a| a == "--speaking");
    // The OS setting decides; --reduce-motion and --force-motion override it for tests.
    let flag = |f: &str| args.iter().any(|a| a == f);
    let reduce_motion = !flag("--force-motion") && (os_reduce_motion() || flag("--reduce-motion"));
    let phase: Option<f32> = value("--phase").map(|v| v.parse().expect("--phase 0..1"));
    println!(
        "reduce motion: OS setting {}, used {reduce_motion}",
        os_reduce_motion()
    );
    // --exit-after SECS: print how many frames were painted, then exit (to measure repaints)
    static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(secs) = value("--exit-after") {
        let secs: u64 = secs.parse().expect("--exit-after SECS");
        std::thread::spawn(move || {
            let count = || FRAMES.load(std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_secs(2));
            let start = count();
            std::thread::sleep(std::time::Duration::from_secs(secs));
            println!("frames painted in {secs} s: {}", count() - start);
            std::process::exit(0);
        });
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0 * zoom, 800.0 * zoom])
            .with_min_inner_size([1100.0 * zoom, 600.0 * zoom])
            .with_decorations(false) // (e) no OS title bar
            .with_title("noXa egui spike"),
        ..Default::default()
    };
    eframe::run_native(
        "noxa-ui-egui",
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            install_fonts(ctx);
            install_icons(ctx, dir);
            ctx.set_zoom_factor(zoom);
            ctx.set_theme(egui::Theme::Dark);
            ctx.all_styles_mut(|s| {
                s.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.35);
                s.visuals.text_cursor.stroke = Stroke::new(1.0, ACCENT);
                s.spacing.item_spacing = Vec2::ZERO;
            });
            let texture = |file: &str| {
                let img = image::open(format!("{dir}/{file}"))
                    .unwrap_or_else(|e| panic!("{file}: {e}"))
                    .to_rgba8();
                let size = [img.width() as usize, img.height() as usize];
                // mipmaps: the 732px logo is drawn at 22px
                let options = egui::TextureOptions::LINEAR
                    .with_mipmap_mode(Some(egui::TextureFilter::Linear));
                ctx.load_texture(
                    file,
                    egui::ColorImage::from_rgba_unmultiplied(size, &img),
                    options,
                )
            };
            Ok(Box::new(App {
                open_channel: d.open_channel_id,
                thumb: texture("link-thumb.jpg"),
                logo: texture("icons/logo.png"),
                d,
                msgs,
                offs: vec![0.0],
                draft: String::new(),
                jump_to_end: false,
                screenshot,
                frame: 0,
                speaking,
                reduce_motion,
                phase,
                frames: &FRAMES,
                st: selftest.then(selftest::State::default),
                log_rect: Rect::NOTHING,
                scroll: (0.0, 0.0),
                hovered: None,
                visible: Vec::new(),
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `check` line of scaling_rule in chat-data.json.
    #[test]
    fn scaling_rule() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../reference/chat-data.json"
        ))
        .unwrap();
        let d: Data = serde_json::from_str(&text).unwrap();
        let m = scale(&d.messages, 10000);
        assert_eq!(m.len(), 10000);
        assert_eq!(
            (m[9999].id, m[9999].text.as_str()),
            (10000, d.messages[9].text.as_str())
        );
        assert_eq!(m[9999].sent_at, "2027-01-01T16:11:30Z");
        assert_eq!(m[9989].reply_to_id, Some(9988));
        assert_eq!(scale(&d.messages, 30)[29].reply_to_id, Some(28));
    }

    /// 1.1s ease-in-out alternate: values of cubic-bezier(0.42, 0, 0.58, 1).
    #[test]
    fn speaking_animation_timing() {
        let near = |t: f64, want: f32| assert!((alternate(t, 1.1) - want).abs() < 0.002, "t={t}");
        near(0.0, 0.0);
        near(0.275, 0.129); // a quarter of the way: slow start
        near(0.55, 0.5);
        near(1.1, 1.0);
        near(1.65, 0.5); // on the way back
        near(2.2, 0.0);
    }
}
