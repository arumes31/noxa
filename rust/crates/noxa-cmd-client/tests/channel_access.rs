//! The access editor saves only the rules whose effect was shown, and the
//! authorization rules of the server accept what it sends.
#![forbid(unsafe_code)]

mod support;

use noxa_authorization::{
    Background, Capability, ChannelPolicy, MemberIdentity, MemberPage, OverrideEffect, Role,
    RoleChange, RoleEvaluator, RoleOverride, RolePolicy, apply_role_change, capabilities,
    preview_channel_access_in_scope,
};
use noxa_netproto::*;
use noxa_ui::{
    AccessAction, AccessEffect, AccessPreset, AccessQuestion, AccessSubject, ChannelAccessState,
    DialogState, UiAction,
};
use support::{CHANNEL, Reply, TestClient, TestServer};

const OWNER: i64 = 42;
const MEMBER: i64 = 7;
const PARENT: i64 = 20;
const EVERYONE: i64 = 1;

fn policy() -> RolePolicy {
    let channel = |channel_id, parent_id| ChannelPolicy {
        channel_id,
        parent_id,
        ..Default::default()
    };
    let mut parent = channel(PARENT, 0);
    parent.overrides.push(RoleOverride {
        role_id: EVERYONE,
        capability: Capability::SPEAK,
        effect: OverrideEffect::DENY,
        ..Default::default()
    });
    RolePolicy {
        revision: 5,
        owner_id: OWNER,
        everyone_id: EVERYONE,
        roles: vec![Role {
            id: EVERYONE,
            name: "@everyone".to_owned(),
            permissions: vec![
                Capability::VIEW_CHANNEL,
                Capability::CONNECT,
                Capability::SPEAK,
            ],
            ..Default::default()
        }],
        channels: vec![parent, channel(CHANNEL, PARENT)],
        ..Default::default()
    }
}

fn state(policy: &RolePolicy) -> RoleState {
    let rules = |id: i64| {
        let evaluator = RoleEvaluator::new(policy.clone()).unwrap();
        evaluator.effective_overrides(id).to_vec()
    };
    RoleState {
        parent_access_available: true,
        effective_overrides: rules(CHANNEL),
        parent_overrides: rules(PARENT),
        actor_id: OWNER,
        policy: policy.clone(),
        capabilities: capabilities().iter().map(CapabilityInfo::from).collect(),
        manageable_role_ids: vec![EVERYONE],
        grantable_capabilities: capabilities().iter().map(|c| c.key.clone()).collect(),
        ..Default::default()
    }
}

fn refusal(request: MessageType) -> Reply {
    let error = noxa_netproto::Error {
        code: 409,
        message: "roles changed".to_owned(),
        origin_type: request.0,
        ..Default::default()
    };
    Reply::Answer(encode(MSG_ERROR, &error).unwrap())
}

fn sent<T: WireDecode + Default>(server: &TestServer, request: MessageType) -> Option<T> {
    let seen = server.script.seen.lock().unwrap();
    let last = seen.iter().rfind(|(mt, _)| *mt == request)?;
    let mut body = T::default();
    body.wire_decode_strict(&last.1).unwrap();
    Some(body)
}

fn view(client: &TestClient) -> &ChannelAccessState {
    &client.bridge.ui_state().channel_access
}

fn act(client: &mut TestClient, action: AccessAction) {
    client
        .bridge
        .dispatch_ui_action(UiAction::ChannelAccess(action));
}

async fn start(prefix: &str) -> (TestClient, TestServer) {
    let mut client = TestClient::new(prefix);
    let (server, _) = client.connect(|_| {}).await;
    show(&server, &policy());
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenChannelAccess(CHANNEL));
    client
        .until("the rules", 15, |b| b.ui_state().channel_access.loaded)
        .await;
    (client, server)
}

fn show(server: &TestServer, policy: &RolePolicy) {
    let state = encode(MSG_ROLE_STATE, &state(policy)).unwrap();
    server.script.on(MSG_ROLE_QUERY, Reply::Answer(state));
}

/// Answers the review of the current draft like the server does.
async fn review(client: &mut TestClient, server: &TestServer) -> ChannelAccessPreview {
    server.script.on(MSG_CHANNEL_ACCESS_PREVIEW, Reply::Silence);
    let before = server.script.count(MSG_CHANNEL_ACCESS_PREVIEW);
    act(client, AccessAction::Review);
    let script = std::sync::Arc::clone(&server.script);
    client
        .until("the question", 15, move |_| {
            script.count(MSG_CHANNEL_ACCESS_PREVIEW) > before
        })
        .await;
    let asked: ChannelAccessPreview = sent(server, MSG_CHANNEL_ACCESS_PREVIEW).unwrap();
    let impact = preview_channel_access_in_scope(
        &Background,
        &policy(),
        OWNER,
        asked.change.clone(),
        asked.scope_channel_id,
        &asked.user_ids,
    )
    .expect("the server accepts the draft");
    let answer = Frame::new(
        MSG_CHANNEL_ACCESS_IMPACT.raw(),
        serde_json::to_vec(&impact).unwrap(),
    );
    server
        .script
        .on(MSG_CHANNEL_ACCESS_PREVIEW, Reply::Answer(answer));
    act(client, AccessAction::Review);
    client
        .until("the effect", 15, |b| b.ui_state().channel_access.reviewed)
        .await;
    asked
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_channel_is_saved_after_its_effect_was_shown() {
    let (mut client, server) = start("access-private").await;
    act(&mut client, AccessAction::Preset(AccessPreset::Private));
    assert!(view(&client).dirty);
    // Nothing is saved that was not shown.
    act(&mut client, AccessAction::Save);
    assert!(!view(&client).busy);

    review(&mut client, &server).await;
    let shown = &view(&client).impact[0];
    assert_eq!(shown.name, "@everyone");
    assert!(
        shown
            .changes
            .contains(&"View channel: allowed → denied".to_owned())
    );
    // Another change needs another look.
    let toggle = AccessAction::Toggle {
        row: 1,
        role_id: EVERYONE,
    };
    act(&mut client, toggle);
    assert!(!view(&client).reviewed && view(&client).impact.is_empty());
    act(&mut client, AccessAction::Save);
    assert_eq!(server.script.count(MSG_ROLE_CHANGE), 0);
    act(&mut client, AccessAction::Discard);
    act(&mut client, AccessAction::Preset(AccessPreset::Private));
    review(&mut client, &server).await;

    let done = RoleChangeResult {
        revision: 6,
        ..Default::default()
    };
    let done = encode(MSG_ROLE_CHANGE_RESULT, &done).unwrap();
    server.script.on(MSG_ROLE_CHANGE, Reply::Answer(done));
    let mut saved = policy();
    saved.revision = 6;
    saved.channels[1].overrides.push(RoleOverride {
        role_id: EVERYONE,
        capability: Capability::VIEW_CHANNEL,
        effect: OverrideEffect::DENY,
        ..Default::default()
    });
    show(&server, &saved);
    act(&mut client, AccessAction::Save);
    client
        .until("the confirmation", 15, |b| {
            b.ui_state().channel_access.notice.is_some()
        })
        .await;
    let change: RoleChange = sent(&server, MSG_ROLE_CHANGE).unwrap();
    let applied = apply_role_change(&policy(), OWNER, change).expect("a valid change");
    let guest = RoleEvaluator::new(applied).unwrap();
    assert!(
        !guest
            .evaluate(0, CHANNEL, &Capability::VIEW_CHANNEL)
            .allowed
    );
    let shown = view(&client);
    assert!(!shown.dirty && !shown.busy);
    assert_eq!(shown.rules[0].effect, AccessEffect::Deny);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_save_keeps_the_draft_and_closing_asks() {
    let (mut client, server) = start("access-refused").await;
    act(&mut client, AccessAction::Preset(AccessPreset::ListenOnly));
    review(&mut client, &server).await;
    server.script.on(MSG_ROLE_CHANGE, refusal(MSG_ROLE_CHANGE));
    act(&mut client, AccessAction::Save);
    client
        .until("the refusal", 15, |b| {
            b.ui_state().channel_access.error.is_some()
        })
        .await;
    assert!(view(&client).dirty && view(&client).outdated && !view(&client).can_save());

    act(&mut client, AccessAction::Close);
    assert_eq!(view(&client).question, Some(AccessQuestion::Close));
    act(&mut client, AccessAction::Answer(false));
    assert!(view(&client).dirty);
    act(&mut client, AccessAction::Close);
    act(&mut client, AccessAction::Answer(true));
    assert_eq!(client.bridge.ui_state().dialog, DialogState::None);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_gets_an_own_rule_and_can_be_checked() {
    let (mut client, server) = start("access-member").await;
    let page = MemberPage {
        revision: 5,
        entries: vec![MemberIdentity {
            user_id: MEMBER,
            nickname: "Robin".to_owned(),
            manageable: true,
            ..Default::default()
        }],
        more: false,
    };
    let page = Frame::new(MSG_ROLE_MEMBERS.raw(), serde_json::to_vec(&page).unwrap());
    server.script.on(MSG_ROLE_MEMBER_QUERY, Reply::Answer(page));
    client.bridge.ui_state_mut().channel_access.search = "rob".to_owned();
    act(&mut client, AccessAction::SearchMembers);
    client
        .until("the member", 15, |b| {
            !b.ui_state().channel_access.found.is_empty()
        })
        .await;
    act(
        &mut client,
        AccessAction::SelectSubject(AccessSubject::Member(MEMBER)),
    );
    let rule = AccessAction::SetRule {
        capability: Capability::CONNECT.as_str().to_owned(),
        effect: AccessEffect::Deny,
    };
    act(&mut client, rule);
    let asked = review(&mut client, &server).await;
    assert_eq!(asked.user_ids, [MEMBER]);
    let robin = view(&client).impact.iter().find(|i| i.name == "Robin");
    assert!(
        robin
            .unwrap()
            .changes
            .contains(&"Connect to voice: allowed → denied".to_owned())
    );

    let decision =
        RoleEvaluator::new(policy())
            .unwrap()
            .evaluate(MEMBER, CHANNEL, &Capability::VIEW_CHANNEL);
    let answer = AccessCheckResult {
        decision,
        can_manage_member: true,
    };
    let answer = encode(MSG_ACCESS_CHECK_RESULT, &answer).unwrap();
    server.script.on(MSG_ACCESS_CHECK, Reply::Answer(answer));
    act(&mut client, AccessAction::Check);
    client
        .until("the answer", 15, |b| {
            let text = b.ui_state().channel_access.check_result.as_deref();
            text == Some("Allowed: granted by a role – @everyone")
        })
        .await;
    let asked: AccessCheck = sent(&server, MSG_ACCESS_CHECK).unwrap();
    assert_eq!((asked.user_id, asked.channel_id), (MEMBER, CHANNEL));
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn following_the_parent_asks_and_leaving_it_keeps_its_rules() {
    let (mut client, server) = start("access-sync").await;
    let speak = |client: &TestClient| {
        let rules = &view(client).rules;
        let rule = rules.iter().find(|r| r.capability == "speak").unwrap();
        (rule.effect, rule.enabled)
    };
    assert_eq!(speak(&client), (AccessEffect::Inherit, true));
    act(&mut client, AccessAction::ToggleSync);
    assert_eq!(
        view(&client).question,
        Some(AccessQuestion::Sync(vec![
            "@everyone · Speak: Inherit → Deny".to_owned()
        ]))
    );
    assert!(!view(&client).synced);
    act(&mut client, AccessAction::Answer(true));
    assert!(view(&client).synced && view(&client).dirty);
    assert_eq!(speak(&client), (AccessEffect::Deny, false));
    review(&mut client, &server).await;
    act(&mut client, AccessAction::ToggleSync);
    assert_eq!(speak(&client), (AccessEffect::Deny, true));
    review(&mut client, &server).await;
    client.close().await;
    server.stop().await;
}
