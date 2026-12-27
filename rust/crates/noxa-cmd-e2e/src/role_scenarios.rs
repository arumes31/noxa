//! Role lifecycle, delegated hierarchy, and channel-access E2E scenarios
//! (port of `cmd/e2e/role_scenarios.go` and `cmd/e2e/role_hierarchy.go`).

use std::collections::HashSet;

use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, MemberIdentity, MemberPage, MemberQuery,
    OverrideEffect, Role, RoleChange, RoleChangeKind, RoleEvaluator, RoleOverride, RolePolicy,
};
use noxa_netproto::{
    AccessCheck, AccessCheckResult, RoleChangeResult, RoleChannelAccess, RoleChannelChange,
    RoleChannelQuery, RoleChannelResult, RoleChannelState, RoleState,
};

use crate::client::rand_hex;
use crate::query::{
    QueryEncode, QuerySession, e2e_query_command, e2e_query_json, e2e_query_json_empty,
};

/// Owns only resources created by the current E2E run, halting cleanup on any
/// uncertain or pending write so unrelated server state is never touched.
pub struct RoleScenario {
    pub query: QuerySession,
    pub revision: i64,
    pub owner_id: i64,
    pub alice: MemberIdentity,
    pub bob: MemberIdentity,
    pub halted: bool,
    pub role_ids: HashSet<i64>,
    pub channel_ids: HashSet<i64>,
}

/// Verifies owner actor and dedicated unassigned Alice/Bob accounts before any
/// policy mutation is sent.
pub fn prepare_role_scenario(
    mut q: QuerySession,
    alice_uid: &str,
    bob_uid: &str,
) -> Result<RoleScenario, String> {
    if alice_uid.is_empty() || bob_uid.is_empty() || alice_uid == bob_uid {
        return Err("role scenarios require two distinct test account unique IDs".to_owned());
    }
    let state: RoleState = e2e_query_json_empty(&mut q, "rolelist")?;
    if state.actor_id <= 0 || state.actor_id != state.policy.owner_id {
        return Err("role scenarios require the actual server owner as the Query actor".to_owned());
    }
    let evaluator = RoleEvaluator::new(state.policy.clone())
        .map_err(|e| format!("invalid owner policy: {e}"))?;

    let mut role_ids = HashSet::new();
    for role in &state.policy.roles {
        role_ids.insert(role.id);
    }
    let mut channel_ids = HashSet::new();
    for channel in &state.policy.channels {
        channel_ids.insert(channel.channel_id);
    }

    let mut s = RoleScenario {
        query: q,
        revision: state.policy.revision,
        owner_id: state.actor_id,
        alice: MemberIdentity::default(),
        bob: MemberIdentity::default(),
        halted: false,
        role_ids,
        channel_ids,
    };

    for (uid, is_alice) in [(alice_uid, true), (bob_uid, false)] {
        let member = s.member(uid)?;
        if member.user_id == s.owner_id
            || !member.manageable
            || !member.role_ids.is_empty()
            || evaluator
                .evaluate(member.user_id, 0, &Capability::MANAGE_ROLES)
                .allowed
        {
            return Err(
                "role scenarios require unassigned non-owner test accounts without role-management authority"
                    .to_owned(),
            );
        }
        if is_alice {
            s.alice = member;
        } else {
            s.bob = member;
        }
    }
    if s.alice.user_id == s.bob.user_id {
        return Err("test unique IDs resolve to the same account".to_owned());
    }
    Ok(s)
}

impl RoleScenario {
    /// Looks up an exact member identity at the current revision.
    pub fn member(&mut self, uid: &str) -> Result<MemberIdentity, String> {
        let req = MemberQuery {
            expected_revision: self.revision,
            search: uid.to_owned(),
            ..MemberQuery::default()
        };
        let page: MemberPage = e2e_query_json(&mut self.query, "rolemembers", Some(&req))?;
        if page.revision != self.revision || page.more {
            return Err("member lookup is stale or incomplete".to_owned());
        }
        let mut result: Option<MemberIdentity> = None;
        for entry in page.entries {
            if entry.unique_id == uid {
                if result.is_some() || entry.user_id <= 0 {
                    return Err("member lookup is ambiguous".to_owned());
                }
                result = Some(entry);
            }
        }
        result.ok_or_else(|| "exact test account unique ID was not found".to_owned())
    }

    /// Reads the current owner policy and asserts neither owner nor revision drifted.
    pub fn policy(&mut self) -> Result<RolePolicy, String> {
        let state: RoleState = e2e_query_json_empty(&mut self.query, "rolelist")?;
        if state.actor_id != self.owner_id
            || state.policy.owner_id != self.owner_id
            || state.policy.revision != self.revision
        {
            return Err("owner or policy revision changed during the scenario".to_owned());
        }
        Ok(state.policy)
    }

    /// Commits a role change as the owner query actor.
    pub fn change_role(&mut self, mut change: RoleChange) -> Result<RoleChangeResult, String> {
        if self.halted {
            return Err(
                "scenario stopped after an uncertain or pending write; inspect its test resources before another run"
                    .to_owned(),
            );
        }
        change.expected_revision = self.revision;
        self.halted = true;
        let result: RoleChangeResult =
            e2e_query_json(&mut self.query, "rolechange", Some(&change))?;
        self.apply_role_change_result(&change.kind, result)
    }

    /// Commits a role change through a delegated `member_query` session.
    pub fn change_role_as(
        &mut self,
        q: &mut QuerySession,
        mut change: RoleChange,
    ) -> Result<RoleChangeResult, String> {
        if self.halted {
            return Err(
                "scenario stopped after an uncertain or pending write; inspect its test resources before another run"
                    .to_owned(),
            );
        }
        change.expected_revision = self.revision;
        self.halted = true;
        let result: RoleChangeResult = e2e_query_json(q, "rolechange", Some(&change))?;
        self.apply_role_change_result(&change.kind, result)
    }

    fn apply_role_change_result(
        &mut self,
        kind: &RoleChangeKind,
        result: RoleChangeResult,
    ) -> Result<RoleChangeResult, String> {
        if result.revision != self.revision + 1
            || (*kind == RoleChangeKind::ROLE_CREATE
                && (result.created_role_id <= 0 || self.role_ids.contains(&result.created_role_id)))
        {
            return Err("invalid committed role acknowledgement".to_owned());
        }
        if *kind == RoleChangeKind::ROLE_CREATE {
            self.role_ids.insert(result.created_role_id);
        }
        self.revision = result.revision;
        if result.enforcement_pending {
            return Err(format!(
                "role change saved at revision {} with enforcement pending (created role {})",
                result.revision, result.created_role_id
            ));
        }
        self.halted = false;
        Ok(result)
    }

    /// Creates a role and verifies the committed policy matches before allowing cleanup.
    pub fn create_role(&mut self, role: Role) -> Result<Role, String> {
        let created = self.change_role(RoleChange {
            kind: RoleChangeKind::ROLE_CREATE,
            role: role.clone(),
            ..RoleChange::default()
        })?;
        self.halted = true;
        let policy = self.policy().map_err(|e| {
            format!(
                "verify new E2E role {} before cleanup: {e}",
                created.created_role_id
            )
        })?;
        let Some(got) = policy
            .roles
            .into_iter()
            .find(|r| r.id == created.created_role_id)
        else {
            return Err(format!(
                "new E2E role {} absent from committed policy; cleanup not attempted",
                created.created_role_id
            ));
        };
        if got.name != role.name
            || got.color != role.color
            || got.icon != role.icon
            || got.hoist != role.hoist
            || got.permissions != role.permissions
        {
            return Err(format!(
                "new E2E role {} does not match creation; cleanup not attempted",
                created.created_role_id
            ));
        }
        self.halted = false;
        Ok(got)
    }

    /// Commits a channel change as the owner query actor.
    pub fn change_channel(
        &mut self,
        mut change: RoleChannelChange,
    ) -> Result<RoleChannelResult, String> {
        if self.halted {
            return Err(
                "scenario stopped after an uncertain or pending write; inspect its test resources before another run"
                    .to_owned(),
            );
        }
        change.expected_revision = self.revision;
        self.halted = true;
        let result: RoleChannelResult =
            e2e_query_json(&mut self.query, "channelchange", Some(&change))?;
        if result.revision != self.revision + 1
            || result.channel_id <= 0
            || (change.kind == ChannelChangeKind::CREATE
                && self.channel_ids.contains(&result.channel_id))
            || (change.kind != ChannelChangeKind::CREATE && result.channel_id != change.channel_id)
        {
            return Err("invalid committed channel acknowledgement".to_owned());
        }
        if change.kind == ChannelChangeKind::CREATE {
            self.channel_ids.insert(result.channel_id);
        }
        self.revision = result.revision;
        if result.enforcement_pending {
            return Err(format!(
                "channel {} saved at revision {} with enforcement pending",
                result.channel_id, result.revision
            ));
        }
        self.halted = false;
        Ok(result)
    }

    /// Checks an `accesscheck` decision at the current revision.
    pub fn expect_access(
        &mut self,
        user_id: i64,
        channel_id: i64,
        capability: Capability,
        allowed: bool,
    ) -> Result<(), String> {
        let req = AccessCheck {
            user_id,
            channel_id,
            capability: capability.clone(),
            expected_revision: self.revision,
        };
        let result: AccessCheckResult = e2e_query_json(&mut self.query, "accesscheck", Some(&req))?;
        if result.decision.revision != self.revision || result.decision.allowed != allowed {
            return Err(format!(
                "unexpected {capability} decision for member {user_id} in channel {channel_id} at revision {}",
                self.revision
            ));
        }
        Ok(())
    }

    /// Cleans up a created E2E role unless the scenario is halted.
    pub fn cleanup_role(&mut self, role_id: i64) -> Result<(), String> {
        if self.halted {
            return Err(format!(
                "inspect E2E role {role_id}; cleanup not attempted after an uncertain or pending write"
            ));
        }
        self.change_role(RoleChange {
            kind: RoleChangeKind::ROLE_DELETE,
            role_id,
            ..RoleChange::default()
        })
        .map(|_| ())
        .map_err(|e| format!("cleaning E2E role {role_id}: {e}"))
    }
}

/// Sends a ServerQuery command expecting a single `error id=<code> msg=...` line.
pub fn expect_role_query_error<Req: QueryEncode>(
    q: &mut QuerySession,
    command: &str,
    request: Option<&Req>,
    code: i32,
) -> Result<(), String> {
    let payload = e2e_query_command(command, request)?;
    let lines = q.cmd(&payload)?;
    let prefix = format!("error id={code} msg=");
    if lines.len() != 1 || !lines[0].starts_with(&prefix) {
        return Err(format!(
            "{command} did not reject with expected error {code}"
        ));
    }
    Ok(())
}

/// Joins an operation error with a cleanup error (matching `errors.Join`).
pub fn join_errors(primary: Result<(), String>, cleanup: Result<(), String>) -> Result<(), String> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
        (Err(a), Err(b)) => Err(format!("{a}\n{b}")),
    }
}

/// Exercises role create, conflict detection, update, assign, unassign, and delete.
pub fn check_role_lifecycle(s: &mut RoleScenario) -> Result<(), String> {
    let name = format!("e2e-role-{}", rand_hex(8));
    let before = s.revision;
    let mut role = s.create_role(Role {
        name,
        ..Role::default()
    })?;
    let mut role_id = role.id;

    let body_res: Result<(), String> = (|| {
        role.name.push_str(" updated");
        role.color = "#5588cc".to_owned();
        let stale = RoleChange {
            kind: RoleChangeKind::ROLE_UPDATE,
            expected_revision: before,
            role: role.clone(),
            ..RoleChange::default()
        };
        if let Err(err) = expect_role_query_error(&mut s.query, "rolechange", Some(&stale), 521) {
            s.halted = true;
            return Err(err);
        }
        s.change_role(RoleChange {
            kind: RoleChangeKind::ROLE_UPDATE,
            role: role.clone(),
            ..RoleChange::default()
        })?;
        let policy = s.policy()?;
        let found = policy.roles.iter().find(|r| r.id == role_id);
        if found.is_none_or(|r| r.name != role.name || r.color != role.color) {
            return Err("role edit was not saved".to_owned());
        }
        let bob_id = s.bob.user_id;
        let bob_uid = s.bob.unique_id.clone();
        s.change_role(RoleChange {
            kind: RoleChangeKind::MEMBER_ROLES_SET,
            user_id: bob_id,
            role_ids: vec![role_id],
            ..RoleChange::default()
        })?;
        let member = s.member(&bob_uid)?;
        if member.role_ids != vec![role_id] {
            return Err("role assignment was not saved".to_owned());
        }
        s.change_role(RoleChange {
            kind: RoleChangeKind::MEMBER_ROLES_SET,
            user_id: bob_id,
            ..RoleChange::default()
        })?;
        let member = s.member(&bob_uid)?;
        if !member.role_ids.is_empty() {
            return Err("role removal was not saved".to_owned());
        }
        s.change_role(RoleChange {
            kind: RoleChangeKind::ROLE_DELETE,
            role_id,
            ..RoleChange::default()
        })?;
        let deleted_id = role_id;
        role_id = 0;
        let policy = s.policy()?;
        if policy.roles.iter().any(|r| r.id == deleted_id) {
            return Err("deleted role remains in committed policy".to_owned());
        }
        Ok(())
    })();

    let cleanup_res = if role_id == 0 {
        Ok(())
    } else if s.halted {
        Err(format!(
            "inspect E2E role {role_id}; cleanup was not attempted after an uncertain or pending write"
        ))
    } else {
        s.change_role(RoleChange {
            kind: RoleChangeKind::ROLE_DELETE,
            role_id,
            ..RoleChange::default()
        })
        .map(|_| ())
        .map_err(|e| format!("cleaning E2E role {role_id}: {e}"))
    };
    join_errors(body_res, cleanup_res)
}

/// Exercises delegated role hierarchy boundaries and live revocation on an
/// already-authenticated Query connection (`role_hierarchy.go`).
pub fn check_role_hierarchy(
    s: &mut RoleScenario,
    member_query: &mut QuerySession,
) -> Result<(), String> {
    expect_role_query_error::<serde_json::Value>(member_query, "rolelist", None, 2568)?;
    let mut manager = s.create_role(Role {
        name: format!("e2e-manager-{}", rand_hex(8)),
        permissions: vec![Capability::MANAGE_ROLES],
        ..Role::default()
    })?;
    let manager_id = manager.id;

    let res = (|| {
        let mut lower = s.create_role(Role {
            name: format!("e2e-lower-{}", rand_hex(8)),
            ..Role::default()
        })?;
        let lower_id = lower.id;

        let inner_res = (|| {
            let alice_id = s.alice.user_id;
            let bob_id = s.bob.user_id;
            s.change_role(RoleChange {
                kind: RoleChangeKind::MEMBER_ROLES_SET,
                user_id: alice_id,
                role_ids: vec![manager_id],
                ..RoleChange::default()
            })?;
            s.change_role(RoleChange {
                kind: RoleChangeKind::MEMBER_ROLES_SET,
                user_id: bob_id,
                role_ids: vec![lower_id],
                ..RoleChange::default()
            })?;
            let state: RoleState = e2e_query_json_empty(member_query, "rolelist")?;
            if state.actor_id != alice_id
                || state.policy.revision != s.revision
                || !state.manageable_role_ids.contains(&lower_id)
                || state.manageable_role_ids.contains(&manager_id)
            {
                return Err("delegated role hierarchy does not match the test accounts".to_owned());
            }
            let Some(mgr_pos) = state.policy.roles.iter().position(|r| r.id == manager_id) else {
                return Err("manager role absent from delegated projection".to_owned());
            };
            manager = state.policy.roles[mgr_pos].clone();
            let mut self_edit = manager.clone();
            self_edit.color = "#dd3355".to_owned();
            let mut admin_grant = lower.clone();
            admin_grant.permissions = vec![Capability::ADMINISTRATOR];
            let denied_changes = [
                RoleChange {
                    kind: RoleChangeKind::ROLE_UPDATE,
                    role: self_edit,
                    ..RoleChange::default()
                },
                RoleChange {
                    kind: RoleChangeKind::ROLE_UPDATE,
                    role: admin_grant,
                    ..RoleChange::default()
                },
                RoleChange {
                    kind: RoleChangeKind::MEMBER_ROLES_SET,
                    user_id: s.owner_id,
                    role_ids: vec![lower_id],
                    ..RoleChange::default()
                },
                RoleChange {
                    kind: RoleChangeKind::MEMBER_ROLES_SET,
                    user_id: alice_id,
                    role_ids: vec![manager_id, lower_id],
                    ..RoleChange::default()
                },
            ];
            for mut denied in denied_changes {
                denied.expected_revision = s.revision;
                if let Err(err) =
                    expect_role_query_error(member_query, "rolechange", Some(&denied), 2568)
                {
                    s.halted = true;
                    return Err(err);
                }
            }
            lower.color = "#33aa66".to_owned();
            s.change_role_as(
                member_query,
                RoleChange {
                    kind: RoleChangeKind::ROLE_UPDATE,
                    role: lower.clone(),
                    ..RoleChange::default()
                },
            )?;
            let policy = s.policy()?;
            if policy
                .roles
                .iter()
                .find(|r| r.id == lower_id)
                .is_none_or(|r| r.color != lower.color)
            {
                return Err("delegated lower-role edit was not committed".to_owned());
            }
            for user_id in [bob_id, alice_id] {
                s.change_role(RoleChange {
                    kind: RoleChangeKind::MEMBER_ROLES_SET,
                    user_id,
                    ..RoleChange::default()
                })?;
            }
            expect_role_query_error::<serde_json::Value>(member_query, "rolelist", None, 2568)
        })();

        let cleanup_lower = s.cleanup_role(lower_id);
        join_errors(inner_res, cleanup_lower)
    })();

    let cleanup_mgr = s.cleanup_role(manager_id);
    join_errors(res, cleanup_mgr)
}

/// Exercises channel create, edit, access override, accesscheck, and delete.
pub fn check_role_channel_lifecycle(s: &mut RoleScenario) -> Result<(), String> {
    let policy = s.policy()?;
    let preflight: RoleChannelState = e2e_query_json(
        &mut s.query,
        "channelquery",
        Some(&RoleChannelQuery {
            kind: ChannelChangeKind::CREATE,
            channel_id: 0,
        }),
    )?;
    if preflight.revision != s.revision
        || !preflight.can_create_permanent
        || !preflight.can_manage_access
        || preflight.everyone_id != policy.everyone_id
    {
        return Err("channel preflight does not match owner policy".to_owned());
    }
    let mut settings = preflight.settings;
    settings.name = format!("e2e-channel-{}", rand_hex(8));
    let mut overrides: Vec<RoleOverride> = [
        Capability::VIEW_CHANNEL,
        Capability::CONNECT,
        Capability::READ_HISTORY,
        Capability::SEND_MESSAGES,
    ]
    .into_iter()
    .map(|cap| RoleOverride {
        role_id: policy.everyone_id,
        user_id: 0,
        capability: cap,
        effect: OverrideEffect::ALLOW,
    })
    .collect();
    let created = s.change_channel(RoleChannelChange {
        kind: ChannelChangeKind::CREATE,
        channel_type: 2,
        settings: Some(settings.clone()),
        access: Some(RoleChannelAccess {
            synced: false,
            overrides: overrides.clone(),
        }),
        ..RoleChannelChange::default()
    })?;
    let channel_id = created.channel_id;
    s.halted = true;

    let body_res: Result<(), String> = (|| {
        let state: RoleChannelState = e2e_query_json(
            &mut s.query,
            "channelquery",
            Some(&RoleChannelQuery {
                kind: ChannelChangeKind::EDIT,
                channel_id,
            }),
        )?;
        if state.revision != s.revision
            || state.channel_id != channel_id
            || state.settings.name != settings.name
        {
            return Err("created channel settings were not saved".to_owned());
        }
        s.halted = false;
        let mut settings = state.settings;
        settings.slow_mode_seconds = 3;
        s.change_channel(RoleChannelChange {
            kind: ChannelChangeKind::EDIT,
            channel_id,
            settings: Some(settings),
            ..RoleChannelChange::default()
        })?;
        let state: RoleChannelState = e2e_query_json(
            &mut s.query,
            "channelquery",
            Some(&RoleChannelQuery {
                kind: ChannelChangeKind::EDIT,
                channel_id,
            }),
        )?;
        if state.revision != s.revision
            || state.channel_id != channel_id
            || state.settings.slow_mode_seconds != 3
        {
            return Err("channel edit was not saved".to_owned());
        }
        s.expect_access(0, channel_id, Capability::SEND_MESSAGES, true)?;
        for ov in &mut overrides {
            if ov.capability == Capability::SEND_MESSAGES {
                ov.effect = OverrideEffect::DENY;
            }
        }
        let mut access = ChannelPolicy {
            channel_id,
            overrides,
            ..ChannelPolicy::default()
        };
        s.change_role(RoleChange {
            kind: RoleChangeKind::CHANNEL_ACCESS_SET,
            channel: access.clone(),
            ..RoleChange::default()
        })?;
        s.expect_access(0, channel_id, Capability::SEND_MESSAGES, false)?;
        let bob_id = s.bob.user_id;
        s.expect_access(bob_id, channel_id, Capability::SEND_MESSAGES, false)?;
        access.overrides.push(RoleOverride {
            role_id: 0,
            user_id: bob_id,
            capability: Capability::SEND_MESSAGES,
            effect: OverrideEffect::ALLOW,
        });
        s.change_role(RoleChange {
            kind: RoleChangeKind::CHANNEL_ACCESS_SET,
            channel: access,
            ..RoleChange::default()
        })?;
        s.expect_access(bob_id, channel_id, Capability::SEND_MESSAGES, true)?;
        s.expect_access(0, channel_id, Capability::SEND_MESSAGES, false)
    })();

    let cleanup_res = if s.halted {
        Err(format!(
            "inspect E2E channel {channel_id}; cleanup was not attempted after an uncertain or pending write"
        ))
    } else {
        match s.change_channel(RoleChannelChange {
            kind: ChannelChangeKind::DELETE,
            channel_id,
            ..RoleChannelChange::default()
        }) {
            Err(e) => Err(format!("cleaning E2E channel {channel_id}: {e}")),
            Ok(_) => match s.policy() {
                Err(e) => Err(e),
                Ok(p) => {
                    if p.channels.iter().any(|c| c.channel_id == channel_id) {
                        Err("deleted channel remains in committed policy".to_owned())
                    } else {
                        Ok(())
                    }
                }
            },
        }
    };
    join_errors(body_res, cleanup_res)
}
