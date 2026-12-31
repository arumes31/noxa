//! Input sanitization and validation for display names, file names,
//! server text, spoken names and custom metadata
//! (port of `display_name.go`, `file_name.go`, `server_text.go`,
//! `spoken_name.go`, `custom_metadata.go`).

use std::fmt;

use crate::wire_json::wire_struct;

// --- Unicode helpers (Go 1.27.5 `unicode.Cf` & `strings.EqualFold`) ---

/// Matches Go's `strings.EqualFold(name, ascii_lower)` for pure lowercase ASCII
/// targets: in Unicode simple case folding, only U+017F (`ſ`) folds to `'s'`
/// and U+212A (`K`) folds to `'k'`.
pub(crate) fn go_equal_fold_ascii(name: &str, ascii_lower: &str) -> bool {
    let mut a = name.chars();
    let mut b = ascii_lower.bytes();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(c), Some(want)) => {
                let folded = match c {
                    '\u{017f}' => 's',
                    '\u{212a}' => 'k',
                    _ => c.to_ascii_lowercase(),
                };
                if folded != want as char {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Matches Go 1.27.5 `unicode.Is(unicode.Cf, r)`.
pub(crate) fn is_unicode_cf(c: char) -> bool {
    matches!(
        c as u32,
        0x00ad
            | 0x0600..=0x0605
            | 0x061c
            | 0x06dd
            | 0x070f
            | 0x0890..=0x0891
            | 0x08e2
            | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x0110bd
            | 0x0110cd
            | 0x013430..=0x01343f
            | 0x01bca0..=0x01bca3
            | 0x01d173..=0x01d17a
            | 0x0e0001
            | 0x0e0020..=0x0e007f
    )
}

// --- file_name.go ---

/// Excludes bidi overrides/isolation and invisible separators from identifiers.
/// ZWJ/ZWNJ remain valid for joined emoji and ordinary scripts.
pub fn deceptive_name_rune(c: char) -> bool {
    (is_unicode_cf(c) && c != '\u{200c}' && c != '\u{200d}')
        || c == '\u{034f}'
        || c == '\u{2028}'
        || c == '\u{2029}'
}

/// Retains real Unicode names while excluding control and invisible formatting.
pub fn valid_identifier_text(value: &str) -> bool {
    !value
        .chars()
        .any(|c| c.is_control() || deceptive_name_rune(c))
}

/// Applies the same portable filename policy on every platform, rejecting
/// Windows reserved device names and alternate data streams even on Linux.
pub fn valid_file_leaf(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name.ends_with('.')
        || name.ends_with(' ')
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
    {
        return false;
    }
    if !valid_identifier_text(name) {
        return false;
    }
    let stem = name.split_once('.').map_or(name, |(s, _)| s);
    let stem = stem.trim_end_matches([' ', '.']).to_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = stem.strip_prefix(prefix)
            && matches!(
                rest,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        {
            return false;
        }
    }
    true
}

// --- display_name.go ---

pub const MAX_DISPLAY_NAME_LENGTH: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayNameSet {
    pub nickname: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayNameSaved {
    pub client_id: String,
    pub nickname: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayNameError {
    ControlCharacters,
    Length,
}

impl fmt::Display for DisplayNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ControlCharacters => {
                f.write_str("display name must not contain control characters")
            }
            Self::Length => f.write_str("display name must contain 1\u{2013}64 characters"),
        }
    }
}

impl std::error::Error for DisplayNameError {}

/// Validates a public display name before it reaches session state.
pub fn normalize_display_name(name: &str) -> Result<String, DisplayNameError> {
    if !valid_identifier_text(name) {
        return Err(DisplayNameError::ControlCharacters);
    }
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_DISPLAY_NAME_LENGTH {
        return Err(DisplayNameError::Length);
    }
    Ok(trimmed.to_string())
}

// --- server_text.go ---

pub const MAX_SERVER_BROADCAST_BYTES: usize = 2048;

/// Exposes only named presentation/rules settings. `Some("")` clears the
/// override; `None` is not a request to erase existing content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerTextSet {
    pub key: String,
    pub value: Option<String>,
}

impl ServerTextSet {
    pub fn valid(&self) -> bool {
        let Some(value) = &self.value else {
            return false;
        };
        if value.contains('\0') {
            return false;
        }
        match self.key.as_str() {
            "server_name" => value.len() <= 256 && !value.contains(['\r', '\n']),
            "motd" | "announcement" | "server_rules" => value.len() <= 64 * 1024,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerTextResult {
    pub key: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerBroadcast {
    pub text: String,
}

impl ServerBroadcast {
    pub fn valid(&self) -> bool {
        !self.text.trim().is_empty()
            && self.text.len() <= MAX_SERVER_BROADCAST_BYTES
            && !self.text.contains('\0')
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerBroadcastResult {
    pub content_hash: String,
}

// --- spoken_name.go ---

pub const CAPABILITY_SPOKEN_NAMES: &str = "server_spoken_names_v1";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpokenNameGet {
    pub client_id: String,
    pub language: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpokenNameData {
    pub client_id: String,
    pub language: String,
    pub nickname: String,
    pub key: String,
    pub data_base64: String,
    pub pending: bool,
}

// --- custom_metadata.go ---

pub const MAX_CUSTOM_METADATA_KEY_BYTES: usize = 128;
pub const MAX_CUSTOM_METADATA_VALUE_BYTES: usize = 4096;

fn valid_metadata_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CUSTOM_METADATA_KEY_BYTES
        && !value.chars().any(char::is_control)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomMetadataQuery {
    pub unique_id: String,
    pub after_key: String,
    pub limit: i64,
}

impl CustomMetadataQuery {
    pub fn valid(&self) -> bool {
        valid_metadata_id(&self.unique_id)
            && (self.after_key.is_empty() || valid_metadata_id(&self.after_key))
            && (0..=100).contains(&self.limit)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomMetadataEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomMetadataPage {
    pub unique_id: String,
    pub entries: Vec<CustomMetadataEntry>,
    pub next_after_key: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomMetadataChange {
    pub unique_id: String,
    pub key: String,
    pub value: Option<String>,
    pub delete: bool,
}

impl CustomMetadataChange {
    pub fn valid(&self) -> bool {
        if !valid_metadata_id(&self.unique_id)
            || !valid_metadata_id(&self.key)
            || self.delete == self.value.is_some()
        {
            return false;
        }
        match &self.value {
            None => true,
            Some(v) => v.len() <= MAX_CUSTOM_METADATA_VALUE_BYTES && !v.contains('\0'),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomMetadataResult {
    pub unique_id: String,
    pub key: String,
    pub deleted: bool,
}

// --- WireEncode / WireDecode ---

wire_struct!(DisplayNameSet {
    nickname: "nickname",
});

wire_struct!(DisplayNameSaved {
    client_id: "client_id",
    nickname: "nickname",
});

wire_struct!(ServerTextSet {
    key: "key",
    value: "value",
});

wire_struct!(ServerTextResult {
    key: "key",
    content_hash: "content_hash",
});

wire_struct!(ServerBroadcast { text: "text" });

wire_struct!(ServerBroadcastResult {
    content_hash: "content_hash",
});

wire_struct!(SpokenNameGet {
    client_id: "client_id",
    language: "language",
});

wire_struct!(SpokenNameData {
    client_id: "client_id",
    language: "language",
    nickname: "nickname",
    key: "key",
    data_base64: "data_base64"(omit),
    pending: "pending"(omit),
});

wire_struct!(CustomMetadataQuery {
    unique_id: "unique_id",
    after_key: "after_key"(omit),
    limit: "limit"(omit),
});

wire_struct!(CustomMetadataEntry {
    key: "key",
    value: "value",
});

wire_struct!(CustomMetadataPage {
    unique_id: "unique_id",
    entries: "entries"(array),
    next_after_key: "next_after_key"(omit),
});

wire_struct!(CustomMetadataChange {
    unique_id: "unique_id",
    key: "key",
    value: "value"(omit),
    delete: "delete"(omit),
});

wire_struct!(CustomMetadataResult {
    unique_id: "unique_id",
    key: "key",
    deleted: "deleted",
});
