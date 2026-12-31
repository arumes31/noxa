//! Message text: markdown, code blocks and mentions.

use egui::{CornerRadius, Ui, vec2};

use crate::model::{UiAction, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{Icon, icon_button_sized};

/// Render selectable message text with fenced code blocks (with Copy button),
/// inline `` `code` ``, `**bold**`, and `@mention` accent pills.
pub(super) fn render_rich_message_body(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    // Fast path for plain text without markdown syntax or mentions
    if !text.contains("```") && !text.contains('`') && !text.contains("**") && !text.contains('@') {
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
                render_inline_formatted_text(ui, theme, before);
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
                render_inline_formatted_text(ui, theme, &rest[start..]);
                break;
            }
        } else {
            render_inline_formatted_text(ui, theme, rest);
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

fn render_inline_formatted_text(ui: &mut Ui, theme: &Theme, text: &str) {
    let c = &theme.colors;
    let mut job = egui::text::LayoutJob::default();
    let normal_fmt = egui::TextFormat {
        font_id: theme.typography.body_font(theme.typography.body),
        color: c.text,
        ..Default::default()
    };
    let bold_fmt = egui::TextFormat {
        font_id: theme.typography.bold_font(theme.typography.body),
        color: c.text,
        ..Default::default()
    };
    let code_fmt = egui::TextFormat {
        font_id: theme.typography.mono_font(theme.typography.sm),
        color: c.accent,
        background: c.bg_panel,
        ..Default::default()
    };
    let mention_fmt = egui::TextFormat {
        font_id: theme.typography.semibold_font(theme.typography.body),
        color: c.accent,
        background: c.accent_dim,
        ..Default::default()
    };

    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    while i < bytes.len() {
        // Inline `code`
        if bytes[i] == b'`'
            && let Some(rel_end) = text[i + 1..].find('`')
            && rel_end > 0
        {
            if i > plain_start {
                job.append(&text[plain_start..i], 0.0, normal_fmt.clone());
            }
            job.append(&text[i + 1..i + 1 + rel_end], 0.0, code_fmt.clone());
            i = i + 2 + rel_end;
            plain_start = i;
            continue;
        }
        // Inline **bold**
        if bytes[i] == b'*'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = text[i + 2..].find("**")
            && rel_end > 0
        {
            if i > plain_start {
                job.append(&text[plain_start..i], 0.0, normal_fmt.clone());
            }
            job.append(&text[i + 2..i + 2 + rel_end], 0.0, bold_fmt.clone());
            i = i + 4 + rel_end;
            plain_start = i;
            continue;
        }
        // @mention pill (preceded by start or whitespace)
        if bytes[i] == b'@' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + 1 {
                if i > plain_start {
                    job.append(&text[plain_start..i], 0.0, normal_fmt.clone());
                }
                job.append(&text[i..end], 0.0, mention_fmt.clone());
                i = end;
                plain_start = i;
                continue;
            }
        }
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    if plain_start < text.len() {
        job.append(&text[plain_start..], 0.0, normal_fmt);
    }

    ui.add(egui::Label::new(job).wrap().selectable(true));
}
