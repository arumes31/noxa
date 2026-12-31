//! Message text: markdown, code blocks, mentions and links.

use egui::{CornerRadius, Id, Ui, vec2};

use super::link_preview::{LinkContext, link_hover_card};
use crate::model::{
    UiAction, autolink_len, has_hover_card, is_link_boundary, link_host, markdown_link,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{Icon, icon_button_sized};

/// Render selectable message text with fenced code blocks (with Copy button), headings,
/// tables, inline `` `code` ``, `**bold**`, `*italic*`, `__underline__`, `~~struck~~`,
/// `@mention` accent pills, and clickable links.
/// Without `link` (private messages) no link is ever looked up.
pub(super) fn render_rich_message_body(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    // Fast path for plain text without markdown syntax or mentions
    if !text.contains("```")
        && !text.contains('`')
        && !text.contains(['*', '@', '#', '|'])
        && !text.contains("__")
        && !text.contains("~~")
        && !text.contains("://")
    {
        ui.add(
            egui::Label::new(
                egui::RichText::new(text)
                    .size(theme.typography.body)
                    .color(c.text),
            )
            .wrap()
            .selectable(true),
        );
        return;
    }

    // Split by fenced code blocks (```lang\n...\n```)
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(start) = rest.find("```") {
            let before = &rest[..start];
            if !before.trim().is_empty() {
                render_blocks(ui, theme, before, link.as_deref_mut(), actions);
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
                render_blocks(ui, theme, &rest[start..], link.as_deref_mut(), actions);
                break;
            }
        } else {
            render_blocks(ui, theme, rest, link.as_deref_mut(), actions);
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

/// A part of the message that has its own lines.
#[derive(Debug, PartialEq, Eq)]
enum Block<'a> {
    Text(&'a str),
    Heading(usize, &'a str),
    /// The first row is the header.
    Table(Vec<Vec<String>>),
}

/// The cells of a table row; `\|` is a bar inside a cell.
fn table_cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let mut cells = vec![String::new()];
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let last = cells.len() - 1;
        match c {
            '\\' if chars.peek() == Some(&'|') => cells[last].extend(chars.next()),
            '|' if chars.peek().is_some() => cells.push(String::new()),
            '|' => {}
            c => cells[last].push(c),
        }
    }
    for cell in &mut cells {
        *cell = cell.trim().to_owned();
    }
    cells
}

/// `| --- | :-: |`, the line that makes the one above it a table header.
fn table_rule_columns(line: &str) -> Option<usize> {
    if !line.contains('|') || !line.contains('-') {
        return None;
    }
    let cells = table_cells(line);
    cells
        .iter()
        .all(|cell| {
            let dashes = cell.strip_prefix(':').unwrap_or(cell);
            let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
            !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
        })
        .then_some(cells.len())
}

/// `## Title`: the level and the title.
fn heading(line: &str) -> Option<(usize, &str)> {
    let title = line.trim_start_matches(' ');
    if line.len() - title.len() > 3 {
        return None;
    }
    let text = title.trim_start_matches('#');
    let level = title.len() - text.len();
    if !(1..=6).contains(&level) || !text.starts_with([' ', '\t']) {
        return None;
    }
    let text = text.trim();
    let open = text.trim_end_matches('#');
    // Closing marks count only after a space: `C#` keeps its mark.
    let text = if open.is_empty() || open.ends_with([' ', '\t']) {
        open.trim_end()
    } else {
        text
    };
    (!text.is_empty()).then_some((level, text))
}

fn parse_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    let (mut pos, mut plain_start) = (0usize, 0usize);
    while let Some(line) = lines.next() {
        let start = pos;
        pos += line.len();
        let block = if let Some((level, title)) = heading(line) {
            Block::Heading(level, title)
        } else if line.contains('|')
            && let Some(columns) = lines.peek().and_then(|rule| table_rule_columns(rule))
            && let header = table_cells(line)
            && header.len() == columns
        {
            pos += lines.next().map_or(0, str::len);
            let mut rows = vec![header];
            while let Some(row) =
                lines.next_if(|row| !row.trim().is_empty() && heading(row).is_none())
            {
                pos += row.len();
                let mut cells = table_cells(row);
                cells.truncate(columns);
                rows.push(cells);
            }
            Block::Table(rows)
        } else {
            continue;
        };
        blocks.push(Block::Text(&text[plain_start..start]));
        blocks.push(block);
        plain_start = pos;
    }
    blocks.push(Block::Text(&text[plain_start..]));
    // The line break next to a heading or table is not an empty line.
    let last = blocks.len() - 1;
    for (i, block) in blocks.iter_mut().enumerate() {
        if let Block::Text(run) = block
            && i < last
        {
            *run = run.strip_suffix('\n').unwrap_or(run);
        }
    }
    blocks.retain(|block| !matches!(block, Block::Text(run) if run.trim().is_empty()));
    blocks
}

/// How a run of text looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Look {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

/// Longer marks first: `**` is not two `*`.
const MARKS: [&str; 4] = ["**", "__", "~~", "*"];

impl Look {
    fn mark(&mut self, index: usize) -> &mut bool {
        match index {
            0 => &mut self.bold,
            1 => &mut self.underline,
            2 => &mut self.strike,
            _ => &mut self.italic,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind<'a> {
    Text,
    Code,
    Mention,
    Link { url: &'a str, image: bool },
}

/// One run of message text with a single look.
#[derive(Debug, PartialEq, Eq)]
struct Span<'a> {
    text: &'a str,
    look: Look,
    kind: Kind<'a>,
}

/// Where the mark at the start of `rest` is closed: the length of the text between.
fn closing_mark(rest: &str, mark: &str) -> Option<usize> {
    let inner = &rest[mark.len()..];
    let mut from = 0;
    while let Some(at) = inner[from..].find(mark) {
        let end = from + at;
        let before = inner[..end].chars().next_back();
        // `*` must not take half of a `**`.
        let single = mark != "*" || !inner[end + 1..].starts_with('*') && before != Some('*');
        if single && before.is_some_and(|c| !c.is_whitespace()) {
            return Some(end);
        }
        from = end + mark.len();
        if mark == "*" && inner[from..].starts_with('*') {
            from += 1;
        }
    }
    None
}

/// Splits `text` into formatted runs. Marks inside a run of the same mark stay text.
fn parse_spans(text: &str, look: Look) -> Vec<Span<'_>> {
    let plain = |text| Span {
        text,
        look,
        kind: Kind::Text,
    };
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    // A mark that is never closed again is not searched for a second time.
    let mut unclosed = [false; MARKS.len()];
    while i < bytes.len() {
        let rest = &text[i..];
        // What starts here, and how many bytes it takes.
        let mut found: Option<(Vec<Span<'_>>, usize)> = None;
        if matches!(bytes[i], b'[' | b'!')
            && let Some(link) = markdown_link(rest)
        {
            let span = Span {
                text: if link.label.is_empty() {
                    link.url
                } else {
                    link.label
                },
                look,
                kind: Kind::Link {
                    url: link.url,
                    image: link.image,
                },
            };
            found = Some((vec![span], link.len));
        } else if matches!(bytes[i], b'h' | b'H')
            && is_link_boundary(text, i)
            && let Some(len) = autolink_len(rest)
        {
            let url = &rest[..len];
            let span = Span {
                text: url,
                look,
                kind: Kind::Link { url, image: false },
            };
            found = Some((vec![span], len));
        } else if bytes[i] == b'`'
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            let span = Span {
                text: &rest[1..=end],
                look,
                kind: Kind::Code,
            };
            found = Some((vec![span], end + 2));
        } else if let Some(m) = MARKS.iter().position(|mark| rest.starts_with(mark)) {
            let mark = MARKS[m];
            let mut inner_look = look;
            let opens = rest[mark.len()..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
                // `snake__case__name` is a word, not underlined.
                && (mark != "__" || i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
            if opens && !unclosed[m] && !std::mem::replace(inner_look.mark(m), true) {
                if let Some(end) = closing_mark(rest, mark) {
                    let inner = &rest[mark.len()..][..end];
                    found = Some((parse_spans(inner, inner_look), end + 2 * mark.len()));
                } else {
                    unclosed[m] = true;
                }
            }
            if found.is_none() {
                i += mark.len();
                continue;
            }
        } else if bytes[i] == b'@' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let name = rest[1..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            if name > 0 {
                let span = Span {
                    text: &rest[..=name],
                    look,
                    kind: Kind::Mention,
                };
                found = Some((vec![span], name + 1));
            }
        }
        match found {
            Some((run, len)) => {
                if i > plain_start {
                    spans.push(plain(&text[plain_start..i]));
                }
                spans.extend(run);
                i += len;
                plain_start = i;
            }
            None => i += rest.chars().next().map_or(1, char::len_utf8),
        }
    }
    if plain_start < text.len() {
        spans.push(plain(&text[plain_start..]));
    }
    spans
}

fn render_blocks(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let size = theme.typography.body;
    for block in parse_blocks(text) {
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
        }
    }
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

    /// Runs as `kind+look:text`, short enough to compare at a glance.
    fn runs(text: &str) -> Vec<String> {
        parse_spans(text, Look::default())
            .iter()
            .map(|span| {
                let kind = match span.kind {
                    Kind::Text => String::new(),
                    Kind::Code => "code ".to_owned(),
                    Kind::Mention => "mention ".to_owned(),
                    Kind::Link { url, .. } => format!("<{url}> "),
                };
                let looks = [
                    (span.look.bold, 'b'),
                    (span.look.italic, 'i'),
                    (span.look.underline, 'u'),
                    (span.look.strike, 's'),
                ];
                let look: String = looks.iter().filter(|l| l.0).map(|l| l.1).collect();
                format!("{kind}{look}:{}", span.text)
            })
            .collect()
    }

    #[test]
    fn spans_keep_text_around_links() {
        assert_eq!(
            runs("Hi @bob, **see https://a.example/x** or [docs](https://b.example)."),
            [
                ":Hi ",
                "mention :@bob",
                ":, ",
                "b:see ",
                "<https://a.example/x> b:https://a.example/x",
                ": or ",
                "<https://b.example> :docs",
                ":."
            ]
        );
        assert_eq!(
            runs("`https://a.example` é"),
            ["code :https://a.example", ": é"]
        );
        assert_eq!(
            runs("[x](javascript:alert(1))"),
            [":[x](javascript:alert(1))"]
        );
    }

    #[test]
    fn marks_format_text_and_unclosed_ones_stay() {
        assert_eq!(
            runs("~~old~~ *new* __line__ **a *b* ~~c~~**"),
            [
                "s:old", ": ", "i:new", ": ", "u:line", ": ", "b:a ", "bi:b", "b: ", "bs:c"
            ]
        );
        for text in [
            "2 * 3 * 4",
            "~~open",
            "a ** b **",
            "snake__case__name",
            "****",
            "~~ é ~~",
            "*",
        ] {
            assert_eq!(runs(text), [format!(":{text}")], "{text}");
        }
        let started = std::time::Instant::now();
        runs(&" *a **b ~~c __d".repeat(20_000));
        assert!(started.elapsed().as_secs() < 2);
    }

    #[test]
    fn headings_and_tables_are_blocks() {
        let row = |cells: &[&str]| cells.iter().map(|&c| c.to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_blocks("hi\n## C# ##\nx\n| a | b |\n|---|:-:|\n| 1 \\| 2 | |\n|3|\n\nend"),
            [
                Block::Text("hi"),
                Block::Heading(2, "C#"),
                Block::Text("x"),
                Block::Table(vec![row(&["a", "b"]), row(&["1 | 2", ""]), row(&["3"])]),
                Block::Text("\nend"),
            ]
        );
        for text in [
            "#channel",
            "####### x",
            "#",
            "a | b\n--- | --- | ---",
            "a | b",
            "    # x",
        ] {
            assert_eq!(parse_blocks(text), [Block::Text(text)], "{text}");
        }
    }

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
