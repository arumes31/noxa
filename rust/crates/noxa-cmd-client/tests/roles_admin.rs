//! What the Roles tab sends is accepted by the authorization rules of the
//! server, and the tab shows what the server has afterwards.
#![forbid(unsafe_code)]

mod support;

use std::sync::Mutex;

use noxa_authorization::{
    Capability, MemberIdentity, MemberPage, MemberQuery, Role, RoleChange, RoleChangeKind,
    RoleMember, RolePolicy, apply_role_change, capabilities,
};
use noxa_netproto::*;
use noxa_ui::{AdminTab, RoleTemplate, RolesAction, ToastTone, UiAction};
use support::{Reply, TestClient};

const OWNER: i64 = 42;
const ANNA: i64 = 7;
const GUEST: i64 = 99;

/// The roles of the server in the first test.
static POLICY: Mutex<Option<RolePolicy>> = Mutex::new(None);

fn role(id: i64, name: &str, position: i64) -> Role {
    Role {
        id,
        name: name.to_owned(),
        position,
        permissions: vec![Capability::CONNECT],
        ..Default::default()
    }
}

fn policy() -> RolePolicy {
    RolePolicy {
        revision: 5,
        owner_id: OWNER,
        everyone_id: 1,
        roles: vec![
            role(1, "@everyone", 0),
            role(2, "Helper", 1),
            role(3, "Admin", 2),
        ],
        members: vec![RoleMember {
            user_id: ANNA,
            role_ids: vec![3],
        }],
        ..Default::default()
    }
}

fn state(policy: &RolePolicy) -> RoleState {
    RoleState {
        actor_id: OWNER,
        policy: policy.clone(),
        capabilities: capabilities().iter().map(CapabilityInfo::from).collect(),
        manageable_role_ids: policy.roles.iter().map(|r| r.id).collect(),
        grantable_capabilities: capabilities().iter().map(|c| c.key.clone()).collect(),
        ..Default::default()
    }
}

fn answer_state(_: &[u8]) -> Frame {
    let policy = POLICY.lock().unwrap();
    encode(MSG_ROLE_STATE, &state(policy.as_ref().unwrap())).unwrap()
}

fn answer_change(body: &[u8]) -> Frame {
    let mut change: RoleChange = serde_json::from_slice(body).unwrap();
    let mut policy = POLICY.lock().unwrap();
    let policy = policy.as_mut().unwrap();
    let mut created_role_id = 0;
    if change.kind == RoleChangeKind::ROLE_CREATE {
        created_role_id = 10;
        change.role.id = created_role_id;
    }
    if !change.member_unique_id.is_empty() {
        assert_eq!(
            (change.member_unique_id.as_str(), change.user_id),
            ("guest", 0)
        );
        change.member_unique_id.clear();
        change.user_id = GUEST;
    }
    match apply_role_change(policy, OWNER, change) {
        Ok(next) => {
            *policy = next;
            let result = RoleChangeResult {
                revision: policy.revision,
                created_role_id,
                ..Default::default()
            };
            encode(MSG_ROLE_CHANGE_RESULT, &result).unwrap()
        }
        Err(error) => {
            let refusal = noxa_netproto::Error {
                code: 409,
                message: error.to_string(),
                origin_type: MSG_ROLE_CHANGE.0,
                ..Default::default()
            };
            encode(MSG_ERROR, &refusal).unwrap()
        }
    }
}

fn answer_members(body: &[u8]) -> Frame {
    let query: MemberQuery = serde_json::from_slice(body).unwrap();
    let policy = POLICY.lock().unwrap();
    let policy = policy.as_ref().unwrap();
    assert_eq!(query.expected_revision, policy.revision);
    let roles = |id| {
        let member = policy.members.iter().find(|m| m.user_id == id);
        member.map(|m| m.role_ids.clone())
    };
    let guest = roles(GUEST).map_or(0, |_| GUEST);
    let entry = |user_id, unique_id: &str, role_ids: Option<Vec<i64>>| MemberIdentity {
        user_id,
        unique_id: unique_id.to_owned(),
        nickname: String::new(),
        role_ids: role_ids.unwrap_or_default(),
        manageable: true,
    };
    let page = MemberPage {
        revision: policy.revision,
        entries: vec![
            entry(ANNA, "anna", roles(ANNA)),
            entry(guest, "guest", roles(GUEST)),
        ],
        more: false,
    };
    Frame::new(MSG_ROLE_MEMBERS.raw(), serde_json::to_vec(&page).unwrap())
}

async fn act(client: &mut TestClient, action: RolesAction) {
    client.bridge.ui_state_mut().toasts.clear();
    client
        .bridge
        .dispatch_ui_action(UiAction::Roles(action.clone()));
    assert!(
        client.bridge.ui_state().admin_panel.role_tools.busy,
        "{action:?} sent nothing"
    );
    client
        .until("the answer", 15, |b| {
            !b.ui_state().admin_panel.role_tools.busy
        })
        .await;
    let toasts = &client.bridge.ui_state().toasts;
    assert!(
        toasts.iter().all(|t| t.tone == ToastTone::Success),
        "{action:?}: {toasts:?}"
    );
}

fn names(client: &TestClient) -> Vec<&str> {
    let roles = &client.bridge.ui_state().admin_panel.roles;
    roles.iter().map(|r| r.name.as_str()).collect()
}

fn stored() -> RolePolicy {
    POLICY.lock().unwrap().clone().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn roles_are_created_ordered_edited_given_and_deleted() {
    *POLICY.lock().unwrap() = Some(policy());
    let mut client = TestClient::new("roles-admin");
    let (server, _) = client.connect(|_| {}).await;
    let script = &server.script;
    script.on(
        MSG_ROLE_QUERY,
        Reply::With(Box::new(|r| answer_state(&r.payload))),
    );
    script.on(
        MSG_ROLE_CHANGE,
        Reply::With(Box::new(|r| answer_change(&r.payload))),
    );
    script.on(
        MSG_ROLE_MEMBER_QUERY,
        Reply::With(Box::new(|r| answer_members(&r.payload))),
    );

    // "Manage Roles" of a member opens the tab with that member found.
    let show = RolesAction::ShowMember("anna".to_owned());
    client.bridge.dispatch_ui_action(UiAction::Roles(show));
    client
        .until("the member", 15, |b| {
            let tools = &b.ui_state().admin_panel.role_tools;
            tools.members.is_some() && !tools.busy
        })
        .await;
    assert_eq!(names(&client), ["Admin", "Helper", "@everyone"]);

    let tools = &mut client.bridge.ui_state_mut().admin_panel.role_tools;
    tools.new_name = " Team ".to_owned();
    tools.new_template = RoleTemplate::Member;
    act(&mut client, RolesAction::Create).await;
    assert_eq!(names(&client), ["Admin", "Helper", "Team", "@everyone"]);
    let panel = &client.bridge.ui_state().admin_panel;
    assert_eq!(panel.selected_role_id.as_deref(), Some("10"));
    let team = stored().roles.iter().find(|r| r.id == 10).cloned().unwrap();
    assert!(team.permissions.contains(&Capability::SPEAK));

    act(
        &mut client,
        RolesAction::Move {
            role_id: 10,
            up: true,
        },
    )
    .await;
    assert_eq!(names(&client), ["Admin", "Team", "Helper", "@everyone"]);
    // The lowest place stays with @everyone, so nothing is sent.
    let lower = RolesAction::Move {
        role_id: 2,
        up: false,
    };
    client.bridge.dispatch_ui_action(UiAction::Roles(lower));
    assert!(!client.bridge.ui_state().admin_panel.role_tools.busy);

    // Name, colour and switches are saved together with the rights.
    let entry = &mut client.bridge.ui_state_mut().admin_panel.roles[1];
    entry.name = "Crew".to_owned();
    entry.color_hex = "#112233".to_owned();
    entry.hoist = true;
    let capabilities = entry.capabilities.clone();
    assert!(!client.bridge.ui_state().admin_panel.can_change_roles());
    client
        .bridge
        .dispatch_ui_action(UiAction::SaveRolePermissions {
            role_id: "10".to_owned(),
            capabilities,
        });
    client
        .until("the save", 15, |b| {
            b.ui_state().admin_panel.can_change_roles()
        })
        .await;
    let crew = stored().roles.iter().find(|r| r.id == 10).cloned().unwrap();
    assert_eq!(
        (crew.name.as_str(), crew.color.as_str(), crew.hoist),
        ("Crew", "#112233", true)
    );

    let give = |who: &str, role_id, has| RolesAction::SetMember {
        unique_id: who.to_owned(),
        role_id,
        has,
    };
    let roles_of = |client: &TestClient, who: usize| {
        let tools = &client.bridge.ui_state().admin_panel.role_tools;
        let member = &tools.members.as_ref().unwrap()[who];
        (member.user_id, member.role_ids.clone())
    };
    act(&mut client, give("anna", 10, true)).await;
    assert_eq!(roles_of(&client, 0), (ANNA, vec![3, 10]));
    act(&mut client, give("anna", 3, false)).await;
    assert_eq!(roles_of(&client, 0), (ANNA, vec![10]));
    // A guest gets an account number with the first role.
    act(&mut client, give("guest", 10, true)).await;
    assert_eq!(roles_of(&client, 1), (GUEST, vec![10]));

    act(&mut client, RolesAction::Delete(10)).await;
    assert_eq!(names(&client), ["Admin", "Helper", "@everyone"]);
    assert!(roles_of(&client, 0).1.is_empty());

    act(&mut client, RolesAction::TransferOwner("anna".to_owned())).await;
    assert_eq!(stored().owner_id, ANNA);
    assert!(!client.bridge.ui_state().admin_panel.role_tools.is_owner);

    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_what_the_server_would_accept_can_be_switched() {
    let mut client = TestClient::new("roles-locked");
    let (server, tab) = client.connect(|_| {}).await;
    let mut limited = state(&policy());
    limited.actor_id = ANNA;
    limited.manageable_role_ids = vec![1, 2];
    limited.grantable_capabilities = vec![Capability::SPEAK, Capability::ADMINISTRATOR];
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenAdminPanel(AdminTab::Roles));
    client.bridge.apply_role_state(&tab, &limited);
    let roles = &client.bridge.ui_state().admin_panel.roles;
    let locked = |name: &str| roles[1].locked.iter().any(|key| key == name);
    assert!(roles[0].read_only && !roles[1].read_only);
    // Held already, so it can be taken away; not held and not ours to give.
    assert!(!locked("connect") && !locked("speak") && locked("manage_roles"));
    assert!(locked("administrator"), "only the owner gives it");
    // The role above is not ours, the one below is @everyone.
    assert!(!roles[1].can_move_up && !roles[1].can_move_down);
    client.close().await;
    server.stop().await;
}
