//! Login, bookmarks, recents, guest/passkey auth, TOFU fingerprint verification,
//! and server rules acceptance screen (`login.css` + `login-background.js`).

use std::collections::HashSet;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Pos2, Rect, Response, ScrollArea, Sense, Shape,
    Stroke, StrokeKind, TextEdit, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, text::LayoutJob,
    vec2,
};
use noxa_client::TrustStatus;
use zeroize::Zeroize as _;

use crate::animations::AnimationClock;
use crate::model::{
    LoginErrorField, UiAction, UiState, UpdaterPhase, sanitize_display_text,
    sanitize_multiline_text,
};
use crate::theme::{Theme, ThemeId, rgb};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, button_enabled, named_region, paint_icon,
    paint_noxa_logo_image, toggle_switch,
};

const LOGIN_TEXT: Color32 = rgb(0xeaf6fa);
const LOGIN_LABEL: Color32 = rgb(0xc6dce6);
const LOGIN_MUTED: Color32 = rgb(0xa1bac7);
const LOGIN_PLACEHOLDER: Color32 = rgb(0x93afbc);
const LOGIN_BORDER: Color32 = rgb(0x34535f);
const LOGIN_CARD_BORDER: Color32 = rgb(0x294652);
const LOGIN_STAR: Color32 = rgb(0xffc65d);
const LOGIN_EDIT_BG: Color32 = rgb(0x102d42);
const LOGIN_ERROR_CORAL: Color32 = rgb(0xffb0b8);
const LOGIN_ACCENT_HOVER: Color32 = rgb(0xa0f5fa);
const LOGIN_ACCENT_ACTIVE: Color32 = rgb(0x44ccdb);
const LOGIN_ON_ACCENT: Color32 = rgb(0x06212b);

const fn is_aurora_theme(id: ThemeId) -> bool {
    matches!(
        id,
        ThemeId::Midnight | ThemeId::ArcticDark | ThemeId::ConsoleDark
    )
}

/// Render the login & connection onboarding screen (1:1 port of `login.css` + `login-background.js`).
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let viewport = ui.max_rect();
    ui.painter()
        .rect_filled(viewport, CornerRadius::ZERO, c.login_bg);

    // Decorative aurora wave + vertical data-rain background on dark themes.
    // Under `reduce_motion`, start paused (`login-background.js`), while keeping
    // the Play/Pause button visible so the user can manually override it.
    let show_aurora = is_aurora_theme(theme.id);
    if show_aurora {
        let rm_sync_id = Id::unique("login-reduce-motion-sync");
        let last_rm = ui.ctx().data(|d| d.get_temp::<bool>(rm_sync_id));
        if last_rm != Some(anim.reduce_motion()) {
            if anim.reduce_motion() {
                state.login.motion_paused = true;
            }
            ui.ctx()
                .data_mut(|d| d.insert_temp(rm_sync_id, anim.reduce_motion()));
        }

        let phase_id = Id::unique("login-aurora-phase");
        let now_secs = anim.elapsed_secs();
        let (mut last_secs, mut phase) = ui.ctx().data(|d| {
            d.get_temp::<(f64, f32)>(phase_id)
                .unwrap_or((now_secs, 0.0))
        });
        if !state.login.motion_paused {
            let dt = (now_secs - last_secs).clamp(0.0, 0.1) as f32;
            phase += dt * 0.7;
        }
        last_secs = now_secs;
        ui.ctx()
            .data_mut(|d| d.insert_temp(phase_id, (last_secs, phase)));
        paint_aurora_rain(ui, viewport, phase);
    }

    named_region(ui, "login-screen", Role::Main, "Connect to server", |ui| {
        ScrollArea::vertical()
            .id_salt("login-screen-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let scroll_origin_y = ui.min_rect().top();
                // Top action strip: Check for Updates (top-left) + Pause / Play motion toggle (top-right)
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    if login_update_button(ui, theme, state.updater.phase == UpdaterPhase::Checking)
                        .clicked()
                    {
                        actions.push(UiAction::OpenUpdaterModal);
                        if !matches!(
                            state.updater.phase,
                            UpdaterPhase::Checking
                                | UpdaterPhase::Downloading
                                | UpdaterPhase::Verifying
                                | UpdaterPhase::Installing
                                | UpdaterPhase::ReadyToRestart
                        ) {
                            actions.push(UiAction::CheckForUpdates);
                        }
                    }
                    if show_aurora {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(24.0);
                            if login_motion_toggle(ui, theme, state.login.motion_paused).clicked() {
                                state.login.motion_paused = !state.login.motion_paused;
                            }
                        });
                    }
                });

                // Exact `.login-shell`: width 26.286rem (368px outer -> 308px inner with 30px padding),
                // ZERO drop shadow (`login.css`), vertically centered using last frame's measured height
                // keyed per card mode so switching from TOFU/Rules to Connect never inherits a stale height,
                // with identity/version footnote anchored cleanly to the bottom of the viewport.
                let (card_mode, default_card_h): (u8, f32) = if state.login.tofu_prompt.is_some() {
                    (1, 340.0)
                } else if state.login.rules_prompt.is_some() {
                    (2, 440.0)
                } else {
                    (0, 560.0)
                };
                let card_h_id = Id::unique(("login-card-measured-h", card_mode));
                let measured_card_h = ui
                    .ctx()
                    .data(|d| d.get_temp::<f32>(card_h_id))
                    .unwrap_or(default_card_h);
                let header_and_footer_h = 104.0;
                let top_pad =
                    ((viewport.height() - measured_card_h - header_and_footer_h) * 0.48).max(12.0);
                ui.add_space(top_pad);

                ui.vertical_centered(|ui| {
                    let narrow = viewport.width() <= 520.0;
                    let pad = if narrow { 24 } else { 30 };
                    let card_outer_w = 368.0_f32.min((ui.available_width() - 40.0).max(260.0));
                    let card_inner_w = (card_outer_w - f32::from(pad * 2)).max(212.0);
                    let card_border = if show_aurora {
                        LOGIN_CARD_BORDER
                    } else {
                        c.login_border
                    };

                    let card_resp = egui::Frame::NONE
                        .fill(c.login_card)
                        .stroke(Stroke::new(1.0, card_border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(egui::Margin::same(pad))
                        .show(ui, |ui| {
                            ui.set_width(card_inner_w);

                            if let Some(tofu) = state.login.tofu_prompt.clone() {
                                render_tofu_card(ui, theme, &tofu, actions);
                                return;
                            }

                            if state.login.rules_prompt.is_some() {
                                render_rules_card(ui, theme, state, actions);
                                return;
                            }

                            render_connect_form(ui, theme, state, actions, card_inner_w);
                        });
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(card_h_id, card_resp.response.rect.height());
                    });

                    // Anchor centered identity & version footnote to bottom of viewport (`login.css`)
                    // using content-space coordinates from the scroll origin so scrolling never expands the spacer.
                    let used_h = (ui.cursor().top() - scroll_origin_y).max(0.0);
                    let remaining_to_bottom = (viewport.height() - used_h - 34.0).max(20.0);
                    ui.add_space(remaining_to_bottom);
                    render_identity_footer(ui, theme, state);
                    ui.add_space(10.0);
                });
            });
    });
}

/// Explicit user toggle of "Remember passwords" scoped to a `(addr, nickname)` pair
/// so switching connections can never overwrite or delete another account's saved credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RememberOverride {
    addr: String,
    nickname: String,
    remember: bool,
}

/// Human-readable classification for a raw server/transport login error (`CONN-015`, `CONN-016`, `START-010`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedLoginError {
    pub category: &'static str,
    pub summary: String,
    pub field: Option<LoginErrorField>,
    pub offer_update: bool,
    pub technical_details: Option<String>,
}

/// Redact obvious inline secret values before displaying raw technical error details.
pub fn redact_error_secrets(raw: &str) -> String {
    // Normalize tabs to spaces before `sanitize_display_text` strips control
    // characters so `Bearer\t<token>` and `password:\t<secret>` stay tokenized.
    let mut out = sanitize_display_text(&raw.replace('\t', " "));

    // 0. Redact PEM private key blocks (`-----BEGIN ... PRIVATE KEY-----...`).
    loop {
        let upper = out.to_ascii_uppercase();
        let Some(begin_idx) = upper.find("-----BEGIN ") else {
            break;
        };
        let Some(hdr_end_rel) = upper[begin_idx..].find("PRIVATE KEY-----") else {
            break;
        };
        let after_hdr = begin_idx + hdr_end_rel + "PRIVATE KEY-----".len();
        let block_end = if let Some(end_rel) = upper[after_hdr..].find("-----END ") {
            let end_start = after_hdr + end_rel;
            upper[end_start..]
                .find("PRIVATE KEY-----")
                .map_or(out.len(), |r| end_start + r + "PRIVATE KEY-----".len())
        } else {
            out.len()
        };
        out.replace_range(begin_idx..block_end, "[redacted private key]");
    }

    // 1. Redact URL userinfo credentials (`scheme://user:secret@host`,
    //    `scheme://user:p/w@host/`, and `scheme://token@host`) and invite URL
    //    fragments (`noxa://host/invite#secret`, `https://host/invite/...#secret`).
    let mut url_from = 0;
    while let Some(scheme_rel) = out[url_from..].find("://") {
        let scheme_sep = url_from + scheme_rel;
        let scheme_start = out[url_from..scheme_sep]
            .char_indices()
            .rfind(|&(_, c)| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.'))
            .map_or(url_from, |(r, c)| url_from + r + c.len_utf8());
        let is_noxa_scheme = out[scheme_start..scheme_sep].eq_ignore_ascii_case("noxa");
        let after_scheme = scheme_sep + 3;
        // Do not terminate URL scanning at `,` or `;` because both are valid
        // characters inside URL userinfo passwords (`https://alice:a,b@host/`).
        let url_end = out[after_scheme..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}'))
            .map_or(out.len(), |r| after_scheme + r);
        let before_qf = out[after_scheme..url_end]
            .find(['?', '#'])
            .map_or(url_end, |r| after_scheme + r);
        let first_slash = out[after_scheme..before_qf]
            .find('/')
            .map_or(before_qf, |r| after_scheme + r);
        let mut cursor = first_slash;
        if let Some(at_rel) = out[after_scheme..before_qf].rfind('@') {
            let at_idx = after_scheme + at_rel;
            let userinfo = &out[after_scheme..at_idx];
            // If a `/` appeared before `@`, only treat this as userinfo when a
            // `user:` prefix came before the slash (e.g. `https://user:p/w@host/`),
            // and the segment between `:` and `/` is not purely a numeric port
            // (avoiding false positives on `https://example.com:8080/users/alice@example.com`).
            let slash_before_at = userinfo.find('/');
            let colon_before_at = userinfo.find(':');
            let valid_userinfo = match slash_before_at {
                None => true,
                Some(s_pos) => colon_before_at.is_some_and(|c_pos| {
                    if c_pos >= s_pos {
                        return false;
                    }
                    let between = &userinfo[c_pos + 1..s_pos];
                    let looks_like_port =
                        !between.is_empty() && between.bytes().all(|b| b.is_ascii_digit());
                    !looks_like_port
                }),
            };
            if valid_userinfo {
                let secret_start = match colon_before_at {
                    Some(colon_rel) => after_scheme + colon_rel + 1,
                    None => after_scheme,
                };
                if secret_start < at_idx && &out[secret_start..at_idx] != "[redacted]" {
                    out.replace_range(secret_start..at_idx, "[redacted]");
                    cursor = secret_start + "[redacted]".len() + 1;
                }
            }
        }
        // Only redact `#<secret>` fragment on noxa:// or /invite URLs so regular docs anchors stay readable.
        let url_end = out[cursor..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            })
            .map_or(out.len(), |r| cursor + r);
        if let Some(hash_rel) = out[cursor..url_end].find('#') {
            let path_part = &out[cursor..cursor + hash_rel];
            let is_invite_url =
                is_noxa_scheme || path_part.to_ascii_lowercase().contains("/invite");
            let frag_start = cursor + hash_rel + 1;
            if is_invite_url && frag_start < url_end && &out[frag_start..url_end] != "[redacted]" {
                out.replace_range(frag_start..url_end, "[redacted]");
                url_from = frag_start + "[redacted]".len();
                continue;
            }
        }
        url_from = url_end.max(cursor);
    }

    // 1b. Redact standalone `invite...#<secret>` tokens without a URL scheme.
    let mut inv_from = 0;
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(rel) = lower[inv_from..].find("invite") else {
            break;
        };
        let inv_idx = inv_from + rel;
        let tok_end = out[inv_idx..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            })
            .map_or(out.len(), |r| inv_idx + r);
        if let Some(hash_rel) = out[inv_idx..tok_end].find('#') {
            let frag_start = inv_idx + hash_rel + 1;
            if frag_start < tok_end && &out[frag_start..tok_end] != "[redacted]" {
                out.replace_range(frag_start..tok_end, "[redacted]");
                inv_from = frag_start + "[redacted]".len();
                continue;
            }
        }
        inv_from = tok_end.max(inv_idx + 6);
    }

    // 1c. Redact bare `user:pass@host:port` / `user:pass@host.tld` credentials without a scheme
    //     while leaving normal email addresses (`alice@example.com`, no `:`) untouched.
    let mut bare_from = 0;
    while bare_from < out.len() {
        let Some(rel_at) = out[bare_from..].find('@') else {
            break;
        };
        let at_idx = bare_from + rel_at;
        let tok_start = out[..at_idx]
            .char_indices()
            .rfind(|&(_, c)| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '[' | '{' | ',' | ';')
            })
            .map_or(0, |(r, c)| r + c.len_utf8());
        let tok_end = out[at_idx + 1..]
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '/' | '?' | '#' | '"' | '\'' | ')' | ']' | '}' | ',' | ';'
                    )
            })
            .map_or(out.len(), |r| at_idx + 1 + r);
        let left = &out[tok_start..at_idx];
        let host = &out[at_idx + 1..tok_end];
        let host_looks_valid = !host.is_empty()
            && (host.contains('.')
                || host.eq_ignore_ascii_case("localhost")
                || host.rsplit_once(':').is_some_and(|(h, p)| {
                    !h.is_empty() && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
                }));
        if !left.contains("://")
            && host_looks_valid
            && let Some(colon_rel) = left.find(':')
            && colon_rel > 0
        {
            let secret_start = tok_start + colon_rel + 1;
            if secret_start < at_idx && &out[secret_start..at_idx] != "[redacted]" {
                out.replace_range(secret_start..at_idx, "[redacted]");
                bare_from = secret_start + "[redacted]".len() + 1;
                continue;
            }
        }
        bare_from = at_idx + 1;
    }

    // 2. Redact key=value, key = value, key: value, JSON `"key":"value"`, escaped
    //    JSON `\"key\":\"value\"`, `Authorization: <scheme> <credentials>`,
    //    `Cookie: ...`, and `Bearer <token>`.
    //    Tuple: `(stem, is_auth_header, is_multiword_password)`
    const KEY_STEMS: &[(&str, bool, bool)] = &[
        ("authorization", true, false),
        ("server_password", false, true),
        ("password", false, true),
        ("passwd", false, true),
        ("passphrase", false, true),
        ("pwd", false, true),
        ("private_key", false, false),
        ("private-key", false, false),
        ("x25519_private", false, false),
        ("access_token", false, false),
        ("refresh_token", false, false),
        ("token", false, false),
        ("secret", false, false),
        ("api_key", false, false),
        ("api-key", false, false),
        ("apikey", false, false),
        ("set-cookie", false, false),
        ("cookie", false, false),
        ("session_id", false, false),
        ("sessionid", false, false),
        ("session", false, false),
        ("otp", false, false),
        ("totp", false, false),
        ("mfa_code", false, false),
    ];

    const AUTH_SCHEMES: &[&str] = &[
        "basic",
        "bearer",
        "digest",
        "token",
        "negotiate",
        "ntlm",
        "oauth",
        "hoba",
        "mutual",
        "aws4-hmac-sha256",
    ];

    // Common prose status words following `token:` / `password:` / `session:` in
    // English error sentences (e.g. `the token: expired at 12:00`), never real secrets.
    const PROSE_STATUS_WORDS: &[&str] = &[
        "expired",
        "invalid",
        "missing",
        "revoked",
        "required",
        "mismatch",
        "rejected",
        "unavailable",
        "incorrect",
        "wrong",
        "failed",
        "error",
        "empty",
        "denied",
        "disabled",
        "unknown",
        "not",
        "cannot",
        "must",
    ];

    // Common English words following `bearer` in prose (`bearer of bad news`).
    const BEARER_PROSE_WORDS: &[&str] = &[
        "of", "in", "on", "at", "to", "for", "with", "the", "a", "an", "is", "was", "are", "from",
        "by",
    ];

    let skip_inline_ws = |s: &str, mut idx: usize| -> usize {
        while let Some(ch) = s[idx..].chars().next() {
            if ch.is_whitespace() && !matches!(ch, '\n' | '\r') {
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        idx
    };

    let next_char_boundary = |s: &str, idx: usize| -> usize {
        if idx >= s.len() {
            s.len()
        } else {
            idx + s[idx..].chars().next().map_or(1, char::len_utf8)
        }
    };

    for &(stem, is_auth_header, is_password_stem) in KEY_STEMS {
        let mut search_from = 0;
        while search_from < out.len() {
            let lower = out.to_ascii_lowercase();
            let Some(rel) = lower[search_from..].find(stem) else {
                break;
            };
            let key_start = search_from + rel;
            let key_end = key_start + stem.len();

            // Require a non-alphanumeric boundary before the key stem so compound
            // keys (`session_token=`, `client_secret=`, `X-Api-Key:`, `Proxy-Authorization:`)
            // are still redacted while unrelated words are skipped.
            let prev_char = out[..key_start].chars().next_back();
            let valid_before = prev_char.is_none_or(|ch| !ch.is_alphanumeric());
            if !valid_before {
                search_from = key_end;
                continue;
            }

            let mut sep_pos = key_end;
            // Allow optional closing quote (or JSON-escaped `\"`) around quoted keys.
            if out[sep_pos..].starts_with("\\\"") {
                sep_pos += 2;
            } else if out
                .as_bytes()
                .get(sep_pos)
                .is_some_and(|b| matches!(b, b'"' | b'\''))
            {
                sep_pos += 1;
            }
            sep_pos = skip_inline_ws(&out, sep_pos);
            let sep_byte = out.as_bytes().get(sep_pos).copied();
            if !matches!(sep_byte, Some(b'=' | b':')) {
                search_from = key_end;
                continue;
            }
            let sep_is_colon = sep_byte == Some(b':');
            let mut val_start = skip_inline_ws(&out, sep_pos + 1);
            if val_start >= out.len() {
                break;
            }

            let escaped_quote = out[val_start..].starts_with("\\\"");
            let quote = if escaped_quote {
                val_start += 2;
                None
            } else {
                match out.as_bytes().get(val_start).copied() {
                    Some(q @ (b'"' | b'\'')) => {
                        val_start += 1;
                        Some(q)
                    }
                    _ => None,
                }
            };

            if out[val_start..].starts_with("[redacted]") {
                search_from = val_start + "[redacted]".len();
                continue;
            }

            let val_end = if escaped_quote {
                out[val_start..]
                    .find("\\\"")
                    .or_else(|| out[val_start..].find(['\n', '\r']))
                    .map_or(out.len(), |r| val_start + r)
            } else if let Some(q) = quote {
                out[val_start..]
                    .find(|c: char| c as u32 == u32::from(q) || matches!(c, '\n' | '\r'))
                    .map_or(out.len(), |r| val_start + r)
            } else {
                let first_end = out[val_start..]
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(c, '&' | ';' | ',' | ')' | ']' | '}' | '"' | '\'')
                    })
                    .map_or(out.len(), |r| val_start + r);
                let first_tok_lower = out[val_start..first_end].to_ascii_lowercase();
                // Narrowly avoid hiding harmless English prose like `the token: expired at`
                // while NEVER exempting password/passphrase stems (`password: not my real password`
                // or `password: unknown` must always be redacted).
                let is_prose_token_phrase = sep_is_colon
                    && stem == "token"
                    && !is_password_stem
                    && !is_auth_header
                    && (out[..key_start].to_ascii_lowercase().ends_with("the ")
                        || out[..key_start].to_ascii_lowercase().ends_with("a "))
                    && PROSE_STATUS_WORDS.contains(&first_tok_lower.as_str());
                if is_prose_token_phrase {
                    search_from = first_end.max(next_char_boundary(&out, val_start));
                    continue;
                }
                if is_auth_header || first_tok_lower == "bearer" {
                    if AUTH_SCHEMES.contains(&first_tok_lower.as_str()) {
                        let mut cred_start = skip_inline_ws(&out, first_end);
                        if cred_start < out.len() {
                            if out
                                .as_bytes()
                                .get(cred_start)
                                .is_some_and(|b| matches!(b, b'"' | b'\''))
                            {
                                let q = out.as_bytes()[cred_start];
                                cred_start += 1;
                                out[cred_start..]
                                    .find(|c: char| {
                                        c as u32 == u32::from(q) || matches!(c, '\n' | '\r')
                                    })
                                    .map_or(out.len(), |r| cred_start + r)
                            } else {
                                out[cred_start..]
                                    .find(|c: char| {
                                        c.is_whitespace()
                                            || matches!(
                                                c,
                                                '&' | ';' | ',' | ')' | ']' | '}' | '"' | '\''
                                            )
                                    })
                                    .map_or(out.len(), |r| cred_start + r)
                            }
                        } else {
                            first_end
                        }
                    } else {
                        first_end
                    }
                } else if matches!(stem, "cookie" | "set-cookie") && sep_is_colon {
                    // Consume all `;`-separated cookie pairs in a `Cookie:` / `Set-Cookie:` header.
                    let end = out[val_start..]
                        .find(['\n', '\r', '"', '\''])
                        .map_or(out.len(), |r| val_start + r);
                    out[val_start..end].trim_end().len() + val_start
                } else if is_password_stem && sep_is_colon {
                    // Unquoted `password: hunter two` may contain spaces until a delimiter or next key-value pair.
                    let delim_end = out[val_start..]
                        .find(|c: char| {
                            matches!(
                                c,
                                '&' | ';' | ',' | ')' | ']' | '}' | '"' | '\'' | '\n' | '\r'
                            )
                        })
                        .map_or(out.len(), |r| val_start + r);
                    let mut end = delim_end;
                    let mut scan = first_end;
                    while scan < delim_end {
                        let next_tok_start = skip_inline_ws(&out, scan);
                        if next_tok_start >= delim_end {
                            break;
                        }
                        let next_tok_end = out[next_tok_start..delim_end]
                            .find(char::is_whitespace)
                            .map_or(delim_end, |r| next_tok_start + r);
                        let tok = &out[next_tok_start..next_tok_end];
                        if tok.contains('=') || tok.ends_with(':') {
                            end = scan;
                            break;
                        }
                        scan = next_tok_end;
                    }
                    out[val_start..end].trim_end().len() + val_start
                } else {
                    first_end
                }
            };

            if val_end > val_start {
                out.replace_range(val_start..val_end, "[redacted]");
                search_from = val_start + "[redacted]".len();
            } else {
                search_from = next_char_boundary(&out, val_start);
            }
        }
    }

    // 2b. Standalone `Bearer <token>` occurrences outside Authorization headers.
    let mut bearer_from = 0;
    while bearer_from < out.len() {
        let lower = out.to_ascii_lowercase();
        let Some(rel) = lower[bearer_from..].find("bearer ") else {
            break;
        };
        let b_idx = bearer_from + rel;
        let prev_ok = out[..b_idx]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
        if !prev_ok {
            bearer_from = b_idx + "bearer ".len();
            continue;
        }
        let mut val_start = skip_inline_ws(&out, b_idx + "bearer ".len());
        if val_start >= out.len() {
            break;
        }
        let quote = match out.as_bytes().get(val_start).copied() {
            Some(q @ (b'"' | b'\'')) => {
                val_start += 1;
                Some(q)
            }
            _ => None,
        };
        if out[val_start..].starts_with("[redacted]") {
            bearer_from = val_start + "[redacted]".len();
            continue;
        }
        let val_end = if let Some(q) = quote {
            out[val_start..]
                .find(|c: char| c as u32 == u32::from(q) || matches!(c, '\n' | '\r'))
                .map_or(out.len(), |r| val_start + r)
        } else {
            out[val_start..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | ';' | ',' | ')' | ']' | '}' | '"' | '\'')
                })
                .map_or(out.len(), |r| val_start + r)
        };
        if quote.is_none()
            && BEARER_PROSE_WORDS.contains(&out[val_start..val_end].to_ascii_lowercase().as_str())
        {
            bearer_from = val_end.max(next_char_boundary(&out, val_start));
            continue;
        }
        if val_end > val_start {
            out.replace_range(val_start..val_end, "[redacted]");
            bearer_from = val_start + "[redacted]".len();
        } else {
            bearer_from = next_char_boundary(&out, val_start);
        }
    }

    out
}

fn parse_minimum_version(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("client version rejected: installed ")?;
    let (installed, after_inst) = rest.split_once("; required >=")?;
    let (required, tail) = after_inst.split_once("; update noXa to connect")?;
    if !tail.is_empty()
        || installed.is_empty()
        || installed.len() > 100
        || required.is_empty()
        || required.len() > 100
        || !required
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    {
        return None;
    }
    Some((installed, required))
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn starts_with_word_prefix(haystack: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| {
        haystack
            .strip_prefix(p)
            .is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
    })
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let left_ok = start == 0 || !haystack.as_bytes()[start - 1].is_ascii_alphanumeric();
        let right_ok = end == haystack.len() || !haystack.as_bytes()[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        from = end;
    }
    false
}

fn is_dns_reason(reason: &str) -> bool {
    if contains_word(reason, "no such host")
        || contains_word(reason, "server misbehaving")
        || reason.contains("failed to lookup address information")
        || reason.contains("name or service not known")
    {
        return true;
    }
    for seg in [reason].into_iter().chain(reason.split(": ").skip(1)) {
        if let Some(rest) = seg.strip_prefix("lookup ")
            && let Some(colon) = rest.find(": ")
            && colon > 0
        {
            return true;
        }
    }
    false
}

fn is_network_reason(reason: &str) -> bool {
    matches!(
        reason,
        "context deadline exceeded"
            | "i/o timeout"
            | "connection refused"
            | "network is unreachable"
    ) || [
        "dial tcp",
        "dial udp",
        "read tcp",
        "read udp",
        "write tcp",
        "write udp",
        "lookup ",
    ]
    .iter()
    .any(|p| reason.starts_with(p))
        || reason.contains("connection refused")
        || reason.contains("actively refused")
        || reason.contains("i/o timeout")
        || reason.contains("handshake timeout")
        || reason.contains("connection timeout")
        || reason.contains("connect timeout")
        || reason.contains("dial timeout")
        || reason.contains("network timeout")
        || reason.contains("read timeout")
        || reason.contains("write timeout")
        || reason.contains("timed out")
        || reason == "timeout"
        || reason.contains("context deadline exceeded")
        || reason.contains("network is unreachable")
}

fn is_certificate_reason(reason: &str) -> bool {
    [
        "tls:",
        "tls ",
        "x509:",
        "certificate ",
        "server certificate ",
        "trust store ",
    ]
    .iter()
    .any(|p| reason.starts_with(p))
        || [
            "x509:",
            "tls: ",
            "certificate has",
            "certificate is",
            "certificate signed",
            "certificate verify",
            "certificate expired",
            "certificate unknown",
            "fingerprint mismatch",
            "trust store",
        ]
        .iter()
        .any(|pat| {
            reason.find(pat).is_some_and(|idx| {
                idx == 0
                    || matches!(
                        reason.as_bytes()[idx - 1],
                        b':' | b' ' | b'\t' | b'\n' | b'\r'
                    )
            })
        })
}

/// Classify a raw backend/transport login error into a plain-English category,
/// actionable next step, optional target input field, and collapsible technical details,
/// mirroring `client/frontend/src/login-errors.js` and `login-error-messages.js`.
pub fn classify_login_error(raw: &str) -> ClassifiedLoginError {
    let clean = redact_error_secrets(raw.trim());
    let text = clean.strip_prefix("Error: ").unwrap_or(&clean).trim();
    let tech = (!text.is_empty()).then(|| text.to_owned());

    // 1. Minimum client version (`minimumVersion`).
    if let Some((installed, required)) = parse_minimum_version(text) {
        return ClassifiedLoginError {
            category: "Version",
            summary: format!(
                "Your noXa version is {installed}. This server requires {required} or newer. Update noXa, then connect again."
            ),
            field: None,
            offer_update: true,
            technical_details: tech,
        };
    }

    // Strip the native TLS dial wrapper before matching network/auth/ban/cert causes
    // so an offline server (`TLS connection failed: dial tcp ...: connection refused`)
    // never looks like a bad certificate.
    let without_tls =
        strip_prefix_ignore_ascii_case(text, "TLS connection failed: ").unwrap_or(text);
    let reason = without_tls.to_ascii_lowercase();

    // 2. Server password.
    if reason == "invalid server password" {
        return ClassifiedLoginError {
            category: "Authentication",
            summary: "The server password was rejected. Enter this server’s password. It is separate from your account password."
                .to_owned(),
            field: Some(LoginErrorField::ServerPassword),
            offer_update: false,
            technical_details: tech,
        };
    }

    // 3. Account password / credentials.
    if matches!(
        reason.as_str(),
        "invalid credentials" | "account password is incorrect"
    ) {
        return ClassifiedLoginError {
            category: "Authentication",
            summary: "The account login or password was rejected. Check the account login above and enter the password for that account."
                .to_owned(),
            field: Some(LoginErrorField::Password),
            offer_update: false,
            technical_details: tech,
        };
    }

    // 4. Generic authentication failure.
    if reason == "authentication failed" {
        return ClassifiedLoginError {
            category: "Authentication",
            summary: "The server could not authenticate this connection. Check your account login and password, or use the identity registered on this server."
                .to_owned(),
            field: Some(LoginErrorField::Password),
            offer_update: false,
            technical_details: tech,
        };
    }

    // 5. Banned (with or without original-case reason).
    if reason == "banned" {
        return ClassifiedLoginError {
            category: "Authentication",
            summary: "This server has denied access. Contact the server administrator about the ban. Changing the password will not remove it."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }
    if let Some(ban_reason) = strip_prefix_ignore_ascii_case(without_tls, "banned: ") {
        let ban_reason = ban_reason.trim();
        let summary = if ban_reason.is_empty() {
            "This server has denied access. Contact the server administrator about the ban. Changing the password will not remove it."
                .to_owned()
        } else {
            format!(
                "This server has denied access. Reason given: {ban_reason}\nContact the server administrator about the ban. Changing the password will not remove it."
            )
        };
        return ClassifiedLoginError {
            category: "Authentication",
            summary,
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }

    // 6. Rate limit & busy.
    if reason == "too many failed logins, try again later" {
        return ClassifiedLoginError {
            category: "Authentication",
            summary: "Too many login attempts. Wait before trying again, then check your connection details."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }
    if reason == "server is busy, try again in a moment" {
        return ClassifiedLoginError {
            category: "Network",
            summary: "The server is busy checking other sign-ins. Try again in a moment."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }

    // 7. Input validation (no category pill, no technical details for empty address/name).
    if reason == "server address is required" {
        return ClassifiedLoginError {
            category: "",
            summary: "Enter a server address. Enter the hostname or IP address provided by the server administrator."
                .to_owned(),
            field: Some(LoginErrorField::Addr),
            offer_update: false,
            technical_details: None,
        };
    }
    if reason == "nickname is required" {
        return ClassifiedLoginError {
            category: "",
            summary: "Enter an account login or guest name. Use your registered account login, or choose a guest name."
                .to_owned(),
            field: Some(LoginErrorField::Nickname),
            offer_update: false,
            technical_details: None,
        };
    }
    if reason.starts_with("display name must ") {
        return ClassifiedLoginError {
            category: "",
            summary:
                "The public name was rejected. Use 1–64 characters without control characters."
                    .to_owned(),
            field: Some(LoginErrorField::Nickname),
            offer_update: false,
            technical_details: tech,
        };
    }

    // 8. Saved password unavailable.
    if matches!(
        reason.as_str(),
        "saved password is no longer available; enter it again"
            | "saved passwords cannot be unlocked by this os account; enter them again"
            | "password storage is unavailable"
            | "os password protection is unavailable"
    ) {
        return ClassifiedLoginError {
            category: "Authentication",
            summary: "A saved password is no longer available. Re-enter the password for this connection. If both passwords were saved, check both fields."
                .to_owned(),
            field: Some(LoginErrorField::Password),
            offer_update: false,
            technical_details: tech,
        };
    }

    // 9. DNS & Network checked BEFORE generic TLS/certificate so offline/timeout
    //    errors (`TLS connection failed: dial tcp ...: connection refused`,
    //    `TLS handshake timed out`) are classified as Network, not Certificate.
    if is_dns_reason(&reason) {
        return ClassifiedLoginError {
            category: "Name resolution",
            summary: "The server name could not be resolved. Check the spelling of the server address. If it is correct, your DNS or internet connection may be down; try an IP address from the administrator."
                .to_owned(),
            field: Some(LoginErrorField::Addr),
            offer_update: false,
            technical_details: tech,
        };
    }
    if is_network_reason(&reason) {
        return ClassifiedLoginError {
            category: "Network",
            summary: "The connection could not be established. Check the server address, port and network connection. The server may be offline; try again when it is available."
                .to_owned(),
            field: Some(LoginErrorField::Addr),
            offer_update: false,
            technical_details: tech,
        };
    }
    if is_certificate_reason(&reason) {
        return ClassifiedLoginError {
            category: "Secure connection / certificate",
            summary: "The secure connection could not be verified. Check your system clock and ask the server administrator to verify the certificate. Do not bypass an unexpected certificate change."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }

    // 10. Version / serverOutdated.
    if matches!(
        reason.as_str(),
        "unsupported server authorization model; upgrade noxa"
            | "the server is under heavy load; update noxa to connect"
    ) {
        return ClassifiedLoginError {
            category: "Version",
            summary: "This client and server use incompatible authorization versions. Update noXa and ask the administrator to check the server version."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }
    if reason.starts_with("this server needs an update: it does not support secure sign-in") {
        return ClassifiedLoginError {
            category: "Version",
            summary: "This server needs an update: it does not support secure sign-in, so noXa did not sign in. Ask the server administrator to update the noXa server, then connect again."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }

    // 11. Authorization / permission.
    if starts_with_word_prefix(
        &reason,
        &[
            "permission denied",
            "forbidden",
            "not authorized",
            "unauthorized",
            "access denied",
            "insufficient permission",
            "registration required",
            "guests are not allowed",
            "guest access is disabled",
            "invite required",
            "invitation required",
        ],
    ) {
        return ClassifiedLoginError {
            category: "Authorization",
            summary: "The server knows this account but refused access. This is a permission problem, not a password problem. Ask the server administrator to grant access, register the account, or send an invitation."
                .to_owned(),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }

    // 12. Server restarting countdown.
    if let Some(secs_str) = reason
        .strip_prefix("server is restarting; try again in ")
        .and_then(|r| r.strip_suffix(" seconds"))
        && !secs_str.is_empty()
        && secs_str.len() <= 6
        && secs_str.bytes().all(|b| b.is_ascii_digit())
        && let Ok(secs) = secs_str.parse::<u32>()
    {
        let retry_after = secs.clamp(1, 3600);
        return ClassifiedLoginError {
            category: "Network",
            summary: format!(
                "The server is restarting. Connect again in about {retry_after} seconds. Open server tabs reconnect on their own."
            ),
            field: None,
            offer_update: false,
            technical_details: tech,
        };
    }

    // 13. Unknown error: keep redacted text verbatim, no invented category or update CTA.
    ClassifiedLoginError {
        category: "",
        summary: if text.is_empty() {
            "Could not connect to the server.".to_owned()
        } else {
            text.to_owned()
        },
        field: None,
        offer_update: false,
        technical_details: None,
    }
}

fn render_connect_form(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    card_w: f32,
) {
    let c = &theme.colors;
    let is_aurora = is_aurora_theme(theme.id);
    let label_color = if is_aurora { LOGIN_LABEL } else { c.text_dim };
    let muted_color = if is_aurora { LOGIN_MUTED } else { c.text_dim };
    let err_color = if is_aurora {
        LOGIN_ERROR_CORAL
    } else {
        c.danger
    };
    let divider_color = if is_aurora {
        LOGIN_CARD_BORDER
    } else {
        c.login_border
    };

    // Automatically classify raw unstructured backend login errors once per error string
    // (including raw backend event names like `"auth_error"` / `"servererror"` or stale
    // categories left over from our own previous classification) while preserving
    // pre-structured caller categories (e.g. `"Authentication"` with explicit details).
    // Covers `CONN-015`, `CONN-016`, and `START-010`.
    let last_classified_key = Id::unique("login-error-last-raw");
    let last_category_key = Id::unique("login-error-last-category");
    let last_offer_update_key = Id::unique("login-error-last-offer-update");
    if let Some(raw_err) = state.login.error.clone() {
        let last_seen = ui.ctx().data(|d| d.get_temp::<String>(last_classified_key));
        let last_cat = ui.ctx().data(|d| d.get_temp::<String>(last_category_key));
        let is_raw_or_stale_cat = match state.login.error_category.as_deref() {
            None => true,
            Some(cat) => {
                cat.eq_ignore_ascii_case("auth_error")
                    || cat.eq_ignore_ascii_case("servererror")
                    || last_cat.as_deref() == Some(cat)
            }
        };
        if is_raw_or_stale_cat && last_seen.as_deref() != Some(raw_err.as_str()) {
            let classified = classify_login_error(&raw_err);
            state.login.error = Some(classified.summary.clone());
            state.login.error_category =
                (!classified.category.is_empty()).then(|| classified.category.to_owned());
            state.login.error_field = classified.field;
            state.login.error_technical_details = classified.technical_details;
            ui.ctx().data_mut(|d| {
                d.insert_temp(last_classified_key, classified.summary);
                if classified.category.is_empty() {
                    d.remove::<String>(last_category_key);
                } else {
                    d.insert_temp(last_category_key, classified.category.to_owned());
                }
                d.insert_temp(last_offer_update_key, classified.offer_update);
            });
        }
    } else {
        state.login.error_category = None;
        state.login.error_field = None;
        state.login.error_technical_details = None;
        ui.ctx().data_mut(|d| {
            d.remove::<String>(last_classified_key);
            d.remove::<String>(last_category_key);
            d.insert_temp(last_offer_update_key, false);
        });
    }
    let offer_update = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(last_offer_update_key).unwrap_or(false));

    // Centered brand header: 58x58 circular logo + 15px gap + Sora 600 38px "noXa"
    ui.vertical_centered(|ui| {
        let logo_size = 58.0_f32;
        let wordmark_font = theme.typography.display_semibold_font(38.0);
        let wordmark_galley =
            ui.painter()
                .layout_no_wrap("noXa".to_owned(), wordmark_font, c.login_accent);
        let gap = 15.0;
        let total_w = logo_size + gap + wordmark_galley.size().x;
        let total_h = logo_size.max(wordmark_galley.size().y);
        let (brand_rect, _) = ui.allocate_exact_size(vec2(total_w, total_h), Sense::hover());
        if ui.is_rect_visible(brand_rect) {
            let logo_rect = Rect::from_min_size(
                pos2(brand_rect.left(), brand_rect.center().y - logo_size * 0.5),
                Vec2::splat(logo_size),
            );
            paint_noxa_logo_image(ui, logo_rect, c.login_accent);
            let text_pos = pos2(
                logo_rect.right() + gap,
                brand_rect.center().y - wordmark_galley.size().y * 0.52,
            );
            ui.painter()
                .galley(text_pos, wordmark_galley, c.login_accent);
        }
    });

    ui.add_space(33.0);

    let label_size = 13.0_f32; // .929rem @ 14px
    let hint_size = 12.0_f32; // .857rem @ 14px

    ui.vertical(|ui| {
        // Server field
        ui.label(
            egui::RichText::new("Server")
                .size(label_size)
                .color(label_color),
        );
        ui.add_space(7.0);
        let addr_invalid = state.login.error_field == Some(LoginErrorField::Addr);
        let addr_resp = login_text_input(
            ui,
            theme,
            "login-addr",
            &mut state.login.addr,
            "host or host:port",
            false,
            addr_invalid,
            "Server",
            card_w,
        );
        if state.login.focus_addr_requested {
            addr_resp.request_focus();
            state.login.focus_addr_requested = false;
        }
        // Track saved-password hint lookup strictly on focus loss (never per keystroke)
        // and scope the user's explicit "Remember passwords" checkbox choice to the
        // target connection so switching bookmarks/accounts can never overwrite or
        // delete another account's stored credentials.
        let last_hint_pair_key = Id::unique("login-last-hint-pair");
        let last_observed_pair_key = Id::unique("login-last-observed-pair");
        let remember_override_key = Id::unique("login-remember-user-override");
        let hint_dirty_key = Id::unique("login-hint-dirty");
        let pending_submit_pair_key = Id::unique("login-pending-submit-pair");

        let pre_pair = (
            state.login.addr.trim().to_owned(),
            state.login.nickname.trim().to_owned(),
        );
        let prev_observed = ui
            .ctx()
            .data(|d| d.get_temp::<(String, String)>(last_observed_pair_key));
        if prev_observed.as_ref() != Some(&pre_pair) {
            // External change (initial load, bookmark/recent selection, or bridge update):
            // drop any prior connection's override and pending submit.
            ui.ctx().data_mut(|d| {
                d.insert_temp(last_observed_pair_key, pre_pair.clone());
                d.remove::<RememberOverride>(remember_override_key);
                d.remove::<(String, String)>(last_hint_pair_key);
                d.remove::<bool>(hint_dirty_key);
                d.remove::<(String, String)>(pending_submit_pair_key);
            });
        }
        if let Some(ov) = ui
            .ctx()
            .data(|d| d.get_temp::<RememberOverride>(remember_override_key))
            && ov.addr == pre_pair.0
            && ov.nickname == pre_pair.1
        {
            state.login.remember_password = ov.remember;
        }
        let mut request_hint_refresh = false;
        let mut field_edited = false;

        if addr_resp.changed() {
            field_edited = true;
            state.login.has_saved_password = false;
            state.login.password_hint = None;
            if state.login.error_field == Some(LoginErrorField::Addr) {
                state.login.error_field = None;
                state.login.error = None;
                state.login.error_category = None;
                state.login.error_technical_details = None;
            }
            state.login.password.zeroize();
            state.login.server_password.zeroize();
        }
        if addr_resp.lost_focus() {
            request_hint_refresh = true;
        }
        if addr_invalid && let Some(err) = &state.login.error {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(sanitize_display_text(err))
                    .size(label_size)
                    .color(err_color),
            );
        }
        ui.add_space(18.0);

        // Account login / guest name field
        ui.label(
            egui::RichText::new("Account login / guest name")
                .size(label_size)
                .color(label_color),
        );
        ui.add_space(7.0);
        let nick_invalid = state.login.error_field == Some(LoginErrorField::Nickname);
        let nick_resp = login_text_input(
            ui,
            theme,
            "login-nick",
            &mut state.login.nickname,
            "owner",
            false,
            nick_invalid,
            "Account login or guest name",
            card_w,
        );
        if nick_resp.changed() {
            field_edited = true;
            state.login.has_saved_password = false;
            state.login.password_hint = None;
            if state.login.error_field == Some(LoginErrorField::Nickname) {
                state.login.error_field = None;
                state.login.error = None;
                state.login.error_category = None;
                state.login.error_technical_details = None;
            }
            state.login.password.zeroize();
            state.login.server_password.zeroize();
        }
        if nick_resp.lost_focus() {
            request_hint_refresh = true;
        }
        let current_pair = (
            state.login.addr.trim().to_owned(),
            state.login.nickname.trim().to_owned(),
        );
        if field_edited {
            ui.ctx().data_mut(|d| {
                d.insert_temp(last_observed_pair_key, current_pair.clone());
                // Invalidate lookup cache so editing and reverting still refreshes on blur.
                d.remove::<(String, String)>(last_hint_pair_key);
                d.insert_temp(hint_dirty_key, true);
                d.remove::<(String, String)>(pending_submit_pair_key);
                if let Some(ov) = d.get_temp::<RememberOverride>(remember_override_key)
                    && (ov.addr != current_pair.0 || ov.nickname != current_pair.1)
                {
                    // Never carry a Remember-password choice across servers or accounts.
                    d.remove::<RememberOverride>(remember_override_key);
                }
            });
        }
        let mut hint_refreshed_this_frame = false;
        if request_hint_refresh {
            let last_pair = ui
                .ctx()
                .data(|d| d.get_temp::<(String, String)>(last_hint_pair_key));
            if last_pair.as_ref() != Some(&current_pair) {
                ui.ctx().data_mut(|d| {
                    d.insert_temp(last_hint_pair_key, current_pair.clone());
                    d.insert_temp(hint_dirty_key, false);
                });
                actions.push(UiAction::RefreshSavedPasswordHint {
                    addr: current_pair.0.clone(),
                    nickname: current_pair.1.clone(),
                });
                hint_refreshed_this_frame = true;
            }
        }
        if nick_invalid && let Some(err) = &state.login.error {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(sanitize_display_text(err))
                    .size(label_size)
                    .color(err_color),
            );
        }
        ui.add_space(18.0);

        // Auto-expand optional details ONCE when a password field error or passkey prompt arrives
        // (never re-locking the accordion open on every frame if the user collapses it).
        let auto_expand_key = Id::unique("login-auto-expanded-reason");
        let current_reason = if state.login.error_field == Some(LoginErrorField::Password) {
            2u8
        } else if state.login.error_field == Some(LoginErrorField::ServerPassword) {
            3u8
        } else if state.login.passkey_prompt.is_some() {
            1u8
        } else {
            0u8
        };
        let last_reason = ui
            .ctx()
            .data(|d| d.get_temp::<u8>(auto_expand_key).unwrap_or(0));
        let scroll_err_frames_key = Id::unique("login-err-scroll-frames");
        let focus_new_err_field = current_reason != last_reason && current_reason >= 2;
        if current_reason != last_reason {
            if current_reason != 0 {
                state.login.options_expanded = true;
            }
            ui.ctx().data_mut(|d| {
                d.insert_temp(auto_expand_key, current_reason);
                if focus_new_err_field {
                    // Run focus + scroll for 2 frames so ScrollArea has the expanded content height.
                    d.insert_temp(scroll_err_frames_key, 2u8);
                }
            });
        }
        let scroll_err_frames = ui
            .ctx()
            .data(|d| d.get_temp::<u8>(scroll_err_frames_key).unwrap_or(0));
        if scroll_err_frames > 0 {
            ui.ctx().data_mut(|d| {
                d.insert_temp(scroll_err_frames_key, scroll_err_frames - 1);
            });
            ui.ctx().request_repaint();
        }
        let should_focus_err_field = focus_new_err_field || scroll_err_frames > 0;

        // Collapsible "Optional details" accordion row (`#login-options`)
        if optional_details_toggle(ui, theme, state.login.options_expanded, card_w).clicked() {
            state.login.options_expanded = !state.login.options_expanded;
        }

        let mut extra_submitted = false;
        if state.login.options_expanded {
            ui.add_space(17.0);
            ui.label(
                egui::RichText::new("Display name (optional)")
                    .size(label_size)
                    .color(label_color),
            );
            ui.add_space(7.0);
            let dn_resp = login_text_input(
                ui,
                theme,
                "login-display-name",
                &mut state.login.display_name,
                "Use account name",
                false,
                false,
                "Display name override",
                card_w,
            );
            ui.add_space(7.0);
            ui.label(
                egui::RichText::new("Visible to everyone. Your account login stays unchanged.")
                    .size(hint_size)
                    .color(muted_color),
            );
            ui.add_space(18.0);

            // Account password (optional)
            ui.label(
                egui::RichText::new("Account password (optional)")
                    .size(label_size)
                    .color(label_color),
            );
            ui.add_space(7.0);
            let pwd_invalid = state.login.error_field == Some(LoginErrorField::Password);
            let pwd_resp = login_text_input(
                ui,
                theme,
                "login-password",
                &mut state.login.password,
                "for a registered account",
                true,
                pwd_invalid,
                "Account password",
                card_w,
            );
            if should_focus_err_field && pwd_invalid {
                pwd_resp.request_focus();
                pwd_resp.scroll_to_me_animation(
                    Some(egui::Align::Center),
                    egui::style::ScrollAnimation::none(),
                );
            }
            if pwd_resp.changed() && state.login.error_field == Some(LoginErrorField::Password) {
                state.login.error_field = None;
                state.login.error = None;
                state.login.error_category = None;
                state.login.error_technical_details = None;
            }
            if pwd_invalid && let Some(err) = &state.login.error {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(sanitize_display_text(err))
                        .size(label_size)
                        .color(err_color),
                );
            }
            ui.add_space(16.0);

            // Server password (optional) — 1:1 with `#login-server-password`
            ui.label(
                egui::RichText::new("Server password (optional)")
                    .size(label_size)
                    .color(label_color),
            );
            ui.add_space(7.0);
            let spwd_invalid = state.login.error_field == Some(LoginErrorField::ServerPassword);
            let spwd_resp = login_text_input(
                ui,
                theme,
                "login-server-password",
                &mut state.login.server_password,
                "if the server requires one",
                true,
                spwd_invalid,
                "Server password",
                card_w,
            );
            if should_focus_err_field && spwd_invalid {
                spwd_resp.request_focus();
                spwd_resp.scroll_to_me_animation(
                    Some(egui::Align::Center),
                    egui::style::ScrollAnimation::none(),
                );
            }
            if spwd_resp.changed()
                && state.login.error_field == Some(LoginErrorField::ServerPassword)
            {
                state.login.error_field = None;
                state.login.error = None;
                state.login.error_category = None;
                state.login.error_technical_details = None;
            }
            if spwd_invalid && let Some(err) = &state.login.error {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(sanitize_display_text(err))
                        .size(label_size)
                        .color(err_color),
                );
            }

            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter && (dn_resp.lost_focus() || pwd_resp.lost_focus() || spwd_resp.lost_focus()) {
                extra_submitted = true;
            }
            ui.add_space(14.0);

            // Native-style 18x18 checkbox matching `#login-remember-passwords` + `#login-password-hint`
            let remember_before = state.login.remember_password;
            login_remember_checkbox(
                ui,
                theme,
                &mut state.login.remember_password,
                "Remember passwords for this connection",
                label_color,
            );
            if state.login.remember_password != remember_before {
                let chosen = state.login.remember_password;
                ui.ctx().data_mut(|d| {
                    d.insert_temp(
                        remember_override_key,
                        RememberOverride {
                            addr: current_pair.0.clone(),
                            nickname: current_pair.1.clone(),
                            remember: chosen,
                        },
                    );
                });
            }
            let hint_text = state.login.password_hint.as_deref().or(state
                .login
                .has_saved_password
                .then_some("Saved passwords are stored securely on this device."));
            if let Some(hint) = hint_text {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(28.0);
                    ui.label(egui::RichText::new(hint).size(hint_size).color(muted_color));
                });
            }
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                toggle_switch(ui, theme, &mut state.login.guest_mode, "Connect as guest");
                ui.label(
                    egui::RichText::new("Connect as guest")
                        .size(hint_size)
                        .color(label_color),
                );
            });
        }

        if let Some(prompt) = &state.login.passkey_prompt {
            ui.add_space(12.0);
            egui::Frame::NONE
                .fill(c.accent_dim)
                .stroke(c.accent_stroke())
                .corner_radius(CornerRadius::same(theme.radius.md))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(prompt)
                            .size(theme.typography.sm)
                            .color(c.text),
                    );
                });
        }

        ui.add_space(23.0);

        let can_connect = !state.login.connecting && !state.login.addr.trim().is_empty();
        let connect_label = if state.login.connecting {
            "Connecting…"
        } else {
            "Connect"
        };
        let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
        let submitted_by_key = can_connect
            && (extra_submitted
                || (enter_pressed && (addr_resp.lost_focus() || nick_resp.lost_focus())));
        let submitted_now =
            login_primary_connect_button(ui, theme, connect_label, can_connect, card_w).clicked()
                || submitted_by_key;
        let deferred_ready = can_connect
            && !field_edited
            && ui.ctx().data(|d| {
                d.get_temp::<(String, String)>(pending_submit_pair_key)
                    .as_ref()
                    == Some(&current_pair)
            });

        if submitted_now || deferred_ready {
            let hint_dirty = ui
                .ctx()
                .data(|d| d.get_temp::<bool>(hint_dirty_key).unwrap_or(false));
            let has_explicit_override = ui.ctx().data(|d| {
                d.get_temp::<RememberOverride>(remember_override_key)
                    .is_some_and(|ov| ov.addr == current_pair.0 && ov.nickname == current_pair.1)
            });
            let needs_saved_hint_before_submit = submitted_now
                && !deferred_ready
                && (hint_refreshed_this_frame || hint_dirty)
                && !has_explicit_override
                && !state.login.remember_password
                && !state.login.guest_mode
                && state.login.password.is_empty()
                && state.login.server_password.is_empty();

            if needs_saved_hint_before_submit {
                if !hint_refreshed_this_frame {
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(last_hint_pair_key, current_pair.clone());
                        d.insert_temp(hint_dirty_key, false);
                    });
                    actions.push(UiAction::RefreshSavedPasswordHint {
                        addr: current_pair.0.clone(),
                        nickname: current_pair.1.clone(),
                    });
                }
                ui.ctx().data_mut(|d| {
                    d.insert_temp(pending_submit_pair_key, current_pair.clone());
                });
                ui.ctx().request_repaint();
            } else {
                ui.ctx().data_mut(|d| {
                    d.remove::<RememberOverride>(remember_override_key);
                    d.remove::<(String, String)>(pending_submit_pair_key);
                    d.insert_temp(auto_expand_key, 0u8);
                    d.insert_temp(hint_dirty_key, false);
                });
                actions.push(UiAction::ConnectSubmit {
                    addr: current_pair.0.clone(),
                    nickname: current_pair.1.clone(),
                    display_name: state.login.display_name.trim().to_owned(),
                    password: state.login.password.clone(),
                    server_password: state.login.server_password.clone(),
                    remember_password: state.login.remember_password,
                    guest_mode: state.login.guest_mode,
                });
            }
        }

        if !state.servers.is_empty() {
            ui.add_space(8.0);
            if button(ui, theme, "Back", ButtonVariant::Ghost).clicked() {
                state.login.password.zeroize();
                state.login.server_password.zeroize();
                state.show_login = false;
            }
        }

        // Structured error box (`#login-error`): outlined coral category pill +
        // explanation (for non-field errors) + collapsible Technical details `<details>`
        // (available for both general and field-level classified errors).
        let has_general_err = state.login.error_field.is_none() && state.login.error.is_some();
        let has_tech_details =
            state.login.error.is_some() && state.login.error_technical_details.is_some();
        if has_general_err || has_tech_details {
            ui.add_space(12.0);
            if has_general_err && let Some(err) = state.login.error.clone() {
                if let Some(cat) = &state.login.error_category {
                    login_category_pill(ui, theme, &sanitize_display_text(cat), err_color);
                    ui.add_space(4.0);
                }
                ui.label(
                    egui::RichText::new(sanitize_display_text(&err))
                        .size(theme.typography.body)
                        .color(err_color),
                );
                if offer_update {
                    ui.add_space(8.0);
                    if button(ui, theme, "Update now", ButtonVariant::Primary).clicked() {
                        actions.push(UiAction::OpenUpdaterModal);
                        actions.push(UiAction::CheckForUpdates);
                    }
                }
            }
            if let Some(tech) = state.login.error_technical_details.clone() {
                ui.add_space(6.0);
                let toggle_label = if state.login.error_details_expanded {
                    "Hide technical details"
                } else {
                    "Technical details"
                };
                let galley = ui.painter().layout_no_wrap(
                    toggle_label.to_owned(),
                    theme.typography.body_font(hint_size),
                    muted_color,
                );
                let (tr, tresp) = ui.allocate_exact_size(
                    vec2(galley.size().x + 4.0, (galley.size().y + 6.0).max(22.0)),
                    Sense::click(),
                );
                tresp.widget_info(|| {
                    WidgetInfo::selected(
                        Role::Button,
                        true,
                        state.login.error_details_expanded,
                        toggle_label,
                    )
                });
                if ui.is_rect_visible(tr) {
                    if tresp.has_focus() {
                        ui.painter().rect_stroke(
                            tr.expand(2.0),
                            CornerRadius::same(4),
                            Stroke::new(2.0, theme.colors.login_accent),
                            StrokeKind::Outside,
                        );
                    }
                    let col = if tresp.hovered() || tresp.has_focus() {
                        if is_aurora { LOGIN_TEXT } else { c.text }
                    } else {
                        muted_color
                    };
                    ui.painter().galley(
                        pos2(tr.left() + 2.0, tr.center().y - galley.size().y * 0.5),
                        galley,
                        col,
                    );
                }
                if tresp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    state.login.error_details_expanded = !state.login.error_details_expanded;
                }
                if state.login.error_details_expanded {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(sanitize_display_text(&tech))
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(muted_color),
                    );
                }
            }
        }

        // Always-visible "Recent servers" panel (`login.css` `.login-recents-panel`)
        render_recent_servers_section(
            ui,
            theme,
            state,
            actions,
            card_w,
            label_color,
            muted_color,
            divider_color,
        );
    });
}

fn login_category_pill(ui: &mut Ui, theme: &Theme, text: &str, color: Color32) {
    let upper = text.to_uppercase();
    let font = theme.typography.medium_font(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(upper, font, color.gamma_multiply(0.85));
    let desired = vec2(galley.size().x + 16.0, (galley.size().y + 4.0).max(18.0));
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            CornerRadius::same(99),
            Color32::TRANSPARENT,
            Stroke::new(1.0, color.gamma_multiply(0.85)),
            StrokeKind::Inside,
        );
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, color.gamma_multiply(0.85));
    }
}

/// Single-tab-stop native-style 18x18 checkbox + label (`#login-remember-passwords`).
fn login_remember_checkbox(
    ui: &mut Ui,
    theme: &Theme,
    checked: &mut bool,
    label: &str,
    label_color: Color32,
) {
    let max_w = ui.available_width().max(120.0);
    let mut job = LayoutJob::single_section(
        label.to_owned(),
        egui::TextFormat::simple(theme.typography.body_font(12.0), label_color),
    );
    job.wrap.max_width = (max_w - 28.0).max(80.0);
    let galley = ui.painter().layout_job(job);
    let total_w = (28.0 + galley.size().x).min(max_w);
    let total_h = galley.size().y.max(20.0);

    let (row_rect, resp) = ui.allocate_exact_size(vec2(total_w, total_h), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *checked, label));
    if resp.clicked() {
        *checked = !*checked;
    }
    if ui.is_rect_visible(row_rect) {
        let box_rect = Rect::from_min_size(
            pos2(row_rect.left(), row_rect.top() + 1.0),
            vec2(18.0, 18.0),
        );
        let fill = if *checked {
            theme.colors.login_accent
        } else {
            theme.colors.login_field
        };
        let border = if *checked || resp.hovered() || resp.has_focus() {
            theme.colors.login_accent
        } else if is_aurora_theme(theme.id) {
            LOGIN_BORDER
        } else {
            theme.colors.login_border
        };
        ui.painter().rect(
            box_rect,
            CornerRadius::same(4),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if *checked {
            let icon_rect = Rect::from_center_size(box_rect.center(), Vec2::splat(13.0));
            paint_icon(
                ui,
                Icon::Check,
                icon_rect,
                if is_aurora_theme(theme.id) {
                    LOGIN_ON_ACCENT
                } else {
                    theme.colors.on_accent
                },
            );
        }
        if resp.has_focus() {
            ui.painter().rect_stroke(
                row_rect.expand(2.0),
                CornerRadius::same(5),
                Stroke::new(2.0, theme.colors.login_accent),
                StrokeKind::Outside,
            );
        }
        let text_pos = pos2(
            box_rect.right() + 10.0,
            row_rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, label_color);
    }
    let _ = resp.on_hover_cursor(CursorIcon::PointingHand);
}

enum ServerRowKind {
    Bookmark(usize),
    Recent(usize),
}

struct ServerRowEntry {
    kind: ServerRowKind,
    starred: bool,
    addr: String,
    nickname: String,
    display_label: String,
}

#[allow(clippy::too_many_arguments)]
fn render_recent_servers_section(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    card_w: f32,
    label_color: Color32,
    muted_color: Color32,
    divider_color: Color32,
) {
    let mut rows: Vec<ServerRowEntry> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for (idx, bm) in state.login.bookmarks.iter().enumerate() {
        let key = (
            bm.addr.trim().to_ascii_lowercase(),
            bm.nickname.trim().to_owned(),
        );
        if !seen.insert(key) {
            continue;
        }
        let addr_clean = sanitize_display_text(&bm.addr);
        let nick_clean = sanitize_display_text(&bm.nickname);
        let display_label = if !nick_clean.is_empty() {
            format!("{nick_clean} @ {addr_clean}")
        } else if !bm.name.is_empty() {
            sanitize_display_text(&bm.name)
        } else {
            addr_clean
        };
        rows.push(ServerRowEntry {
            kind: ServerRowKind::Bookmark(idx),
            starred: true,
            addr: bm.addr.clone(),
            nickname: bm.nickname.clone(),
            display_label,
        });
    }

    for (idx, rec) in state.login.recents.iter().enumerate() {
        let key = (
            rec.addr.trim().to_ascii_lowercase(),
            rec.nickname.trim().to_owned(),
        );
        if seen.contains(&key) {
            continue;
        }
        seen.insert(key);
        let addr_clean = sanitize_display_text(&rec.addr);
        let nick_clean = sanitize_display_text(&rec.nickname);
        let display_label = if !nick_clean.is_empty() {
            format!("{nick_clean} @ {addr_clean}")
        } else {
            addr_clean
        };
        rows.push(ServerRowEntry {
            kind: ServerRowKind::Recent(idx),
            starred: false,
            addr: rec.addr.clone(),
            nickname: rec.nickname.clone(),
            display_label,
        });
    }

    // `.login-recents-panel`: margin-top 24px, padding-top 19px, border-top 1px #294652
    ui.add_space(24.0);
    let (div_rect, _) = ui.allocate_exact_size(vec2(card_w, 1.0), Sense::hover());
    ui.painter().hline(
        div_rect.left()..=div_rect.right(),
        div_rect.center().y,
        Stroke::new(1.0, divider_color),
    );
    ui.add_space(19.0);

    ui.label(
        egui::RichText::new("Recent servers")
            .font(theme.typography.medium_font(12.0))
            .color(label_color),
    );
    ui.add_space(8.0);

    if rows.is_empty() {
        ui.label(
            egui::RichText::new("Your recent servers will appear here.")
                .size(12.0)
                .color(muted_color),
        );
        return;
    }

    let is_aurora = is_aurora_theme(theme.id);
    let mut selected: Option<(ServerRowKind, String, String, bool)> = None;
    let mut toggle_bookmark: Option<(String, String)> = None;

    // `#login-recents`: max-height 14rem (196px) scrollable list
    ScrollArea::vertical()
        .id_salt("login-recents-scroll")
        .max_height(196.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (row_idx, row) in rows.iter().enumerate() {
                if row_idx > 0 {
                    let (sep_rect, _) = ui.allocate_exact_size(vec2(card_w, 1.0), Sense::hover());
                    ui.painter().hline(
                        sep_rect.left()..=sep_rect.right(),
                        sep_rect.center().y,
                        Stroke::new(1.0, divider_color),
                    );
                }

                let row_h = 44.0;
                ui.allocate_ui(vec2(card_w, row_h), |ui| {
                    ui.horizontal_centered(|ui| {
                        // Clickable gold star bookmark toggle (icon-only -> hover tooltip!)
                        let star_color = if is_aurora {
                            LOGIN_STAR
                        } else {
                            theme.colors.warn
                        };
                        let star_tip = if row.starred {
                            "Remove bookmark"
                        } else {
                            "Bookmark server"
                        };
                        let (star_rect, star_resp) =
                            ui.allocate_exact_size(vec2(28.0, row_h), Sense::click());
                        star_resp.widget_info(|| {
                            WidgetInfo::selected(Role::Button, true, row.starred, star_tip)
                        });
                        if ui.is_rect_visible(star_rect) {
                            if star_resp.has_focus() {
                                ui.painter().rect_stroke(
                                    star_rect.shrink(2.0),
                                    CornerRadius::same(4),
                                    Stroke::new(2.0, theme.colors.login_accent),
                                    StrokeKind::Inside,
                                );
                            }
                            let r = if star_resp.hovered() { 9.5 } else { 8.5 };
                            paint_star(
                                ui.painter(),
                                star_rect.center(),
                                r,
                                row.starred,
                                star_color,
                            );
                        }
                        if star_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(star_tip)
                            .clicked()
                        {
                            toggle_bookmark = Some((row.addr.clone(), row.nickname.clone()));
                        }

                        ui.add_space(8.0);

                        // Clickable single-line truncated "<nick> @ <addr>" label
                        let edit_w = 50.0;
                        let label_w = (ui.available_width() - edit_w - 8.0).max(80.0);
                        let (lbl_rect, lbl_resp) =
                            ui.allocate_exact_size(vec2(label_w, 40.0), Sense::click());
                        lbl_resp.widget_info(|| {
                            WidgetInfo::labeled(Role::Button, true, &row.display_label)
                        });
                        if ui.is_rect_visible(lbl_rect) {
                            if lbl_resp.has_focus() {
                                ui.painter().rect_stroke(
                                    lbl_rect.shrink(1.0),
                                    CornerRadius::same(4),
                                    Stroke::new(2.0, theme.colors.border_accent),
                                    StrokeKind::Inside,
                                );
                            }
                            let color = if lbl_resp.hovered() || lbl_resp.has_focus() {
                                theme.colors.login_accent
                            } else if is_aurora {
                                LOGIN_TEXT
                            } else {
                                theme.colors.text
                            };
                            let mut job = LayoutJob::single_section(
                                row.display_label.clone(),
                                egui::TextFormat::simple(theme.typography.body_font(13.0), color),
                            );
                            job.wrap.max_width = label_w;
                            job.wrap.max_rows = 1;
                            job.wrap.break_anywhere = true;
                            let galley = ui.painter().layout_job(job);
                            let pos =
                                pos2(lbl_rect.left(), lbl_rect.center().y - galley.size().y * 0.5);
                            ui.painter()
                                .with_clip_rect(lbl_rect)
                                .galley(pos, galley, color);
                        }
                        if lbl_resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            selected = Some((
                                match row.kind {
                                    ServerRowKind::Bookmark(i) => ServerRowKind::Bookmark(i),
                                    ServerRowKind::Recent(i) => ServerRowKind::Recent(i),
                                },
                                row.addr.clone(),
                                row.nickname.clone(),
                                false,
                            ));
                        }

                        // Right-aligned bordered "Edit" pill button (visible text -> NO hover tooltip)
                        let (edit_rect, edit_resp) =
                            ui.allocate_exact_size(vec2(edit_w, 40.0), Sense::click());
                        let edit_a11y = format!("Edit {}", row.display_label);
                        edit_resp
                            .widget_info(|| WidgetInfo::labeled(Role::Button, true, &edit_a11y));
                        if ui.is_rect_visible(edit_rect) {
                            let bg = if is_aurora {
                                LOGIN_EDIT_BG
                            } else {
                                theme.colors.bg_panel
                            };
                            let border = if edit_resp.hovered() || edit_resp.has_focus() {
                                theme.colors.login_accent
                            } else if is_aurora {
                                LOGIN_BORDER
                            } else {
                                theme.colors.login_border
                            };
                            ui.painter().rect(
                                edit_rect,
                                CornerRadius::same(6),
                                bg,
                                Stroke::new(1.0, border),
                                StrokeKind::Inside,
                            );
                            if edit_resp.has_focus() {
                                ui.painter().rect_stroke(
                                    edit_rect.expand(1.0),
                                    CornerRadius::same(7),
                                    Stroke::new(2.0, theme.colors.border_accent),
                                    StrokeKind::Outside,
                                );
                            }
                            let text_col = if is_aurora {
                                LOGIN_TEXT
                            } else {
                                theme.colors.text
                            };
                            ui.painter().text(
                                edit_rect.center(),
                                Align2::CENTER_CENTER,
                                "Edit",
                                theme.typography.body_font(12.0),
                                text_col,
                            );
                        }
                        if edit_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            selected = Some((
                                match row.kind {
                                    ServerRowKind::Bookmark(i) => ServerRowKind::Bookmark(i),
                                    ServerRowKind::Recent(i) => ServerRowKind::Recent(i),
                                },
                                row.addr.clone(),
                                row.nickname.clone(),
                                true,
                            ));
                        }
                    });
                });
            }
        });

    if let Some((addr, nickname)) = toggle_bookmark {
        actions.push(UiAction::ToggleBookmark { addr, nickname });
    }

    if let Some((kind, addr, nickname, edit_mode)) = selected {
        ui.ctx().data_mut(|d| {
            d.remove::<RememberOverride>(Id::unique("login-remember-user-override"));
            d.remove::<(String, String)>(Id::unique("login-last-hint-pair"));
            d.remove::<bool>(Id::unique("login-hint-dirty"));
            d.remove::<(String, String)>(Id::unique("login-pending-submit-pair"));
        });
        state.login.password.zeroize();
        state.login.server_password.zeroize();
        state.login.addr = addr;
        if !nickname.is_empty() {
            state.login.nickname = nickname;
        }
        if edit_mode {
            state.login.options_expanded = true;
            state.login.focus_addr_requested = true;
        }
        match kind {
            ServerRowKind::Bookmark(idx) => actions.push(UiAction::SelectBookmark(idx)),
            ServerRowKind::Recent(idx) => actions.push(UiAction::SelectRecentServer(idx)),
        }
    }
}

fn render_identity_footer(ui: &mut Ui, theme: &Theme, state: &UiState) {
    let muted = if is_aurora_theme(theme.id) {
        LOGIN_MUTED
    } else {
        theme.colors.text_faint
    };
    let mut parts: Vec<(String, bool)> = Vec::new();
    parts.push(("Identity auto-generated — stored locally".to_owned(), false));
    if !state.login.identity_uid_short.is_empty() {
        parts.push((sanitize_display_text(&state.login.identity_uid_short), true));
    }
    if !state.login.client_version.is_empty() {
        let ver = sanitize_display_text(&state.login.client_version);
        let label = if ver.starts_with("noXa") {
            ver
        } else {
            format!("noXa {ver}")
        };
        parts.push((label, true));
    }

    let font_body = theme.typography.body_font(12.0);
    let font_mono = theme.typography.mono_font(12.0);
    let mut job = LayoutJob {
        halign: egui::Align::Center,
        ..Default::default()
    };
    for (idx, (text, is_mono)) in parts.into_iter().enumerate() {
        if idx > 0 {
            job.append(
                "   ",
                0.0,
                egui::TextFormat::simple(font_body.clone(), muted),
            );
        }
        job.append(
            &text,
            0.0,
            egui::TextFormat::simple(
                if is_mono {
                    font_mono.clone()
                } else {
                    font_body.clone()
                },
                muted,
            ),
        );
    }
    ui.vertical_centered(|ui| {
        ui.add(egui::Label::new(job).wrap());
    });
}

/// Custom 46px tall sleek login input matching `#login-overlay .login-card input`.
#[allow(clippy::too_many_arguments)]
fn login_text_input(
    ui: &mut Ui,
    theme: &Theme,
    salt: &str,
    value: &mut String,
    placeholder: &str,
    password: bool,
    invalid: bool,
    accessible_label: &str,
    width: f32,
) -> Response {
    let c = &theme.colors;
    let is_aurora = is_aurora_theme(theme.id);
    let border_idle = if invalid {
        if is_aurora {
            LOGIN_ERROR_CORAL
        } else {
            c.danger
        }
    } else if is_aurora {
        LOGIN_BORDER
    } else {
        c.login_border
    };
    let text_col = if is_aurora { LOGIN_TEXT } else { c.text };
    let hint_col = if is_aurora {
        LOGIN_PLACEHOLDER
    } else {
        c.text_faint
    };

    let id = ui.make_persistent_id(salt);
    let has_focus = ui.memory(|m| m.has_focus(id));
    let dur = if crate::widgets::context_reduce_motion(ui.ctx()) {
        0.0
    } else {
        0.15
    };
    let focus_t = ui
        .ctx()
        .animate_bool_with_time(id.with("focus-border"), has_focus, dur);
    let stroke_col = crate::theme::blend(border_idle, c.login_accent, focus_t);
    let stroke_w = egui::lerp(1.0..=2.0, focus_t);
    let stroke = Stroke::new(stroke_w, stroke_col);

    let input_size = 14.0_f32;
    let frame_resp = egui::Frame::NONE
        .fill(c.login_field)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(12, 13))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(120.0));
            let edit = TextEdit::singleline(value)
                .id(id)
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY)
                .font(theme.typography.body_font(input_size))
                .text_color(text_col)
                .password(password)
                .hint_text(
                    egui::RichText::new(placeholder)
                        .font(theme.typography.body_font(input_size))
                        .color(hint_col),
                );
            let resp = ui.add(edit);
            resp.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, accessible_label));
            resp
        });
    frame_resp.inner
}

/// Full-width collapsible `Optional details` row with right-aligned chevron.
fn optional_details_toggle(ui: &mut Ui, theme: &Theme, expanded: bool, width: f32) -> Response {
    let is_aurora = is_aurora_theme(theme.id);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, expanded, "Optional details"));
    if ui.is_rect_visible(rect) {
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                CornerRadius::same(4),
                Stroke::new(2.0, theme.colors.login_accent),
                StrokeKind::Outside,
            );
        }
        let color = if resp.hovered() || resp.has_focus() {
            if is_aurora {
                LOGIN_TEXT
            } else {
                theme.colors.text
            }
        } else if is_aurora {
            LOGIN_MUTED
        } else {
            theme.colors.text_dim
        };
        ui.painter().text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            "Optional details",
            theme.typography.body_font(13.0),
            color,
        );
        let chev_rect =
            Rect::from_center_size(pos2(rect.right() - 8.0, rect.center().y), vec2(15.0, 15.0));
        let icon = if expanded {
            Icon::ChevronUp
        } else {
            Icon::ChevronDown
        };
        paint_icon(ui, icon, chev_rect, color);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Full-width 49px primary `Connect ->` button matching `#login-connect` (`login.css`).
fn login_primary_connect_button(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    enabled: bool,
    width: f32,
) -> Response {
    let c = &theme.colors;
    let is_aurora = is_aurora_theme(theme.id);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 49.0), sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));

    if ui.is_rect_visible(rect) {
        let base_fill = c.login_accent;
        let reduce = crate::widgets::context_reduce_motion(ui.ctx());
        let hover_t = ui.ctx().animate_bool_with_time(
            resp.id.with("login-btn-hov"),
            enabled && resp.hovered(),
            if reduce { 0.0 } else { 0.15 },
        );
        let press_t = ui.ctx().animate_bool_with_time(
            resp.id.with("login-btn-press"),
            enabled && resp.is_pointer_button_down_on(),
            if reduce { 0.0 } else { 0.10 },
        );
        let hover_target = if is_aurora {
            LOGIN_ACCENT_HOVER
        } else if theme.id.is_dark() {
            base_fill.lerp_to_gamma(Color32::WHITE, 0.22)
        } else {
            base_fill.lerp_to_gamma(Color32::BLACK, 0.10)
        };
        let active_target = if is_aurora {
            LOGIN_ACCENT_ACTIVE
        } else {
            base_fill.lerp_to_gamma(Color32::BLACK, 0.14)
        };
        let fill = if !enabled {
            base_fill.gamma_multiply(0.65)
        } else {
            let hovered_col = crate::theme::blend(base_fill, hover_target, hover_t);
            crate::theme::blend(hovered_col, active_target, press_t)
        };
        let draw_rect = rect.translate(vec2(0.0, press_t));
        ui.painter()
            .rect_filled(draw_rect, CornerRadius::same(6), fill);
        if resp.has_focus() {
            ui.painter().rect_stroke(
                draw_rect.expand(3.0),
                CornerRadius::same(8),
                Stroke::new(2.0, if is_aurora { LOGIN_TEXT } else { c.text }),
                StrokeKind::Outside,
            );
        }
        let fg = if is_aurora {
            LOGIN_ON_ACCENT
        } else {
            c.on_accent
        };
        let fg = if enabled { fg } else { fg.gamma_multiply(0.75) };
        ui.painter().text(
            pos2(draw_rect.left() + 16.0, draw_rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme.typography.semibold_font(14.0),
            fg,
        );
        let arrow_rect = Rect::from_center_size(
            pos2(draw_rect.right() - 25.0, draw_rect.center().y),
            vec2(19.0, 19.0),
        );
        paint_icon(ui, Icon::ArrowRight, arrow_rect, fg);
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Top-left "Check for Updates" button styled identically to `#login-motion`.
fn login_update_button(ui: &mut Ui, theme: &Theme, checking: bool) -> Response {
    let label = if checking {
        "Checking..."
    } else {
        "Check for Updates"
    };
    let font = theme.typography.medium_font(12.5);
    let text_color = if is_aurora_theme(theme.id) {
        LOGIN_TEXT
    } else {
        theme.colors.text
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let w = (galley.size().x + 28.0).max(126.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if ui.is_rect_visible(rect) {
        let border = if resp.hovered() || resp.has_focus() {
            theme.colors.login_accent
        } else if is_aurora_theme(theme.id) {
            LOGIN_BORDER
        } else {
            theme.colors.login_border
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            theme.colors.login_card,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                CornerRadius::same(7),
                Stroke::new(2.0, theme.colors.login_accent),
                StrokeKind::Outside,
            );
        }
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            text_color,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Top-right stroked `|| Pause` / `Play` motion toggle button matching `#login-motion`.
fn login_motion_toggle(ui: &mut Ui, theme: &Theme, paused: bool) -> Response {
    let label = if paused { "Play" } else { "Pause" };
    let (rect, resp) = ui.allocate_exact_size(vec2(84.0, 34.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if ui.is_rect_visible(rect) {
        let border = if resp.hovered() || resp.has_focus() {
            theme.colors.login_accent
        } else {
            LOGIN_BORDER
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            theme.colors.login_card,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                CornerRadius::same(7),
                Stroke::new(2.0, theme.colors.login_accent),
                StrokeKind::Outside,
            );
        }
        let icon_c = pos2(rect.left() + 19.0, rect.center().y);
        let stroke = Stroke::new(1.7, LOGIN_TEXT);
        if paused {
            // Stroked play triangle matching `#login-overlay svg` (stroke-width 1.7, fill: none)
            ui.painter().add(Shape::closed_line(
                vec![
                    pos2(icon_c.x - 4.0, icon_c.y - 5.0),
                    pos2(icon_c.x + 5.0, icon_c.y),
                    pos2(icon_c.x - 4.0, icon_c.y + 5.0),
                ],
                stroke,
            ));
        } else {
            ui.painter().line_segment(
                [
                    pos2(icon_c.x - 3.0, icon_c.y - 5.0),
                    pos2(icon_c.x - 3.0, icon_c.y + 5.0),
                ],
                stroke,
            );
            ui.painter().line_segment(
                [
                    pos2(icon_c.x + 3.0, icon_c.y - 5.0),
                    pos2(icon_c.x + 3.0, icon_c.y + 5.0),
                ],
                stroke,
            );
        }
        ui.painter().text(
            pos2(rect.left() + 33.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme.typography.body_font(12.0),
            LOGIN_TEXT,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Paint a crisp 5-point vector star (filled for bookmarks, outline for recents).
fn paint_star(painter: &egui::Painter, center: Pos2, outer_r: f32, filled: bool, color: Color32) {
    let inner_r = outer_r * 0.42;
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let angle = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::PI / 5.0;
        let rad = if i % 2 == 0 { outer_r } else { inner_r };
        pts.push(pos2(
            center.x + angle.cos() * rad,
            center.y + angle.sin() * rad,
        ));
    }
    if filled {
        for i in 0..10 {
            let a = pts[i];
            let b = pts[(i + 1) % 10];
            painter.add(Shape::convex_polygon(
                vec![center, a, b],
                color,
                Stroke::NONE,
            ));
        }
    } else {
        painter.add(Shape::closed_line(pts, Stroke::new(1.4, color)));
    }
}

/// Deterministic pseudo-random helper matching `login-background.js`.
fn aurora_random(seed: f32) -> f32 {
    let v = (seed * 127.1 + 311.7).sin() * 43_758.545;
    v - v.floor()
}

/// Convert `hsla(hue_deg, 85%, 65%, alpha)` to `Color32`.
fn hsla_to_color32(hue_deg: f32, sat: f32, light: f32, alpha: f32) -> Color32 {
    let h = hue_deg.rem_euclid(360.0) / 60.0;
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r1, g1, b1) = if h < 1.0 {
        (c, x, 0.0)
    } else if h < 2.0 {
        (x, c, 0.0)
    } else if h < 3.0 {
        (0.0, c, x)
    } else if h < 4.0 {
        (0.0, x, c)
    } else if h < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let m = light - c * 0.5;
    let r = ((r1 + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = ((g1 + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = ((b1 + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// Paint the full-density animated aurora waves + vertical rain streaks + radial
/// center vignette ported 1:1 from `client/frontend/src/login-background.js` & `login.css`.
fn paint_aurora_rain(ui: &Ui, viewport: Rect, time: f32) {
    let width = viewport.width();
    let height = viewport.height();
    if width <= 1.0 || height <= 1.0 {
        return;
    }
    let painter = ui.painter().with_clip_rect(viewport);
    let x0 = viewport.left();
    let y0 = viewport.top();

    // 4 flowing translucent aurora wave bands x 18 strands (`login-background.js`, 100 curve points)
    const POINTS: usize = 100;
    for band in 0..4 {
        let bf = band as f32;
        for strand in 0..18 {
            let sf = strand as f32;
            let mut pts = Vec::with_capacity(POINTS + 1);
            for p in 0..=POINTS {
                let u = p as f32 / POINTS as f32;
                let x = x0 + u * width;
                let y = y0
                    + height * 0.5
                    + (u * 8.0 + time * 0.25 + bf * 0.65).sin() * height * 0.138
                    + (u * 17.0 - time * 0.18).sin() * 15.4
                    + (bf - 1.5) * 33.0
                    + (sf - 9.0) * 3.0 * (u * 6.0 + bf + time * 0.1).sin();
                pts.push(pos2(x, y));
            }
            let col = hsla_to_color32(150.0 + bf * 45.0 + sf + time * 7.0, 0.85, 0.65, 0.065);
            painter.add(Shape::line(pts, Stroke::new(1.0, col)));
        }
    }

    // 2 depth layers of vertical glowing data-rain columns (up to 128 cols x 14 segments)
    let columns = (width / 15.0).round().clamp(1.0, 128.0) as usize;
    for layer in 0..2 {
        let lf = layer as f32;
        let depth = (lf + 1.0) * 0.5;
        for col_idx in 0..columns {
            let cf = col_idx as f32;
            let seed = cf + lf * 171.0;
            let velocity = (14.0 + aurora_random(seed + 7.0) * 28.0) * (1.0 + lf * 0.22);
            let span = height + 230.0;
            let phase = (aurora_random(seed) * height + time * velocity).rem_euclid(span) - 115.0;
            let x = x0 + (cf + 0.5) / (columns as f32) * width + ((layer % 2) as f32) * 4.0;
            let pulse = 0.7 + 0.3 * (cf * 0.27 + time * 0.75 + lf).sin();
            let base_hue = 155.0 + (cf / (columns as f32)) * 150.0 + lf * 35.0 + time * 7.0;
            for seg in 0..14 {
                let sf = seg as f32;
                let y = y0 + phase + sf * (7.0 + depth * 6.0);
                if y < y0 - 16.0 || y > viewport.bottom() + 16.0 {
                    continue;
                }
                let alpha = (sf / 13.0).powf(1.65) * (0.16 + depth * 0.43) * 0.7 * pulse;
                let length = 3.0 + depth * 4.0 + (cf * 0.29 + time * 0.5 + sf * 0.12).sin() * 2.0;
                let w = 1.4 + depth * 0.7;
                let col = hsla_to_color32(base_hue, 0.85, 0.65, alpha);
                painter.rect_filled(
                    Rect::from_min_size(pos2(x, y), vec2(w, length.max(1.5))),
                    CornerRadius::ZERO,
                    col,
                );
                if seg == 13 && depth > 0.6 {
                    let head_col = hsla_to_color32(
                        175.0 + (cf / (columns as f32)) * 120.0 + time * 7.0,
                        0.85,
                        0.65,
                        alpha * 0.65,
                    );
                    painter.rect_filled(
                        Rect::from_min_size(
                            pos2(x - 1.0, y - 1.0),
                            vec2(3.0 + depth * 2.0, length + 2.0),
                        ),
                        CornerRadius::same(1),
                        head_col,
                    );
                }
            }
        }
    }

    // Center radial dark vignette matching `#login-overlay::before`:
    // `radial-gradient(ellipse at center, rgb(6 21 30 / 50%), transparent 65%)`
    let center = viewport.center();
    let max_r = width.max(height) * 0.42;
    const VIGNETTE_STEPS: usize = 20;
    for step in (0..VIGNETTE_STEPS).rev() {
        let frac = (step as f32 + 1.0) / (VIGNETTE_STEPS as f32);
        let a = (1.0 - frac) * 0.06;
        painter.circle_filled(
            center,
            max_r * frac,
            Color32::from_rgba_unmultiplied(6, 21, 30, (a * 255.0).round() as u8),
        );
    }
}

fn render_tofu_card(
    ui: &mut Ui,
    theme: &Theme,
    tofu: &crate::model::TofuPrompt,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let status = tofu.trust_status;
    let safe_addr = sanitize_display_text(&tofu.server_addr);
    let safe_fp = sanitize_display_text(&tofu.fingerprint);
    let can_accept = !tofu.fingerprint.trim().is_empty();

    ui.vertical(|ui| {
        let (badge_label, badge_tone, explanation, explanation_color) = match status {
            TrustStatus::Mismatch => (
                "CERTIFICATE CHANGED",
                BadgeTone::Danger,
                "Warning: This server presented a different TLS certificate than the one previously pinned. Only accept if the server operator rotated certificates.",
                c.danger,
            ),
            TrustStatus::Unknown => (
                "VERIFY SERVER FINGERPRINT",
                BadgeTone::Warn,
                "First connection to this server. Verify the SHA-256 certificate fingerprint before trusting it.",
                c.text_dim,
            ),
            TrustStatus::Ok => (
                "CERTIFICATE VERIFIED",
                BadgeTone::Success,
                "This server's TLS certificate matches the pinned fingerprint.",
                c.online,
            ),
        };

        badge_pill(ui, theme, badge_label, badge_tone);
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(format!("Server: {safe_addr}"))
                .font(theme.typography.semibold_font(theme.typography.body))
                .color(c.text),
        );
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(explanation)
                .size(theme.typography.sm)
                .color(explanation_color),
        );
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(if safe_fp.is_empty() {
                "(missing certificate fingerprint)"
            } else {
                &safe_fp
            })
            .font(theme.typography.mono_font(theme.typography.xs))
            .color(if can_accept { c.accent } else { c.danger }),
        );
        if let Some(prev) = &tofu.previous_fingerprint {
            let safe_prev = sanitize_display_text(prev);
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!("Previous: {safe_prev}"))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_faint),
            );
        }
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            if matches!(status, TrustStatus::Mismatch) {
                let abort_resp = button(ui, theme, "Abort Connection", ButtonVariant::Secondary);
                let focus_key = Id::unique((
                    "tofu-mismatch-focused",
                    tofu.server_addr.as_str(),
                    tofu.fingerprint.as_str(),
                ));
                let already_focused = ui
                    .ctx()
                    .data(|d| d.get_temp::<bool>(focus_key).unwrap_or(false));
                if !already_focused {
                    abort_resp.request_focus();
                    ui.ctx().data_mut(|d| d.insert_temp(focus_key, true));
                }
                if abort_resp.clicked() {
                    actions.push(UiAction::TofuReject {
                        server_addr: tofu.server_addr.clone(),
                    });
                }
                if button_enabled(
                    ui,
                    theme,
                    "Replace Pinned Certificate",
                    ButtonVariant::Danger,
                    can_accept,
                )
                .clicked()
                {
                    actions.push(UiAction::TofuAccept {
                        server_addr: tofu.server_addr.clone(),
                        fingerprint: tofu.fingerprint.clone(),
                    });
                }
            } else {
                let accept_label = match status {
                    TrustStatus::Ok => "Continue",
                    _ => "Trust & Pin Fingerprint",
                };
                if button_enabled(
                    ui,
                    theme,
                    accept_label,
                    ButtonVariant::Primary,
                    can_accept,
                )
                .clicked()
                {
                    actions.push(UiAction::TofuAccept {
                        server_addr: tofu.server_addr.clone(),
                        fingerprint: tofu.fingerprint.clone(),
                    });
                }
                if button(ui, theme, "Abort Connection", ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::TofuReject {
                        server_addr: tofu.server_addr.clone(),
                    });
                }
            }
        });
    });
}

fn render_rules_card(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let Some(rules) = state.login.rules_prompt.as_mut() else {
        return;
    };
    let safe_server = sanitize_display_text(&rules.server_name);
    let safe_version = sanitize_display_text(&rules.version);
    ui.vertical(|ui| {
        ui.label(
            egui::RichText::new(format!("{safe_server} - Server Rules"))
                .font(theme.typography.semibold_font(theme.typography.lg))
                .color(c.text),
        );
        ui.label(
            egui::RichText::new(format!("Version {safe_version}"))
                .size(theme.typography.xs)
                .color(c.text_faint),
        );
        ui.add_space(8.0);
        ScrollArea::vertical()
            .id_salt("server-rules-scroll")
            .max_height(220.0)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(sanitize_multiline_text(&rules.rules_text))
                            .size(theme.typography.sm)
                            .color(c.text_dim),
                    )
                    .selectable(true),
                );
            });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            toggle_switch(
                ui,
                theme,
                &mut rules.accepted_checked,
                "I accept the server rules",
            );
            ui.label("I have read and accept the server rules");
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if button_enabled(
                ui,
                theme,
                "Accept & Continue",
                ButtonVariant::Primary,
                rules.accepted_checked,
            )
            .clicked()
            {
                actions.push(UiAction::AcceptServerRules {
                    version: rules.version.clone(),
                });
            }
            if button(ui, theme, "Decline", ButtonVariant::Secondary).clicked() {
                actions.push(UiAction::DeclineServerRules);
            }
        });
    });
}
