//! Spoken session names for the desktop client's announcements ("Joshi
//! ist dem Channel beigetreten"), a port of the Go package
//! `internal/speechnames`.
//!
//! Each (language, normalized name) is synthesized once with the ST13
//! voice, stored as a WAV under the data directory and pruned after 30
//! days without use.
//!
//! A name is bytes here, as a Go string may hold bytes that are not UTF-8.
//! Known differences from Go are listed in `rust/BRIDGE.md`.

use std::fmt;
use std::time::Duration;

use sha2::{Digest, Sha256};

mod engine;
mod master;
mod service;
mod tables;

pub use engine::{DEFAULT_MODEL_DIR, DEFAULT_TTS, Engine, EngineError, ST13_BLEND, blend_style};
pub use master::{BadClip, SAMPLE_RATE, master};
pub use service::{PRONUNCIATIONS_FILE, Service, SynthesisError, Synthesizer, open};

/// The most characters a spoken name has.
pub const MAX_NAME_RUNES: usize = 32;

/// Unused clips are deleted after this; a later fetch makes them again.
pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);

/// The recorded announcement languages.
pub const LANGUAGES: [&str; 2] = ["en", "de"];

/// Why [`Service::clip`] has no clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The feature is off, the language is not recorded, or the name
    /// failed a short while ago.
    Unavailable,
    /// Nothing of the name can be spoken.
    Unspeakable,
    /// Too many clips are being made, or the caller's allowance is used up.
    RateLimited,
    /// The clip is being made in the background.
    Pending,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "speechnames: unavailable",
            Self::Unspeakable => "speechnames: nothing speakable in this name",
            Self::RateLimited => "speechnames: synthesis budget exhausted",
            Self::Pending => "speechnames: clip is being synthesized",
        })
    }
}

impl std::error::Error for Error {}

fn in_ranges(table: &[(u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    table
        .binary_search_by(|&(low, high)| {
            if high < c {
                std::cmp::Ordering::Less
            } else if low > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// The name without the server's duplicate suffix: Go's regular
/// expression `#M?[0-9]+$`.
fn without_dedupe_suffix(name: &[u8]) -> &[u8] {
    let digits = name.iter().rev().take_while(|b| b.is_ascii_digit()).count();
    let head = &name[..name.len() - digits];
    match head {
        _ if digits == 0 => name,
        [rest @ .., b'#'] | [rest @ .., b'#', b'M'] => rest,
        _ => name,
    }
}

/// The spoken form of a nickname: without the server's duplicate suffix
/// (#2, #M1), emoji, control and format characters, at most
/// [`MAX_NAME_RUNES`] characters. It is empty when nothing speakable is
/// left. Bytes that are not UTF-8 are left out.
#[must_use]
pub fn normalize(nickname: &[u8]) -> String {
    let name = without_dedupe_suffix(noxa_gocompat_strings::trim_space(nickname));
    // Go's strings.Map sees every byte that is not UTF-8 as U+FFFD, which
    // is dropped like the character itself.
    let mapped: String = String::from_utf8_lossy(name)
        .chars()
        .filter_map(|c| {
            if in_ranges(tables::SPACE, c) {
                Some(' ')
            } else if in_ranges(tables::DROPPED, c) {
                None
            } else {
                Some(c)
            }
        })
        .collect();
    let words: Vec<&str> = mapped.split(' ').filter(|word| !word.is_empty()).collect();
    let name: String = words.join(" ").chars().take(MAX_NAME_RUNES).collect();
    let name = name.trim_matches(' ');
    if name.chars().any(|c| in_ranges(tables::LETTER_OR_DIGIT, c)) {
        name.to_owned()
    } else {
        String::new()
    }
}

/// The name of the clip of a normalized name in one language.
#[must_use]
pub fn key(language: &[u8], name: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(language);
    hash.update(b"\n");
    hash.update(name);
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The smallest character of the orbit of `c` under Go's
/// `unicode.SimpleFold`.
fn fold(c: char) -> u32 {
    let c = u32::from(c);
    match tables::FOLD.binary_search_by_key(&c, |&(from, _)| from) {
        Ok(at) => tables::FOLD[at].1,
        Err(_) => c,
    }
}

/// Go's `strings.EqualFold` for strings that are UTF-8.
fn equal_fold(a: &str, b: &str) -> bool {
    a.chars().map(fold).eq(b.chars().map(fold))
}
