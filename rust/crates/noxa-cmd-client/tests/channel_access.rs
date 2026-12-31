//! The access editor saves only the rules whose effect was shown, and the
//! authorization rules of the server accept what it sends.
#![forbid(unsafe_code)]

mod support;

use noxa_authorization::{
    Background, Capability, ChannelPolicy, MemberIdentity, MemberPage, MemberQuery, OverrideEffect,
    Role, RoleChange, RoleEvaluator, RoleOverride, RolePolicy, apply_role_change, capabilities,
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
    start_with(prefix, &policy(), vec![member(MEMBER, "Robin", true)]).await
}

fn member(user_id: i64, nickname: &str, manageable: bool) -> MemberIdentity {
    MemberIdentity {
        user_id,
        unique_id: format!("uid-{user_id}"),
        nickname: nickname.to_owned(),
        manageable,
        ..Default::default()
    }
}

/// The members of the server, sorted by number.
async fn start_with(
    prefix: &str,
    policy: &RolePolicy,
    members: Vec<MemberIdentity>,
) -> (TestClient, TestServer) {
    let mut client = TestClient::new(prefix);
    let (server, _) = client.connect(|_| {}).await;
    show(&server, policy);
    let answer = move |request: &Frame| {
        let query: MemberQuery = serde_json::from_slice(&request.payload).unwrap();
        let mut entries = members.clone();
        entries.retain(|m| {
            m.user_id > query.after_id
                && m.nickname
                    .to_lowercase()
                    .contains(&query.search.to_lowercase())
        });
        let more = entries.len() > 100;
        entries.truncate(100);
        let page = MemberPage {
            revision: 5,
            entries,
            more,
        };
        Frame::new(MSG_ROLE_MEMBERS.raw(), serde_json::to_vec(&page).unwrap())
    };
    let answer = Reply::With(Box::new(answer));
    server.script.on(MSG_ROLE_MEMBER_QUERY, answer);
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

/// Answers a review like the server does.
fn impact(policy: &RolePolicy, request: &Frame) -> Frame {
    let mut asked = ChannelAccessPreview::default();
    asked.wire_decode_strict(&request.payload).unwrap();
    let impact = preview_channel_access_in_scope(
        &Background,
        policy,
        OWNER,
        asked.change,
        asked.scope_channel_id,
        &asked.user_ids,
    )
    .expect("the server accepts the draft");
    Frame::new(
        MSG_CHANNEL_ACCESS_IMPACT.raw(),
        serde_json::to_vec(&impact).unwrap(),
    )
}

async fn review(client: &mut TestClient, server: &TestServer) -> ChannelAccessPreview {
    review_with(client, server, policy()).await
}

async fn review_with(
    client: &mut TestClient,
    server: &TestServer,
    policy: RolePolicy,
) -> ChannelAccessPreview {
    let answer = Reply::With(Box::new(move |request: &Frame| impact(&policy, request)));
    server.script.on(MSG_CHANNEL_ACCESS_PREVIEW, answer);
    act(client, AccessAction::Review);
    client
        .until("the effect", 15, |b| b.ui_state().channel_access.reviewed)
        .await;
    sent(server, MSG_CHANNEL_ACCESS_PREVIEW).unwrap()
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

fn rule(
    role_id: i64,
    user_id: i64,
    capability: Capability,
    effect: OverrideEffect,
) -> RoleOverride {
    RoleOverride {
        role_id,
        user_id,
        capability,
        effect,
    }
}

/// The channel has rules of its own.
fn policy_with(rules: Vec<RoleOverride>) -> RolePolicy {
    let mut policy = policy();
    policy.channels[1].overrides = rules;
    policy
}

fn effect(client: &TestClient, capability: &Capability) -> AccessEffect {
    let rules = &view(client).rules;
    let rule = rules.iter().find(|r| r.capability == capability.as_str());
    rule.unwrap().effect
}

/// Answers that the member has the right.
fn answer_check(server: &TestServer) {
    let evaluator = RoleEvaluator::new(policy()).unwrap();
    let answer = AccessCheckResult {
        decision: evaluator.evaluate(MEMBER, CHANNEL, &Capability::VIEW_CHANNEL),
        can_manage_member: true,
    };
    let answer = encode(MSG_ACCESS_CHECK_RESULT, &answer).unwrap();
    server.script.on(MSG_ACCESS_CHECK, Reply::Answer(answer));
}

fn choose_member(client: &mut TestClient, id: i64) {
    let member = AccessSubject::Member(id);
    act(client, AccessAction::SelectSubject(member));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resetting_a_cell_keeps_the_rules_of_what_it_needs() {
    let policy = policy_with(vec![
        rule(EVERYONE, 0, Capability::VIEW_CHANNEL, OverrideEffect::DENY),
        rule(EVERYONE, 0, Capability::CONNECT, OverrideEffect::DENY),
        rule(EVERYONE, 0, Capability::SHARE_CAMERA, OverrideEffect::ALLOW),
    ]);
    let (mut client, server) = start_with("access-reset-cell", &policy, Vec::new()).await;
    assert_eq!(view(&client).rows[1].label, "Camera");
    let reset = AccessAction::ResetCell {
        row: 1,
        role_id: EVERYONE,
    };
    act(&mut client, reset);
    assert!(view(&client).dirty);
    assert_eq!(
        effect(&client, &Capability::SHARE_CAMERA),
        AccessEffect::Inherit
    );
    assert_eq!(
        effect(&client, &Capability::VIEW_CHANNEL),
        AccessEffect::Deny
    );
    assert_eq!(effect(&client, &Capability::CONNECT), AccessEffect::Deny);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_shows_every_member_with_changed_rules() {
    // More than the server reviews at once, and none of them was searched for.
    let ids = 1000..1101;
    let people = ids
        .clone()
        .map(|id| member(id, &format!("Person {id}"), true));
    let rules = ids.map(|id| rule(0, id, Capability::SPEAK, OverrideEffect::DENY));
    let policy = policy_with(rules.collect());
    let (mut client, server) = start_with("access-review-all", &policy, people.collect()).await;
    choose_member(&mut client, 1100);
    client
        .until("the right to change the member", 15, |b| {
            b.ui_state().channel_access.rules.iter().any(|r| r.enabled)
        })
        .await;
    let inherit = AccessAction::SetRule {
        capability: Capability::SPEAK.as_str().to_owned(),
        effect: AccessEffect::Inherit,
    };
    act(&mut client, inherit);
    let asked = review_with(&mut client, &server, policy.clone()).await;
    assert_eq!(asked.user_ids, [1100]);
    let shown = view(&client)
        .impact
        .iter()
        .find(|i| i.name == "Person 1100");
    assert_eq!(shown.unwrap().changes, ["Speak: denied → allowed"]);
    assert_eq!(view(&client).impact_note, None);

    // Following the parent drops all 101 rules; one does not fit.
    act(&mut client, AccessAction::ToggleSync);
    act(&mut client, AccessAction::Answer(true));
    let asked = review_with(&mut client, &server, policy).await;
    assert_eq!(asked.user_ids.len(), 100);
    let note = view(&client).impact_note.as_deref().unwrap();
    assert!(note.contains("1 more with changed rules"), "{note}");
    // Saving says so once more.
    server.script.on(MSG_ROLE_CHANGE, refusal(MSG_ROLE_CHANGE));
    act(&mut client, AccessAction::Save);
    assert_eq!(view(&client).question, Some(AccessQuestion::Save(1)));
    act(&mut client, AccessAction::Answer(false));
    assert!(view(&client).can_save());
    assert_eq!(server.script.count(MSG_ROLE_CHANGE), 0);
    act(&mut client, AccessAction::Save);
    act(&mut client, AccessAction::Answer(true));
    client
        .until("the save", 15, |b| {
            b.ui_state().channel_access.error.is_some()
        })
        .await;
    assert_eq!(server.script.count(MSG_ROLE_CHANGE), 1);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_for_another_person_or_right_is_dropped() {
    let (mut client, server) = start("access-late-check").await;
    answer_check(&server);
    let late = |client: &mut TestClient, change: fn(&mut TestClient)| {
        let before = server.script.count(MSG_ACCESS_CHECK);
        act(client, AccessAction::Check);
        assert!(view(client).check_result.is_some());
        change(client);
        before
    };
    let answered = async |client: &mut TestClient, before: usize| {
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            client.bridge.drain_events();
        }
        assert!(server.script.count(MSG_ACCESS_CHECK) > before);
    };
    let before = late(&mut client, |c| choose_member(c, MEMBER));
    answered(&mut client, before).await;
    assert_eq!(view(&client).check_result, None);
    let before = late(&mut client, |c| {
        c.bridge.ui_state_mut().channel_access.check_capability =
            Capability::SPEAK.as_str().to_owned();
    });
    answered(&mut client, before).await;
    let shown = view(&client).check_result.clone();
    assert!(!shown.unwrap_or_default().contains("llowed"));
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resetting_all_rules_asks_before_it_follows_the_parent() {
    let own = rule(0, MEMBER, Capability::CONNECT, OverrideEffect::DENY);
    let policy = policy_with(vec![own]);
    let (mut client, server) = start_with("access-reset-all", &policy, Vec::new()).await;
    client
        .until("the members", 15, |b| b.ui_state().channel_access.can_reset)
        .await;
    act(&mut client, AccessAction::ResetAll);
    let shown = view(&client);
    assert!(!shown.synced && !shown.dirty);
    let Some(AccessQuestion::Sync(lines)) = &shown.question else {
        panic!("{:?}", shown.question);
    };
    assert!(lines.contains(&"Member #7 · Connect to voice: Deny → Inherit".to_owned()));
    act(&mut client, AccessAction::Answer(false));
    assert!(!view(&client).synced && !view(&client).dirty);
    act(&mut client, AccessAction::ResetAll);
    act(&mut client, AccessAction::Answer(true));
    assert!(view(&client).synced && view(&client).dirty);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_of_a_member_above_the_user_cannot_be_changed() {
    let own = rule(0, MEMBER, Capability::SPEAK, OverrideEffect::DENY);
    let policy = policy_with(vec![own]);
    let robin = vec![member(MEMBER, "Robin", false)];
    let (mut client, server) = start_with("access-manageable", &policy, robin).await;
    let try_it = |client: &mut TestClient| {
        let allow = AccessAction::SetRule {
            capability: Capability::SPEAK.as_str().to_owned(),
            effect: AccessEffect::Allow,
        };
        act(client, allow);
        view(client).dirty
    };
    choose_member(&mut client, MEMBER);
    // Not before the server said so, and not after it said no.
    assert!(!try_it(&mut client));
    client
        .until("the refusal", 15, |b| {
            b.ui_state().channel_access.subject_note.is_some()
        })
        .await;
    assert_eq!(effect(&client, &Capability::SPEAK), AccessEffect::Deny);
    assert!(view(&client).rules.iter().all(|r| !r.enabled));
    assert!(!try_it(&mut client));
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preset_removes_the_check_of_another_subject() {
    let (mut client, server) = start("access-preset-check").await;
    answer_check(&server);
    choose_member(&mut client, MEMBER);
    act(&mut client, AccessAction::Check);
    client
        .until("the answer", 15, |b| {
            let text = b.ui_state().channel_access.check_result.as_deref();
            text.is_some_and(|text| text.starts_with("Allowed"))
        })
        .await;
    act(&mut client, AccessAction::Preset(AccessPreset::Private));
    assert_eq!(view(&client).subject, Some(AccessSubject::Role(EVERYONE)));
    assert_eq!(view(&client).check_result, None);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resetting_all_rules_removes_those_of_members_the_user_may_manage() {
    const ADMIN: i64 = 900;
    let mut policy = policy_with(vec![
        rule(EVERYONE, 0, Capability::SPEAK, OverrideEffect::DENY),
        rule(0, MEMBER, Capability::SPEAK, OverrideEffect::DENY),
        rule(0, ADMIN, Capability::SPEAK, OverrideEffect::DENY),
    ]);
    policy.channels[1].parent_id = 0;
    let people = vec![member(MEMBER, "Robin", true), member(ADMIN, "Ash", false)];
    let (mut client, server) = start_with("access-reset-own", &policy, people).await;
    client
        .until("the names", 15, |b| b.ui_state().channel_access.can_reset)
        .await;
    act(&mut client, AccessAction::ResetAll);
    let shown = view(&client);
    assert_eq!(shown.question, None);
    let kept = Some("Kept, because you may not change them: Ash.".to_owned());
    assert_eq!(shown.kept, kept);
    let subjects: Vec<_> = shown.subjects.iter().map(|s| s.value).collect();
    let left = [AccessSubject::Role(EVERYONE), AccessSubject::Member(ADMIN)];
    assert_eq!(subjects, left);
    assert_eq!(effect(&client, &Capability::SPEAK), AccessEffect::Inherit);
    // The review does not hide it.
    review_with(&mut client, &server, policy).await;
    assert_eq!(view(&client).kept, kept);
    act(&mut client, AccessAction::Discard);
    assert_eq!(view(&client).kept, None);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_with_the_same_name_are_told_apart() {
    const OTHER: i64 = 900;
    let policy = policy_with(vec![rule(
        0,
        MEMBER,
        Capability::SPEAK,
        OverrideEffect::DENY,
    )]);
    let people = vec![
        member(MEMBER, "Robin", true),
        member(8, "Robina", true),
        member(OTHER, "robin ", true),
    ];
    let (mut client, server) = start_with("access-same-name", &policy, people).await;
    client.bridge.ui_state_mut().channel_access.search = "rob".to_owned();
    act(&mut client, AccessAction::SearchMembers);
    client
        .until("the members", 15, |b| {
            !b.ui_state().channel_access.found.is_empty()
        })
        .await;
    let found: Vec<_> = view(&client).found.iter().map(|m| &m.label).collect();
    let names = ["Robin (#7 · uid-7)", "Robina", "robin (#900 · uid-900)"];
    assert_eq!(found, names);
    choose_member(&mut client, OTHER);
    let subjects: Vec<_> = view(&client).subjects.iter().map(|s| &s.label).collect();
    assert_eq!(subjects, ["@everyone", names[0], names[2]]);
    let deny = AccessAction::SetRule {
        capability: Capability::CONNECT.as_str().to_owned(),
        effect: AccessEffect::Deny,
    };
    act(&mut client, deny);
    review_with(&mut client, &server, policy).await;
    assert!(view(&client).impact.iter().any(|i| i.name == names[2]));
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_are_reset_only_after_the_rights_over_their_members_are_known() {
    let own = rule(0, MEMBER, Capability::SPEAK, OverrideEffect::DENY);
    let mut policy = policy_with(vec![own]);
    policy.channels[1].parent_id = 0;
    let robin = vec![member(MEMBER, "Robin", true)];
    let (mut client, server) = start_with("access-reset-early", &policy, robin).await;
    client
        .until("the members", 15, |b| b.ui_state().channel_access.can_reset)
        .await;
    let refused = refusal(MSG_ROLE_MEMBER_QUERY);
    server.script.on(MSG_ROLE_MEMBER_QUERY, refused);
    act(&mut client, AccessAction::Reload);
    client
        .until("the refusal", 15, |b| {
            b.ui_state().channel_access.error.is_some()
        })
        .await;
    assert!(!view(&client).can_reset);
    act(&mut client, AccessAction::ResetAll);
    assert!(!view(&client).dirty);
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_above_the_user_can_be_looked_at_but_not_changed() {
    let people = vec![member(MEMBER, "Robin", false)];
    let (mut client, server) = start_with("access-look", &policy(), people).await;
    client.bridge.ui_state_mut().channel_access.search = "rob".to_owned();
    act(&mut client, AccessAction::SearchMembers);
    client
        .until("the member", 15, |b| {
            !b.ui_state().channel_access.found.is_empty()
        })
        .await;
    assert!(view(&client).found[0].enabled);
    choose_member(&mut client, MEMBER);
    assert!(view(&client).subject_note.is_some());
    assert!(view(&client).rules.iter().all(|rule| !rule.enabled));
    client.close().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_says_how_many_found_members_it_leaves_out() {
    const CHANGED: i64 = 5000;
    let mut people: Vec<_> = (1000..1100)
        .map(|id| member(id, &format!("Person {id}"), true))
        .collect();
    people.push(member(CHANGED, "Robin", true));
    let own = rule(0, CHANGED, Capability::SPEAK, OverrideEffect::DENY);
    let mut policy = policy_with(vec![own]);
    policy.channels[1].parent_id = 0;
    let (mut client, server) = start_with("access-left-out", &policy, people).await;
    client
        .until("the members", 15, |b| b.ui_state().channel_access.can_reset)
        .await;
    client.bridge.ui_state_mut().channel_access.search = "person".to_owned();
    act(&mut client, AccessAction::SearchMembers);
    client
        .until("the search", 15, |b| {
            b.ui_state().channel_access.found.len() == 100
        })
        .await;
    act(&mut client, AccessAction::ResetAll);
    let asked = review_with(&mut client, &server, policy).await;
    assert_eq!(asked.user_ids.len(), 100);
    let note = view(&client).impact_note.as_deref().unwrap();
    assert!(note.ends_with("Not listed here: 1 more of the members found."));
    assert!(view(&client).can_save());
    // Saved is saved, also when the new rules cannot be loaded.
    let saved = encode(MSG_ROLE_CHANGE_RESULT, &RoleChangeResult::default()).unwrap();
    server.script.on(MSG_ROLE_CHANGE, Reply::Answer(saved));
    server.script.on(MSG_ROLE_QUERY, refusal(MSG_ROLE_QUERY));
    act(&mut client, AccessAction::Save);
    client
        .until("the failed reload", 15, |b| {
            b.ui_state().channel_access.outdated
        })
        .await;
    assert!(!view(&client).dirty);
    client.close().await;
    server.stop().await;
}
