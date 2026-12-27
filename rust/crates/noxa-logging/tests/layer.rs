//! The layer end to end: events of `tracing` become zap's lines. The
//! bytes of a line for given values are in tests/golden.rs.

use std::io::Write;
use std::sync::{Arc, Mutex};

use noxa_logging::new;
use tracing_subscriber::{prelude::*, reload};

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lines").extend(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().expect("lines"))).expect("text")
    }
}

fn clock() -> i64 {
    1_766_750_000_500_000_000
}

#[test]
fn events_become_lines_with_the_fields_in_their_order() {
    let lines = Lines::default();
    let config = new(false, "info").expect("config");
    let layer = config.layer(lines.clone()).with_clock(clock);
    let (filter, level) = reload::Layer::new(config.level_filter());
    let subscriber = tracing_subscriber::registry().with(filter).with(layer);
    tracing::subscriber::with_default(subscriber, || {
        let error = std::io::Error::other("unavailable");
        let line = line!() + 1;
        tracing::warn!(
            dataset = "chat",
            error = &error as &dyn std::error::Error,
            n = -3,
            big = u64::MAX,
            ok = true,
            ratio = 0.5,
            "retention batch failed"
        );
        let want = format!(
            "{{\"level\":\"warn\",\"ts\":1766750000.5,\"caller\":\"tests/layer.rs:{line}\",\"msg\":\"retention batch failed\",\"dataset\":\"chat\",\"error\":\"unavailable\",\"n\":-3,\"big\":18446744073709551615,\"ok\":true,\"ratio\":0.5}}\n"
        );
        assert_eq!(lines.take(), want);

        tracing::info!("user {} said \"hi\"\n", 7);
        assert!(lines.take().contains(r#""msg":"user 7 said \"hi\"\n"}"#));

        // Below the level nothing is written, until the level changes.
        tracing::debug!("quiet");
        assert_eq!(lines.take(), "");
        let debug = new(false, "debug").expect("config").level_filter();
        level.modify(|filter| *filter = debug).expect("reload");
        tracing::debug!("loud");
        assert!(lines.take().starts_with(r#"{"level":"debug","#));

        // Production writes the first 100 of a message in a second, then
        // every 10th.
        for _ in 0..250 {
            tracing::error!("same");
        }
        assert_eq!(lines.take().lines().count(), 115);
    });
}

#[test]
fn development_writes_console_lines_without_sampling_and_levels_above_error_write_nothing() {
    let lines = Lines::default();
    let config = new(true, "debug").expect("config");
    let subscriber = tracing_subscriber::registry()
        .with(config.level_filter())
        .with(config.layer(lines.clone()).with_clock(clock));
    tracing::subscriber::with_default(subscriber, || {
        let error = std::io::Error::other("unavailable");
        let line = line!() + 1;
        tracing::warn!(
            dataset = "chat",
            error = &error as &dyn std::error::Error,
            n = -3,
            "retention batch failed"
        );
        let want = format!(
            "2025-12-26T11:53:20.500Z\tWARN\ttests/layer.rs:{line}\tretention batch failed\t{{\"dataset\": \"chat\", \"error\": \"unavailable\", \"n\": -3}}\n"
        );
        assert_eq!(lines.take(), want);

        let line = line!() + 1;
        tracing::info!("plain dev message");
        assert_eq!(
            lines.take(),
            format!("2025-12-26T11:53:20.500Z\tINFO\ttests/layer.rs:{line}\tplain dev message\n")
        );

        for _ in 0..250 {
            tracing::info!("same");
        }
    });
    assert_eq!(lines.take().lines().count(), 250);

    // Custom timezone offset in development mode.
    let subscriber = tracing_subscriber::registry()
        .with(config.level_filter())
        .with(
            config
                .layer(lines.clone())
                .with_clock(clock)
                .with_offset(2 * 3600),
        );
    tracing::subscriber::with_default(subscriber, || {
        let line = line!() + 1;
        tracing::debug!("shifted");
        assert_eq!(
            lines.take(),
            format!("2025-12-26T13:53:20.500+0200\tDEBUG\ttests/layer.rs:{line}\tshifted\n")
        );
    });

    let config = new(false, "panic").expect("config");
    let subscriber = tracing_subscriber::registry()
        .with(config.level_filter())
        .with(config.layer(lines.clone()));
    tracing::subscriber::with_default(subscriber, || tracing::error!("lost"));
    assert_eq!(lines.take(), "");
}
