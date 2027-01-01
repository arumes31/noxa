//! Creates, deletes, orders and assigns roles.

use std::sync::Arc;

use noxa_authorization::{Capability, MemberPage, MemberQuery, Role, RoleChange, RoleChangeKind};
use noxa_netproto::{RoleChangeResult, RoleState};
use noxa_ui::{
    AdminRoleEntry, AdminTab, DialogState, RoleMemberRow, RoleTemplate, RolesAction, ToastTone,
    sanitize_display_text,
};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

/// Answers to one step in the Roles tab.
#[derive(Debug, Clone)]
pub struct RolesOutcome {
    tab_id: String,
    serial: u64,
    /// Answer to the change and what it was.
    changed: Option<(&'static str, Result<RoleChangeResult, String>)>,
    state: Option<Result<Box<RoleState>, String>>,
    /// The found members; whether they follow the ones shown.
    members: Option<(bool, Result<MemberPage, String>)>,
}

/// Capabilities the server would refuse to add to the role.
fn locked(state: &RoleState, role: &Role) -> Vec<String> {
    let owner = state.actor_id == state.policy.owner_id;
    let may_grant = |key: &Capability| {
        state.grantable_capabilities.contains(key)
            && (*key != Capability::ADMINISTRATOR || (owner && role.id != state.policy.everyone_id))
    };
    let known = state.capabilities.iter().map(|info| &info.key);
    known
        .filter(|key| !may_grant(key) && !role.permissions.contains(key))
        .map(|key| key.as_str().to_owned())
        .collect()
}

/// The parts of a role that are edited as text or a single switch.
pub(super) fn show_details(entry: &mut AdminRoleEntry, role: &Role) {
    entry.name = sanitize_display_text(&role.name);
    entry.color_hex.clone_from(&role.color);
    entry.hoist = role.hoist;
    entry.mentionable = role.mentionable;
}

/// Takes the edited parts over; a name that was only cleaned for display stays.
pub(super) fn edit_details(role: &mut Role, entry: &AdminRoleEntry) {
    if entry.name != sanitize_display_text(&role.name) {
        entry.name.trim().clone_into(&mut role.name);
    }
    entry.color_hex.trim().clone_into(&mut role.color);
    role.hoist = entry.hoist;
    role.mentionable = entry.mentionable;
}

/// Highest role first, with what may be done to each.
pub(super) fn finish_entries(state: &RoleState, entries: &mut [AdminRoleEntry]) {
    let roles = &state.policy.roles;
    let everyone = state.policy.everyone_id;
    let may_move = |id: i64| id != everyone && state.manageable_role_ids.contains(&id);
    let position = |entry: &AdminRoleEntry| {
        let role = roles.iter().find(|r| r.id.to_string() == entry.id);
        role.map_or(0, |r| r.position)
    };
    for entry in entries.iter_mut() {
        let Some(role) = roles.iter().find(|r| r.id.to_string() == entry.id) else {
            continue;
        };
        let next_to = |step: i64| {
            let neighbour = roles.iter().find(|r| r.position == role.position + step);
            may_move(role.id) && neighbour.is_some_and(|r| may_move(r.id))
        };
        show_details(entry, role);
        entry.read_only = !state.manageable_role_ids.contains(&role.id);
        entry.everyone = role.id == everyone;
        entry.protected = role.deletion_protected;
        entry.can_move_up = next_to(1);
        entry.can_move_down = next_to(-1);
        entry.locked = locked(state, role);
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(position(entry)));
}

fn template_rights(template: RoleTemplate) -> Vec<Capability> {
    let mut rights = match template {
        RoleTemplate::Blank => return Vec::new(),
        RoleTemplate::Administrator => return vec![Capability::ADMINISTRATOR],
        RoleTemplate::Member | RoleTemplate::Moderator => vec![
            Capability::VIEW_CHANNEL,
            Capability::READ_HISTORY,
            Capability::SEND_MESSAGES,
            Capability::CONNECT,
            Capability::SPEAK,
        ],
    };
    if template == RoleTemplate::Moderator {
        rights.extend([
            Capability::MANAGE_MESSAGES,
            Capability::MOVE_MEMBERS,
            Capability::MUTE_MEMBERS,
            Capability::DEAFEN_MEMBERS,
            Capability::DISCONNECT_MEMBERS,
            Capability::KICK_MEMBERS,
        ]);
    }
    rights
}

/// The roles lowest first after one was swapped with its neighbour.
fn moved(roles: &[Role], role_id: i64, up: bool) -> Option<Vec<i64>> {
    let mut order: Vec<&Role> = roles.iter().collect();
    order.sort_by_key(|role| role.position);
    let from = order.iter().position(|role| role.id == role_id)?;
    let to = if up { from + 1 } else { from.checked_sub(1)? };
    // The lowest place belongs to @everyone.
    if from == 0 || to == 0 || to >= order.len() {
        return None;
    }
    order.swap(from, to);
    Some(order.iter().map(|role| role.id).collect())
}

impl ClientUiBridge {
    /// Keeps what the Roles tab needs from a loaded state of the shown server.
    pub(super) fn show_roles_panel(&mut self, state: &RoleState) {
        self.role_grants = state.grantable_capabilities.clone();
        let panel = &mut self.ui_state.admin_panel;
        let tools = &mut panel.role_tools;
        tools.saved.clone_from(&panel.roles);
        tools.owner_id = state.policy.owner_id;
        tools.is_owner = state.actor_id > 0 && state.actor_id == state.policy.owner_id;
        tools.question = None;
        for member in tools.members.iter_mut().flatten() {
            let stored = state
                .policy
                .members
                .iter()
                .find(|m| m.user_id == member.user_id);
            if member.user_id > 0 {
                member.role_ids = stored.map(|m| m.role_ids.clone()).unwrap_or_default();
            }
        }
    }

    pub(super) fn action_roles(&mut self, action: RolesAction) {
        if let RolesAction::ShowMember(unique_id) = action {
            self.action_open_admin_panel(AdminTab::Roles);
            self.ui_state.admin_panel.role_tools.member_search = unique_id;
            self.ui_state.admin_panel.role_tools.members = None;
            return;
        }
        let Some(tab_id) = self.roles_tab() else {
            return;
        };
        let panel = &mut self.ui_state.admin_panel;
        if action == RolesAction::Discard {
            panel.roles.clone_from(&panel.role_tools.saved);
            return;
        }
        let saving = self.role_saves.iter().any(|(tab, _)| *tab == tab_id);
        if panel.role_tools.busy || saving {
            return;
        }
        let change = |kind| RoleChange {
            kind,
            ..Default::default()
        };
        let query = |after_id| MemberQuery {
            search: panel.role_tools.member_search.trim().to_owned(),
            after_id,
            ..Default::default()
        };
        let members = panel.role_tools.members.as_deref().unwrap_or_default();
        let member = |unique_id: &str| members.iter().find(|m| m.unique_id == unique_id);
        let roles = self.server_roles_by_tab.get(&tab_id);
        let (change, query) = match action {
            RolesAction::SearchMembers => (None, Some(query(0))),
            RolesAction::MoreMembers => {
                let last = members.last().map_or(0, |m| m.user_id);
                (None, Some(query(last)))
            }
            RolesAction::Create => {
                let name = panel.role_tools.new_name.trim();
                if name.is_empty() {
                    return;
                }
                let mut permissions = template_rights(panel.role_tools.new_template);
                permissions.retain(|right| self.role_grants.contains(right));
                let role = Role {
                    name: name.to_owned(),
                    permissions,
                    ..Default::default()
                };
                let create = RoleChange {
                    role,
                    ..change(RoleChangeKind::ROLE_CREATE)
                };
                (Some(("Role created", create)), None)
            }
            RolesAction::Delete(role_id) => {
                let delete = RoleChange {
                    role_id,
                    ..change(RoleChangeKind::ROLE_DELETE)
                };
                (Some(("Role deleted", delete)), None)
            }
            RolesAction::Move { role_id, up } => {
                let roles: Vec<Role> = roles
                    .into_iter()
                    .flat_map(|r| r.values().cloned())
                    .collect();
                let Some(role_ids) = moved(&roles, role_id, up) else {
                    return;
                };
                let order = RoleChange {
                    role_ids,
                    ..change(RoleChangeKind::ROLES_REORDER)
                };
                (Some(("Order of the roles saved", order)), None)
            }
            RolesAction::SetMember {
                unique_id,
                role_id,
                has,
            } => {
                let Some(member) = member(&unique_id) else {
                    return;
                };
                let mut role_ids = member.role_ids.clone();
                role_ids.retain(|id| *id != role_id);
                if has {
                    role_ids.push(role_id);
                }
                let guest = member.user_id == 0;
                let set = RoleChange {
                    user_id: member.user_id,
                    // The server registers a guest who gets a first role.
                    member_unique_id: if guest { unique_id } else { String::new() },
                    role_ids,
                    ..change(RoleChangeKind::MEMBER_ROLES_SET)
                };
                (
                    Some(("Roles of the member saved", set)),
                    guest.then(|| query(0)),
                )
            }
            RolesAction::TransferOwner(unique_id) => {
                let Some(member) = member(&unique_id).filter(|m| m.user_id > 0) else {
                    return;
                };
                let transfer = RoleChange {
                    user_id: member.user_id,
                    ..change(RoleChangeKind::OWNER_TRANSFER)
                };
                (Some(("The server has a new owner", transfer)), None)
            }
            RolesAction::Discard | RolesAction::ShowMember(_) => return,
        };
        self.request_roles(tab_id, change, query);
    }

    /// Looks for the member the tab was opened for.
    pub(super) fn search_shown_member(&mut self) {
        let tools = &self.ui_state.admin_panel.role_tools;
        if tools.members.is_none() && !tools.member_search.is_empty() {
            self.action_roles(RolesAction::SearchMembers);
        }
    }

    /// The server has this version of the role now.
    pub(super) fn role_was_saved(&mut self, tab_id: &str, role: &Role) {
        if self.admin_roles_tab_id.as_deref() != Some(tab_id) {
            return;
        }
        let id = role.id.to_string();
        let saved = &mut self.ui_state.admin_panel.role_tools.saved;
        if let Some(entry) = saved.iter_mut().find(|entry| entry.id == id) {
            show_details(entry, role);
            for (name, granted) in &mut entry.capabilities {
                *granted = role.permissions.iter().any(|p| p.as_str() == name);
            }
        }
    }

    /// The tab whose roles are shown and can be changed.
    fn roles_tab(&self) -> Option<String> {
        let server = self.ui_state.active_server().filter(|s| s.connected)?;
        let shown = self.ui_state.dialog == DialogState::Admin
            && self.admin_roles_tab_id.as_ref() == Some(&server.tab_id);
        shown.then(|| server.tab_id.clone())
    }

    /// Sends a change, loads the roles again after it, then looks for members.
    fn request_roles(
        &mut self,
        tab_id: String,
        change: Option<(&'static str, RoleChange)>,
        query: Option<MemberQuery>,
    ) {
        let revision = self.role_policy_revision.get(&tab_id).copied();
        let mut revision = revision.unwrap_or_default();
        self.roles_serial += 1;
        let serial = self.roles_serial;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.ui_state.admin_panel.role_tools.busy = true;
        let started = self.spawn_task(async move {
            let mut outcome = RolesOutcome {
                tab_id,
                serial,
                changed: None,
                state: None,
                members: None,
            };
            let tab_id = &outcome.tab_id;
            if let Some((done, mut change)) = change {
                change.expected_revision = revision;
                let result = app.role_change_for_tab(tab_id, &change).await;
                outcome.changed = Some((done, result));
                // Also after a refusal: the roles may have changed meanwhile.
                let state = app.role_state_for_tab(tab_id, 0).await;
                if let Ok(state) = &state {
                    revision = state.policy.revision;
                }
                outcome.state = Some(state.map(Box::new));
            }
            if let Some(mut query) = query {
                query.expected_revision = revision;
                let page = app.role_members_for_tab(tab_id, &query).await;
                outcome.members = Some((query.after_id > 0, page));
            }
            let event = BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::Roles(outcome));
            let _ = tx.send(event).await;
            wake_repaint(&repaint);
        });
        self.ui_state.admin_panel.role_tools.busy = started;
    }

    pub(super) fn outcome_roles(&mut self, outcome: RolesOutcome) {
        let RolesOutcome {
            tab_id,
            serial,
            changed,
            state,
            members,
        } = outcome;
        let mut created = 0;
        if let Some((done, result)) = changed {
            let (text, tone) = match result {
                Ok(result) if result.enforcement_pending => (
                    format!("{done}, but the server has not applied it to everyone yet."),
                    ToastTone::Warn,
                ),
                Ok(result) => {
                    created = result.created_role_id;
                    (done.to_owned(), ToastTone::Success)
                }
                Err(error) => (error, ToastTone::Error),
            };
            self.push_toast("Roles", &text, tone);
        }
        match state {
            Some(Ok(state)) if self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) => {
                self.apply_role_state(&tab_id, &state);
            }
            // What is known of the roles is out of date now.
            Some(_) => {
                self.role_policy_revision.remove(&tab_id);
            }
            None => {}
        }
        if serial != self.roles_serial {
            return;
        }
        let panel = &mut self.ui_state.admin_panel;
        panel.role_tools.busy = false;
        if created > 0 {
            panel.selected_role_id = Some(created.to_string());
            panel.role_tools.new_name.clear();
        }
        match members {
            Some((follow, Ok(page))) => {
                let shown = panel.role_tools.members.get_or_insert_default();
                if !follow {
                    shown.clear();
                }
                shown.extend(page.entries.into_iter().map(|member| RoleMemberRow {
                    name: sanitize_display_text(if member.nickname.is_empty() {
                        &member.unique_id
                    } else {
                        &member.nickname
                    }),
                    user_id: member.user_id,
                    unique_id: member.unique_id,
                    role_ids: member.role_ids,
                    manageable: member.manageable,
                }));
                panel.role_tools.more_members = page.more;
            }
            Some((_, Err(error))) => self.push_toast("Roles", &error, ToastTone::Error),
            None => {}
        }
    }
}
