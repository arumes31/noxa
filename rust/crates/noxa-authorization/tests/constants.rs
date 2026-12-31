//! The constants and JSON wire shapes of this crate match the recorded
//! baseline in `tests/constants.txt`.

#![allow(clippy::unwrap_used)]

use noxa_authorization::{
    AccessImpactChange, Capability, ChannelAccessImpact, ChannelChangeKind, ChannelPolicy,
    ChannelTreeChange, Error, MAX_ROLE_ICON_BYTES, MAX_ROLE_ICON_DIMENSION,
    MAX_ROLE_ICON_IMAGES_ENCODED, MemberAccessImpact, MemberIdentity, MemberPage, MemberQuery,
    OverrideEffect, Reason, Role, RoleAccessImpact, RoleAppearance, RoleChange, RoleChangeKind,
    RoleDecision, RoleMember, RoleOverride, RolePolicy, capabilities, starter_roles,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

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

    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/constants.txt");
    let go = std::fs::read_to_string(path).unwrap();
    let mut go_const = Vec::new();
    let mut json_catalog = None;
    let mut json_vectors = Vec::new();
    for line in go.lines() {
        if let Some(rest) = line.strip_prefix("json_catalog\t") {
            assert!(
                json_catalog.replace(rest).is_none(),
                "duplicate json_catalog"
            );
        } else if let Some(rest) = line.strip_prefix("json\t") {
            let mut parts = rest.split('\t');
            let kind = parts.next().unwrap();
            let input = parts.next().unwrap();
            let want = parts.next().unwrap();
            assert!(parts.next().is_none(), "unexpected extra tab in {line}");
            json_vectors.push((kind, input, want));
        } else {
            go_const.push(line);
        }
    }
    assert_eq!(lines.join("\n"), go_const.join("\n"));

    // Verify CapabilityInfo catalog JSON matches Go byte-for-byte.
    let go_catalog = json_catalog.expect("json_catalog line in constants.txt");
    assert_eq!(serde_json::to_string(capabilities()).unwrap(), go_catalog);

    // Verify all Go-printed JSON encode/decode vectors.
    assert!(!json_vectors.is_empty());
    let mut different = 0usize;
    let mut unequal = Vec::new();
    for (kind, input, go_answer) in json_vectors {
        let rust_answer = match kind {
            "Role" => json_answer::<Role>(input),
            "RoleMember" => json_answer::<RoleMember>(input),
            "RoleOverride" => json_answer::<RoleOverride>(input),
            "ChannelPolicy" => json_answer::<ChannelPolicy>(input),
            "RolePolicy" => json_answer::<RolePolicy>(input),
            "RoleDecision" => json_answer::<RoleDecision>(input),
            "RoleChange" => json_answer::<RoleChange>(input),
            "ChannelTreeChange" => json_answer::<ChannelTreeChange>(input),
            "AccessImpactChange" => json_answer::<AccessImpactChange>(input),
            "MemberAccessImpact" => json_answer::<MemberAccessImpact>(input),
            "RoleAccessImpact" => json_answer::<RoleAccessImpact>(input),
            "ChannelAccessImpact" => json_answer::<ChannelAccessImpact>(input),
            "RoleAppearance" => json_answer::<RoleAppearance>(input),
            "MemberQuery" => json_answer::<MemberQuery>(input),
            "MemberIdentity" => json_answer::<MemberIdentity>(input),
            "MemberPage" => json_answer::<MemberPage>(input),
            other => panic!("constants.txt has json of unknown type {other}"),
        };
        let known = JSON_DIFFERENT
            .iter()
            .find(|(k, t, _)| (*k, *t) == (kind, input));
        match known {
            Some((_, _, expected)) => {
                assert_eq!(rust_answer, *expected, "{kind} {input}");
                assert_ne!(
                    rust_answer, go_answer,
                    "no longer different: {kind} {input}"
                );
                different += 1;
            }
            None if rust_answer != go_answer => {
                unequal.push(format!(
                    "{kind}\t{input}\ngot:  {rust_answer}\nwant: {go_answer}"
                ));
            }
            None => {}
        }
    }
    assert_eq!(different, JSON_DIFFERENT.len());
    assert!(
        unequal.is_empty(),
        "not Go's JSON answer:\n{}",
        unequal.join("\n")
    );
}

fn json_answer<T: Serialize + DeserializeOwned>(text: &str) -> String {
    serde_json::from_str::<T>(text).map_or_else(
        |_| "refused".to_string(),
        |v| serde_json::to_string(&v).unwrap(),
    )
}

/// Inputs in `constants.txt` where serde's JSON behavior intentionally differs
/// from Go's `encoding/json` (documented in `rust/MAP.md`, same pattern as
/// `noxa-olmdir`).
const JSON_DIFFERENT: &[(&str, &str, &str)] = &[
    // Impact & MemberPage empty Vecs serialize as [] (matching Go's runtime
    // constructors and frontend Array.isArray checks), whereas Go's uninitialized
    // zero structs encode nil slices as null.
    (
        "MemberAccessImpact",
        r#"{}"#,
        r#"{"user_id":0,"changes":[],"permissions":[]}"#,
    ),
    (
        "MemberAccessImpact",
        r#"{"user_id":null,"changes":null,"permissions":null}"#,
        r#"{"user_id":0,"changes":[],"permissions":[]}"#,
    ),
    (
        "MemberAccessImpact",
        r#"{"changes":[null,{"capability":"speak","before":false,"after":true}]}"#,
        r#"{"user_id":0,"changes":[{"capability":"","before":false,"after":false},{"capability":"speak","before":false,"after":true}],"permissions":[]}"#,
    ),
    (
        "RoleAccessImpact",
        r#"{}"#,
        r#"{"role_id":0,"name":"","changes":[]}"#,
    ),
    (
        "RoleAccessImpact",
        r#"{"role_id":null,"name":null,"changes":null}"#,
        r#"{"role_id":0,"name":"","changes":[]}"#,
    ),
    (
        "ChannelAccessImpact",
        r#"{}"#,
        r#"{"revision":0,"channel_id":0,"members":[],"roles":[]}"#,
    ),
    (
        "ChannelAccessImpact",
        r#"{"revision":null,"channel_id":null,"members":null,"roles":null}"#,
        r#"{"revision":0,"channel_id":0,"members":[],"roles":[]}"#,
    ),
    (
        "MemberPage",
        r#"{}"#,
        r#"{"revision":0,"entries":[],"more":false}"#,
    ),
    (
        "MemberPage",
        r#"{"revision":null,"entries":null,"more":null}"#,
        r#"{"revision":0,"entries":[],"more":false}"#,
    ),
    (
        "Role",
        r#"{"permissions":[]}"#,
        r#"{"id":0,"name":"","position":0,"color":"","icon":"","hoist":false,"mentionable":false,"deletion_protected":false,"permissions":null}"#,
    ),
    ("RoleDecision", r#"{}"#, "refused"),
    ("RoleDecision", r#"{"reason":null}"#, "refused"),
    ("RoleDecision", r#"{"reason":"custom_unknown"}"#, "refused"),
    ("RolePolicy", r#"null"#, "refused"),
    (
        "MemberQuery",
        r#"{"ChannelID":9,"SEARCH":"x"}"#,
        r#"{"channel_id":0,"expected_revision":0,"search":"","after_id":0}"#,
    ),
    (
        "MemberQuery",
        r#"{"channel_id":1,"channel_id":2}"#,
        "refused",
    ),
    ("MemberQuery", r#"{"search":"a","search":null}"#, "refused"),
    ("MemberQuery", r#"{"search":"\ud800"}"#, "refused"),
    ("MemberQuery", r#"{"channel_id":-0}"#, "refused"),
    (
        "MemberQuery",
        r#"{"search":"<&>\u2028\u2029"}"#,
        "{\"channel_id\":0,\"expected_revision\":0,\"search\":\"<&>\u{2028}\u{2029}\",\"after_id\":0}",
    ),
    (
        "MemberQuery",
        r#"[]"#,
        r#"{"channel_id":0,"expected_revision":0,"search":"","after_id":0}"#,
    ),
    // A member without a role: Go's store and server always set [].
    (
        "MemberIdentity",
        r#"{}"#,
        r#"{"user_id":0,"unique_id":"","nickname":"","role_ids":[],"manageable":false}"#,
    ),
    (
        "MemberIdentity",
        r#"{"user_id":null,"unique_id":null,"nickname":null,"role_ids":null,"manageable":null}"#,
        r#"{"user_id":0,"unique_id":"","nickname":"","role_ids":[],"manageable":false}"#,
    ),
    (
        "MemberPage",
        r#"{"entries":[null,{"user_id":7,"nickname":"alice"}]}"#,
        r#"{"revision":0,"entries":[{"user_id":0,"unique_id":"","nickname":"","role_ids":[],"manageable":false},{"user_id":7,"unique_id":"","nickname":"alice","role_ids":[],"manageable":false}],"more":false}"#,
    ),
];
