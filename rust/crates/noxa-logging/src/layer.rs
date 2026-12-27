//! The `tracing` layer that writes zap's lines.

use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use crate::{Level, Sampler, Value, encode, encode_console};

enum Owned {
    Str(String),
    Error(String),
    Int(i64),
    Uint(u64),
    Bool(bool),
    Float(f64),
}

#[derive(Default)]
struct Fields {
    message: String,
    fields: Vec<(&'static str, Owned)>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let text = format!("{value:?}");
        if field.name() == "message" {
            self.message = text;
        } else {
            self.fields.push((field.name(), Owned::Str(text)));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.into();
        } else {
            self.fields.push((field.name(), Owned::Str(value.into())));
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.fields
            .push((field.name(), Owned::Error(value.to_string())));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.push((field.name(), Owned::Int(value)));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.push((field.name(), Owned::Uint(value)));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields.push((field.name(), Owned::Bool(value)));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.fields.push((field.name(), Owned::Float(value)));
    }
}

/// The last two parts of a path and the line, as zap's short caller.
fn caller(file: &str, line: u32) -> String {
    let file = file.replace('\\', "/");
    let short = file.rsplitn(3, '/').collect::<Vec<_>>();
    match short[..] {
        [name, folder, _] => format!("{folder}/{name}:{line}"),
        _ => format!("{file}:{line}"),
    }
}

fn system_nanos() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |since| since.as_nanos() as i64)
}

/// Writes one line per event that the sampler lets through: JSON in
/// production mode, tab-separated console lines in development mode.
pub struct JsonLayer<W> {
    writer: Mutex<W>,
    sampler: Option<Sampler>,
    development: bool,
    offset_secs: i32,
    clock: fn() -> i64,
}

impl<W: Write + Send + 'static> JsonLayer<W> {
    pub fn new(writer: W, sampler: Option<Sampler>) -> Self {
        Self {
            writer: Mutex::new(writer),
            sampler,
            development: false,
            offset_secs: 0,
            clock: system_nanos,
        }
    }

    /// Selects development console output (`true`) or production JSON output (`false`).
    pub fn with_development(mut self, development: bool) -> Self {
        self.development = development;
        self
    }

    /// Fixed timezone offset in seconds east of UTC for development console timestamps.
    pub fn with_offset(mut self, offset_secs: i32) -> Self {
        self.offset_secs = offset_secs;
        self
    }

    /// The same layer with another clock: nanoseconds since 1970.
    pub fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = clock;
        self
    }
}

impl<S: Subscriber, W: Write + Send + 'static> Layer<S> for JsonLayer<W> {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let metadata = event.metadata();
        let level = match *metadata.level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            // zap has nothing below debug.
            tracing::Level::DEBUG | tracing::Level::TRACE => Level::Debug,
        };
        let mut seen = Fields::default();
        event.record(&mut seen);
        let now = (self.clock)();
        let sampled = self.sampler.as_ref();
        if sampled.is_some_and(|sampler| !sampler.check(level, seen.message.as_bytes(), now)) {
            return;
        }
        let fields: Vec<(&[u8], Value)> = seen
            .fields
            .iter()
            .map(|(name, value)| {
                let value = match value {
                    Owned::Str(text) => Value::Str(text.as_bytes()),
                    Owned::Error(text) => Value::Error(text.as_bytes()),
                    Owned::Int(number) => Value::Int(*number),
                    Owned::Uint(number) => Value::Uint(*number),
                    Owned::Bool(value) => Value::Bool(*value),
                    Owned::Float(number) => Value::Float(*number),
                };
                (name.as_bytes(), value)
            })
            .collect();
        let caller = caller(
            metadata.file().unwrap_or("undefined"),
            metadata.line().unwrap_or(0),
        );
        let line = if self.development {
            encode_console(
                level,
                now,
                self.offset_secs,
                caller.as_bytes(),
                seen.message.as_bytes(),
                &fields,
            )
        } else {
            encode(
                level,
                now,
                caller.as_bytes(),
                seen.message.as_bytes(),
                &fields,
            )
        };
        // A log that cannot be written has nowhere to say so.
        let _ = self.writer.lock().expect("writer").write_all(&line);
    }
}
