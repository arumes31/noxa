//! The log of the server: its level and mode, the sampling of repeated
//! messages and the lines it writes, as zap does them in Go.
//!
//! [`new`] reads what the operator configured. [`Config::layer`] gives the
//! `tracing` layer that writes zap's production JSON lines or development
//! console lines, and [`Config::level_filter`] the filter to put in front of
//! it, inside a `tracing_subscriber::reload::Layer` where the level changes
//! at runtime:
//!
//! ```
//! use tracing_subscriber::{prelude::*, reload};
//! let config = noxa_logging::new(false, "info").expect("level");
//! let (filter, _handle) = reload::Layer::new(config.level_filter());
//! let subscriber = tracing_subscriber::registry()
//!     .with(filter)
//!     .with(config.layer(std::io::stderr()));
//! tracing::subscriber::with_default(subscriber, || tracing::info!("ready"));
//! ```
//!
//! Development mode writes zap's tab-separated console lines with UTC
//! ISO-8601 timestamps by default (or a fixed timezone offset via
//! [`JsonLayer::with_offset`]), without sampling.

use std::fmt;

use noxa_gocompat_strconv::quote;
use tracing_subscriber::filter::LevelFilter;

mod console;
mod json;
mod layer;
mod sampler;

pub use console::encode_console;
pub use json::{Value, encode};
pub use layer::JsonLayer;
pub use sampler::Sampler;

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
    /// The name zap writes in JSON mode.
    pub fn name(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::DPanic => "dpanic",
            Self::Panic => "panic",
            Self::Fatal => "fatal",
        }
    }

    /// The upper-case name zap writes in development console mode.
    pub fn upper_name(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::DPanic => "DPANIC",
            Self::Panic => "PANIC",
            Self::Fatal => "FATAL",
        }
    }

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
    /// Human-readable console format (matching `zap.NewDevelopmentConfig`); otherwise structured JSON.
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

    /// The filter of `tracing` for the level. The levels above error have
    /// no events in `tracing`, so they let nothing through.
    pub fn level_filter(&self) -> LevelFilter {
        match self.level {
            Level::Debug => LevelFilter::DEBUG,
            Level::Info => LevelFilter::INFO,
            Level::Warn => LevelFilter::WARN,
            Level::Error => LevelFilter::ERROR,
            Level::DPanic | Level::Panic | Level::Fatal => LevelFilter::OFF,
        }
    }

    /// The layer that writes the lines to `writer`, with the format and
    /// sampling of this configuration and the clock of the machine.
    pub fn layer<W: std::io::Write + Send + 'static>(&self, writer: W) -> JsonLayer<W> {
        JsonLayer::new(writer, self.sampling.map(Sampler::new)).with_development(self.development)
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
