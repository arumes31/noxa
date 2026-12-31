//! Message text: markdown, code blocks, mentions and links.

use egui::{CornerRadius, Id, Ui, vec2};

use super::link_preview::{LinkContext, link_hover_card};
use crate::model::{
    UiAction, autolink_len, has_hover_card, is_link_boundary, link_host, markdown_link,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{Icon, icon_button_sized};

/// Render selectable message text with fenced code blocks (with Copy button),
/// inline `` `code` ``, `**bold**`, `@mention` accent pills, and clickable links.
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
        && !text.contains("**")
        && !text.contains('@')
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
                render_inline_formatted_text(ui, theme, before, link.as_deref_mut(), actions);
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
                render_inline_formatted_text(
                    ui,
                    theme,
                    &rest[start..],
                    link.as_deref_mut(),
                    actions,
                );
                break;
            }
        } else {
            render_inline_formatted_text(ui, theme, rest, link.as_deref_mut(), actions);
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

/// One run of message text with a single look.
#[derive(Debug, PartialEq, Eq)]
enum Span<'a> {
    Text(&'a str),
    Bold(&'a str),
    Code(&'a str),
    Mention(&'a str),
    Link {
        label: &'a str,
        url: &'a str,
        bold: bool,
        image: bool,
    },
}

/// Splits `text` into formatted runs. With `bold`, only links are looked for.
fn parse_spans(text: &str, bold: bool) -> Vec<Span<'_>> {
    let plain = |run| {
        if bold {
            Span::Bold(run)
        } else {
            Span::Text(run)
        }
    };
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    while i < bytes.len() {
        let rest = &text[i..];
        // What starts here, and how many bytes it takes.
        let mut found: Option<(Vec<Span<'_>>, usize)> = None;
        if matches!(bytes[i], b'[' | b'!')
            && let Some(link) = markdown_link(rest)
        {
            let label = if link.label.is_empty() {
                link.url
            } else {
                link.label
            };
            let span = Span::Link {
                label,
                url: link.url,
                bold,
                image: link.image,
            };
            found = Some((vec![span], link.len));
        } else if matches!(bytes[i], b'h' | b'H')
            && is_link_boundary(text, i)
            && let Some(len) = autolink_len(rest)
        {
            let url = &rest[..len];
            let span = Span::Link {
                label: url,
                url,
                bold,
                image: false,
            };
            found = Some((vec![span], len));
        } else if !bold
            && bytes[i] == b'`'
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            found = Some((vec![Span::Code(&rest[1..=end])], end + 2));
        } else if !bold
            && let Some(inner) = rest.strip_prefix("**")
            && let Some(end) = inner.find("**")
            && end > 0
        {
            found = Some((parse_spans(&inner[..end], true), end + 4));
        } else if !bold && bytes[i] == b'@' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let name = rest[1..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            if name > 0 {
                found = Some((vec![Span::Mention(&rest[..=name])], name + 1));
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

fn render_inline_formatted_text(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    mut link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let fmt = |span: &Span<'_>| {
        let mut format = egui::TextFormat {
            font_id: theme.typography.body_font(theme.typography.body),
            color: c.text,
            ..Default::default()
        };
        match span {
            Span::Text(_) | Span::Link { .. } => {}
            Span::Bold(_) => format.font_id = theme.typography.bold_font(theme.typography.body),
            Span::Code(_) => {
                format.font_id = theme.typography.mono_font(theme.typography.sm);
                format.color = c.accent;
                format.background = c.bg_panel;
            }
            Span::Mention(_) => {
                format.font_id = theme.typography.semibold_font(theme.typography.body);
                format.color = c.accent;
                format.background = c.accent_dim;
            }
        }
        format
    };
    let show = |ui: &mut Ui, job: &mut egui::text::LayoutJob| {
        if !job.is_empty() {
            ui.add(
                egui::Label::new(std::mem::take(job))
                    .wrap()
                    .selectable(true),
            );
        }
    };

    let spans = parse_spans(text, false);
    let has_links = spans.iter().any(|s| matches!(s, Span::Link { .. }));
    let mut render = |ui: &mut Ui| {
        let mut job = egui::text::LayoutJob::default();
        for span in &spans {
            match *span {
                Span::Text(run) | Span::Bold(run) | Span::Code(run) | Span::Mention(run) => {
                    job.append(run, 0.0, fmt(span));
                }
                Span::Link {
                    label,
                    url,
                    bold,
                    image,
                } => {
                    show(ui, &mut job);
                    let context = link
                        .as_deref_mut()
                        .filter(|_| !image && has_hover_card(url));
                    render_link(ui, theme, (label, url, bold), context, actions);
                }
            }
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
    (label, url, bold): (&str, &str, bool),
    link: Option<&mut LinkContext<'_>>,
    actions: &mut Vec<UiAction>,
) {
    let font = if bold {
        theme.typography.bold_font(theme.typography.body)
    } else {
        theme.typography.body_font(theme.typography.body)
    };
    let resp = ui.link(
        egui::RichText::new(label)
            .font(font.clone())
            .color(theme.colors.accent),
    );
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
    fn spans_keep_text_around_links() {
        assert_eq!(
            parse_spans(
                "Hi @bob, **see https://a.example/x** or [docs](https://b.example).",
                false
            ),
            [
                Span::Text("Hi "),
                Span::Mention("@bob"),
                Span::Text(", "),
                Span::Bold("see "),
                Span::Link {
                    label: "https://a.example/x",
                    url: "https://a.example/x",
                    bold: true,
                    image: false
                },
                Span::Text(" or "),
                Span::Link {
                    label: "docs",
                    url: "https://b.example",
                    bold: false,
                    image: false
                },
                Span::Text("."),
            ]
        );
        assert_eq!(
            parse_spans("`https://a.example` é", false),
            [Span::Code("https://a.example"), Span::Text(" é")]
        );
        assert_eq!(
            parse_spans("[x](javascript:alert(1))", false),
            [Span::Text("[x](javascript:alert(1))")]
        );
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
