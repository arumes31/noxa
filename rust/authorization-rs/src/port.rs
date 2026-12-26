//! Adapter between the rust-anything bridge and `noxa_authorization`.
//! The port itself lives in `rust/crates/noxa-authorization`.
//!
//! The Go side of the bridge is `testdata/authorization`, with one function
//! for each export. The structs here repeat the ones of its `adapter.go`. A
//! method of `RoleEvaluator` takes the policy the evaluator is made of, a
//! context is a number (1 cancelled, 2 past its deadline), and one call of
//! `Authority` is one life of an `Authority`: its steps and what each
//! answered.

#![forbid(unsafe_code)]

use noxa_authorization as auth;
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};

/// Go's `encoding/json` leaves a field at its zero value for `null`, and the
/// generated inputs hold such fields. They are taken out before decoding.
fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let kept = fields.into_iter().filter(|(_, v)| !v.is_null());
            Value::Object(kept.map(|(k, v)| (k, without_nulls(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(without_nulls(value)).map_err(|e| e.to_string())
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Role {
    #[serde(rename = "ID")]
    id: i64,
    name: String,
    position: i64,
    color: String,
    icon: String,
    has_icon_image: bool,
    icon_image: String,
    hoist: bool,
    mentionable: bool,
    deletion_protected: bool,
    permissions: Vec<String>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Member {
    #[serde(rename = "UserID")]
    user_id: i64,
    #[serde(rename = "RoleIDs")]
    role_ids: Vec<i64>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Override {
    #[serde(rename = "RoleID")]
    role_id: i64,
    #[serde(rename = "UserID")]
    user_id: i64,
    capability: String,
    effect: String,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Channel {
    system_kind: String,
    #[serde(rename = "ChannelID")]
    channel_id: i64,
    #[serde(rename = "ParentID")]
    parent_id: i64,
    synced: bool,
    overrides: Vec<Override>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Policy {
    revision: i64,
    #[serde(rename = "OwnerID")]
    owner_id: i64,
    #[serde(rename = "EveryoneID")]
    everyone_id: i64,
    #[serde(rename = "DefaultMemberRoleID")]
    default_member_role_id: i64,
    roles: Vec<Role>,
    members: Vec<Member>,
    channels: Vec<Channel>,
}

fn role(r: Role) -> auth::Role {
    auth::Role {
        id: r.id,
        name: r.name,
        position: r.position,
        color: r.color,
        icon: r.icon,
        icon_image: r.has_icon_image.then_some(r.icon_image),
        hoist: r.hoist,
        mentionable: r.mentionable,
        deletion_protected: r.deletion_protected,
        permissions: r
            .permissions
            .into_iter()
            .map(auth::Capability::from)
            .collect(),
    }
}

fn channel(c: Channel) -> auth::ChannelPolicy {
    let overrides = c.overrides.into_iter().map(|o| auth::RoleOverride {
        role_id: o.role_id,
        user_id: o.user_id,
        capability: o.capability.into(),
        effect: o.effect.into(),
    });
    auth::ChannelPolicy {
        system_kind: c.system_kind,
        channel_id: c.channel_id,
        parent_id: c.parent_id,
        synced: c.synced,
        overrides: overrides.collect(),
    }
}

fn policy(p: Policy) -> auth::RolePolicy {
    let member = |m: Member| auth::RoleMember {
        user_id: m.user_id,
        role_ids: m.role_ids,
    };
    auth::RolePolicy {
        revision: p.revision,
        owner_id: p.owner_id,
        everyone_id: p.everyone_id,
        default_member_role_id: p.default_member_role_id,
        roles: p.roles.into_iter().map(role).collect(),
        members: p.members.into_iter().map(member).collect(),
        channels: p.channels.into_iter().map(channel).collect(),
    }
}

fn text(error: impl ToString) -> String {
    error.to_string()
}

fn evaluator_of(p: Value) -> Result<auth::RoleEvaluator, String> {
    auth::RoleEvaluator::new(policy(decode(p)?)).map_err(text)
}

fn role_out(r: &auth::Role) -> Value {
    let permissions: Vec<&str> = r.permissions.iter().map(auth::Capability::as_str).collect();
    json!({"ID": r.id, "Name": r.name, "Position": r.position, "Color": r.color, "Icon": r.icon,
        "HasIconImage": r.icon_image.is_some(), "IconImage": r.icon_image.as_deref().unwrap_or(""),
        "Hoist": r.hoist, "Mentionable": r.mentionable, "DeletionProtected": r.deletion_protected,
        "Permissions": permissions})
}

fn overrides_out(overrides: &[auth::RoleOverride]) -> Vec<Value> {
    let one = |o: &auth::RoleOverride| {
        json!({"RoleID": o.role_id, "UserID": o.user_id, "Capability": o.capability.as_str(),
            "Effect": o.effect.as_str()})
    };
    overrides.iter().map(one).collect()
}

fn policy_out(p: &auth::RolePolicy) -> Value {
    let member = |m: &auth::RoleMember| json!({"UserID": m.user_id, "RoleIDs": m.role_ids});
    let channel = |c: &auth::ChannelPolicy| {
        json!({"SystemKind": c.system_kind, "ChannelID": c.channel_id, "ParentID": c.parent_id,
            "Synced": c.synced, "Overrides": overrides_out(&c.overrides)})
    };
    json!({"Revision": p.revision, "OwnerID": p.owner_id, "EveryoneID": p.everyone_id,
        "DefaultMemberRoleID": p.default_member_role_id,
        "Roles": p.roles.iter().map(role_out).collect::<Vec<_>>(),
        "Members": p.members.iter().map(member).collect::<Vec<_>>(),
        "Channels": p.channels.iter().map(channel).collect::<Vec<_>>()})
}

fn over(state: i64) -> Result<(), auth::Error> {
    match state {
        1 => Err(auth::Error::Canceled),
        2 => Err(auth::Error::DeadlineExceeded),
        _ => Ok(()),
    }
}

/// A context that is over from the start, or never.
struct Ctx(i64);

fn context(state: i64) -> Ctx {
    Ctx(state)
}

impl auth::Context for Ctx {
    fn check(&self) -> Result<(), auth::Error> {
        over(self.0)
    }
}

/// The context of a caller, which the storage of the script can cancel.
struct Caller<'a>(&'a Cell<i64>);

impl auth::Context for Caller<'_> {
    fn check(&self) -> Result<(), auth::Error> {
        over(self.0.get())
    }
}

/// Port of `Capabilities` (`authorization/adapter.go`).
pub fn capabilities() -> Result<Vec<Value>, String> {
    let info = |i: &auth::CapabilityInfo| {
        let requires: Vec<&str> = i.requires.iter().map(auth::Capability::as_str).collect();
        json!({"Key": i.key.as_str(), "Group": i.group, "English": i.english, "German": i.german,
            "Channel": i.channel, "Requires": requires})
    };
    Ok(auth::capabilities().iter().map(info).collect())
}

/// Port of `StarterRoles`.
pub fn starter_roles() -> Result<Vec<Value>, String> {
    Ok(auth::starter_roles().iter().map(role_out).collect())
}

/// Port of `MaxRoleIconBytes`.
pub fn max_role_icon_bytes() -> Result<i64, String> {
    Ok(auth::MAX_ROLE_ICON_BYTES as i64)
}

/// Port of `MaxRoleIconDimension`.
pub fn max_role_icon_dimension() -> Result<i64, String> {
    Ok(auth::MAX_ROLE_ICON_DIMENSION)
}

/// Port of `MaxRoleIconImagesEncoded`.
pub fn max_role_icon_images_encoded() -> Result<i64, String> {
    Ok(auth::MAX_ROLE_ICON_IMAGES_ENCODED as i64)
}

/// Port of `RoleIconImage`: Go's helper for a `*string`, which is
/// `Option::unwrap_or_default` in Rust.
pub fn role_icon_image(has: bool, value: String) -> Result<String, String> {
    Ok(if has { value } else { String::new() })
}

/// Port of `ErrAuthorizationUnavailable`.
pub fn err_authorization_unavailable() -> Result<(), String> {
    Err(text(auth::Error::Unavailable(None)))
}

/// Port of `ErrAuthorizationBusy`.
pub fn err_authorization_busy() -> Result<(), String> {
    Err(text(auth::Error::Busy))
}

/// Port of `ErrLifecycleUnchanged`.
pub fn err_lifecycle_unchanged() -> Result<(), String> {
    Err(text(auth::Error::LifecycleUnchanged))
}

/// Port of `ErrEnforcementPending`.
pub fn err_enforcement_pending() -> Result<(), String> {
    Err(text(auth::Error::EnforcementPending {
        committed: Box::default(),
        cause: None,
    }))
}

/// Port of `ErrRoleForbidden`.
pub fn err_role_forbidden() -> Result<(), String> {
    Err(text(auth::Error::RoleForbidden))
}

/// Port of `ErrRoleConflict`.
pub fn err_role_conflict() -> Result<(), String> {
    Err(text(auth::Error::RoleConflict))
}

/// Port of `ErrRoleInvalid`.
pub fn err_role_invalid() -> Result<(), String> {
    Err(text(auth::Error::RoleInvalid(None)))
}

/// Port of `ErrRolesNotConfigured`.
pub fn err_roles_not_configured() -> Result<(), String> {
    Err(text(auth::Error::RolesNotConfigured))
}

/// Port of `ErrRolesInactive`.
pub fn err_roles_inactive() -> Result<(), String> {
    Err(text(auth::Error::RolesInactive))
}

/// Port of `ErrIncompatibleAdministration`.
pub fn err_incompatible_administration() -> Result<(), String> {
    Err(text(auth::Error::IncompatibleAdministration))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Query {
    actor: i64,
    target: i64,
    channel: i64,
    role: i64,
    capability: String,
}

fn decision_out(d: &auth::RoleDecision) -> Value {
    let requirement = d.requirement.as_ref().map_or("", auth::Capability::as_str);
    json!({"Allowed": d.allowed, "Reason": d.reason.as_str(), "RoleIDs": d.role_ids,
        "ChannelID": d.channel_id, "Requirement": requirement, "Revision": d.revision})
}

/// Port of `Evaluate`.
pub fn evaluate(
    p: Value,
    user_ids: Option<Vec<i64>>,
    channel_ids: Option<Vec<i64>>,
    capabilities: Option<Vec<String>>,
) -> Result<Vec<Value>, String> {
    let e = evaluator_of(p)?;
    let (channel_ids, capabilities) = (
        channel_ids.unwrap_or_default(),
        capabilities.unwrap_or_default(),
    );
    let mut result = Vec::new();
    for user_id in user_ids.unwrap_or_default() {
        for &channel_id in &channel_ids {
            for capability in &capabilities {
                result.push(decision_out(&e.evaluate(
                    user_id,
                    channel_id,
                    &capability.clone().into(),
                )));
            }
        }
    }
    Ok(result)
}

/// Port of `Evaluator`.
pub fn evaluator(p: Value, queries: Option<Vec<Value>>) -> Result<Vec<Value>, String> {
    let e = evaluator_of(p)?;
    let mut result = Vec::new();
    for q in queries.unwrap_or_default() {
        let q: Query = decode(q)?;
        let d = e.evaluate(q.actor, q.channel, &q.capability.into());
        let appearance = |a: auth::RoleAppearance| {
            json!({"ID": a.id, "Name": a.name, "Position": a.position, "Color": a.color,
                "Icon": a.icon, "Hoist": a.hoist})
        };
        result.push(json!({
            "Decision": decision_out(&d),
            "HighestRole": e.highest_role(q.actor),
            "EffectiveOverrides": overrides_out(e.effective_overrides(q.channel)),
            "CanManageMember": e.can_manage_member(q.actor, q.target),
            "CanMoveMember": e.can_move_member(q.actor, q.target),
            "CanManageRole": e.can_manage_role(q.actor, q.role),
            "CanManageChannelRole": e.can_manage_channel_role(q.actor, q.channel, q.role),
            "MemberAppearance": e.member_appearance(q.actor).into_iter().map(appearance).collect::<Vec<_>>(),
            "RoleImage": e.role_image(q.role),
        }));
    }
    Ok(result)
}

/// Port of `EvaluatorPolicy`.
pub fn evaluator_policy(p: Value) -> Result<Value, String> {
    Ok(policy_out(evaluator_of(p)?.policy()))
}

/// Port of `BoundedPolicy`.
pub fn bounded_policy(p: Value, ctx: i64, limit: i64) -> Result<Value, String> {
    let bounded = evaluator_of(p)?
        .bounded_policy(&context(ctx), limit)
        .map_err(text)?;
    Ok(policy_out(&bounded))
}

/// Port of `ImpactDescendants`.
pub fn impact_descendants(
    p: Value,
    ctx: i64,
    actor_id: i64,
    source_id: i64,
) -> Result<Vec<i64>, String> {
    evaluator_of(p)?
        .impact_descendants(&context(ctx), actor_id, source_id)
        .map_err(text)
}

/// Port of `RevokedReadScopes`.
pub fn revoked_read_scopes(before: Value, after: Value) -> Result<Vec<i64>, String> {
    let before = evaluator_of(before)?;
    Ok(auth::revoked_read_scopes(&before, &evaluator_of(after)?))
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct RoleChange {
    kind: String,
    expected_revision: i64,
    role: Role,
    #[serde(rename = "RoleID")]
    role_id: i64,
    #[serde(rename = "RoleIDs")]
    role_ids: Vec<i64>,
    #[serde(rename = "UserID")]
    user_id: i64,
    #[serde(rename = "MemberUniqueID")]
    member_unique_id: String,
    channel: Channel,
    keep_deletion_protection: bool,
}

fn role_change(c: RoleChange) -> auth::RoleChange {
    auth::RoleChange {
        kind: c.kind.into(),
        expected_revision: c.expected_revision,
        role: role(c.role),
        role_id: c.role_id,
        role_ids: c.role_ids,
        user_id: c.user_id,
        member_unique_id: c.member_unique_id,
        channel: channel(c.channel),
        keep_deletion_protection: c.keep_deletion_protection,
    }
}

/// Port of `ApplyRoleChange`.
pub fn apply_role_change(p: Value, actor_id: i64, change: Value) -> Result<Value, String> {
    let next = auth::apply_role_change(&policy(decode(p)?), actor_id, role_change(decode(change)?));
    Ok(policy_out(&next.map_err(text)?))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct TreeChange {
    kind: String,
    expected_revision: i64,
    #[serde(rename = "ChannelID")]
    channel_id: i64,
    #[serde(rename = "ParentID")]
    parent_id: i64,
    temporary: bool,
    access: Channel,
    sync_to_parent: bool,
    has_order_index: bool,
    order_index: i32,
}

fn tree_change(c: TreeChange) -> auth::ChannelTreeChange {
    auth::ChannelTreeChange {
        kind: c.kind.into(),
        expected_revision: c.expected_revision,
        channel_id: c.channel_id,
        parent_id: c.parent_id,
        temporary: c.temporary,
        access: channel(c.access),
        sync_to_parent: c.sync_to_parent,
        order_index: c.has_order_index.then_some(c.order_index),
    }
}

/// Port of `ApplyChannelTreeChange`.
pub fn apply_channel_tree_change(p: Value, actor_id: i64, change: Value) -> Result<Value, String> {
    let change = tree_change(decode(change)?);
    let next = auth::apply_channel_tree_change(&policy(decode(p)?), actor_id, &change);
    Ok(policy_out(&next.map_err(text)?))
}

fn impact_out(impact: auth::ChannelAccessImpact) -> Value {
    let changes = |changes: &[auth::AccessImpactChange]| -> Vec<Value> {
        let one = |c: &auth::AccessImpactChange| json!({"Capability": c.capability.as_str(), "Before": c.before, "After": c.after});
        changes.iter().map(one).collect()
    };
    let member = |m: &auth::MemberAccessImpact| json!({"UserID": m.user_id, "Changes": changes(&m.changes), "Permissions": changes(&m.permissions)});
    let role = |r: &auth::RoleAccessImpact| json!({"RoleID": r.role_id, "Name": r.name, "Changes": changes(&r.changes)});
    json!({"Revision": impact.revision, "ChannelID": impact.channel_id,
        "Members": impact.members.iter().map(member).collect::<Vec<_>>(),
        "Roles": impact.roles.iter().map(role).collect::<Vec<_>>()})
}

/// Port of `PreviewChannelAccessInScope`.
pub fn preview_channel_access_in_scope(
    ctx: i64,
    p: Value,
    actor_id: i64,
    change: Value,
    scope_id: i64,
    user_ids: Option<Vec<i64>>,
) -> Result<Value, String> {
    let (p, change) = (policy(decode(p)?), role_change(decode(change)?));
    let users = user_ids.unwrap_or_default();
    let impact = auth::preview_channel_access_in_scope(
        &context(ctx),
        &p,
        actor_id,
        change,
        scope_id,
        &users,
    );
    Ok(impact_out(impact.map_err(text)?))
}

/// Port of `PreviewChannelTreeInScope`.
pub fn preview_channel_tree_in_scope(
    ctx: i64,
    p: Value,
    actor_id: i64,
    change: Value,
    preview_scope_id: i64,
    user_ids: Option<Vec<i64>>,
) -> Result<Value, String> {
    let (p, change) = (policy(decode(p)?), tree_change(decode(change)?));
    let users = user_ids.unwrap_or_default();
    let impact = auth::preview_channel_tree_in_scope(
        &context(ctx),
        &p,
        actor_id,
        change,
        preview_scope_id,
        &users,
    );
    Ok(impact_out(impact.map_err(text)?))
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Failure {
    kind: i64,
    text: String,
}

impl Failure {
    fn error(&self) -> Result<(), auth::Error> {
        Err(match self.kind {
            0 => return Ok(()),
            2 => auth::Error::LifecycleUnchanged,
            3 => auth::Error::RoleForbidden,
            4 => auth::Error::RoleInvalid(None),
            5 => auth::Error::RoleConflict,
            6 => auth::Error::Unavailable(None),
            _ => auth::Error::Other(self.text.clone()),
        })
    }
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Step {
    op: i64,
    ctx: i64,
    #[serde(rename = "ActorID")]
    actor_id: i64,
    #[serde(rename = "ChannelID")]
    channel_id: i64,
    capability: String,
    effect: Failure,
    nested: bool,
    change: RoleChange,
    cancel_in_commit: bool,
    has_validate: bool,
    validate: Failure,
    expected_revision: i64,
    commit: Failure,
    has_policy: bool,
    policy: Policy,
    storage: Failure,
    reconcile: Failure,
    #[serde(rename = "AdmittedUserID")]
    admitted_user_id: i64,
    has_no_live_session: bool,
    no_live_session: bool,
}

/// The storage of the script and what the callbacks of the running step saw.
#[derive(Default)]
struct Scene<'a> {
    cancel: Option<&'a Cell<i64>>,
    stored: auth::RolePolicy,
    failure: Failure,
    reconcile: Failure,
    seen: Vec<i64>,
    reconciled: Vec<i64>,
    asked: Vec<i64>,
}

struct Storage<'a, 'b>(&'a RefCell<Scene<'b>>);

impl Scene<'_> {
    fn fails(&self) -> Result<(), auth::Error> {
        if self.failure.kind == 7 {
            Ok(())
        } else {
            self.failure.error()
        }
    }
}

impl auth::PolicyBackend for Storage<'_, '_> {
    fn role_policy(&self, _: &dyn auth::Context) -> Result<auth::RolePolicy, auth::Error> {
        let scene = self.0.borrow();
        scene.fails().map(|()| scene.stored.clone())
    }

    fn change_role_policy(
        &self,
        ctx: &dyn auth::Context,
        actor_id: i64,
        change: &auth::RoleChange,
    ) -> Result<auth::RolePolicy, auth::Error> {
        let mut scene = self.0.borrow_mut();
        if let Some(caller) = scene.cancel.take() {
            caller.set(1);
        }
        ctx.check()?;
        scene.fails()?;
        let next = auth::apply_role_change(&scene.stored, actor_id, change.clone())?;
        scene.failure.error()?;
        scene.stored = next;
        Ok(scene.stored.clone())
    }
}

/// Port of `Authority`.
pub fn authority(first: Value, steps: Option<Vec<Value>>) -> Result<Vec<Value>, String> {
    let caller = Cell::new(0);
    let scene = RefCell::new(Scene {
        stored: policy(decode(first)?),
        ..Scene::default()
    });
    let reconcile =
        |ctx: &dyn auth::Context, before: &auth::RoleEvaluator, after: &auth::RoleEvaluator| {
            let mut scene = scene.borrow_mut();
            scene
                .reconciled
                .extend([before.policy().revision, after.policy().revision]);
            ctx.check()?;
            scene.reconcile.error()
        };
    let a = auth::Authority::new(&context(0), Storage(&scene), reconcile).map_err(text)?;
    let mut result = Vec::new();
    for step in steps.unwrap_or_default() {
        let step: Step = decode(step)?;
        caller.set(step.ctx);
        let ctx = Caller(&caller);
        {
            let mut scene = scene.borrow_mut();
            scene.reconcile = step.reconcile.clone();
            scene.cancel = step.cancel_in_commit.then_some(&caller);
        }
        let effect = |e: &auth::RoleEvaluator| {
            scene.borrow_mut().seen.push(e.policy().revision);
            step.effect.error()
        };
        let validate = |_: &dyn auth::Context| step.validate.error();
        let validate: auth::Validate<'_> = if step.has_validate {
            Some(&validate)
        } else {
            None
        };
        let commit = |_: &dyn auth::Context| {
            let committed = step.has_policy.then(|| policy(step.policy.clone()));
            if let Some(committed) = &committed {
                scene.borrow_mut().stored = committed.clone();
            }
            match step.commit.error() {
                Ok(()) => Ok(committed.unwrap_or_default()),
                Err(error) => Err(auth::CommitError {
                    error,
                    committed: committed.map(Box::new),
                }),
            }
        };
        let no_live_session = |user_id: i64| {
            scene.borrow_mut().asked.push(user_id);
            step.no_live_session
        };
        let mut nested = String::new();
        let done = |outcome: Result<(), auth::Error>| outcome.map(|()| None);
        let change = role_change(step.change.clone());
        let outcome = match step.op {
            0 => {
                let mut scene = scene.borrow_mut();
                scene.failure = step.storage.clone();
                if step.has_policy {
                    scene.stored = policy(step.policy.clone());
                }
                Ok(None)
            }
            1 => done(a.with_access(
                &ctx,
                step.actor_id,
                step.channel_id,
                &step.capability.clone().into(),
                effect,
            )),
            2 => done(a.with_policy(&ctx, effect)),
            3 => done(a.try_with_policy(effect)),
            4 => done(a.with_exclusive_policy(&ctx, |e| {
                if step.nested {
                    nested = a
                        .try_with_policy(effect)
                        .err()
                        .map(text)
                        .unwrap_or_default();
                }
                effect(e)
            })),
            5 => a.role_policy(&ctx).map(Some),
            6 => a.change_role_policy(&ctx, step.actor_id, &change).map(Some),
            7 => a
                .change_role_policy_validated(&ctx, step.actor_id, &change, validate)
                .map(Some),
            8 => a
                .change_lifecycle_policy(&ctx, step.expected_revision, commit)
                .map(Some),
            9 => a
                .change_lifecycle_policy_validated(&ctx, step.expected_revision, validate, commit)
                .map(Some),
            10 => done(a.reload(&ctx)),
            11 => {
                let asks: Option<&dyn Fn(i64) -> bool> = if step.has_no_live_session {
                    Some(&no_live_session)
                } else {
                    None
                };
                done(a.refresh_if_changed(&ctx, step.admitted_user_id, asks))
            }
            _ => Ok(None),
        };
        let (error, unavailable) = match &outcome {
            Err(error) => (text(error), error.is_unavailable()),
            Ok(_) => (String::new(), false),
        };
        let answered = match outcome {
            Ok(answered) => answered.unwrap_or_default(),
            Err(auth::Error::EnforcementPending { committed, .. }) => *committed,
            Err(_) => auth::RolePolicy::default(),
        };
        let mut scene = scene.borrow_mut();
        result.push(json!({"Error": error, "Unavailable": unavailable, "Policy": policy_out(&answered),
            "Seen": std::mem::take(&mut scene.seen), "Reconciled": std::mem::take(&mut scene.reconciled),
            "Asked": std::mem::take(&mut scene.asked), "Nested": nested, "Stored": scene.stored.revision}));
    }
    Ok(result)
}
