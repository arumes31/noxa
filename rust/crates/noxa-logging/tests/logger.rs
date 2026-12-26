//! The tests of internal/logging/logger_test.go, as far as they are about
//! the level and the mode.

use noxa_logging::{Level, Sampling, new};

#[test]
fn dev_honors_configured_level() {
    let config = new(true, "error").expect("config");
    assert!(!config.enabled(Level::Debug) && !config.enabled(Level::Info));
    assert!(config.enabled(Level::Error));
    assert!(new(true, "debug").expect("config").enabled(Level::Info));
}

#[test]
fn production_sampling_is_explicit() {
    let production = new(false, "info").expect("config");
    let want = Sampling {
        initial: 100,
        thereafter: 10,
    };
    assert_eq!(production.sampling, Some(want));
    assert_eq!(production.encoding(), "json");
    let development = new(true, "info").expect("config");
    assert_eq!(development.sampling, None);
    assert_eq!(development.encoding(), "console");
}

#[test]
fn invalid_level() {
    for dev in [false, true] {
        assert!(new(dev, "invalid-level").is_err());
    }
}

#[test]
fn production_levels() {
    for level in ["debug", "info", "warn", "error", "dpanic", "panic", "fatal"] {
        assert!(new(false, level).is_ok(), "{level}");
    }
}
