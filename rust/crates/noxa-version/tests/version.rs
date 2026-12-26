//! The tests of internal/version for what is ported: version_test.go
//! (metadata, Parse, Compare, IsPrerelease, IsRelease) and
//! client_minimum_test.go.

use noxa_version::{
    ClientMinimum, DECLARED_RELEASE, Metadata, client_recommended, compare, is_prerelease,
    is_release, parse,
};

#[test]
fn metadata_versions() {
    let fallback = format!("{DECLARED_RELEASE}-dev+unknown");
    for (version, expected) in [
        ("v0.4.0", "0.4.0"),
        ("0.4.0-dev+gabc1234", "0.4.0-dev+gabc1234"),
        (
            "0.4.0-dev+gabc1234.dirty.hdef5678",
            "0.4.0-dev+gabc1234.dirty.hdef5678",
        ),
        ("0.0.0-dev", fallback.as_str()),
    ] {
        let metadata = Metadata {
            version: version.into(),
            ..Metadata::default()
        };
        assert_eq!(metadata.to_string(), expected);
        assert_eq!(metadata.short(), expected);
    }
}

#[test]
fn parse_versions() {
    assert_eq!(parse("v0.4.0+87"), ("0.4.0", 87));
    assert_eq!(parse("0.4.0-dev+gabc1234"), ("0.4.0", 0));
    assert_eq!(parse("v1.2.3"), ("1.2.3", 0));
}

#[test]
fn compare_versions() {
    for (candidate, current, expected) in [
        ("v0.4.1", "0.4.0", true),
        ("v0.4.0", "0.5.0", false),
        ("v0.4.0", "0.4.0-dev+gabc", true),
        ("v0.4.0-dev.2", "0.4.0", false),
        ("v0.4.0-rc.10", "0.4.0-rc.2", true),
        ("v0.4.0+new", "0.4.0+old", false),
        ("v1.0.0", "0.9.9", true),
        ("latest", "0.4.0", false),
    ] {
        assert_eq!(
            compare(candidate, current),
            expected,
            "{candidate} {current}"
        );
    }
}

#[test]
fn prerelease_and_release() {
    for (version, expected) in [
        ("v0.4.0-rc.1", true),
        ("0.4.0-dev+gabc", true),
        ("0.4.0", false),
        ("not-semver", false),
    ] {
        assert_eq!(is_prerelease(version), expected, "{version}");
    }
    for (version, expected) in [
        ("0.6.1", true),
        ("v0.6.1+abc", true),
        ("0.6.1-dev+gabc", false),
        ("0.6.1-rc.1", false),
        ("dev", false),
        ("", false),
    ] {
        assert_eq!(is_release(version), expected, "{version}");
    }
}

#[test]
fn client_minimum() {
    // configured, server, client, allow; None for a configured value that is invalid.
    for (name, configured, server, client, allow) in [
        ("any legacy", "0.0.0", "unknown", "", Some(true)),
        (
            "any descriptive",
            "0.0.0",
            "unknown",
            "0.5.59 (Windows amd64)",
            Some(true),
        ),
        ("old", "0.5.94", "0.5.95", "0.5.59", Some(false)),
        ("boundary", "0.5.94", "0.5.95", "0.5.94", Some(true)),
        ("newer", "0.5.94", "0.5.95", "0.6.0", Some(true)),
        ("missing", "0.5.94", "0.5.95", "", Some(false)),
        ("unknown", "0.5.94", "0.5.95", "unknown", Some(false)),
        (
            "malformed client",
            "0.5.94",
            "0.5.95",
            "0.5.94.1",
            Some(false),
        ),
        ("leading zero", "0.5.94", "0.5.95", "0.5.094", Some(false)),
        (
            "prerelease below stable",
            "0.5.94",
            "0.5.95",
            "0.5.94-rc.1",
            Some(false),
        ),
        (
            "later prerelease",
            "0.5.94",
            "0.5.95",
            "0.5.95-rc.1",
            Some(true),
        ),
        (
            "prerelease numeric order",
            "0.5.94-rc.10",
            "0.5.95",
            "0.5.94-rc.2",
            Some(false),
        ),
        (
            "metadata ignored",
            "0.5.94+server",
            "0.5.95",
            "v0.5.94+client.123",
            Some(true),
        ),
        (
            "sentinel old",
            "9.9.9",
            "0.5.94+server",
            "0.5.93",
            Some(false),
        ),
        (
            "sentinel equal",
            "9.9.9",
            "0.5.94+server",
            "0.5.94+client",
            Some(true),
        ),
        ("sentinel newer", "9.9.9", "0.5.94", "0.5.95", Some(true)),
        (
            "sentinel prerelease",
            "9.9.9",
            "0.5.94-rc.2",
            "0.5.94-rc.1",
            Some(false),
        ),
        ("sentinel unknown", "9.9.9", "unknown", "99.0.0", None),
        ("sentinel missing", "9.9.9", "", "99.0.0", None),
        ("four part invalid", "9.9.9.9", "0.5.94", "99.0.0", None),
        (
            "exact sentinel only",
            "v9.9.9",
            "0.5.94",
            "0.5.94",
            Some(false),
        ),
        (
            "metadata not sentinel",
            "9.9.9+build",
            "0.5.94",
            "0.5.94",
            Some(false),
        ),
        ("empty invalid", "", "0.5.94", "0.5.94", None),
        ("garbage invalid", "latest", "0.5.94", "0.5.94", None),
    ] {
        let policy = ClientMinimum::new(configured, server);
        assert_eq!(policy.is_err(), allow.is_none(), "{name}");
        let Ok(policy) = policy else { continue };
        let reason = policy.rejection(client);
        assert_eq!(reason.is_empty(), allow == Some(true), "{name}: {reason}");
        let actionable = reason.contains("required >=") && reason.contains("update noXa");
        assert!(
            reason.is_empty() || actionable,
            "{name}: not actionable: {reason}"
        );
    }
}

#[test]
fn client_recommended_versions() {
    for (name, configured, server, want) in [
        ("default is the server version", "", "0.6.1", Some("0.6.1")),
        ("default normalized", "", "v0.6.1+abc", Some("0.6.1+abc")),
        ("dev server recommends nothing", "", "0.6.1-dev", Some("")),
        ("unknown server recommends nothing", "", "unknown", Some("")),
        ("override", "0.6.0", "0.6.1", Some("0.6.0")),
        ("override normalized", "v0.6.0", "0.6.1", Some("0.6.0")),
        ("none disables", "none", "0.6.1", Some("")),
        ("garbage invalid", "latest", "0.6.1", None),
        ("four part invalid", "0.6.0.1", "0.6.1", None),
    ] {
        assert_eq!(client_recommended(configured, server).ok(), want, "{name}");
    }
}
