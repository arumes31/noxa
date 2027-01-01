//! Channel access editor: loads the rules of a channel, changes a draft, shows
//! what the draft does and saves exactly the draft that was shown.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use noxa_authorization::{
    AccessImpactChange, Capability, ChannelAccessImpact, ChannelPolicy, MemberIdentity, MemberPage,
    MemberQuery, OverrideEffect, Reason, Role, RoleChange, RoleChangeKind, RoleOverride,
};
use noxa_client::app::App;
use noxa_netproto::{
    AccessCheck, AccessCheckResult, ChannelAccessPreview, RoleChangeResult, RoleState,
};
use noxa_ui::{
    AccessAction, AccessCell, AccessChoice, AccessEffect, AccessImpact, AccessPreset,
    AccessQuestion, AccessRole, AccessRow, AccessRule, AccessSubject, ChannelAccessState,
    DialogState, ToastTone, sanitize_display_text,
};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::shorten_uid;

/// The rows of the table with the rights each one switches.
const ROWS: [(&str, &[Capability]); 6] = [
    ("Voice", &[Capability::CONNECT, Capability::SPEAK]),
    ("Camera", &[Capability::SHARE_CAMERA]),
    ("Screen sharing", &[Capability::SHARE_SCREEN]),
    ("Messages", &[Capability::SEND_MESSAGES]),
    ("Files", &[Capability::UPLOAD_FILES]),
    ("Invites", &[Capability::INVITE_OTHERS]),
];

/// Shown until the answer of a request arrives.
const WAITING: &str = "Asking the server…";

/// Members the server reviews in one request.
const MAX_REVIEWED: usize = 100;

/// An answer for the access editor.
#[derive(Debug, Clone)]
pub enum ChannelAccessOutcome {
    Loaded(Result<Box<RoleState>, String>),
    Members(Result<MemberPage, String>),
    Reviewed(Result<ChannelAccessImpact, String>),
    /// The answer for this right.
    Checked(String, Result<AccessCheckResult, String>),
    /// The members that have rules here.
    Known(Result<Vec<MemberIdentity>, String>),
    Saved(Result<RoleChangeResult, String>),
}

/// Parts of the editor that the view does not need.
#[derive(Default)]
pub(super) struct ChannelAccessContext {
    /// Grows with every change and request; answers to older ones are dropped.
    serial: u64,
    snapshot: Option<Box<RoleState>>,
    saved: ChannelPolicy,
    draft: ChannelPolicy,
    /// `serial` when the rules were loaded.
    loaded: u64,
    /// The members seen since then.
    members: BTreeMap<i64, MemberIdentity>,
    /// `members` has everybody with rules here, except those who are gone.
    members_known: bool,
    /// The members the shown search found.
    found: Vec<i64>,
    after_save: bool,
    /// Members with changed rules that the review could not show.
    unchecked: usize,
}

fn effect_of(effect: AccessEffect) -> Option<OverrideEffect> {
    match effect {
        AccessEffect::Inherit => None,
        AccessEffect::Allow => Some(OverrideEffect::ALLOW),
        AccessEffect::Deny => Some(OverrideEffect::DENY),
    }
}

fn shown_effect(rule: Option<&RoleOverride>) -> AccessEffect {
    match rule {
        Some(rule) if rule.effect == OverrideEffect::ALLOW => AccessEffect::Allow,
        Some(_) => AccessEffect::Deny,
        None => AccessEffect::Inherit,
    }
}

fn same_rule(rule: &RoleOverride, subject: AccessSubject, capability: &Capability) -> bool {
    let (role_id, user_id) = match subject {
        AccessSubject::Role(id) => (id, 0),
        AccessSubject::Member(id) => (0, id),
    };
    rule.role_id == role_id && rule.user_id == user_id && rule.capability == *capability
}

fn set_rule(
    rules: &mut Vec<RoleOverride>,
    subject: AccessSubject,
    capability: &Capability,
    effect: AccessEffect,
) {
    rules.retain(|rule| !same_rule(rule, subject, capability));
    let Some(effect) = effect_of(effect) else {
        return;
    };
    let (role_id, user_id) = match subject {
        AccessSubject::Role(id) => (id, 0),
        AccessSubject::Member(id) => (0, id),
    };
    rules.push(RoleOverride {
        role_id,
        user_id,
        capability: capability.clone(),
        effect,
    });
}

fn with_preset(rules: &[RoleOverride], everyone: i64, preset: AccessPreset) -> Vec<RoleOverride> {
    use AccessEffect::{Allow, Deny};
    let changes: &[(Capability, AccessEffect)] = match preset {
        AccessPreset::Public => &[
            (Capability::VIEW_CHANNEL, Allow),
            (Capability::READ_HISTORY, Allow),
            (Capability::SEND_MESSAGES, Allow),
            (Capability::CONNECT, Allow),
            (Capability::SPEAK, Allow),
        ],
        AccessPreset::Private => &[(Capability::VIEW_CHANNEL, Deny)],
        AccessPreset::ReadOnly => &[
            (Capability::VIEW_CHANNEL, Allow),
            (Capability::READ_HISTORY, Allow),
            (Capability::SEND_MESSAGES, Deny),
        ],
        AccessPreset::ListenOnly => &[
            (Capability::VIEW_CHANNEL, Allow),
            (Capability::CONNECT, Allow),
            (Capability::SPEAK, Deny),
            (Capability::SHARE_CAMERA, Deny),
            (Capability::SHARE_SCREEN, Deny),
        ],
    };
    let mut rules = rules.to_vec();
    for (capability, effect) in changes {
        set_rule(
            &mut rules,
            AccessSubject::Role(everyone),
            capability,
            *effect,
        );
    }
    rules
}

/// The rules that differ, with their effect before and after.
fn rule_changes(
    before: &[RoleOverride],
    after: &[RoleOverride],
) -> Vec<(RoleOverride, AccessEffect, AccessEffect)> {
    let key = |rule: &RoleOverride| {
        (
            rule.role_id,
            rule.user_id,
            rule.capability.as_str().to_owned(),
        )
    };
    let old: BTreeMap<_, _> = before.iter().map(|rule| (key(rule), rule)).collect();
    let new: BTreeMap<_, _> = after.iter().map(|rule| (key(rule), rule)).collect();
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let (was, is) = (old.get(key).copied(), new.get(key).copied());
            let (from, to) = (shown_effect(was), shown_effect(is));
            (from != to).then(|| (is.or(was).unwrap().clone(), from, to))
        })
        .collect()
}

/// `capabilities` with everything they need.
fn with_required(state: &RoleState, capabilities: &[Capability]) -> Vec<Capability> {
    let mut all = capabilities.to_vec();
    let mut next = 0;
    while next < all.len() {
        let info = state.capabilities.iter().find(|c| c.key == all[next]);
        for required in info.map(|c| c.requires.as_slice()).unwrap_or_default() {
            if !all.contains(required) {
                all.push(required.clone());
            }
        }
        next += 1;
    }
    all
}

/// Whether somebody with only `role` has the right in this channel. The server
/// decides; this only draws the switches before the review.
fn role_allows(
    state: &RoleState,
    rules: &[RoleOverride],
    role: &Role,
    capability: &Capability,
) -> bool {
    if role.permissions.contains(&Capability::ADMINISTRATOR) {
        return true;
    }
    let everyone = state.policy.everyone_id;
    let granted = |capability: &Capability| {
        let mut allowed =
            state.policy.roles.iter().any(|r| {
                (r.id == everyone || r.id == role.id) && r.permissions.contains(capability)
            });
        for id in [everyone, role.id] {
            let rule = rules
                .iter()
                .find(|rule| same_rule(rule, AccessSubject::Role(id), capability));
            if let Some(rule) = rule {
                allowed = rule.effect == OverrideEffect::ALLOW;
            }
        }
        allowed
    };
    with_required(state, std::slice::from_ref(capability))
        .iter()
        .all(granted)
}

impl ChannelAccessContext {
    /// The rules in force for the draft: its own or those of the parent.
    fn rules(&self) -> &[RoleOverride] {
        self.rules_of(&self.draft)
    }

    fn rules_of<'a>(&'a self, policy: &'a ChannelPolicy) -> &'a [RoleOverride] {
        let Some(state) = self.snapshot.as_deref().filter(|_| policy.synced) else {
            return &policy.overrides;
        };
        if self.saved.synced {
            &state.effective_overrides
        } else {
            &state.parent_overrides
        }
    }

    /// The members whose own rules the draft changes.
    fn changed_members(&self) -> BTreeSet<i64> {
        rule_changes(self.rules_of(&self.saved), self.rules())
            .iter()
            .map(|(rule, ..)| rule.user_id)
            .filter(|id| *id > 0)
            .collect()
    }

    /// Asks before the rules of the parent replace the own ones.
    fn sync_question(&self, state: &RoleState) -> AccessQuestion {
        let changes = rule_changes(&self.draft.overrides, &state.parent_overrides);
        let lines = changes.iter().map(|(rule, from, to)| {
            format!(
                "{} · {}: {} → {}",
                self.subject_name(rule),
                self.capability_label(&rule.capability),
                from.label(),
                to.label()
            )
        });
        AccessQuestion::Sync(lines.collect())
    }

    fn change(&self) -> Option<RoleChange> {
        Some(RoleChange {
            kind: RoleChangeKind::CHANNEL_ACCESS_SET,
            expected_revision: self.snapshot.as_ref()?.policy.revision,
            channel: self.draft.clone(),
            ..Default::default()
        })
    }

    /// The name of a member, with number and ID if another one looks the same.
    fn member_name(&self, id: i64) -> String {
        let name_of = |member: &MemberIdentity| {
            let name = if member.nickname.is_empty() {
                &member.unique_id
            } else {
                &member.nickname
            };
            sanitize_display_text(name).trim().to_owned()
        };
        let Some(member) = self.members.get(&id) else {
            return format!("Member #{id}");
        };
        let name = name_of(member);
        let same = |other: &str| other.to_lowercase() == name.to_lowercase();
        let others = self.members.values().filter(|m| m.user_id != id);
        let mut roles = self.snapshot.iter().flat_map(|s| &s.policy.roles);
        // A name with '#' could imitate what is added here.
        if name.contains('#')
            || others.map(name_of).any(|other| same(&other))
            || roles.any(|role| same(role.name.trim()))
        {
            format!("{name} (#{id} · {})", shorten_uid(&member.unique_id))
        } else {
            name
        }
    }

    fn subject_name(&self, rule: &RoleOverride) -> String {
        let mut roles = self.snapshot.iter().flat_map(|s| &s.policy.roles);
        let role = roles.find(|role| role.id == rule.role_id);
        role.map_or_else(|| self.member_name(rule.user_id), |role| role.name.clone())
    }

    /// `None` until the server has said it.
    fn may_manage(&self, id: i64) -> Option<bool> {
        self.members.get(&id).map(|member| member.manageable)
    }

    fn capability_label(&self, key: &Capability) -> String {
        let known = self.snapshot.as_deref().and_then(|state| {
            let info = state.capabilities.iter().find(|c| c.key == *key)?;
            Some(info.en.clone())
        });
        known.unwrap_or_else(|| key.as_str().to_owned())
    }

    fn impact_lines(&self, changes: &[AccessImpactChange]) -> Vec<String> {
        let word = |allowed| if allowed { "allowed" } else { "denied" };
        changes
            .iter()
            .filter(|change| change.before != change.after)
            .map(|change| {
                format!(
                    "{}: {} → {}",
                    self.capability_label(&change.capability),
                    word(change.before),
                    word(change.after)
                )
            })
            .collect()
    }

    /// Draws the rows of the editor from the draft.
    fn show(&self, view: &mut ChannelAccessState) {
        let Some(state) = self.snapshot.as_deref() else {
            return;
        };
        let policy = &state.policy;
        let everyone = policy.everyone_id;
        let rules = self.rules();
        let grantable = |c: &Capability| state.grantable_capabilities.contains(c);
        let manageable = |id: i64| id == everyone || state.manageable_role_ids.contains(&id);

        view.synced = self.draft.synced;
        view.can_sync =
            self.draft.synced || (self.draft.parent_id > 0 && state.parent_access_available);
        view.dirty = self.draft != self.saved;
        view.can_reset = self.members_known && !self.draft.synced;

        let mut roles: Vec<&Role> = policy.roles.iter().collect();
        roles.sort_by_key(|role| {
            let rank = if role.id == policy.default_member_role_id {
                0
            } else {
                1 + i64::from(role.id != everyone)
            };
            (rank, role.position)
        });
        view.roles = roles
            .iter()
            .map(|role| AccessRole {
                id: role.id,
                name: role.name.clone(),
                hint: if role.id == everyone {
                    "Guests and everyone".to_owned()
                } else if role.id == policy.default_member_role_id {
                    "Default member role".to_owned()
                } else {
                    String::new()
                },
            })
            .collect();
        view.rows = ROWS
            .iter()
            .map(|(label, capabilities)| {
                let known = capabilities
                    .iter()
                    .all(|c| state.capabilities.iter().any(|i| i.key == *c && i.channel));
                let may_change = known && with_required(state, capabilities).iter().all(grantable);
                AccessRow {
                    label: (*label).to_owned(),
                    cells: roles
                        .iter()
                        .map(|role| AccessCell {
                            allowed: known
                                && capabilities
                                    .iter()
                                    .all(|c| role_allows(state, rules, role, c)),
                            custom: capabilities.iter().any(|c| {
                                let subject = AccessSubject::Role(role.id);
                                rules.iter().any(|rule| same_rule(rule, subject, c))
                            }),
                            enabled: may_change && !self.draft.synced && manageable(role.id),
                        })
                        .collect(),
                }
            })
            .collect();

        view.presets = AccessPreset::ALL
            .into_iter()
            .map(|preset| {
                let own = &self.draft.overrides;
                let changes = rule_changes(own, &with_preset(own, everyone, preset));
                AccessChoice {
                    value: preset,
                    label: preset.label().to_owned(),
                    enabled: !self.draft.synced
                        && changes.iter().all(|(rule, ..)| grantable(&rule.capability)),
                }
            })
            .collect();

        let subject = *view.subject.get_or_insert(AccessSubject::Role(everyone));
        let mut subjects: Vec<_> = policy
            .roles
            .iter()
            .map(|role| AccessChoice {
                value: AccessSubject::Role(role.id),
                label: role.name.clone(),
                enabled: manageable(role.id),
            })
            .collect();
        let mut members: BTreeSet<i64> = rules.iter().map(|rule| rule.user_id).collect();
        if let AccessSubject::Member(id) = subject {
            members.insert(id);
        }
        members.remove(&0);
        subjects.extend(members.into_iter().map(|id| AccessChoice {
            value: AccessSubject::Member(id),
            label: self.member_name(id),
            enabled: true,
        }));
        view.subjects = subjects;
        for member in &mut view.found {
            member.label = self.member_name(member.value);
        }
        let subject_manageable = match subject {
            AccessSubject::Role(id) => manageable(id),
            AccessSubject::Member(id) => self.may_manage(id) == Some(true),
        };
        view.subject_note = match subject {
            AccessSubject::Member(id) if self.may_manage(id) == Some(false) => {
                Some("You may not change the rules of this member.".to_owned())
            }
            _ => None,
        };
        let in_channel = || state.capabilities.iter().filter(|c| c.channel);
        view.rules = in_channel()
            .map(|info| AccessRule {
                capability: info.key.as_str().to_owned(),
                label: info.en.clone(),
                effect: shown_effect(
                    rules
                        .iter()
                        .find(|rule| same_rule(rule, subject, &info.key)),
                ),
                enabled: !self.draft.synced && subject_manageable && grantable(&info.key),
            })
            .collect();
        view.check_capabilities = in_channel()
            .map(|info| AccessChoice {
                value: info.key.as_str().to_owned(),
                label: info.en.clone(),
                enabled: true,
            })
            .collect();
        if view.check_capability.is_empty() {
            view.check_capability = Capability::VIEW_CHANNEL.as_str().to_owned();
        }
    }
}

/// Why the server allows or denies something.
fn reason_text(reason: Reason) -> &'static str {
    match reason {
        Reason::NotGranted => "no role grants it",
        Reason::InvalidContext | Reason::InvalidScope => "it does not apply to this channel",
        Reason::UnknownChannel => "the channel does not exist any more",
        Reason::HomeChannel => "fixed for the home channel",
        Reason::Owner => "server owner",
        Reason::Administrator => "administrator",
        Reason::RoleGrant => "granted by a role",
        Reason::EveryoneOverride => "rule of this channel for everyone",
        Reason::RoleOverride => "rule of this channel for a role",
        Reason::MemberOverride => "rule of this channel for this member",
        Reason::Requires => "another right is missing",
    }
}

impl ClientUiBridge {
    fn access_is_open(&self) -> bool {
        self.ui_state.dialog == DialogState::ChannelAccess
    }

    pub(super) fn action_open_channel_access(&mut self, channel_id: i64) {
        let Some(server) = self.ui_state.active_server().filter(|s| s.connected) else {
            self.push_toast(
                "Channel access",
                "Not connected to a server.",
                ToastTone::Error,
            );
            return;
        };
        let channel = server.channels.iter().find(|c| c.id == channel_id);
        let view = ChannelAccessState {
            tab_id: server.tab_id.clone(),
            channel_id,
            channel_name: channel.map_or_else(|| format!("#{channel_id}"), |c| c.name.clone()),
            scope: channel_id,
            ..Default::default()
        };
        let serial = self.channel_access.serial;
        self.channel_access = ChannelAccessContext {
            serial,
            ..Default::default()
        };
        self.ui_state.channel_access = view;
        self.ui_state.dialog = DialogState::ChannelAccess;
        self.load_channel_access();
    }

    /// Sends a request for the open editor. Its answer counts only until the
    /// next change or request.
    fn access_request<F>(&mut self, request: impl FnOnce(Arc<App>, String) -> F) -> bool
    where
        F: Future<Output = ChannelAccessOutcome> + Send + 'static,
    {
        self.channel_access.serial += 1;
        self.send_access_request(self.channel_access.serial, request)
    }

    fn send_access_request<F>(
        &mut self,
        serial: u64,
        request: impl FnOnce(Arc<App>, String) -> F,
    ) -> bool
    where
        F: Future<Output = ChannelAccessOutcome> + Send + 'static,
    {
        let answer = request(
            Arc::clone(&self.app),
            self.ui_state.channel_access.tab_id.clone(),
        );
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.spawn_task(async move {
            let outcome = answer.await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ChannelAccess { serial, outcome },
                ))
                .await;
            wake_repaint(&repaint);
        })
    }

    fn load_channel_access(&mut self) {
        let channel_id = self.ui_state.channel_access.channel_id;
        self.ui_state.channel_access.busy = true;
        let started = self.access_request(|app, tab_id| async move {
            let result = app.role_state_for_tab(&tab_id, channel_id).await;
            ChannelAccessOutcome::Loaded(result.map(Box::new))
        });
        self.ui_state.channel_access.busy = started;
    }

    /// The answers to earlier requests no longer count.
    fn stop_waiting(&mut self) {
        let view = &mut self.ui_state.channel_access;
        for note in [
            &mut view.search_note,
            &mut view.impact_note,
            &mut view.check_result,
        ] {
            note.take_if(|text| text == WAITING);
        }
    }

    /// Redraws after a change of the draft. What was reviewed is void now.
    fn access_changed(&mut self) {
        self.stop_waiting();
        self.channel_access.serial += 1;
        let view = &mut self.ui_state.channel_access;
        view.reviewed = false;
        view.impact.clear();
        view.impact_note = None;
        view.notice = None;
        self.channel_access.show(view);
    }

    pub(super) fn action_channel_access(&mut self, action: AccessAction) {
        let view = &mut self.ui_state.channel_access;
        if self.ui_state.dialog != DialogState::ChannelAccess {
            return;
        }
        match &action {
            AccessAction::Answer(_) if view.question.is_some() => {}
            AccessAction::Close | AccessAction::Reload if !view.busy => {}
            _ if view.can_edit() => {}
            _ => return,
        }
        let access = &mut self.channel_access;
        match action {
            AccessAction::Toggle { row, role_id } | AccessAction::ResetCell { row, role_id } => {
                let Some(state) = access.snapshot.as_deref() else {
                    return;
                };
                let column = view.roles.iter().position(|role| role.id == role_id);
                let cell = column.and_then(|c| view.rows.get(row)?.cells.get(c).copied());
                let Some(cell) = cell.filter(|cell| cell.enabled) else {
                    return;
                };
                let own = ROWS[row].1;
                let all = with_required(state, own);
                // Only this right goes; what it needs may serve others.
                let (capabilities, effect) = if matches!(action, AccessAction::ResetCell { .. }) {
                    (own, AccessEffect::Inherit)
                } else if cell.allowed {
                    (own, AccessEffect::Deny)
                } else {
                    (all.as_slice(), AccessEffect::Allow)
                };
                for capability in capabilities {
                    set_rule(
                        &mut access.draft.overrides,
                        AccessSubject::Role(role_id),
                        capability,
                        effect,
                    );
                }
                self.access_changed();
            }
            AccessAction::SetRule { capability, effect } => {
                let rule = view.rules.iter().find(|rule| rule.capability == capability);
                let (Some(subject), Some(true)) = (view.subject, rule.map(|r| r.enabled)) else {
                    return;
                };
                let capability = Capability::from(capability);
                set_rule(&mut access.draft.overrides, subject, &capability, effect);
                self.access_changed();
            }
            AccessAction::Preset(preset) => {
                let allowed = view.presets.iter().any(|p| p.value == preset && p.enabled);
                let Some(state) = access.snapshot.as_deref().filter(|_| allowed) else {
                    return;
                };
                let everyone = state.policy.everyone_id;
                access.draft.overrides = with_preset(&access.draft.overrides, everyone, preset);
                view.subject = Some(AccessSubject::Role(everyone));
                view.check_result = None;
                self.access_changed();
            }
            AccessAction::SelectSubject(subject) => {
                view.subject = Some(subject);
                view.check_result = None;
                access.show(view);
                if let AccessSubject::Member(id) = subject
                    && !access.members.contains_key(&id)
                {
                    self.load_access_members(Some(id));
                }
            }
            AccessAction::SelectScope(scope) => {
                view.scope = scope;
                self.access_changed();
            }
            AccessAction::ToggleSync => {
                if !view.can_sync {
                    return;
                }
                if access.draft.synced {
                    access.draft.overrides = access.rules().to_vec();
                    access.draft.synced = false;
                    self.access_changed();
                    return;
                }
                let Some(state) = access.snapshot.as_deref() else {
                    return;
                };
                view.question = Some(access.sync_question(state));
            }
            AccessAction::Reload if view.dirty => view.question = Some(AccessQuestion::Reload),
            AccessAction::Close if view.dirty => view.question = Some(AccessQuestion::Close),
            AccessAction::Reload => self.load_channel_access(),
            AccessAction::Close => self.close_channel_access(),
            AccessAction::Answer(yes) => match view.question.take() {
                Some(AccessQuestion::Sync(_)) if yes => {
                    access.draft.synced = true;
                    access.draft.overrides.clear();
                    view.kept = None;
                    self.access_changed();
                }
                Some(AccessQuestion::Reload) if yes => self.load_channel_access(),
                Some(AccessQuestion::Close) if yes => self.close_channel_access(),
                Some(AccessQuestion::Save(_)) if yes => self.save_channel_access(),
                _ => {}
            },
            AccessAction::ResetAll => {
                let Some(state) = access.snapshot.as_deref() else {
                    return;
                };
                let everyone = state.policy.everyone_id;
                if !view.can_reset {
                    return;
                }
                if view.can_sync {
                    view.question = Some(access.sync_question(state));
                    return;
                }
                // The server would refuse to remove the rules of others.
                let may_change = |rule: &RoleOverride| {
                    state.grantable_capabilities.contains(&rule.capability)
                        && if rule.user_id > 0 {
                            access.may_manage(rule.user_id) == Some(true)
                        } else {
                            rule.role_id == everyone
                                || state.manageable_role_ids.contains(&rule.role_id)
                        }
                };
                let mut kept = access.draft.overrides.clone();
                kept.retain(|rule| !may_change(rule));
                let names: BTreeSet<_> = kept.iter().map(|r| access.subject_name(r)).collect();
                access.draft.overrides = kept;
                view.kept = (!names.is_empty()).then(|| {
                    let names = Vec::from_iter(names).join(", ");
                    format!("Kept, because you may not change them: {names}.")
                });
                self.access_changed();
            }
            AccessAction::Discard => {
                access.draft = access.saved.clone();
                view.error = None;
                view.kept = None;
                self.access_changed();
            }
            AccessAction::SearchMembers => self.search_access_members(),
            AccessAction::Review => self.review_channel_access(),
            AccessAction::Check => self.check_channel_access(),
            AccessAction::Save if view.can_save() && access.unchecked > 0 => {
                view.question = Some(AccessQuestion::Save(access.unchecked));
            }
            AccessAction::Save => self.save_channel_access(),
        }
    }

    fn close_channel_access(&mut self) {
        self.channel_access.serial += 1;
        self.channel_access.snapshot = None;
        self.ui_state.channel_access = ChannelAccessState::default();
        self.ui_state.dialog = DialogState::None;
    }

    fn access_revision(&self) -> i64 {
        let snapshot = self.channel_access.snapshot.as_ref();
        snapshot.map_or(0, |state| state.policy.revision)
    }

    fn search_access_members(&mut self) {
        self.stop_waiting();
        let query = MemberQuery {
            channel_id: self.ui_state.channel_access.channel_id,
            expected_revision: self.access_revision(),
            search: self.ui_state.channel_access.search.trim().to_owned(),
            after_id: 0,
        };
        self.ui_state.channel_access.search_note = Some(WAITING.to_owned());
        self.access_request(|app, tab_id| async move {
            ChannelAccessOutcome::Members(app.role_members_for_tab(&tab_id, &query).await)
        });
    }

    fn review_channel_access(&mut self) {
        let Some(change) = self.channel_access.change() else {
            return;
        };
        self.access_changed();
        let view = &mut self.ui_state.channel_access;
        view.impact_note = Some(WAITING.to_owned());
        let scope = view.scope;
        // The members with changed rules come first, they must not be missed.
        let changed = self.channel_access.changed_members();
        let found = self.channel_access.found.iter().copied();
        let found: Vec<i64> = found.filter(|id| !changed.contains(id)).collect();
        let mut user_ids: Vec<i64> = changed.into_iter().chain(found).collect();
        user_ids.truncate(MAX_REVIEWED);
        if user_ids.is_empty() {
            // The guest: the server wants at least one.
            user_ids.push(0);
        }
        let query = ChannelAccessPreview {
            scope_channel_id: if scope == view.channel_id { 0 } else { scope },
            change,
            tree: None,
            user_ids,
        };
        self.access_request(|app, tab_id| async move {
            ChannelAccessOutcome::Reviewed(
                app.preview_channel_access_for_tab(&tab_id, &query).await,
            )
        });
    }

    /// Asks who the members with rules and `chosen` are and whether the user may
    /// manage them. Their rules cannot be changed before the answer.
    fn load_access_members(&mut self, chosen: Option<i64>) {
        let access = &self.channel_access;
        let Some(state) = access.snapshot.as_deref() else {
            return;
        };
        let rules = access.draft.overrides.iter();
        let rules = rules.chain(&state.effective_overrides);
        let rules = rules.chain(&state.parent_overrides);
        let ids = rules.map(|rule| rule.user_id).chain(chosen);
        let mut ids: BTreeSet<i64> = ids
            .filter(|id| *id > 0 && !access.members.contains_key(id))
            .collect();
        let channel_id = self.ui_state.channel_access.channel_id;
        let expected_revision = self.access_revision();
        self.send_access_request(self.channel_access.loaded, |app, tab_id| async move {
            let mut known = Vec::new();
            while let Some(first) = ids.pop_first() {
                // The list is sorted by number, so this page begins with `first`.
                let query = MemberQuery {
                    channel_id,
                    expected_revision,
                    search: String::new(),
                    after_id: first - 1,
                };
                let page = match app.role_members_for_tab(&tab_id, &query).await {
                    Ok(page) => page,
                    Err(error) => return ChannelAccessOutcome::Known(Err(error)),
                };
                let wanted = page.entries.into_iter();
                known.extend(wanted.filter(|m| m.user_id == first || ids.remove(&m.user_id)));
                if !page.more {
                    break;
                }
            }
            ChannelAccessOutcome::Known(Ok(known))
        });
    }

    fn check_channel_access(&mut self) {
        self.stop_waiting();
        let revision = self.access_revision();
        let view = &mut self.ui_state.channel_access;
        let query = AccessCheck {
            user_id: match view.subject {
                Some(AccessSubject::Member(id)) => id,
                _ => 0,
            },
            channel_id: view.channel_id,
            capability: Capability::from(view.check_capability.clone()),
            expected_revision: revision,
        };
        view.check_result = Some(WAITING.to_owned());
        let right = view.check_capability.clone();
        self.access_request(|app, tab_id| async move {
            let answer = app.check_access_for_tab(&tab_id, &query).await;
            ChannelAccessOutcome::Checked(right, answer)
        });
    }

    fn save_channel_access(&mut self) {
        let Some(change) = self.channel_access.change() else {
            return;
        };
        if !self.ui_state.channel_access.can_save() {
            return;
        }
        self.ui_state.channel_access.error = None;
        self.ui_state.channel_access.busy = true;
        let started = self.access_request(|app, tab_id| async move {
            ChannelAccessOutcome::Saved(app.role_change_for_tab(&tab_id, &change).await)
        });
        self.ui_state.channel_access.busy = started;
    }

    pub(super) fn outcome_channel_access(&mut self, serial: u64, outcome: ChannelAccessOutcome) {
        let current = match &outcome {
            ChannelAccessOutcome::Known(..) => self.channel_access.loaded,
            _ => self.channel_access.serial,
        };
        if serial != current || !self.access_is_open() {
            return;
        }
        let access = &mut self.channel_access;
        let view = &mut self.ui_state.channel_access;
        match outcome {
            ChannelAccessOutcome::Loaded(result) => {
                view.busy = false;
                let after_save = std::mem::take(&mut access.after_save);
                let loaded = result.and_then(|state| {
                    let mut channels = state.policy.channels.iter();
                    let policy = channels.find(|c| c.channel_id == view.channel_id).cloned();
                    let policy = policy.ok_or("You may not manage the access to this channel.")?;
                    Ok((state, policy))
                });
                match loaded {
                    Ok((state, policy)) => {
                        let names = self
                            .ui_state
                            .servers
                            .iter()
                            .find(|s| s.tab_id == view.tab_id);
                        let name_of = |id: i64| {
                            let channel = names?.channels.iter().find(|c| c.id == id)?;
                            Some(channel.name.clone())
                        };
                        view.scopes = std::iter::once(view.channel_id)
                            .chain(state.impact_channel_ids.iter().copied())
                            .map(|id| AccessChoice {
                                value: id,
                                label: name_of(id).unwrap_or_else(|| format!("Channel #{id}")),
                                enabled: true,
                            })
                            .collect();
                        view.scope = view.channel_id;
                        view.loaded = true;
                        view.outdated = false;
                        view.error = None;
                        view.subject = None;
                        view.check_result = None;
                        view.found.clear();
                        view.search_note = None;
                        access.found.clear();
                        view.kept = None;
                        access.members.clear();
                        access.members_known = false;
                        access.loaded = serial;
                        access.saved = policy.clone();
                        access.draft = policy;
                        access.snapshot = Some(state);
                        self.access_changed();
                        self.load_access_members(None);
                        if after_save {
                            self.ui_state.channel_access.notice = Some("Saved.".to_owned());
                        }
                    }
                    Err(error) => {
                        view.outdated = true;
                        view.error = Some(if after_save {
                            format!("Saved, but the new rules could not be loaded: {error}")
                        } else {
                            error
                        });
                    }
                }
            }
            ChannelAccessOutcome::Members(Ok(page)) => {
                access.found = page.entries.iter().map(|m| m.user_id).collect();
                access.found.retain(|id| *id > 0);
                view.found.clear();
                for member in &page.entries {
                    access.members.insert(member.user_id, member.clone());
                    view.found.push(AccessChoice {
                        value: member.user_id,
                        label: String::new(),
                        enabled: member.user_id > 0,
                    });
                }
                view.search_note = Some(match (page.entries.len(), page.more) {
                    (0, _) => "Nobody found.".to_owned(),
                    (n, true) => format!("The first {n} matches. Search for more letters."),
                    (n, false) => format!("{n} found."),
                });
                access.show(view);
            }
            ChannelAccessOutcome::Members(Err(error)) => view.search_note = Some(error),
            ChannelAccessOutcome::Reviewed(Ok(impact)) => {
                let roles = impact.roles.iter().map(|role| AccessImpact {
                    name: role.name.clone(),
                    changes: access.impact_lines(&role.changes),
                });
                let members = impact.members.iter().filter(|m| m.user_id > 0);
                let members = members.map(|member| AccessImpact {
                    name: access.member_name(member.user_id),
                    changes: access.impact_lines(&member.changes),
                });
                view.impact = roles.chain(members).collect();
                let mut missing = access.changed_members();
                missing.retain(|id| !impact.members.iter().any(|m| m.user_id == *id));
                access.unchecked = missing.len();
                let mut found = access.found.clone();
                found.retain(|id| {
                    !missing.contains(id) && !impact.members.iter().any(|m| m.user_id == *id)
                });
                let left_out = [
                    (missing.len(), "with changed rules"),
                    (found.len(), "of the members found"),
                ];
                let left_out = left_out.iter().filter(|(count, _)| *count > 0);
                let left_out: Vec<_> = left_out.map(|(n, who)| format!("{n} more {who}")).collect();
                view.impact_note = (!left_out.is_empty()).then(|| {
                    format!(
                        "The server shows at most {MAX_REVIEWED} members at once. Not listed here: {}.",
                        left_out.join(", ")
                    )
                });
                // An unchanged draft can be looked at, but there is nothing to save.
                view.reviewed = !impact.roles.is_empty();
            }
            ChannelAccessOutcome::Reviewed(Err(error)) => view.impact_note = Some(error),
            ChannelAccessOutcome::Known(Ok(members)) => {
                let members = members.into_iter().map(|m| (m.user_id, m));
                access.members.extend(members);
                access.members_known = true;
                access.show(view);
            }
            ChannelAccessOutcome::Known(Err(error)) => {
                if let Some(AccessSubject::Member(id)) = view.subject
                    && access.may_manage(id).is_none()
                {
                    view.subject_note = Some(error.clone());
                }
                if !access.members_known {
                    view.error = Some(format!(
                        "The members with own rules could not be loaded: {error}. Reload to try again."
                    ));
                }
            }
            // Another person or right was chosen while the server answered.
            ChannelAccessOutcome::Checked(right, _)
                if view.check_result.is_none() || right != view.check_capability => {}
            ChannelAccessOutcome::Checked(_, result) => {
                view.check_result = Some(match result {
                    Ok(answer) => {
                        let decision = &answer.decision;
                        let word = if decision.allowed {
                            "Allowed"
                        } else {
                            "Denied"
                        };
                        let mut text = format!("{word}: {}", reason_text(decision.reason));
                        if let Some(needed) = &decision.requirement {
                            text += &format!(" ({})", access.capability_label(needed));
                        }
                        let roles = access.snapshot.iter().flat_map(|s| &s.policy.roles);
                        let names: Vec<_> = roles
                            .filter(|role| decision.role_ids.contains(&role.id))
                            .map(|role| role.name.as_str())
                            .collect();
                        if !names.is_empty() {
                            text += &format!(" – {}", names.join(", "));
                        }
                        text
                    }
                    Err(error) => error,
                });
            }
            ChannelAccessOutcome::Saved(result) => {
                view.busy = false;
                match result {
                    Ok(saved) if saved.enforcement_pending => {
                        access.saved = access.draft.clone();
                        view.dirty = false;
                        view.outdated = true;
                        view.error = Some(
                            "Saved, but the server has not applied it to everyone yet. Reload to see the rules in force."
                                .to_owned(),
                        );
                    }
                    Ok(_) => {
                        access.after_save = true;
                        access.saved = access.draft.clone();
                        view.dirty = false;
                        self.load_channel_access();
                    }
                    // The draft stays; the review has to be repeated on the new rules.
                    Err(error) => {
                        view.reviewed = false;
                        view.outdated = true;
                        view.error = Some(format!("Not saved: {error}. Reload to continue."));
                    }
                }
            }
        }
    }
}
