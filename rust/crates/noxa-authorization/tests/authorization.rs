//! The unit tests of `internal/authorization/`, file by file. A test that
//! reads a private field in Go asks the public API for the same fact here.

#![allow(clippy::unwrap_used)]

use noxa_authorization::{
    self as auth, AccessImpactChange, Background, Capability as C, ChannelChangeKind as K,
    ChannelPolicy, ChannelTreeChange, Context, Error, OverrideEffect as E, Reason, Role,
    RoleChange, RoleChangeKind as R, RoleEvaluator, RoleMember, RoleOverride, RolePolicy,
    apply_channel_tree_change as apply_tree, apply_role_change as apply_role, capabilities,
    preview_channel_access_in_scope as preview_access,
    preview_channel_tree_in_scope as preview_tree, revoked_read_scopes,
};

fn role(id: i64, name: &str, position: i64, permissions: &[C]) -> Role {
    Role {
        id,
        name: name.into(),
        position,
        permissions: permissions.to_vec(),
        ..Role::default()
    }
}

fn member(user_id: i64, role_ids: &[i64]) -> RoleMember {
    RoleMember {
        user_id,
        role_ids: role_ids.to_vec(),
    }
}

fn on_role(role_id: i64, capability: C, effect: E) -> RoleOverride {
    RoleOverride {
        role_id,
        user_id: 0,
        capability,
        effect,
    }
}

fn on_user(user_id: i64, capability: C, effect: E) -> RoleOverride {
    RoleOverride {
        role_id: 0,
        user_id,
        capability,
        effect,
    }
}

fn channel(
    channel_id: i64,
    parent_id: i64,
    synced: bool,
    overrides: &[RoleOverride],
) -> ChannelPolicy {
    ChannelPolicy {
        system_kind: String::new(),
        channel_id,
        parent_id,
        synced,
        overrides: overrides.to_vec(),
    }
}

fn fixture() -> RolePolicy {
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        default_member_role_id: 0,
        roles: vec![
            role(10, "@everyone", 0, &[C::VIEW_CHANNEL, C::CONNECT, C::SPEAK]),
            role(20, "Member", 1, &[C::SEND_MESSAGES]),
            role(30, "Moderator", 2, &[C::MANAGE_ROLES, C::KICK_MEMBERS]),
            role(40, "Admin", 3, &[C::ADMINISTRATOR]),
        ],
        members: vec![member(2, &[20, 30]), member(3, &[20]), member(4, &[40])],
        channels: vec![
            channel(
                100,
                0,
                false,
                &[
                    on_role(10, C::VIEW_CHANNEL, E::DENY),
                    on_role(20, C::VIEW_CHANNEL, E::DENY),
                    on_role(30, C::VIEW_CHANNEL, E::ALLOW),
                ],
            ),
            channel(101, 100, true, &[]),
            channel(102, 100, false, &[]),
        ],
    }
}

fn evaluator(p: &RolePolicy) -> RoleEvaluator {
    RoleEvaluator::new(p.clone()).unwrap()
}

fn allowed(e: &RoleEvaluator, user: i64, scope: i64, capability: C) -> bool {
    e.evaluate(user, scope, &capability).allowed
}

fn role_change(kind: R) -> RoleChange {
    RoleChange {
        kind,
        expected_revision: 1,
        ..RoleChange::default()
    }
}

fn tree_change(kind: K, channel_id: i64, parent_id: i64) -> ChannelTreeChange {
    ChannelTreeChange {
        kind,
        expected_revision: 1,
        channel_id,
        parent_id,
        ..ChannelTreeChange::default()
    }
}

fn forbidden<T>(result: Result<T, Error>) -> bool {
    matches!(result, Err(Error::RoleForbidden))
}

fn invalid<T>(result: Result<T, Error>) -> bool {
    matches!(result, Err(Error::RoleInvalid(_)))
}

/// Go's tests ask `errors.Is(err, ErrRoleInvalid)`, whatever made it invalid.
fn without_cause(error: Error) -> Error {
    match error {
        Error::RoleInvalid(_) => Error::RoleInvalid(None),
        other => other,
    }
}

fn stored(e: &RoleEvaluator, channel_id: i64) -> ChannelPolicy {
    let found = e
        .policy()
        .channels
        .iter()
        .find(|ch| ch.channel_id == channel_id);
    found.unwrap().clone()
}

// roles_test.go

#[test]
fn role_resolution() {
    let e = evaluator(&fixture());
    for (name, user, scope, capability, want) in [
        (
            "role allow wins over another role deny",
            2,
            100,
            C::VIEW_CHANNEL,
            true,
        ),
        (
            "member denied private channel",
            3,
            100,
            C::VIEW_CHANNEL,
            false,
        ),
        ("hidden channel also blocks speak", 3, 100, C::SPEAK, false),
        (
            "synced child uses parent policy",
            3,
            101,
            C::VIEW_CHANNEL,
            false,
        ),
        (
            "custom child uses own policy",
            3,
            102,
            C::VIEW_CHANNEL,
            true,
        ),
        (
            "administrator bypasses channel override",
            4,
            100,
            C::SPEAK,
            true,
        ),
        (
            "owner bypasses channel override",
            1,
            100,
            C::VIEW_CHANNEL,
            true,
        ),
        (
            "unknown capability denied even for owner",
            1,
            100,
            C::from("unknown".to_string()),
            false,
        ),
        (
            "server capability rejects channel scope even for owner",
            1,
            100,
            C::MANAGE_ROLES,
            false,
        ),
        (
            "missing channel denied even for owner",
            1,
            999,
            C::VIEW_CHANNEL,
            false,
        ),
        ("guest only has everyone", 0, 102, C::SEND_MESSAGES, false),
        ("server grants compose", 2, 0, C::MANAGE_ROLES, true),
    ] {
        let d = e.evaluate(user, scope, &capability);
        assert!(d.allowed == want && d.revision == 1, "{name}: {d:?}");
    }
}

#[test]
fn channel_management_requires_visible_scope() {
    for capability in [
        C::MANAGE_CHANNELS,
        C::MANAGE_CHANNEL_ACCESS,
        C::CREATE_TEMPORARY_CHANNELS,
    ] {
        let mut p = fixture();
        p.roles[1].permissions = vec![capability.clone()];
        let e = evaluator(&p);
        assert!(
            !allowed(&e, 3, 100, capability.clone()) && !allowed(&e, 3, 101, capability.clone())
        );
        assert!(allowed(&e, 3, 102, capability));
    }
}

#[test]
fn role_member_override_and_order_independence() {
    let mut p = fixture();
    p.channels[0]
        .overrides
        .push(on_user(2, C::VIEW_CHANNEL, E::DENY));
    for _ in 0..2 {
        let d = evaluator(&p).evaluate(2, 101, &C::VIEW_CHANNEL);
        assert!(!d.allowed && d.reason == Reason::MemberOverride, "{d:?}");
        p.roles.reverse();
        p.members[0].role_ids.reverse();
    }
}

#[test]
fn role_policy_validation() {
    type Change = fn(&mut RolePolicy);
    let changes: [(&str, Change); 7] = [
        ("missing owner", |p| p.owner_id = 0),
        ("duplicate rank", |p| p.roles[1].position = 0),
        ("unknown role", |p| p.members[0].role_ids = vec![999]),
        ("parent cycle", |p| p.channels[0].parent_id = 101),
        ("unknown parent", |p| p.channels[0].parent_id = 999),
        ("server capability override", |p| {
            p.channels[0].overrides[0].capability = C::ADMINISTRATOR
        }),
        ("duplicate override", |p| {
            let again = p.channels[0].overrides[0].clone();
            p.channels[0].overrides.push(again);
        }),
    ];
    for (name, change) in changes {
        let mut p = fixture();
        change(&mut p);
        assert!(RoleEvaluator::new(p).is_err(), "{name}");
    }
}

#[test]
fn role_hierarchy() {
    let e = evaluator(&fixture());
    assert!(e.can_manage_member(2, 3) && !e.can_manage_member(2, 2));
    assert!(!e.can_manage_member(2, 1) && !e.can_manage_member(2, 4));
    assert!(e.can_manage_role(2, 20) && !e.can_manage_role(2, 30) && !e.can_manage_role(2, 40));
    // Go also checks that the caller's slices are not shared with the
    // evaluator; an evaluator owns its policy here.
    assert!(!allowed(&e, 2, 0, C::ADMINISTRATOR));
}

#[test]
fn move_hierarchy_allows_peers_without_granting_other_moderation() {
    let mut p = fixture();
    p.members.push(member(5, &[20]));
    let e = evaluator(&p);
    for (actor, target, want) in [
        (3, 5, true),
        (3, 0, true),
        (6, 7, true),
        (1, 4, true),
        (3, 2, false),
        (3, 4, false),
        (3, 1, false),
        (3, 3, false),
        (0, 3, false),
        (-1, 3, false),
        (3, -1, false),
    ] {
        assert_eq!(
            e.can_move_member(actor, target),
            want,
            "{actor} moves {target}"
        );
    }
    assert!(!e.can_manage_member(3, 5) && !e.can_manage_member(6, 7));
}

// role_changes_test.go

#[test]
fn role_changes_use_pre_change_authority() {
    let create = |name: &str, capability: C| RoleChange {
        role: role(50, name, 0, &[capability]),
        ..role_change(R::ROLE_CREATE)
    };
    let members = |user_id: i64, role_ids: &[i64]| RoleChange {
        user_id,
        role_ids: role_ids.to_vec(),
        ..role_change(R::MEMBER_ROLES_SET)
    };
    let delete = |role_id: i64| RoleChange {
        role_id,
        ..role_change(R::ROLE_DELETE)
    };
    let reorder = |role_ids: &[i64]| RoleChange {
        role_ids: role_ids.to_vec(),
        ..role_change(R::ROLES_REORDER)
    };
    let ok = None;
    let no = Some(Error::RoleForbidden);
    let bad = Some(Error::RoleInvalid(None));
    for (name, actor, change, want) in [
        (
            "owner creates admin",
            1,
            create("Admin 2", C::ADMINISTRATOR),
            ok.clone(),
        ),
        (
            "manager cannot create admin",
            2,
            create("Admin 2", C::ADMINISTRATOR),
            no.clone(),
        ),
        (
            "admin cannot delegate admin",
            4,
            members(3, &[40]),
            no.clone(),
        ),
        (
            "manager cannot grant absent capability",
            2,
            create("Ban", C::BAN_MEMBERS),
            no.clone(),
        ),
        (
            "manager can create lower role",
            2,
            create("Helper", C::KICK_MEMBERS),
            ok.clone(),
        ),
        (
            "manager cannot edit own highest role",
            2,
            RoleChange {
                role: role(30, "Manager", 2, &[]),
                ..role_change(R::ROLE_UPDATE)
            },
            no.clone(),
        ),
        ("cannot assign own role", 2, members(3, &[30]), no.clone()),
        (
            "cannot edit own memberships",
            2,
            members(2, &[20]),
            no.clone(),
        ),
        ("owner may assign admin", 1, members(3, &[40]), ok.clone()),
        ("everyone is permanent", 1, delete(10), bad.clone()),
        ("guest cannot change policy", 0, delete(20), no.clone()),
        (
            "generic API cannot enroll identities",
            1,
            RoleChange {
                member_unique_id: "guest".into(),
                ..members(3, &[20])
            },
            bad.clone(),
        ),
        (
            "manager cannot reorder above admin",
            2,
            reorder(&[10, 40, 20, 30]),
            no,
        ),
        ("owner can reorder", 1, reorder(&[10, 40, 20, 30]), ok),
        (
            "duplicate reorder rejected",
            1,
            reorder(&[10, 20, 20, 30]),
            bad.clone(),
        ),
        (
            "unknown operation rejected",
            1,
            role_change(R::from("unknown".to_string())),
            bad,
        ),
    ] {
        let p = fixture();
        let got = apply_role(&p, actor, change);
        assert_eq!(got.clone().err().map(without_cause), want, "{name}");
        if let Ok(next) = got {
            assert_eq!(next.revision, p.revision + 1, "{name}");
            evaluator(&next);
        }
    }
}

#[test]
fn role_change_conflict_and_cleanup() {
    let mut p = fixture();
    let delete = |expected_revision| RoleChange {
        role_id: 20,
        expected_revision,
        ..role_change(R::ROLE_DELETE)
    };
    assert_eq!(apply_role(&p, 1, delete(2)), Err(Error::RoleConflict));
    p.default_member_role_id = 20;
    let next = apply_role(&p, 1, delete(1)).unwrap();
    assert_eq!(next.default_member_role_id, 0);
    assert!(!allowed(&evaluator(&next), 3, 102, C::SEND_MESSAGES));
}

#[test]
fn ownership_transfer() {
    let p = fixture();
    let transfer = |user_id, expected_revision| RoleChange {
        user_id,
        expected_revision,
        ..role_change(R::OWNER_TRANSFER)
    };
    for actor in [0, 2, 4] {
        assert!(
            forbidden(apply_role(&p, actor, transfer(3, 1))),
            "actor {actor}"
        );
    }
    for target in [0, -1, p.owner_id] {
        assert!(
            invalid(apply_role(&p, p.owner_id, transfer(target, 1))),
            "target {target}"
        );
    }
    let next = apply_role(&p, p.owner_id, transfer(3, 1)).unwrap();
    let e = evaluator(&next);
    assert!(next.owner_id == 3 && next.revision == 2 && p.owner_id == 1);
    assert!(allowed(&e, 3, 0, C::ADMINISTRATOR) && !allowed(&e, 1, 0, C::MANAGE_ROLES));
    assert!(!e.can_manage_member(4, 3));
    assert!(forbidden(apply_role(&next, 1, transfer(1, next.revision))));
}

#[test]
fn role_channel_change_hierarchy_and_sync() {
    let mut p = fixture();
    p.roles[2].permissions.push(C::MANAGE_CHANNEL_ACCESS);
    let access = |channel: &ChannelPolicy| RoleChange {
        channel: channel.clone(),
        ..role_change(R::CHANNEL_ACCESS_SET)
    };
    // A manager cannot rewrite an override on a higher role.
    let mut ch = p.channels[2].clone();
    ch.overrides = vec![on_role(40, C::VIEW_CHANNEL, E::DENY)];
    assert!(forbidden(apply_role(&p, 2, access(&ch))));
    // Syncing discards the custom policy and follows the parent at once.
    (ch.synced, ch.overrides) = (true, Vec::new());
    let next = apply_role(&p, 1, access(&ch)).unwrap();
    assert!(!allowed(&evaluator(&next), 3, 102, C::VIEW_CHANNEL));
    // Changes of the tree belong to the channel lifecycle transaction.
    ch.parent_id = 101;
    assert!(invalid(apply_role(&p, 1, access(&ch))));
}

#[test]
fn channel_access_delegation_does_not_grant_role_management() {
    let mut p = fixture();
    p.roles[2].permissions = vec![C::MANAGE_CHANNEL_ACCESS];
    let e = evaluator(&p);
    assert!(!e.can_manage_role(2, 20));
    assert!(e.can_manage_channel_role(2, 102, 20));
    assert!(!e.can_manage_channel_role(2, 102, 30) && !e.can_manage_channel_role(2, 102, 40));
    assert!(!e.can_manage_channel_role(3, 102, 10));
    let mut ch = p.channels[2].clone();
    ch.overrides = vec![on_role(20, C::VIEW_CHANNEL, E::ALLOW)];
    let access = |channel: &ChannelPolicy| RoleChange {
        channel: channel.clone(),
        ..role_change(R::CHANNEL_ACCESS_SET)
    };
    apply_role(&p, 2, access(&ch)).unwrap();
    let delete = RoleChange {
        role_id: 20,
        ..role_change(R::ROLE_DELETE)
    };
    assert!(forbidden(apply_role(&p, 2, delete)));
    ch.overrides[0].role_id = 30;
    assert!(forbidden(apply_role(&p, 2, access(&ch))));
}

// channel_changes_test.go and channel_order_test.go

#[test]
fn channel_move_keeps_access_unless_sync_is_explicit() {
    let p = fixture();
    for sync in [false, true] {
        let change = ChannelTreeChange {
            sync_to_parent: sync,
            ..tree_change(K::MOVE, 101, 102)
        };
        let e = evaluator(&apply_tree(&p, 1, &change).unwrap());
        assert_eq!(allowed(&e, 3, 101, C::VIEW_CHANNEL), sync);
        let ch = stored(&e, 101);
        assert!(ch.parent_id == 102 && ch.synced == sync && ch.overrides.is_empty() == sync);
    }
    assert!(p.channels[1].parent_id == 100 && p.channels[1].synced && p.revision == 1);
}

#[test]
fn channel_move_validates_both_scopes_and_access_delegation() {
    let mut p = fixture();
    p.roles[2].permissions = vec![C::MANAGE_CHANNELS];
    let mut change = tree_change(K::MOVE, 101, 102);
    apply_tree(&p, 2, &change).unwrap();
    change.sync_to_parent = true;
    assert!(forbidden(apply_tree(&p, 2, &change)));
    change.sync_to_parent = false;
    p.channels[2].overrides = vec![on_user(2, C::MANAGE_CHANNELS, E::DENY)];
    assert!(forbidden(apply_tree(&p, 2, &change)));
}

#[test]
fn explicit_channel_sync_requires_access_authority_even_without_current_difference() {
    let mut p = fixture();
    p.roles[2].permissions = vec![C::MANAGE_CHANNELS];
    let mut change = ChannelTreeChange {
        sync_to_parent: true,
        ..tree_change(K::MOVE, 102, 0)
    };
    assert!(forbidden(apply_tree(&p, 2, &change)));
    change.sync_to_parent = false;
    apply_tree(&p, 2, &change).unwrap();
}

#[test]
fn channel_delete_requires_whole_subtree_authority() {
    let mut p = fixture();
    p.roles[2].permissions.push(C::MANAGE_CHANNELS);
    p.channels[2].overrides = vec![on_user(2, C::MANAGE_CHANNELS, E::DENY)];
    let change = tree_change(K::DELETE, 100, 0);
    assert!(forbidden(apply_tree(&p, 2, &change)));
    assert!(forbidden(apply_tree(&p, 2, &tree_change(K::MOVE, 100, 0))));
    let next = apply_tree(&p, 1, &change).unwrap();
    assert!(next.channels.is_empty() && p.channels.len() == 3);
}

#[test]
fn channel_creation_separates_temporary_and_access_privileges() {
    let mut p = fixture();
    p.roles[1].permissions = vec![C::CREATE_TEMPORARY_CHANNELS];
    let mut change = ChannelTreeChange {
        temporary: true,
        access: channel(200, 102, true, &[]),
        ..tree_change(K::CREATE, 200, 102)
    };
    assert_eq!(apply_tree(&p, 3, &change).unwrap().channels.len(), 4);
    change.temporary = false;
    assert!(forbidden(apply_tree(&p, 3, &change)));
    change.temporary = true;
    change.access.synced = false;
    assert!(forbidden(apply_tree(&p, 3, &change)));
    p.roles[2].permissions = vec![C::MANAGE_CHANNELS, C::MANAGE_CHANNEL_ACCESS];
    (change.parent_id, change.access.parent_id) = (0, 0);
    change.access.overrides = vec![on_role(10, C::VIEW_CHANNEL, E::DENY)];
    apply_tree(&p, 2, &change).unwrap();
    change.access.overrides[0].role_id = 40;
    assert!(forbidden(apply_tree(&p, 2, &change)));
}

#[test]
fn channel_tree_rejects_invalid_operations_without_mutation() {
    let p = fixture();
    for change in [
        tree_change(K::MOVE, 100, 101),
        tree_change(K::MOVE, 101, 101),
        ChannelTreeChange {
            access: channel(100, 0, false, &[]),
            ..tree_change(K::CREATE, 100, 0)
        },
        ChannelTreeChange {
            access: channel(201, 0, false, &[]),
            ..tree_change(K::CREATE, 200, 0)
        },
        tree_change(K::DELETE, 999, 0),
        tree_change(K::from("cleanup".to_string()), 100, 0),
    ] {
        assert!(invalid(apply_tree(&p, 1, &change)), "{change:?}");
    }
    assert_eq!(p, fixture());
    assert!(forbidden(apply_tree(
        &p,
        0,
        &tree_change(K::DELETE, 100, 0)
    )));
    let stale = ChannelTreeChange {
        expected_revision: 0,
        ..tree_change(K::DELETE, 100, 0)
    };
    assert_eq!(apply_tree(&p, 1, &stale), Err(Error::RoleConflict));
}

#[test]
fn moving_synced_branch_keeps_its_descendants_but_not_unrelated_policies() {
    let mut p = fixture();
    p.channels
        .extend([channel(103, 101, true, &[]), channel(104, 101, false, &[])]);
    let e = evaluator(&apply_tree(&p, 1, &tree_change(K::MOVE, 101, 102)).unwrap());
    assert!(!allowed(&e, 3, 103, C::VIEW_CHANNEL) && allowed(&e, 3, 104, C::VIEW_CHANNEL));
    assert_eq!(e.effective_overrides(103), &p.channels[0].overrides[..]);
}

#[test]
fn channel_move_order_does_not_change_access_semantics() {
    let p = fixture();
    let mut change = tree_change(K::MOVE, 101, 102);
    let want = apply_tree(&p, 1, &change).unwrap();
    for order in [i32::MIN, 0, i32::MAX] {
        change.order_index = Some(order);
        assert_eq!(apply_tree(&p, 1, &change).as_ref(), Ok(&want));
    }
    for kind in [K::CREATE, K::EDIT, K::DELETE] {
        change.kind = kind;
        assert!(invalid(apply_tree(&p, 1, &change)));
    }
}

// channel_access_gain_test.go

fn members_set(user_id: i64, role_ids: &[i64]) -> RoleChange {
    RoleChange {
        user_id,
        role_ids: role_ids.to_vec(),
        ..role_change(R::MEMBER_ROLES_SET)
    }
}

#[test]
fn member_roles_set_checks_channel_override_gains() {
    let gain = |manager_sees_channel: bool| {
        let mut p = fixture();
        p.roles[1].permissions.clear();
        p.members = vec![member(2, &[30]), member(5, &[])];
        let mut overrides = vec![
            on_role(10, C::VIEW_CHANNEL, E::DENY),
            on_role(20, C::VIEW_CHANNEL, E::ALLOW),
        ];
        if manager_sees_channel {
            overrides.push(on_role(30, C::VIEW_CHANNEL, E::ALLOW));
        }
        p.channels.push(channel(103, 0, false, &overrides));
        p
    };
    assert!(forbidden(apply_role(
        &gain(false),
        2,
        members_set(5, &[20])
    )));
    apply_role(&gain(true), 2, members_set(5, &[20])).unwrap();
    apply_role(&gain(false), 1, members_set(5, &[20])).unwrap();
    // Removing a role that denies is a gain as well.
    let mut p = gain(false);
    p.members[1].role_ids = vec![20];
    p.channels[3].overrides = vec![
        on_role(20, C::VIEW_CHANNEL, E::DENY),
        on_role(30, C::VIEW_CHANNEL, E::DENY),
    ];
    assert!(forbidden(apply_role(&p, 2, members_set(5, &[]))));
}

#[test]
fn member_roles_set_checks_dependent_channel_gains() {
    let mut p = fixture();
    p.roles[0].permissions.push(C::READ_HISTORY);
    p.roles[1].permissions.clear();
    p.members = vec![member(2, &[30]), member(5, &[])];
    p.channels.push(channel(
        103,
        0,
        false,
        &[
            on_role(10, C::VIEW_CHANNEL, E::DENY),
            on_role(20, C::VIEW_CHANNEL, E::ALLOW),
            on_role(30, C::VIEW_CHANNEL, E::ALLOW),
            on_role(30, C::READ_HISTORY, E::DENY),
        ],
    ));
    assert!(forbidden(apply_role(&p, 2, members_set(5, &[20]))));
}

#[test]
fn member_roles_set_rejects_oversized_and_duplicate_lists() {
    let p = fixture();
    assert!(invalid(apply_role(&p, 1, members_set(3, &[20, 20]))));
    assert!(invalid(apply_role(&p, 1, members_set(3, &[0; 5]))));
}

#[test]
fn channel_ancestry_validation_is_linear() {
    let mut p = fixture();
    const DEPTH: i64 = 20000;
    p.channels = (1..=DEPTH)
        .map(|id| channel(id, id - 1, false, &[]))
        .collect();
    evaluator(&p);
    p.channels[0].parent_id = DEPTH; // closes a cycle
    assert!(RoleEvaluator::new(p.clone()).is_err());
    p.channels[0].parent_id = DEPTH + 1; // no such parent
    assert!(RoleEvaluator::new(p).is_err());
}

#[test]
fn role_delete_checks_channel_override_gains() {
    let mut p = fixture();
    p.channels.push(channel(
        103,
        0,
        false,
        &[on_role(20, C::VIEW_CHANNEL, E::DENY)],
    ));
    let change = RoleChange {
        role_id: 20,
        ..role_change(R::ROLE_DELETE)
    };
    assert!(forbidden(apply_role(&p, 2, change.clone())));
    apply_role(&p, 1, change.clone()).unwrap();
    // Without a gain the manager may still delete the role.
    apply_role(&fixture(), 2, change).unwrap();
}

#[test]
fn channel_access_checks_dependent_gains() {
    let denied = [
        on_role(30, C::READ_HISTORY, E::DENY),
        on_role(30, C::CONNECT, E::DENY),
    ];
    let base = [
        on_role(10, C::VIEW_CHANNEL, E::DENY),
        on_role(20, C::VIEW_CHANNEL, E::ALLOW),
        on_role(30, C::VIEW_CHANNEL, E::ALLOW),
    ];
    // User 2 manages access in the private channel 103; with `editor_denied`
    // their role is denied READ_HISTORY and CONNECT there.
    let dependent = |editor_denied: bool| {
        let mut overrides = base.to_vec();
        if editor_denied {
            overrides.extend(denied.iter().cloned());
        }
        RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 10,
            default_member_role_id: 0,
            roles: vec![
                role(
                    10,
                    "@everyone",
                    0,
                    &[C::VIEW_CHANNEL, C::READ_HISTORY, C::CONNECT, C::SPEAK],
                ),
                role(20, "Member", 1, &[]),
                role(
                    30,
                    "ChannelMod",
                    2,
                    &[C::MANAGE_CHANNELS, C::MANAGE_CHANNEL_ACCESS],
                ),
            ],
            members: vec![member(2, &[30])],
            channels: vec![channel(103, 0, false, &overrides)],
        }
    };
    let set = |p: &RolePolicy, actor: i64, overrides: Vec<RoleOverride>| {
        let change = RoleChange {
            channel: channel(103, 0, false, &overrides),
            ..role_change(R::CHANNEL_ACCESS_SET)
        };
        apply_role(p, actor, change)
    };
    let join = |parts: &[&[RoleOverride]]| parts.concat();
    let open = join(&[&base[1..], &denied]); // without the denial for @everyone
    assert!(forbidden(set(&dependent(true), 2, open.clone())));
    let named = join(&[&base, &denied, &[on_user(5, C::VIEW_CHANNEL, E::ALLOW)]]);
    assert!(forbidden(set(&dependent(true), 2, named)));
    set(&dependent(true), 1, open.clone()).unwrap();
    // Members with the same roles gain alike, except one an override names.
    let mut same_roles = dependent(true);
    same_roles
        .members
        .extend([member(6, &[40]), member(7, &[40])]);
    same_roles.roles[2].position = 3;
    same_roles.roles.insert(2, role(40, "Team", 2, &[]));
    same_roles.channels[0]
        .overrides
        .push(on_user(6, C::VIEW_CHANNEL, E::DENY));
    let named = same_roles.channels[0].overrides.clone();
    for _ in 0..20 {
        let wider = join(&[&named, &[on_role(40, C::VIEW_CHANNEL, E::ALLOW)]]);
        assert!(forbidden(set(&same_roles, 2, wider)));
    }
    set(&dependent(false), 2, base[1..].to_vec()).unwrap();
    // SPEAK depends on CONNECT, which the editor is denied here.
    let quieter = join(&[&base, &denied, &[on_role(20, C::SPEAK, E::DENY)]]);
    assert!(forbidden(set(&dependent(true), 2, quieter)));
    set(
        &dependent(true),
        2,
        join(&[&base[..1], &base[2..], &denied]),
    )
    .unwrap();
    // A new channel with its own access is compared with its parent alike.
    let create = |p: &RolePolicy, overrides: Vec<RoleOverride>| {
        let change = ChannelTreeChange {
            access: channel(104, 103, false, &overrides),
            ..tree_change(K::CREATE, 104, 103)
        };
        apply_tree(p, 2, &change)
    };
    assert!(forbidden(create(&dependent(true), open)));
    create(&dependent(false), base[1..].to_vec()).unwrap();
}

#[test]
fn role_update_and_member_roles_set_check_server_wide_channel_gains() {
    // Channel 103 denies VIEW_CHANNEL to @everyone and allows it to role 20
    // only. Role 30 holds READ_HISTORY but does not see 103.
    let hidden = channel(
        103,
        0,
        false,
        &[
            on_role(10, C::VIEW_CHANNEL, E::DENY),
            on_role(20, C::VIEW_CHANNEL, E::ALLOW),
        ],
    );
    let mut p = fixture();
    p.roles[0].permissions = vec![C::VIEW_CHANNEL];
    p.roles[1].permissions.clear();
    p.roles[2].permissions.push(C::READ_HISTORY);
    p.members = vec![member(2, &[30]), member(5, &[20])];
    p.channels.push(hidden);
    let mut updated = p.roles[1].clone();
    updated.permissions = vec![C::READ_HISTORY];
    let change = RoleChange {
        role: updated,
        ..role_change(R::ROLE_UPDATE)
    };
    assert!(forbidden(apply_role(&p, 2, change)));
    // Role 25 carries READ_HISTORY and has no override in 103.
    for r in p.roles.iter_mut().filter(|r| r.position >= 2) {
        r.position += 1;
    }
    p.roles.push(role(25, "Reader", 2, &[C::READ_HISTORY]));
    assert!(forbidden(apply_role(&p, 2, members_set(5, &[20, 25]))));
}

// access_impact_test.go, channel_tree_impact_test.go, impact_scope_test.go

fn impact_fixture() -> RolePolicy {
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        default_member_role_id: 0,
        roles: vec![
            role(
                10,
                "@everyone",
                0,
                &[C::VIEW_CHANNEL, C::READ_HISTORY, C::CONNECT, C::SPEAK],
            ),
            role(20, "Admin", 1, &[C::ADMINISTRATOR]),
        ],
        members: vec![member(2, &[20])],
        channels: vec![channel(100, 0, false, &[]), channel(101, 100, false, &[])],
    }
}

fn access_set(channel: ChannelPolicy) -> RoleChange {
    RoleChange {
        channel,
        ..role_change(R::CHANNEL_ACCESS_SET)
    }
}

fn silenced() -> Vec<AccessImpactChange> {
    vec![AccessImpactChange {
        capability: C::SPEAK,
        before: true,
        after: false,
    }]
}

#[test]
fn channel_access_impact_matches_committed_policy_without_mutation() {
    let p = impact_fixture();
    let change = access_set(channel(
        101,
        100,
        false,
        &[on_role(10, C::VIEW_CHANNEL, E::DENY)],
    ));
    let impact = preview_access(&Background, &p, 1, change.clone(), 0, &[0, 1, 2, 3]).unwrap();
    assert!(p == impact_fixture() && impact.revision == 1 && impact.channel_id == 101);
    assert_eq!(impact.members.len(), 4);
    let (old, new) = (
        evaluator(&p),
        evaluator(&apply_role(&p, 1, change).unwrap()),
    );
    for member in &impact.members {
        let mut want = Vec::new();
        for info in capabilities().iter().filter(|info| info.channel) {
            let before = allowed(&old, member.user_id, 101, info.key.clone());
            let after = allowed(&new, member.user_id, 101, info.key.clone());
            if before != after {
                want.push(AccessImpactChange {
                    capability: info.key.clone(),
                    before,
                    after,
                });
            }
        }
        assert_eq!(member.changes, want);
        let expected = if member.user_id == 1 || member.user_id == 2 {
            0
        } else {
            4
        };
        assert_eq!(member.changes.len(), expected, "user {}", member.user_id);
    }
}

#[test]
fn channel_access_impact_rejects_invalid_or_unauthorized_drafts() {
    let p = impact_fixture();
    let change = access_set(p.channels[1].clone());
    let stale = RoleChange {
        expected_revision: 2,
        ..change.clone()
    };
    let delete = RoleChange {
        role_id: 20,
        ..role_change(R::ROLE_DELETE)
    };
    let bad = Error::RoleInvalid(None);
    for (name, actor, draft, users, want) in [
        (
            "unprivileged",
            3,
            change.clone(),
            vec![3],
            Error::RoleForbidden,
        ),
        ("stale", 1, stale, vec![3], Error::RoleConflict),
        (
            "unknown channel",
            1,
            access_set(channel(999, 0, false, &[])),
            vec![3],
            Error::RoleForbidden,
        ),
        ("another mutation", 1, delete, vec![3], bad.clone()),
        ("no subjects", 1, change.clone(), vec![], bad.clone()),
        ("negative subject", 1, change.clone(), vec![-1], bad.clone()),
        (
            "duplicate subject",
            1,
            change.clone(),
            vec![3, 3],
            bad.clone(),
        ),
        ("oversized", 1, change.clone(), vec![0; 102], bad),
    ] {
        let got = preview_access(&Background, &p, actor, draft, 0, &users);
        assert_eq!(got.err().map(without_cause), Some(want), "{name}");
    }
    let got = preview_access(&Cancelled, &p, 1, change, 0, &[3]);
    assert_eq!(got.err(), Some(Error::Canceled));
}

struct Cancelled;

impl Context for Cancelled {
    fn check(&self) -> Result<(), Error> {
        Err(Error::Canceled)
    }
}

#[test]
fn channel_access_impact_resync_and_member_exception() {
    let mut p = impact_fixture();
    p.channels[0].overrides = vec![
        on_role(10, C::SPEAK, E::DENY),
        on_user(3, C::SPEAK, E::ALLOW),
    ];
    let change = access_set(channel(101, 100, true, &[]));
    let impact = preview_access(&Background, &p, 1, change, 0, &[3, 4]).unwrap();
    assert!(impact.members[0].changes.is_empty());
    assert_eq!(impact.members[1].changes, silenced());
    assert!(impact.roles.len() == 2 && impact.roles[0].role_id == 10);
    assert!(impact.roles[0].name == "@everyone" && impact.roles[0].changes == silenced());
    assert!(impact.roles[1].changes.is_empty());
    for member in &impact.members {
        let speak = member
            .permissions
            .iter()
            .find(|d| d.capability == C::SPEAK)
            .unwrap();
        assert!(speak.before && speak.after == (member.user_id == 3));
    }
}

#[test]
fn channel_tree_impact_move_keeps_or_syncs_access() {
    let mut p = impact_fixture();
    p.channels
        .push(channel(102, 0, false, &[on_role(10, C::SPEAK, E::DENY)]));
    for sync in [false, true] {
        let change = ChannelTreeChange {
            sync_to_parent: sync,
            ..tree_change(K::MOVE, 101, 102)
        };
        let result = preview_tree(&Background, &p, 1, change, 0, &[0, 1, 2, 3]).unwrap();
        assert!(result.channel_id == 101 && result.revision == 1);
        for member in result.members {
            let changes = sync && (member.user_id == 0 || member.user_id == 3);
            assert_eq!(
                member.changes,
                if changes { silenced() } else { Vec::new() }
            );
        }
    }
}

#[test]
fn channel_tree_impact_creation_has_no_persisted_id_or_effects() {
    let p = impact_fixture();
    let mut change = ChannelTreeChange {
        access: channel(0, 100, true, &[]),
        ..tree_change(K::CREATE, 0, 100)
    };
    let result = preview_tree(&Background, &p, 1, change.clone(), 0, &[0, 1, 2, 3]).unwrap();
    assert!(result.channel_id == 0 && result.revision == 1 && p == impact_fixture());
    for member in &result.members {
        assert!(member.changes.len() >= 4);
        assert!(
            member
                .changes
                .iter()
                .all(|change| !change.before && change.after)
        );
    }
    change.access.synced = false;
    change.access.overrides = vec![on_role(10, C::VIEW_CHANNEL, E::DENY)];
    let result = preview_tree(&Background, &p, 1, change, 0, &[0, 1]).unwrap();
    assert!(result.members[0].changes.is_empty() && !result.members[1].changes.is_empty());
}

#[test]
fn channel_tree_impact_rejects_scope_and_authority_violations() {
    let p = impact_fixture();
    let valid = tree_change(K::MOVE, 101, 100);
    let stale = ChannelTreeChange {
        expected_revision: 2,
        ..tree_change(K::MOVE, 101, 0)
    };
    let bad = Error::RoleInvalid(None);
    for (name, actor, change, users, want) in [
        (
            "unauthorized",
            3,
            valid.clone(),
            vec![0],
            Error::RoleForbidden,
        ),
        ("duplicate users", 1, valid.clone(), vec![0, 0], bad.clone()),
        (
            "too many users",
            1,
            valid.clone(),
            vec![0; 102],
            bad.clone(),
        ),
        ("no users", 1, valid.clone(), vec![], bad.clone()),
        ("negative user", 1, valid, vec![-1], bad.clone()),
        (
            "cycle",
            1,
            tree_change(K::MOVE, 100, 101),
            vec![0],
            bad.clone(),
        ),
        ("stale", 1, stale, vec![0], Error::RoleConflict),
        (
            "delete",
            1,
            tree_change(K::DELETE, 101, 0),
            vec![0],
            bad.clone(),
        ),
        (
            "client allocated ID",
            1,
            tree_change(K::CREATE, 200, 0),
            vec![0],
            bad,
        ),
    ] {
        let got = preview_tree(&Background, &p, actor, change, 0, &users);
        assert_eq!(got.err().map(without_cause), Some(want), "{name}");
    }
}

#[test]
fn channel_impact_synced_descendant_scopes() {
    let mut p = impact_fixture();
    p.channels[1].synced = true;
    p.channels.extend([
        channel(102, 101, true, &[]),
        channel(103, 100, false, &[]),
        channel(104, 103, true, &[]),
    ]);
    let e = evaluator(&p);
    assert_eq!(
        e.impact_descendants(&Background, 1, 100),
        Ok(vec![101, 102])
    );
    let change = access_set(channel(100, 0, false, &[on_role(10, C::SPEAK, E::DENY)]));
    for id in [100, 101, 102] {
        let result = preview_access(&Background, &p, 1, change.clone(), id, &[0, 1]).unwrap();
        assert!(result.channel_id == id && result.members.len() == 2);
        assert!(result.members[0].changes == silenced() && result.members[1].changes.is_empty());
    }
    for id in [103, 104, 999] {
        assert!(forbidden(preview_access(
            &Background,
            &p,
            1,
            change.clone(),
            id,
            &[0]
        )));
    }
    assert!(invalid(preview_access(
        &Background,
        &p,
        1,
        change,
        -1,
        &[0]
    )));
}

#[test]
fn channel_move_impact_descendant_matches_moved_policy() {
    let mut p = impact_fixture();
    p.channels[1].synced = true;
    p.channels
        .push(channel(102, 0, false, &[on_role(10, C::SPEAK, E::DENY)]));
    for sync in [false, true] {
        let change = ChannelTreeChange {
            sync_to_parent: sync,
            ..tree_change(K::MOVE, 100, 102)
        };
        let result = preview_tree(&Background, &p, 1, change, 101, &[0]).unwrap();
        assert!(result.channel_id == 101 && result.members[0].changes.len() == usize::from(sync));
    }
    let create = ChannelTreeChange {
        access: channel(0, 0, true, &[]),
        ..tree_change(K::CREATE, 0, 0)
    };
    assert!(invalid(preview_tree(&Background, &p, 1, create, 101, &[0])));
}

#[test]
fn impact_scope_cannot_inspect_without_source_authority() {
    let mut p = impact_fixture();
    p.channels[1].synced = true;
    assert!(forbidden(evaluator(&p).impact_descendants(
        &Background,
        3,
        100
    )));
    let change = access_set(p.channels[0].clone());
    assert!(forbidden(preview_access(
        &Background,
        &p,
        3,
        change,
        101,
        &[0]
    )));
}

// channel_privacy_matrix_test.go

/// The presets of `testdata/channel-access-presets.json`, which the frontend
/// is checked against as well: the key, the overrides for @everyone, the
/// capabilities denied, and the ones allowed when @everyone grants nothing.
type Preset = (&'static str, Vec<(C, E)>, Vec<C>, Vec<C>);

fn presets() -> Vec<Preset> {
    let allow = |c: C| (c, E::ALLOW);
    let deny = |c: C| (c, E::DENY);
    let public = vec![
        C::VIEW_CHANNEL,
        C::READ_HISTORY,
        C::SEND_MESSAGES,
        C::CONNECT,
        C::SPEAK,
    ];
    vec![
        (
            "public",
            public.iter().cloned().map(allow).collect(),
            vec![],
            public,
        ),
        (
            "private",
            vec![deny(C::VIEW_CHANNEL)],
            preset_capabilities(),
            vec![],
        ),
        (
            "readOnlyPreset",
            vec![
                allow(C::VIEW_CHANNEL),
                allow(C::READ_HISTORY),
                deny(C::SEND_MESSAGES),
            ],
            vec![C::SEND_MESSAGES],
            vec![C::VIEW_CHANNEL, C::READ_HISTORY],
        ),
        (
            "listenOnly",
            vec![
                allow(C::VIEW_CHANNEL),
                allow(C::CONNECT),
                deny(C::SPEAK),
                deny(C::SHARE_CAMERA),
                deny(C::SHARE_SCREEN),
            ],
            vec![C::SPEAK, C::SHARE_CAMERA, C::SHARE_SCREEN],
            vec![C::VIEW_CHANNEL, C::CONNECT],
        ),
    ]
}

fn preset_capabilities() -> Vec<C> {
    vec![
        C::VIEW_CHANNEL,
        C::READ_HISTORY,
        C::SEND_MESSAGES,
        C::CONNECT,
        C::SPEAK,
        C::SHARE_CAMERA,
        C::SHARE_SCREEN,
    ]
}

#[test]
fn presets_are_the_ones_of_the_shared_fixture() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../testdata/channel-access-presets.json"
    );
    let mut want: String = std::fs::read_to_string(path).unwrap();
    want.retain(|c| !c.is_whitespace());
    let list = |keys: &[C]| {
        let quoted: Vec<String> = keys.iter().map(|key| format!("\"{key}\"")).collect();
        format!("[{}]", quoted.join(","))
    };
    let mut got = format!(
        "{{\"capabilities\":{},\"presets\":[",
        list(&preset_capabilities())
    );
    for (i, (key, overrides, denied, allowed_from_empty)) in presets().iter().enumerate() {
        let overrides: Vec<String> = overrides
            .iter()
            .map(|(c, e)| format!("{{\"role_id\":10,\"capability\":\"{c}\",\"effect\":\"{e}\"}}"))
            .collect();
        got += &format!(
            "{}{{\"key\":\"{key}\",\"overrides\":[{}],\"denied\":{},\"allowed_from_empty\":{}}}",
            if i > 0 { "," } else { "" },
            overrides.join(","),
            list(denied),
            list(allowed_from_empty),
        );
    }
    assert_eq!(got + "]}", want);
}

#[test]
fn channel_preset_privacy_matrix() {
    let granted = preset_capabilities();
    let operations = [
        "set",
        "customize",
        "resync",
        "move_keep",
        "move_sync",
        "create_custom",
        "create_inherit",
    ];
    for (key, overrides, denied, allowed_from_empty) in presets() {
        for baseline in ["granted", "empty"] {
            for operation in operations {
                let name = format!("{key}/{baseline}/{operation}");
                let exceptions = [
                    on_role(30, C::VIEW_CHANNEL, E::ALLOW),
                    on_user(4, C::VIEW_CHANNEL, E::DENY),
                ];
                let mut preset: Vec<RoleOverride> = overrides
                    .iter()
                    .map(|(c, e)| on_role(10, c.clone(), e.clone()))
                    .collect();
                preset.extend(exceptions.iter().cloned());
                let mut p = RolePolicy {
                    revision: 1,
                    owner_id: 1,
                    everyone_id: 10,
                    default_member_role_id: 0,
                    roles: vec![
                        role(10, "@everyone", 0, &granted),
                        role(30, "Selected", 1, &[]),
                        role(20, "Administrator", 2, &[C::ADMINISTRATOR]),
                    ],
                    members: vec![member(2, &[20]), member(3, &[30]), member(4, &[30])],
                    channels: vec![
                        channel(90, 0, false, &exceptions),
                        channel(100, 0, false, &preset),
                        channel(101, 100, false, &exceptions),
                        channel(102, 101, true, &[]),
                        channel(103, 101, false, &[]),
                        channel(104, 103, true, &[]),
                    ],
                };
                if baseline == "empty" {
                    p.roles[0].permissions.clear();
                }
                if operation == "customize" {
                    p.channels[2] = channel(101, 100, true, &[]);
                }
                let moves = operation == "move_keep" || operation == "move_sync";
                if moves {
                    p.channels[2] = channel(101, 90, true, &[]);
                }
                let original = p.clone();
                let mut role_draft = access_set(channel(101, 100, false, &preset));
                let mut tree = ChannelTreeChange {
                    sync_to_parent: operation == "move_sync",
                    ..tree_change(K::MOVE, 101, 100)
                };
                let creation = operation == "create_custom" || operation == "create_inherit";
                if creation {
                    tree = ChannelTreeChange {
                        access: channel(0, 100, false, &preset),
                        ..tree_change(K::CREATE, 0, 100)
                    };
                }
                if operation == "resync" {
                    role_draft.channel = channel(101, 100, true, &[]);
                }
                if operation == "create_inherit" {
                    tree.access = channel(0, 100, true, &[]);
                }
                let use_tree = creation || moves;
                let next = if use_tree {
                    let mut commit = tree.clone();
                    if creation {
                        (commit.channel_id, commit.access.channel_id) = (200, 200);
                    }
                    apply_tree(&p, 1, &commit).unwrap()
                } else {
                    apply_role(&p, 1, role_draft.clone()).unwrap()
                };
                let e = evaluator(&next);
                // Users: anonymous guest, owner, administrator, allowed role,
                // member denied despite that role, account without roles.
                let users = [0, 1, 2, 3, 4, 5];
                let scopes: &[i64] = if creation { &[200] } else { &[101, 102] };
                for &scope in scopes {
                    let response_scope = if creation { 0 } else { scope };
                    let impact = if use_tree {
                        preview_tree(&Background, &p, 1, tree.clone(), response_scope, &users)
                    } else {
                        preview_access(&Background, &p, 1, role_draft.clone(), scope, &users)
                    }
                    .unwrap();
                    assert!(
                        impact.revision == 1 && impact.channel_id == response_scope,
                        "{name}"
                    );
                    assert_eq!(impact.members.len(), users.len(), "{name}");
                    for (index, user) in users.into_iter().enumerate() {
                        let mut want_changes = Vec::new();
                        for info in capabilities().iter().filter(|info| info.channel) {
                            let cap = &info.key;
                            let privileged = user == 1 || user == 2;
                            let selected = user == 3 && *cap == C::VIEW_CHANNEL;
                            let base = privileged
                                || (user != 4 && baseline == "granted" && granted.contains(cap))
                                || selected;
                            let mut want = base;
                            if operation != "move_keep"
                                && !privileged
                                && (key != "private" || user != 3)
                                && denied.contains(cap)
                            {
                                want = false;
                            }
                            if baseline == "empty" && operation != "move_keep" && !privileged {
                                want = user != 4 && (allowed_from_empty.contains(cap) || selected);
                            }
                            let actual = allowed(&e, user, scope, cap.clone());
                            assert_eq!(actual, want, "{name}: channel {scope} user {user} {cap}");
                            let before = match operation {
                                _ if creation => false,
                                "customize" => want,
                                _ => base,
                            };
                            if before != want {
                                want_changes.push(AccessImpactChange {
                                    capability: cap.clone(),
                                    before,
                                    after: want,
                                });
                            }
                        }
                        let got = &impact.members[index];
                        assert!(
                            got.user_id == user && got.changes == want_changes,
                            "{name}: {got:?}"
                        );
                    }
                }
                for scope in [103, 104] {
                    for user in users {
                        for cap in &granted {
                            let want = baseline == "granted" || user == 1 || user == 2;
                            assert_eq!(allowed(&e, user, scope, cap.clone()), want, "{name}");
                        }
                    }
                }
                if operation == "customize" {
                    let ch = stored(&e, 101);
                    assert!(!ch.synced && ch.overrides == preset, "{name}: {ch:?}");
                    let parent = RoleChange {
                        expected_revision: next.revision,
                        ..access_set(channel(
                            100,
                            0,
                            false,
                            &[on_role(10, C::VIEW_CHANNEL, E::DENY)],
                        ))
                    };
                    let changed = evaluator(&apply_role(&next, 1, parent).unwrap());
                    assert!(allowed(&e, 3, 100, C::VIEW_CHANNEL));
                    assert!(!allowed(&changed, 3, 100, C::VIEW_CHANNEL));
                    for scope in [101, 102] {
                        for user in users {
                            for info in capabilities().iter().filter(|info| info.channel) {
                                let cap = info.key.clone();
                                let (old, new) = (
                                    allowed(&e, user, scope, cap.clone()),
                                    allowed(&changed, user, scope, cap),
                                );
                                assert_eq!(old, new, "{name}: channel {scope} user {user}");
                            }
                        }
                    }
                }
                assert_eq!(p, original, "{name}");
            }
        }
    }
}

// home_channels_test.go

#[test]
fn home_channel_is_visible_but_never_media_or_chat() {
    let mut p = fixture();
    p.channels[0].system_kind = "home".into();
    let e = evaluator(&p);
    for user in [0, 1, 3, 4] {
        assert!(
            allowed(&e, user, 100, C::VIEW_CHANNEL),
            "home hidden for {user}"
        );
        for cap in [
            C::CONNECT,
            C::SPEAK,
            C::SHARE_CAMERA,
            C::SHARE_SCREEN,
            C::READ_HISTORY,
            C::SEND_MESSAGES,
            C::UPLOAD_FILES,
            C::DOWNLOAD_FILES,
            C::RECORD_CHANNEL,
        ] {
            assert!(
                !allowed(&e, user, 100, cap.clone()),
                "home grants {cap} to {user}"
            );
        }
    }
    for kind in [K::DELETE, K::MOVE, K::EDIT] {
        assert!(apply_tree(&p, 1, &tree_change(kind, 100, 0)).is_err());
    }
    // What the home channel itself lacks is not inherited by its children.
    assert!(allowed(&e, 1, 101, C::CONNECT));
}

#[test]
fn channel_access_edits_cannot_change_lifecycle_markers() {
    for kind in ["", "home", "public"] {
        for supplied in ["", "home", "public"] {
            let mut p = fixture();
            p.channels[0].system_kind = kind.into();
            let mut draft = p.channels[0].clone();
            draft.system_kind = supplied.into();
            let e = evaluator(&apply_role(&p, 1, access_set(draft)).unwrap());
            assert_eq!(
                stored(&e, 100).system_kind,
                kind,
                "{kind:?} to {supplied:?}"
            );
            assert!(kind != "home" || !allowed(&e, 1, 100, C::SEND_MESSAGES));
        }
    }
    let p = fixture();
    for kind in ["home", "public"] {
        let mut access = channel(999, 0, false, &[]);
        access.system_kind = kind.into();
        let change = ChannelTreeChange {
            access,
            ..tree_change(K::CREATE, 999, 0)
        };
        assert_eq!(apply_tree(&p, 1, &change), Err(Error::RoleInvalid(None)));
    }
}

// revocation_test.go

#[test]
fn revoked_read_scopes_includes_offline_exceptions_and_synced_children() {
    let mut p = fixture();
    p.channels[0]
        .overrides
        .push(on_user(999, C::VIEW_CHANNEL, E::ALLOW));
    let before = evaluator(&p);
    p.channels[0].overrides.truncate(3);
    let after = evaluator(&p);
    assert_eq!(revoked_read_scopes(&before, &after), [100, 101]);
    assert_eq!(revoked_read_scopes(&after, &before), [0i64; 0]);
}

#[test]
fn revoked_read_scopes_includes_everyone_and_global_chat() {
    let mut p = fixture();
    let before = evaluator(&p);
    p.roles[0].permissions.clear();
    assert_eq!(revoked_read_scopes(&before, &evaluator(&p)), [0, 102]);
}

// role_appearance_test.go

#[test]
fn member_appearance_is_public_and_ordered() {
    let e = evaluator(&fixture());
    let roles = e.member_appearance(2);
    assert!(roles.len() == 2 && roles[0].id == 30 && roles[1].id == 20);
    assert!(e.member_appearance(0).is_empty());
    // Go checks the JSON of an appearance for grants; the type has no field
    // that could carry one.
    assert_eq!(e.member_appearance(2)[0].name, "Moderator");
}

// role_deletion_protection_test.go

#[test]
fn role_deletion_protection() {
    let mut p = fixture();
    p.roles[1].deletion_protected = true;
    let delete = |expected_revision| RoleChange {
        role_id: 20,
        expected_revision,
        ..role_change(R::ROLE_DELETE)
    };
    for actor in [1, 2, 4] {
        assert!(forbidden(apply_role(&p, actor, delete(1))), "actor {actor}");
    }
    let mut plain = p.roles[1].clone();
    plain.deletion_protected = false;
    let update = RoleChange {
        role: plain,
        ..role_change(R::ROLE_UPDATE)
    };
    assert!(forbidden(apply_role(&p, 2, update.clone())));
    let next = apply_role(&p, 1, update).unwrap();
    apply_role(&next, 1, delete(next.revision)).unwrap();
}

#[test]
fn new_administrator_role_starts_protected() {
    let change = RoleChange {
        role: role(50, "Admin", 0, &[C::ADMINISTRATOR]),
        ..role_change(R::ROLE_CREATE)
    };
    let next = apply_role(&fixture(), 1, change).unwrap();
    assert!(
        next.roles
            .iter()
            .any(|r| r.id == 50 && r.deletion_protected)
    );
}

#[test]
fn role_update_keeps_deletion_protection() {
    let mut p = fixture();
    p.roles[1].deletion_protected = true;
    let mut renamed = p.roles[1].clone();
    (renamed.deletion_protected, renamed.name) = (false, "Renamed".into());
    for actor in [1, 2] {
        let change = RoleChange {
            role: renamed.clone(),
            keep_deletion_protection: true,
            ..role_change(R::ROLE_UPDATE)
        };
        let next = apply_role(&p, actor, change).unwrap();
        let r = next.roles.iter().find(|r| r.id == 20).unwrap();
        assert!(
            r.deletion_protected && r.name == "Renamed",
            "actor {actor}: {r:?}"
        );
    }
}

// role_icons_test.go

/// A PNG of `size` by `size` pixels of eight-bit RGBA, not compressed.
fn icon_png(size: u32) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let step = |crc: u32, _| {
            if crc & 1 == 1 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            }
        };
        !data
            .iter()
            .fold(!0, |crc, byte| (0..8).fold(crc ^ u32::from(*byte), step))
    }
    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let body = [&kind[..], data].concat();
        let length = u32::try_from(data.len()).unwrap();
        [
            &length.to_be_bytes()[..],
            &body,
            &crc32(&body).to_be_bytes(),
        ]
        .concat()
    }
    let mut raw = Vec::new();
    for y in 0..size {
        raw.push(0);
        for x in 0..size {
            raw.extend([(x * 7) as u8, (y * 7) as u8, 255, 255]);
        }
    }
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + u32::from(*byte)) % 65521;
        (a, (a + b) % 65521)
    });
    let length = u16::try_from(raw.len()).unwrap();
    let mut data = vec![0x78, 0x01, 0x01];
    data.extend(length.to_le_bytes());
    data.extend((!length).to_le_bytes());
    data.extend(&raw);
    data.extend(((b << 16) | a).to_be_bytes());
    let header = [
        &size.to_be_bytes()[..],
        &size.to_be_bytes(),
        &[8, 6, 0, 0, 0],
    ]
    .concat();
    [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &header),
        &chunk(b"IDAT", &data),
        &chunk(b"IEND", &[]),
    ]
    .concat()
}

const PREFIX: &str = "data:image/png;base64,";

fn data_url(file: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::from(PREFIX);
    for group in file.chunks(3) {
        let bits = group
            .iter()
            .fold(0u32, |bits, byte| bits << 8 | u32::from(*byte))
            << (8 * (3 - group.len()));
        for i in 0..4 {
            let sextet = (bits >> (18 - 6 * i)) & 63;
            text.push(if i <= group.len() {
                char::from(ALPHABET[sextet as usize])
            } else {
                '='
            });
        }
    }
    text
}

#[test]
fn role_icon_validation() {
    let valid = data_url(&icon_png(32));
    for (name, value, want) in [
        ("png", valid.clone(), true),
        ("empty", String::new(), true),
        ("oversized dimensions", data_url(&icon_png(33)), false),
        ("url", "https://example.com/icon.png".into(), false),
        ("svg", "data:image/svg+xml;base64,PHN2Zz4=".into(), false),
        ("bad base64", format!("{PREFIX}%%%%"), false),
        ("corrupt png", valid[..valid.len() - 16].into(), false),
        (
            "over byte limit",
            data_url(&vec![0; auth::MAX_ROLE_ICON_BYTES + 1]),
            false,
        ),
    ] {
        let mut p = fixture();
        p.roles[1].icon_image = Some(value);
        assert_eq!(RoleEvaluator::new(p).is_ok(), want, "{name}");
    }
}

#[test]
fn role_icon_update_compatibility() {
    let mut p = fixture();
    p.roles[1].icon_image = Some(data_url(&icon_png(16)));
    let e = evaluator(&p);
    let original = e.role_image(20).to_string();
    assert!(original.starts_with(PREFIX));
    // A client that knows no pictures sends none, and the picture stays.
    let mut renamed = p.roles[1].clone();
    (renamed.icon_image, renamed.name) = (None, "Renamed by old client".into());
    let update = |role: &Role, expected_revision| RoleChange {
        role: role.clone(),
        expected_revision,
        ..role_change(R::ROLE_UPDATE)
    };
    let next = apply_role(&p, 1, update(&renamed, 1)).unwrap();
    assert_eq!(next.roles[1].icon_image.as_deref(), Some(&original[..]));
    let mut cleared = next.roles[1].clone();
    cleared.icon_image = Some(String::new());
    let removed = apply_role(&next, 1, update(&cleared, next.revision)).unwrap();
    assert_eq!(
        removed.roles[1].icon_image.as_deref().unwrap_or_default(),
        ""
    );
    assert_eq!(
        apply_role(&next, 3, update(&cleared, next.revision)),
        Err(Error::RoleForbidden)
    );
}

#[test]
fn role_icon_policy_budget() {
    let mut p = fixture();
    // Bytes after the end of a PNG stay inside the limit of one picture.
    let mut file = icon_png(32);
    file.resize(auth::MAX_ROLE_ICON_BYTES, 0);
    let value = data_url(&file);
    for i in 0..20 {
        let mut pictured = role(100 + i, "Image", 4 + i, &[]);
        pictured.icon_image = Some(value.clone());
        p.roles.push(pictured);
    }
    assert!(RoleEvaluator::new(p).is_err());
}

// role_projection_test.go and capabilities_test.go

#[test]
fn bounded_policy_includes_nested_assignments_and_overrides() {
    let p = fixture();
    let e = evaluator(&p);
    let top = p.roles.len() + p.members.len() + p.channels.len();
    let limit = |count: usize| i64::try_from(count).unwrap();
    assert!(
        e.bounded_policy(&Background, limit(top))
            .unwrap_err()
            .is_unavailable()
    );
    let nested = p.roles.iter().map(|r| r.permissions.len()).sum::<usize>()
        + p.members.iter().map(|m| m.role_ids.len()).sum::<usize>()
        + p.channels.iter().map(|c| c.overrides.len()).sum::<usize>();
    assert_eq!(e.bounded_policy(&Background, limit(top + nested)), Ok(p));
    assert_eq!(
        e.bounded_policy(&Cancelled, limit(top + nested)),
        Err(Error::Canceled)
    );
}

#[test]
fn unimplemented_invitations_are_not_grantable() {
    for key in ["manage_invitations", "use_invitations"] {
        let key = C::from(key.to_string());
        let mut p = fixture();
        p.roles[0].permissions.push(key.clone());
        assert!(RoleEvaluator::new(p).is_err(), "{key}");
        assert!(capabilities().iter().all(|info| info.key != key), "{key}");
    }
}

#[test]
fn a_member_without_a_role_has_an_empty_list() {
    let json = serde_json::to_value(noxa_authorization::MemberIdentity::default()).unwrap();
    assert_eq!(json["role_ids"], serde_json::json!([]));
}
