//! Pairing and device-link secret redaction for client logs
//! (port of `client/log_redaction.go`).

/// Replacement text substituted for redacted secrets.
pub const LOG_REDACTED: &str = "[redacted]";

const SECRET_PARAMS: &[&str] = &[
    "pairing_code",
    "pairing-code",
    "pairingcode",
    "pair_code",
    "pair-code",
    "paircode",
    "link_secret",
    "link-secret",
    "linksecret",
    "device_link",
    "device-link",
    "devicelink",
    "secret",
    "token",
    "code",
    "link",
    "key",
    "k",
];

const SECRET_JSON_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "link_secret",
    "pairing_code",
    "pairing_token",
    "link_code",
    "device_link",
    "secret",
    "token",
    "qr",
    "k",
];

/// Masks pairing URLs, secret query/fragment parameters, secret JSON members,
/// formatted pairing codes (`XXXX-XXXX` with at least one letter), and QR
/// image data URLs in a log record. Text without secrets is returned unchanged.
pub fn redact_log_secrets(input: &[u8]) -> Vec<u8> {
    let step1 = redact_link_url_fragments(input);
    let step2 = redact_secret_parameters(&step1);
    let step3 = redact_secret_json_members(&step2);
    let step4 = redact_pairing_codes(&step3);
    redact_qr_data_urls(&step4)
}

fn is_re2_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r')
}

fn is_url_stop(b: u8) -> bool {
    is_re2_space(b) || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'\\')
}

fn is_param_val_stop(b: u8) -> bool {
    is_url_stop(b) || b == b'&'
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

/// Pattern 1: `(?i)(https?://[^\s"'<>\\]*?/link)#[^\s"'<>\\]*` -> `${1}#[redacted]`
fn redact_link_url_fragments(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let prefix_len = if starts_with_ignore_ascii_case(&input[i..], b"https://") {
            8
        } else if starts_with_ignore_ascii_case(&input[i..], b"http://") {
            7
        } else {
            0
        };
        if prefix_len > 0 {
            let mut token_end = i + prefix_len;
            while token_end < input.len() && !is_url_stop(input[token_end]) {
                token_end += 1;
            }
            // Find earliest `/link#` inside `input[i + prefix_len .. token_end]`.
            let search = &input[i + prefix_len..token_end];
            let mut found = None;
            if search.len() >= 6 {
                for pos in 0..=(search.len() - 6) {
                    if starts_with_ignore_ascii_case(&search[pos..], b"/link#") {
                        found = Some(i + prefix_len + pos);
                        break;
                    }
                }
            }
            if let Some(link_pos) = found {
                // Keep everything up to and including `/link#`, replace rest of fragment.
                out.extend_from_slice(&input[i..link_pos + 6]);
                out.extend_from_slice(LOG_REDACTED.as_bytes());
            } else {
                // No `/link#` anywhere in this URL token: copy the whole token in O(N).
                out.extend_from_slice(&input[i..token_end]);
            }
            i = token_end;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

/// Pattern 2: `(?i)([#&?](?:k|key|secret|token|code|link|pair(?:ing)?[_-]?code|link[_-]?secret|device[_-]?link)=)[^\s&"'<>\\]+`
fn redact_secret_parameters(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if matches!(input[i], b'#' | b'&' | b'?') {
            let mut matched_param = None;
            for name in SECRET_PARAMS {
                let nb = name.as_bytes();
                let eq_pos = i + 1 + nb.len();
                if eq_pos < input.len()
                    && input[eq_pos] == b'='
                    && starts_with_ignore_ascii_case(&input[i + 1..], nb)
                {
                    let val_start = eq_pos + 1;
                    let mut val_end = val_start;
                    while val_end < input.len() && !is_param_val_stop(input[val_end]) {
                        val_end += 1;
                    }
                    if val_end > val_start {
                        matched_param = Some((val_start, val_end));
                        break;
                    }
                }
            }
            if let Some((val_start, val_end)) = matched_param {
                out.extend_from_slice(&input[i..val_start]);
                out.extend_from_slice(LOG_REDACTED.as_bytes());
                i = val_end;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

/// Pattern 3: `(?i)("(?:k|secret|token|access_token|refresh_token|link_secret|pairing_code|pairing_token|link_code|device_link|qr)"\s*:\s*")(?:[^"\\]|\\.)*(")`
fn redact_secret_json_members(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'"' {
            let mut matched = None;
            for key in SECRET_JSON_KEYS {
                let kb = key.as_bytes();
                let close_key = i + 1 + kb.len();
                if close_key < input.len()
                    && input[close_key] == b'"'
                    && starts_with_ignore_ascii_case(&input[i + 1..], kb)
                {
                    let mut p = close_key + 1;
                    while p < input.len() && is_re2_space(input[p]) {
                        p += 1;
                    }
                    if p >= input.len() || input[p] != b':' {
                        continue;
                    }
                    p += 1;
                    while p < input.len() && is_re2_space(input[p]) {
                        p += 1;
                    }
                    if p >= input.len() || input[p] != b'"' {
                        continue;
                    }
                    let val_start = p + 1;
                    let mut q = val_start;
                    let mut valid_end = None;
                    while q < input.len() {
                        if input[q] == b'"' {
                            valid_end = Some(q);
                            break;
                        }
                        if input[q] == b'\\' {
                            // In RE2 `.` matches any character except `\n`.
                            if q + 1 >= input.len() || input[q + 1] == b'\n' {
                                break;
                            }
                            q += 2;
                        } else {
                            q += 1;
                        }
                    }
                    if let Some(close_val) = valid_end {
                        matched = Some((val_start, close_val));
                        break;
                    }
                }
            }
            if let Some((val_start, close_val)) = matched {
                out.extend_from_slice(&input[i..val_start]);
                out.extend_from_slice(LOG_REDACTED.as_bytes());
                out.push(b'"');
                i = close_val + 1;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_pairing_code_byte(b: u8) -> bool {
    matches!(
        b,
        b'2'..=b'9'
            | b'A'..=b'H'
            | b'J'..=b'K'
            | b'M'..=b'N'
            | b'P'..=b'Z'
    )
}

/// Pattern 4: `\b[23456789ABCDEFGHJKMNPQRSTUVWXYZ]{4}-[23456789ABCDEFGHJKMNPQRSTUVWXYZ]{4}\b`
/// (only redacted when containing at least one ASCII uppercase letter).
fn redact_pairing_codes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if i + 9 <= input.len()
            && input[i + 4] == b'-'
            && (i == 0 || !is_word_byte(input[i - 1]))
            && (i + 9 == input.len() || !is_word_byte(input[i + 9]))
            && input[i..i + 4].iter().all(|&b| is_pairing_code_byte(b))
            && input[i + 5..i + 9].iter().all(|&b| is_pairing_code_byte(b))
        {
            let slice = &input[i..i + 9];
            if slice.iter().any(|b| b.is_ascii_uppercase()) {
                out.extend_from_slice(LOG_REDACTED.as_bytes());
            } else {
                out.extend_from_slice(slice);
            }
            i += 9;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn is_base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

/// Pattern 5: `data:image/(?:png|svg\+xml|jpeg|gif);base64,[A-Za-z0-9+/=]{64,}`
fn redact_qr_data_urls(input: &[u8]) -> Vec<u8> {
    const PREFIXES: &[&[u8]] = &[
        b"data:image/png;base64,",
        b"data:image/svg+xml;base64,",
        b"data:image/jpeg;base64,",
        b"data:image/gif;base64,",
    ];
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let mut matched_end = None;
        if input[i] == b'd' {
            for prefix in PREFIXES {
                if input[i..].starts_with(prefix) {
                    let b64_start = i + prefix.len();
                    let mut b64_end = b64_start;
                    while b64_end < input.len() && is_base64_byte(input[b64_end]) {
                        b64_end += 1;
                    }
                    if b64_end - b64_start >= 64 {
                        matched_end = Some(b64_end);
                        break;
                    }
                }
            }
        }
        if let Some(end) = matched_end {
            out.extend_from_slice(b"data:image/png;base64,");
            out.extend_from_slice(LOG_REDACTED.as_bytes());
            i = end;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}
