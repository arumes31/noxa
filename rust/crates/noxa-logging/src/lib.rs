//! The level and the mode of the server's log.
//!
//! Go builds a zap logger here. The port stops at what the caller asked
//! for: which logger writes it is not decided yet (rust/BRIDGE.md).

use std::fmt;

use noxa_gocompat_strconv::quote;

/// A logging priority, lowest first, as zap orders them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
    DPanic,
    Panic,
    Fatal,
}

impl Level {
    pub const ALL: [Self; 7] = [
        Self::Debug,
        Self::Info,
        Self::Warn,
        Self::Error,
        Self::DPanic,
        Self::Panic,
        Self::Fatal,
    ];

    fn exact(text: &[u8]) -> Option<Self> {
        Some(match text {
            b"debug" => Self::Debug,
            // The empty text is info, as in zap.
            b"info" | b"" => Self::Info,
            b"warn" | b"warning" => Self::Warn,
            b"error" => Self::Error,
            b"dpanic" => Self::DPanic,
            b"panic" => Self::Panic,
            b"fatal" => Self::Fatal,
            _ => return None,
        })
    }

    /// Reads a level as zap does: as written, or in lower case.
    pub fn parse(text: impl AsRef<[u8]>) -> Result<Self, Error> {
        let text = text.as_ref();
        // Go lowers one character to one character.
        let lower: String = String::from_utf8_lossy(text)
            .chars()
            .map(|c| c.to_lowercase().next().unwrap_or(c))
            .collect();
        Self::exact(text)
            .or_else(|| Self::exact(lower.as_bytes()))
            .ok_or_else(|| Error(text.to_vec()))
    }
}

/// The level text that is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(Vec<u8>);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = quote(&self.0);
        write!(f, "invalid log level {level}: unrecognized level: {level}")
    }
}

impl std::error::Error for Error {}

/// How often a repeated message is written within a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sampling {
    pub initial: u32,
    pub thereafter: u32,
}

/// What `new` decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Console-friendly and colored; otherwise structured JSON.
    pub development: bool,
    pub level: Level,
    pub sampling: Option<Sampling>,
}

impl Config {
    /// Whether a message of `level` is written.
    pub fn enabled(&self, level: Level) -> bool {
        level >= self.level
    }

    pub fn encoding(&self) -> &'static str {
        if self.development { "console" } else { "json" }
    }
}

/// The configuration for development or production use. Both modes honor
/// the validated level.
pub fn new(dev_mode: bool, level: impl AsRef<[u8]>) -> Result<Config, Error> {
    Ok(Config {
        development: dev_mode,
        level: Level::parse(level)?,
        sampling: (!dev_mode).then_some(Sampling {
            initial: 100,
            thereafter: 10,
        }),
    })
}
