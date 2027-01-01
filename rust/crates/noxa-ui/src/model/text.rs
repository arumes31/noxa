//! Text sanitizers, URL safety and small number/label helpers shared by every view.

/// Clamp a finite `f32` to `[lo, hi]`, returning `lo` when non-finite.
pub fn safe_clamp_f32(v: f32, lo: f32, hi: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { lo }
}

/// Clamp a finite `f32` to `[0.0, 1.0]`, returning `0.0` when non-finite.
pub fn safe_unit_f32(v: f32) -> f32 {
    safe_clamp_f32(v, 0.0, 1.0)
}

/// A device number in lines of four groups, so that it is easy to compare.
pub fn number_lines(number: &str) -> String {
    let groups: Vec<&str> = number.split(' ').collect();
    let lines: Vec<String> = groups.chunks(4).map(|line| line.join(" ")).collect();
    lines.join("\n")
}

/// Strip C0/DEL/C1 control characters and Unicode BiDi override/isolate marks
/// from untrusted single-line display metadata (filenames, nicknames, addresses,
/// domains, fingerprints).
pub fn sanitize_display_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        let is_c0 = code <= 0x1F;
        let is_del_or_c1 = (0x7F..=0x9F).contains(&code);
        let is_bidi = matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
        );
        if is_c0 || is_del_or_c1 || is_bidi {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Strip BiDi overrides and control characters from untrusted multiline text
/// (server rules, release notes) while preserving `\n` and `\t`.
pub fn sanitize_multiline_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\n' || ch == '\t' {
            out.push(ch);
            continue;
        }
        let code = ch as u32;
        let is_c0 = code <= 0x1F;
        let is_del_or_c1 = (0x7F..=0x9F).contains(&code);
        let is_bidi = matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
        );
        if is_c0 || is_del_or_c1 || is_bidi {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Validate that a link preview URL uses `http://` or `https://` (ASCII
/// case-insensitive), has a non-empty host, and contains no control, BiDi,
/// or whitespace bytes.
pub fn is_safe_http_url(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    if raw.chars().any(|ch| {
        let code = ch as u32;
        ch.is_whitespace()
            || code <= 0x1F
            || (0x7F..=0x9F).contains(&code)
            || matches!(
                code,
                0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
            )
    }) {
        return false;
    }
    // `get`: a byte index may lie inside a character of a hostile address.
    let after = |scheme: &str| {
        raw.get(..scheme.len())
            .filter(|head| head.eq_ignore_ascii_case(scheme))
            .and_then(|_| raw.get(scheme.len()..))
    };
    let Some(rest) = after("https://").or_else(|| after("http://")) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        // IPv6 literal `[::1]` or `[::1]:8080`
        let Some(end) = after_open.find(']') else {
            return false;
        };
        let inner = &after_open[..end];
        if inner.is_empty() {
            return false;
        }
        let trailing = &after_open[end + 1..];
        if !trailing.is_empty()
            && !trailing
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        inner
    } else if let Some((h, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        authority
    };
    !host.is_empty() && !host.starts_with('.') && !host.ends_with('.')
}

/// Extract the leading alphanumeric uppercase initial for a server badge (`shell-model.js`).
pub fn server_initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

/// A typed address without the secret part of an invite link, for logs and saved state.
pub(super) fn without_invite_token(addr: &str) -> &str {
    addr.split_once('#').map_or(addr, |(before, _)| before)
}
