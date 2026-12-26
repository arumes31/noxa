//! The constants of this crate are those of `internal/authorization/`.
//!
//! `rust/authorization-rs/constants/constants.txt` is printed by a Go
//! program from the Go package, and `rust/tools/parity.sh` checks that it
//! still is what that program prints. Here the same text is built from this
//! crate and compared whole: a constant that Go does not have, one that is
//! missing here and one with another value all fail.

#![allow(clippy::unwrap_used)]

use noxa_authorization::{
    Capability, ChannelChangeKind, Error, MAX_ROLE_ICON_BYTES, MAX_ROLE_ICON_DIMENSION,
    MAX_ROLE_ICON_IMAGES_ENCODED, OverrideEffect, Reason, RoleChangeKind, RolePolicy, capabilities,
    starter_roles,
};

/// `VIEW_CHANNEL` as Go names it: `ViewChannel`.
fn go_name(constant: &str) -> String {
    constant
        .split('_')
        .map(|word| word[..1].to_string() + &word[1..].to_lowercase())
        .collect()
}

fn keys(capabilities: &[Capability]) -> String {
    let keys: Vec<&str> = capabilities.iter().map(Capability::as_str).collect();
    keys.join(",")
}

#[test]
fn constants_are_those_of_the_go_package() {
    let mut lines = Vec::new();
    for (kind, prefix, all) in [
        ("Capability", "", Capability::ALL),
        ("OverrideEffect", "", OverrideEffect::ALL),
        ("RoleChangeKind", "", RoleChangeKind::ALL),
        ("ChannelChangeKind", "Channel", ChannelChangeKind::ALL),
    ] {
        for (constant, text) in all {
            lines.push(format!(
                "const\t{kind}\t{prefix}{}\t{text}",
                go_name(constant)
            ));
        }
    }
    for (name, value) in [
        ("MaxRoleIconBytes", MAX_ROLE_ICON_BYTES as i64),
        ("MaxRoleIconDimension", MAX_ROLE_ICON_DIMENSION),
        (
            "MaxRoleIconImagesEncoded",
            MAX_ROLE_ICON_IMAGES_ENCODED as i64,
        ),
    ] {
        lines.push(format!("const\tuntyped int\t{name}\t{value}"));
    }
    lines.sort();

    assert_eq!(capabilities().len(), Capability::ALL.len());
    for info in capabilities() {
        lines.push(format!(
            "capability\t{}\t{}\t{}\t{}\t{}\t{}",
            info.key,
            info.group,
            info.english,
            info.german,
            info.channel,
            keys(info.requires)
        ));
    }
    for role in starter_roles() {
        assert_eq!((role.id, &role.icon_image), (0, &None));
        lines.push(format!(
            "starter\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            role.name,
            role.position,
            role.color,
            role.icon,
            role.hoist,
            role.mentionable,
            role.deletion_protected,
            keys(&role.permissions)
        ));
    }
    let pending = Error::EnforcementPending {
        committed: Box::new(RolePolicy::default()),
        cause: None,
    };
    for (name, error) in [
        ("ErrAuthorizationBusy", Error::Busy),
        ("ErrAuthorizationUnavailable", Error::Unavailable(None)),
        ("ErrEnforcementPending", pending),
        (
            "ErrIncompatibleAdministration",
            Error::IncompatibleAdministration,
        ),
        ("ErrLifecycleUnchanged", Error::LifecycleUnchanged),
        ("ErrRoleConflict", Error::RoleConflict),
        ("ErrRoleForbidden", Error::RoleForbidden),
        ("ErrRoleInvalid", Error::RoleInvalid(None)),
        ("ErrRolesInactive", Error::RolesInactive),
        ("ErrRolesNotConfigured", Error::RolesNotConfigured),
    ] {
        lines.push(format!("error\t{name}\t{error}"));
    }
    let mut reasons: Vec<&str> = Reason::ALL.iter().map(|reason| reason.as_str()).collect();
    reasons.sort_unstable();
    lines.extend(reasons.iter().map(|reason| format!("reason\t{reason}")));

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../authorization-rs/constants/constants.txt"
    );
    let go = std::fs::read_to_string(path).unwrap();
    assert_eq!(lines.join("\n") + "\n", go);
}
