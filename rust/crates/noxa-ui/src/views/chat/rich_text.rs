//! Message text: markdown, code blocks, mentions and links.

use egui::{CornerRadius, Id, Ui, vec2};

use super::link_preview::{LinkContext, link_hover_card};
use crate::model::markdown::{Block, Kind, Look, Span, parse_blocks, parse_spans};
use crate::model::{UiAction, has_hover_card, link_host, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{Icon, icon_button_sized};

/// Render selectable message text with fenced code blocks (with Copy button), headings,
/// tables, lists, quotes, inline `` `code` ``, `**bold**`, `*italic*`, `__underline__`, `~~struck~~`,
/// `@mention` accent pills, and clickable links.
/// Without `link` (private messages) no link is ever looked up.
pub(super) fn render_rich_message_body(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    // Split by fenced code blocks (```lang\n...\n```)
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(start) = rest.find("```") {
            let before = &rest[..start];
            if !before.trim().is_empty() {
                render_blocks(ui, theme, before, 0, link.as_deref_mut(), actions);
            }
            let after_open = &rest[start + 3..];
            if let Some(end) = after_open.find("```") {
                let raw_block = &after_open[..end];
                let (lang, code) = match raw_block.find('\n') {
                    Some(nl) => (raw_block[..nl].trim(), raw_block[nl + 1..].trim_end()),
                    None => ("", raw_block.trim()),
                };
                render_code_block(ui, theme, lang, code, actions);
                rest = &after_open[end + 3..];
                if let Some(stripped) = rest.strip_prefix('\n') {
                    rest = stripped;
                }
            } else {
                render_blocks(ui, theme, &rest[start..], 0, link.as_deref_mut(), actions);
                break;
            }
        } else {
            render_blocks(ui, theme, rest, 0, link.as_deref_mut(), actions);
            break;
        }
    }
}

fn render_code_block(
    ui: &mut Ui,
    theme: &Theme,
    lang: &str,
    code: &str,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_lang = sanitize_display_text(lang);
    egui::Frame::NONE
        .fill(c.bg)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if safe_lang.is_empty() {
                        "code"
                    } else {
                        &safe_lang
                    })
                    .font(theme.typography.mono_font(10.5))
                    .color(c.text_faint),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Copy,
                        "Copy code block",
                        vec2(22.0, 22.0),
                        false,
                        false,
                    )
                    .clicked()
                    {
                        ui.ctx().copy_text(code.to_owned());
                        actions.push(UiAction::CopyText(code.to_owned()));
                    }
                });
            });
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(code)
                        .font(theme.typography.mono_font(theme.typography.sm))
                        .color(c.text),
                )
                .wrap()
                .selectable(true),
            );
        });
}

fn render_blocks(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    depth: usize,
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let size = theme.typography.body;
    for block in parse_blocks(text, depth) {
        match block {
            Block::Text(run) => {
                let style = (size, Look::default());
                render_inline(ui, theme, run, style, link.as_deref_mut(), actions);
            }
            Block::Heading(level, title) => {
                let scale = match level {
                    1 => 1.3,
                    2 => 1.18,
                    3 => 1.08,
                    _ => 1.0,
                };
                let bold = Look {
                    bold: true,
                    ..Default::default()
                };
                render_inline(
                    ui,
                    theme,
                    title,
                    (size * scale, bold),
                    link.as_deref_mut(),
                    actions,
                );
            }
            Block::Table(rows) => render_table(ui, theme, &rows, link.as_deref_mut(), actions),
            Block::Rule => {
                let size = vec2(ui.available_width(), theme.spacing.row_gap.max(9.0));
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                ui.painter().hline(
                    rect.x_range(),
                    rect.center().y,
                    theme.colors.border_stroke(),
                );
            }
            Block::Quote(inside) => {
                let bar = ui.painter().add(egui::Shape::Noop);
                let rect = render_inside(
                    ui,
                    theme,
                    &inside,
                    12.0,
                    depth,
                    link.as_deref_mut(),
                    actions,
                );
                let bar_rect = egui::Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
                let color = theme.colors.text_faint;
                ui.painter()
                    .set(bar, egui::Shape::rect_filled(bar_rect, 1.0, color));
            }
            Block::Item(mark, inside) => {
                let font = theme.typography.body_font(size);
                let mark = ui
                    .painter()
                    .layout_no_wrap(mark, font, theme.colors.text_dim);
                let indent = (mark.size().x + 6.0).max(18.0);
                let place = ui.cursor().min + vec2(indent - 6.0 - mark.size().x, 0.0);
                ui.painter().galley(place, mark, theme.colors.text_dim);
                render_inside(
                    ui,
                    theme,
                    &inside,
                    indent,
                    depth,
                    link.as_deref_mut(),
                    actions,
                );
            }
        }
    }
}

/// The blocks inside a quote or list entry, moved in by `indent`.
fn render_inside(
    ui: &mut Ui,
    theme: &Theme,
    inside: &str,
    indent: f32,
    depth: usize,
    link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) -> egui::Rect {
    let mut area = ui.available_rect_before_wrap();
    area.min.x += indent;
    let text = inside.strip_suffix('\n').unwrap_or(inside);
    let used = ui
        .scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            render_blocks(ui, theme, text, depth + 1, link, actions);
        })
        .response
        .rect;
    used.with_min_x(area.min.x - indent)
}

/// Wider columns wrap; tables wider than the chat scroll sideways.
const MAX_COLUMN: f32 = 320.0;

fn render_table(
    ui: &mut Ui,
    theme: &Theme,
    rows: &[Vec<String>],
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let size = theme.typography.body * 0.93;
    let pad = vec2(8.0, 3.0);
    let look = |row: usize| Look {
        bold: row == 0,
        ..Default::default()
    };
    let mut widths = vec![0.0f32; rows.first().map_or(0, Vec::len)];
    for (r, row) in rows.iter().enumerate() {
        for (width, cell) in widths.iter_mut().zip(row) {
            let mut job = egui::text::LayoutJob::default();
            for span in parse_spans(cell, look(r)) {
                job.append(span.text, 0.0, span_format(theme, &span, size));
            }
            // One point more, so that rounding never breaks the last word.
            let text = ui.fonts_mut(|f| f.layout_job(job)).size().x.ceil() + 1.0;
            *width = width.max(text.clamp(8.0, MAX_COLUMN));
        }
    }
    let id = ui.next_auto_id();
    ui.push_id(id, |ui| {
        egui::ScrollArea::horizontal().show(ui, |ui| {
            let origin = ui.cursor().min;
            let total = widths.iter().map(|w| w + 2.0 * pad.x).sum::<f32>();
            let header = ui.painter().add(egui::Shape::Noop);
            let mut lines = vec![origin.y];
            for (r, row) in rows.iter().enumerate() {
                let top = lines[r];
                let mut bottom = top + size + 2.0 * pad.y;
                let mut x = origin.x;
                for (width, cell) in widths.iter().zip(row) {
                    let area = egui::Rect::from_min_size(
                        egui::pos2(x, top) + pad,
                        vec2(*width, f32::INFINITY),
                    );
                    let used = ui
                        .scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                            let style = (size, look(r));
                            render_inline(ui, theme, cell, style, link.as_deref_mut(), actions);
                        })
                        .response
                        .rect;
                    if !cell.is_empty() {
                        bottom = bottom.max(used.bottom() + pad.y);
                    }
                    x += width + 2.0 * pad.x;
                }
                lines.push(bottom);
            }
            let bottom = lines[rows.len()];
            let table = egui::Rect::from_min_max(origin, egui::pos2(origin.x + total, bottom));
            let head = egui::Rect::from_min_max(table.min, egui::pos2(table.right(), lines[1]));
            ui.painter()
                .set(header, egui::Shape::rect_filled(head, 0.0, c.bg_panel));
            for y in lines {
                ui.painter().hline(table.x_range(), y, c.border_stroke());
            }
            let mut x = table.left();
            ui.painter().vline(x, table.y_range(), c.border_stroke());
            for width in &widths {
                x += width + 2.0 * pad.x;
                ui.painter().vline(x, table.y_range(), c.border_stroke());
            }
            ui.advance_cursor_after_rect(table);
        });
    });
}

fn span_format(theme: &Theme, span: &Span<'_>, size: f32) -> egui::TextFormat {
    let (c, fonts) = (&theme.colors, &theme.typography);
    let (font_id, color, background) = match span.kind {
        Kind::Code => (
            fonts.mono_font(size * fonts.sm / fonts.body),
            c.accent,
            c.bg_panel,
        ),
        Kind::Mention => (fonts.semibold_font(size), c.accent, c.accent_dim),
        Kind::Text | Kind::Link { .. } => {
            let font = if span.look.bold {
                fonts.bold_font(size)
            } else {
                fonts.body_font(size)
            };
            let link = matches!(span.kind, Kind::Link { .. });
            (
                font,
                if link { c.accent } else { c.text },
                egui::Color32::TRANSPARENT,
            )
        }
    };
    let line = |on: bool| {
        if on {
            egui::Stroke::new(1.0, color)
        } else {
            egui::Stroke::NONE
        }
    };
    egui::TextFormat {
        font_id,
        color,
        background,
        italics: span.look.italic,
        underline: line(span.look.underline),
        strikethrough: line(span.look.strike),
        ..Default::default()
    }
}

fn render_inline(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    (size, look): (f32, Look),
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let show = |ui: &mut Ui, job: &mut egui::text::LayoutJob| {
        if !job.is_empty() {
            ui.add(
                egui::Label::new(std::mem::take(job))
                    .wrap()
                    .selectable(true),
            );
        }
    };

    let spans = parse_spans(text, look);
    let has_links = spans.iter().any(|s| matches!(s.kind, Kind::Link { .. }));
    let mut render = |ui: &mut Ui| {
        let mut job = egui::text::LayoutJob::default();
        for span in &spans {
            let format = span_format(theme, span, size);
            let Kind::Link { url, image } = span.kind else {
                job.append(span.text, 0.0, format);
                continue;
            };
            show(ui, &mut job);
            let context = link
                .as_deref_mut()
                .filter(|_| !image && has_hover_card(url));
            render_link(ui, theme, (span.text, url, format), context, actions);
        }
        show(ui, &mut job);
    };
    if has_links {
        // Links are their own widgets: hover, focus, keyboard and accessible name.
        let line = egui::Layout::left_to_right(egui::Align::TOP).with_main_wrap(true);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            // Without a fixed height the first line would fill the rest of the window.
            let size = vec2(ui.available_width(), 0.0);
            ui.allocate_ui_with_layout(size, line, |ui| render(ui));
        });
    } else {
        render(ui);
    }
}

/// A clickable link (`.md-link`). It opens through [`UiAction::OpenLinkUrl`] only.
fn render_link(
    ui: &mut Ui,
    theme: &Theme,
    (label, url, format): (&str, &str, egui::TextFormat),
    link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let font = format.font_id.clone();
    let mut job = egui::text::LayoutJob::default();
    job.append(label, 0.0, format);
    let resp = ui.link(job);
    let resp = match link {
        Some(link) if link.previews.enabled => {
            resp.on_hover_ui(|ui| link_hover_card(ui, theme, url, link, actions))
        }
        _ => resp.on_hover_text(link_target_text(url)),
    };
    if resp.clicked() {
        actions.push(UiAction::OpenLinkUrl(url.to_owned()));
    }
    if resp.secondary_clicked() {
        ui.data_mut(|d| d.insert_temp(link_menu_id(), url.to_owned()));
    }
    // A label that names another site than the one it opens says so.
    if let Some(host) = disguised_host(label, url) {
        ui.label(
            egui::RichText::new(format!(" ({host})"))
                .font(font)
                .color(theme.colors.warn),
        );
    }
}

/// The real target, with the ASCII host first when the shown letters could mislead.
pub(super) fn link_target_text(url: &str) -> String {
    let host = link_host(url);
    if url.is_ascii() || !host.contains("xn--") {
        url.to_owned()
    } else {
        format!("{host}\n{url}")
    }
}

/// The link's host when `label` looks like an address of a different site.
fn disguised_host(label: &str, url: &str) -> Option<String> {
    let label = label.trim();
    if label == url || !label.contains('.') || label.contains(char::is_whitespace) {
        return None;
    }
    let shown = if label.contains("://") {
        link_host(label)
    } else {
        link_host(&format!("https://{label}"))
    };
    let host = link_host(url);
    let bare = |h: &str| h.strip_prefix("www.").unwrap_or(h).to_owned();
    (!shown.is_empty() && bare(&shown) != bare(&host)).then_some(host)
}

fn link_menu_id() -> Id {
    Id::unique("chat-context-menu-link")
}

/// Forgets the link of the last right-click as soon as a new one starts.
pub(super) fn reset_link_menu(ui: &Ui) {
    if ui.input(|i| i.pointer.secondary_pressed()) {
        ui.data_mut(|d| d.remove::<String>(link_menu_id()));
    }
}

/// "Open Link" and "Copy Link" in the message menu, when a link was right-clicked.
pub(super) fn link_menu_items(ui: &mut Ui, actions: &mut Vec<UiAction>) {
    let Some(url) = ui.data(|d| d.get_temp::<String>(link_menu_id())) else {
        return;
    };
    if ui.button("Open Link").clicked() {
        actions.push(UiAction::OpenLinkUrl(url.clone()));
        ui.close();
    }
    if ui.button("Copy Link").clicked() {
        ui.ctx().copy_text(url.clone());
        actions.push(UiAction::CopyText(url));
        ui.close();
    }
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_that_name_another_site_are_marked() {
        let evil = "https://evil.example/login";
        assert_eq!(
            disguised_host("https://bank.example", evil).as_deref(),
            Some("evil.example")
        );
        assert_eq!(
            disguised_host("bank.example/login", evil).as_deref(),
            Some("evil.example")
        );
        assert_eq!(disguised_host("www.evil.example", evil), None);
        assert_eq!(disguised_host("Read more.", evil), None);
        assert_eq!(disguised_host(evil, evil), None);
    }
}
