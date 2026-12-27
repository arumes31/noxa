//! `voicx.v1.Control` RPC handlers and protobuf conversions (port of
//! `internal/grpcserver/control.go`, `roles.go`, `role_reads.go`,
//! `role_discovery.go`, `role_inspection.go`, `role_channels.go`,
//! `role_moderation.go`, `role_removal.go`, `role_metadata.go`,
//! `role_config.go`, `role_media_limits.go`, `role_filters.go`,
//! `role_text.go`, `role_custom.go`, `role_devices.go`, `role_audit.go`,
//! `role_complaints.go`, `role_rules.go`, `role_bots.go`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_auth::IntegrationPrincipal;
use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, MemberQuery, OverrideEffect, Role, RoleChange,
    RoleChangeKind, RoleOverride,
};
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_netproto::{
    AccessCheck, AuditLog, BAN_SAVED, BanQuery, ChatFilterSet, ComplaintClear, ComplaintQuery,
    CustomMetadataChange, CustomMetadataQuery, DeviceInfo, IntegrationDeviceRequest,
    IntegrationScopesQuery, IntegrationScopesSet, MAX_BAN_DURATION_SECONDS, MediaLimits, MemberBan,
    MemberDisconnect, MemberKick, MemberVoiceSet, MessageBulkDelete, MoveClient,
    RoleChannelAccess as WireRoleChannelAccess, RoleChannelChange, RoleChannelOption,
    RoleChannelQuery, RoleChannelSettings as WireRoleChannelSettings, RoleState, ServerConfig,
    ServerTextSet,
};
use noxa_query::{BackendError, ChannelInfo, QueryBackend};
use prost::Message as _;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};
use tracing::warn;

use crate::proto::*;
use crate::server::{RpcResponder, remaining_budget, wait_flag};
use crate::status::{Status, role_status};

/// Maximum encoded size of a single protected gRPC response (8 MiB).
pub const MAX_PROTECTED_GRPC_RESPONSE_BYTES: usize = 8 << 20;

const MAX_INVALID_CHANNEL_WARNINGS: usize = 8;

/// Renders a channel ID as the string used by legacy proto `Channel.parent_id`.
pub fn format_int(v: i64) -> String {
    if v == 0 { String::new() } else { v.to_string() }
}

/// Preserves first-occurrence order and drops duplicate channel IDs so
/// traversal and wire output remain deterministic.
pub fn unique_channels(all: &[ChannelInfo]) -> Vec<ChannelInfo> {
    let mut seen = HashSet::with_capacity(all.len());
    let mut unique = Vec::with_capacity(all.len());
    for ch in all {
        if seen.insert(ch.channel_id) {
            unique.push(ch.clone());
        }
    }
    unique
}

/// Returns the channel IDs reachable from `root` (`0` = all channels).
/// Handles shuffled child-before-parent rows and cycles without looping.
pub fn subtree(all: &[ChannelInfo], root: i64) -> HashSet<i64> {
    subtree_canonical(&unique_channels(all), root)
}

fn subtree_canonical(all: &[ChannelInfo], root: i64) -> HashSet<i64> {
    let mut keep = HashSet::with_capacity(all.len());
    if root == 0 {
        for ch in all {
            keep.insert(ch.channel_id);
        }
        return keep;
    }
    let mut children: HashMap<i64, Vec<i64>> = HashMap::with_capacity(all.len());
    let mut found_root = false;
    for ch in all {
        children
            .entry(ch.parent_id)
            .or_default()
            .push(ch.channel_id);
        if ch.channel_id == root {
            found_root = true;
        }
    }
    if !found_root {
        return keep;
    }
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !keep.insert(id) {
            continue;
        }
        if let Some(kids) = children.get(&id) {
            stack.extend(kids.iter().copied());
        }
    }
    keep
}

/// Converts a slice of [`ChannelInfo`] into a filtered [`ListChannelsResponse`],
/// skipping negative or overflowing `max_clients` / `client_count` rows with
/// bounded non-sensitive warnings.
pub fn channel_list_response(channels: &[ChannelInfo], root: i64) -> ListChannelsResponse {
    let all = unique_channels(channels);
    let keep = subtree_canonical(&all, root);
    let mut resp = ListChannelsResponse::default();
    let mut warnings = 0usize;

    for ch in all {
        if !keep.contains(&ch.channel_id) {
            continue;
        }
        let max_clients = match isize::try_from(ch.max_clients)
            .ok()
            .and_then(|v| noxa_safecast::isize_to_i32(v).ok())
        {
            Some(v) if ch.max_clients >= 0 => v,
            _ => {
                warn_invalid_channel_row(ch.channel_id, "max_clients", &mut warnings);
                continue;
            }
        };
        let current_clients = match isize::try_from(ch.client_count)
            .ok()
            .and_then(|v| noxa_safecast::isize_to_i32(v).ok())
        {
            Some(v) if ch.client_count >= 0 => v,
            _ => {
                warn_invalid_channel_row(ch.channel_id, "current_clients", &mut warnings);
                continue;
            }
        };
        resp.channels.push(Channel {
            id: ch.channel_id.to_string(),
            name: ch.name,
            parent_id: format_int(ch.parent_id),
            max_clients,
            permanent: ch.channel_type == 2,
            current_clients,
            metadata: HashMap::new(),
        });
    }
    resp
}

fn warn_invalid_channel_row(channel_id: i64, field: &str, warnings: &mut usize) {
    if *warnings >= MAX_INVALID_CHANNEL_WARNINGS {
        return;
    }
    *warnings += 1;
    warn!(channel_id, field, "skipping invalid channel row");
}

pub fn role_change_from_proto(req: &ChangeRolesRequest) -> RoleChange {
    let r = req.role.as_ref();
    let ch = req.channel.as_ref();
    let mut change = RoleChange {
        kind: RoleChangeKind::from(req.kind.clone()),
        expected_revision: req.expected_revision,
        role_id: req.role_id,
        role_ids: req.role_ids.clone(),
        user_id: req.user_id,
        member_unique_id: String::new(),
        keep_deletion_protection: true,
        role: match r {
            Some(r) => Role {
                id: r.id,
                name: r.name.clone(),
                position: i64::from(r.position),
                color: r.color.clone(),
                icon: r.icon.clone(),
                icon_image: None,
                hoist: r.hoist,
                mentionable: r.mentionable,
                permissions: r
                    .permissions
                    .iter()
                    .cloned()
                    .map(Capability::from)
                    .collect(),
                deletion_protected: false,
            },
            None => Role::default(),
        },
        channel: match ch {
            Some(ch) => ChannelPolicy {
                system_kind: String::new(),
                channel_id: ch.channel_id,
                parent_id: ch.parent_id,
                synced: ch.synced,
                overrides: ch
                    .overrides
                    .iter()
                    .map(|o| RoleOverride {
                        role_id: o.role_id,
                        user_id: o.user_id,
                        capability: Capability::from(o.capability.clone()),
                        effect: OverrideEffect::from(o.effect.clone()),
                    })
                    .collect(),
            },
            None => ChannelPolicy::default(),
        },
    };
    // Ensure Vec fields stay empty rather than retaining capacity quirks.
    if change.role.permissions.is_empty() {
        change.role.permissions.clear();
    }
    change
}

pub fn channel_change_from_proto(req: &ChangeChannelRequest) -> RoleChannelChange {
    RoleChannelChange {
        kind: ChannelChangeKind::from(req.kind.clone()),
        expected_revision: req.expected_revision,
        channel_id: req.channel_id,
        parent_id: req.parent_id,
        sync_to_parent: req.sync_to_parent,
        channel_type: i64::from(req.channel_type),
        password: req.password.clone(),
        set_password: false,
        text_only: false,
        order_index: req.order_index,
        settings: req.settings.as_ref().map(|s| WireRoleChannelSettings {
            name: s.name.clone(),
            topic: s.topic.clone(),
            description: s.description.clone(),
            order_index: i64::from(s.order_index),
            max_clients: i64::from(s.max_clients),
            slow_mode_seconds: i64::from(s.slow_mode_seconds),
            opus_bitrate: i64::from(s.opus_bitrate),
            opus_fec: s.opus_fec,
            opus_dtx: s.opus_dtx,
            opus_stereo: s.opus_stereo,
        }),
        access: req.access.as_ref().map(|a| WireRoleChannelAccess {
            synced: a.synced,
            overrides: a
                .overrides
                .iter()
                .map(|o| RoleOverride {
                    role_id: o.role_id,
                    user_id: o.user_id,
                    capability: Capability::from(o.capability.clone()),
                    effect: OverrideEffect::from(o.effect.clone()),
                })
                .collect(),
        }),
    }
}

pub fn device_record(d: &DeviceInfo) -> DeviceRecord {
    DeviceRecord {
        device_id: d.device_id.clone(),
        kind: d.kind.clone(),
        name: d.name.clone(),
        fingerprint: d.fingerprint.clone(),
        first_device: d.first_device,
        approved_by: d.approved_by.clone(),
        created_at: d.created_at,
        last_seen_at: d.last_seen_at,
        revoked_at: d.revoked_at,
    }
}

fn capabilities_to_proto(values: &[Capability]) -> Vec<String> {
    values.iter().map(|c| c.as_str().to_string()).collect()
}

fn overrides_to_proto(values: &[RoleOverride]) -> Vec<ChannelRoleOverride> {
    values
        .iter()
        .map(|o| ChannelRoleOverride {
            role_id: o.role_id,
            user_id: o.user_id,
            capability: o.capability.as_str().to_string(),
            effect: o.effect.as_str().to_string(),
        })
        .collect()
}

fn channel_options_to_proto(values: &[RoleChannelOption]) -> Vec<ChannelManagementOption> {
    values
        .iter()
        .map(|o| ChannelManagementOption {
            id: o.id,
            name: o.name.clone(),
            can_sync: o.can_sync,
        })
        .collect()
}

pub fn role_state_to_proto(state: &RoleState) -> Result<GetRoleStateResponse, Status> {
    let p = &state.policy;
    let mut roles = Vec::with_capacity(p.roles.len());
    for r in &p.roles {
        if r.position < 0 || r.position > i64::from(i32::MAX) {
            return Err(Status::internal("role position exceeds protobuf range"));
        }
        roles.push(RoleDefinition {
            id: r.id,
            name: r.name.clone(),
            position: r.position as i32,
            color: r.color.clone(),
            icon: r.icon.clone(),
            hoist: r.hoist,
            mentionable: r.mentionable,
            permissions: capabilities_to_proto(&r.permissions),
        });
    }
    let members = p
        .members
        .iter()
        .map(|m| RoleAssignment {
            user_id: m.user_id,
            role_ids: m.role_ids.clone(),
        })
        .collect();
    let channels = p
        .channels
        .iter()
        .map(|ch| ChannelRoleAccess {
            channel_id: ch.channel_id,
            parent_id: ch.parent_id,
            synced: ch.synced,
            overrides: overrides_to_proto(&ch.overrides),
        })
        .collect();
    let capabilities = state
        .capabilities
        .iter()
        .map(|c| CapabilityDescriptor {
            key: c.key.as_str().to_string(),
            group: c.group.clone(),
            english: c.en.clone(),
            german: c.de.clone(),
            channel: c.channel,
            requires: capabilities_to_proto(&c.requires),
        })
        .collect();
    Ok(GetRoleStateResponse {
        parent_access_available: state.parent_access_available,
        effective_overrides: overrides_to_proto(&state.effective_overrides),
        parent_overrides: overrides_to_proto(&state.parent_overrides),
        actor_id: state.actor_id,
        policy: Some(RolePolicySnapshot {
            revision: p.revision,
            owner_id: p.owner_id,
            everyone_id: p.everyone_id,
            default_member_role_id: p.default_member_role_id,
            roles,
            members,
            channels,
        }),
        capabilities,
        manageable_role_ids: state.manageable_role_ids.clone(),
        grantable_capabilities: capabilities_to_proto(&state.grantable_capabilities),
    })
}

async fn run_bounded_op<T, F>(
    dur: Duration,
    force_stop_rx: &mut watch::Receiver<bool>,
    fut: F,
) -> Result<T, Status>
where
    F: Future<Output = Result<T, BackendError>>,
{
    if *force_stop_rx.borrow() {
        return Err(Status::unavailable("server shutting down"));
    }
    tokio::select! {
        biased;
        _ = wait_flag(force_stop_rx) => Err(Status::unavailable("server shutting down")),
        res = timeout(dur, fut) => match res {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(e)) => Err(role_status(e)),
            Err(_) => Err(Status::deadline_exceeded("context deadline exceeded")),
        }
    }
}

async fn finish_delivered_read(
    res: Result<(), Status>,
    responder: &RpcResponder,
) -> Result<(), Status> {
    res?;
    if !responder.is_done().await {
        return Err(Status::unavailable("protected response unavailable"));
    }
    Ok(())
}

async fn finish_delivered_read_with_err(
    res: Result<(), Status>,
    responder: &RpcResponder,
    err_slot: Arc<Mutex<Option<Status>>>,
) -> Result<(), Status> {
    if let Some(st) = err_slot.lock().expect("err_slot").take() {
        return Err(st);
    }
    finish_delivered_read(res, responder).await
}

/// Dispatches an authenticated, scope-checked `Control` unary RPC, delivering
/// protected read responses directly inside their `DeliverFn` callbacks while
/// holding the backend policy lease and enforcing `req_deadline` + forced
/// shutdown.
pub async fn dispatch_control_unary(
    full_method: &str,
    payload: &[u8],
    principal: &IntegrationPrincipal,
    backend: &Arc<dyn QueryBackend>,
    req_deadline: Option<Instant>,
    mut force_stop_rx: watch::Receiver<bool>,
    responder: &RpcResponder,
) -> Result<(), Status> {
    let read_dur = remaining_budget(req_deadline, Duration::from_secs(10))?;
    let mut_dur_10 = remaining_budget(req_deadline, Duration::from_secs(10))?;
    let mut_dur_30 = remaining_budget(req_deadline, Duration::from_secs(30))?;

    match full_method {
        CONTROL_LIST_CHANNELS => {
            let req = ListChannelsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let root = if req.root_channel_id.is_empty() {
                0
            } else {
                req.root_channel_id
                    .parse::<i64>()
                    .map_err(|_| Status::invalid_argument("root_channel_id must be numeric"))?
            };
            if root < 0 {
                return Err(Status::invalid_argument(
                    "root_channel_id must be nonnegative",
                ));
            }
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                backend.with_integration_snapshot(
                    principal,
                    Box::new(move |snap: TreeSnapshot| {
                        Box::pin(async move {
                            let mut channels = Vec::new();
                            fn visit(nodes: &[ChannelNode], out: &mut Vec<ChannelInfo>) {
                                for n in nodes {
                                    out.push(ChannelInfo {
                                        channel_id: n.channel.channel_id,
                                        parent_id: n.channel.parent_id,
                                        name: n.channel.name.clone(),
                                        topic: n.channel.topic.clone(),
                                        channel_type: n.channel.channel_type,
                                        max_clients: n.channel.max_clients,
                                        client_count: n.channel.client_count,
                                        opus_bitrate: n.channel.opus_bitrate,
                                        opus_fec: n.channel.opus_fec,
                                        opus_dtx: n.channel.opus_dtx,
                                        opus_stereo: n.channel.opus_stereo,
                                        slow_mode_seconds: n.channel.slow_mode_seconds,
                                    });
                                    visit(&n.children, out);
                                }
                            }
                            visit(&snap.root_channels, &mut channels);
                            let resp = channel_list_response(&channels, root);
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_LIST_CLIENTS => {
            let _req = ListClientsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                backend.with_integration_snapshot(
                    principal,
                    Box::new(move |snap: TreeSnapshot| {
                        Box::pin(async move {
                            let mut resp = ListClientsResponse::default();
                            let add = |clients: &[ClientInfo], out: &mut Vec<VisibleClient>| {
                                for c in clients {
                                    out.push(VisibleClient {
                                        client_id: c.client_id.clone(),
                                        unique_id: c.unique_id.clone(),
                                        nickname: c.nickname.clone(),
                                        channel_id: c.channel_id,
                                    });
                                }
                            };
                            add(&snap.unassigned_clients, &mut resp.clients);
                            fn visit(nodes: &[ChannelNode], out: &mut Vec<VisibleClient>) {
                                for n in nodes {
                                    for c in &n.clients {
                                        out.push(VisibleClient {
                                            client_id: c.client_id.clone(),
                                            unique_id: c.unique_id.clone(),
                                            nickname: c.nickname.clone(),
                                            channel_id: c.channel_id,
                                        });
                                    }
                                    visit(&n.children, out);
                                }
                            }
                            visit(&snap.root_channels, &mut resp.clients);
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_GET_CHANNEL_INFO => {
            let req = GetChannelInfoRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.channel_id <= 0 {
                return Err(Status::invalid_argument("channel_id must be positive"));
            }
            let target_id = req.channel_id;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                backend.with_integration_snapshot(
                    principal,
                    Box::new(move |snap: TreeSnapshot| {
                        Box::pin(async move {
                            let mut stack: Vec<&ChannelNode> = snap.root_channels.iter().collect();
                            while let Some(node) = stack.pop() {
                                if node.channel.channel_id == target_id {
                                    let resp = GetChannelInfoResponse {
                                        channel_id: node.channel.channel_id,
                                        parent_id: node.channel.parent_id,
                                        name: node.channel.name.clone(),
                                        topic: node.channel.topic.clone(),
                                        channel_type: node.channel.channel_type,
                                        max_clients: node.channel.max_clients,
                                        current_clients: node.channel.client_count,
                                        opus_bitrate: node.channel.opus_bitrate,
                                        opus_fec: node.channel.opus_fec,
                                        opus_dtx: node.channel.opus_dtx,
                                        opus_stereo: node.channel.opus_stereo,
                                        slow_mode_seconds: node.channel.slow_mode_seconds,
                                    };
                                    return resp_sender.deliver_proto(&resp).await;
                                }
                                stack.extend(node.children.iter());
                            }
                            Err(BackendError::RoleForbidden)
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_CHANGE_ROLES => {
            let b = backend
                .role_management()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ChangeRolesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.expected_revision <= 0 {
                return Err(Status::invalid_argument(
                    "expected_revision must be positive",
                ));
            }
            let change = role_change_from_proto(&req);
            let result = run_bounded_op(
                mut_dur_30,
                &mut force_stop_rx,
                b.change_integration_roles(principal, change),
            )
            .await?;
            responder
                .deliver_proto(&ChangeRolesResponse {
                    revision: result.revision,
                    created_role_id: result.created_role_id,
                    enforcement_pending: result.enforcement_pending,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_GET_ROLE_STATE => {
            let b = backend
                .role_management()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = GetRoleStateRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.channel_id < 0 {
                return Err(Status::invalid_argument("channel_id must be nonnegative"));
            }
            let err_slot = Arc::new(Mutex::new(None::<Status>));
            let err_cb = Arc::clone(&err_slot);
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_role_state(
                    principal,
                    req.channel_id,
                    Box::new(move |state: RoleState| {
                        Box::pin(async move {
                            match role_state_to_proto(&state) {
                                Ok(resp) => resp_sender.deliver_proto(&resp).await,
                                Err(status) => {
                                    *err_cb.lock().expect("err_slot") = Some(status);
                                    Ok(())
                                }
                            }
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read_with_err(res, responder, err_slot).await
        }
        CONTROL_LIST_ROLE_MEMBERS => {
            let b = backend
                .role_inspection()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ListRoleMembersRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.expected_revision <= 0
                || req.channel_id < 0
                || req.after_id < 0
                || req.search.len() > 100
            {
                return Err(Status::invalid_argument("invalid member query"));
            }
            let q = MemberQuery {
                channel_id: req.channel_id,
                expected_revision: req.expected_revision,
                search: req.search,
                after_id: req.after_id,
            };
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_role_members(
                    principal,
                    q,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let resp = ListRoleMembersResponse {
                                revision: page.revision,
                                more: page.more,
                                entries: page
                                    .entries
                                    .into_iter()
                                    .map(|m| RoleMemberIdentity {
                                        user_id: m.user_id,
                                        unique_id: m.unique_id,
                                        nickname: m.nickname,
                                        role_ids: m.role_ids,
                                        manageable: m.manageable,
                                    })
                                    .collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_CHECK_ACCESS => {
            let b = backend
                .role_inspection()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = CheckAccessRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.expected_revision <= 0
                || req.channel_id < 0
                || req.user_id < 0
                || req.capability.is_empty()
            {
                return Err(Status::invalid_argument("invalid access query"));
            }
            let check = AccessCheck {
                user_id: req.user_id,
                channel_id: req.channel_id,
                capability: Capability::from(req.capability),
                expected_revision: req.expected_revision,
            };
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_access_check(
                    principal,
                    check,
                    Box::new(move |result| {
                        Box::pin(async move {
                            let d = result.decision;
                            let resp = CheckAccessResponse {
                                can_manage_member: result.can_manage_member,
                                decision: Some(RoleAccessDecision {
                                    allowed: d.allowed,
                                    reason: d.reason.as_str().to_string(),
                                    role_ids: d.role_ids,
                                    channel_id: d.channel_id,
                                    requirement: d
                                        .requirement
                                        .map(|c| c.as_str().to_string())
                                        .unwrap_or_default(),
                                    revision: d.revision,
                                }),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_GET_CHANNEL_OPTIONS => {
            let b = backend
                .role_channels()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = GetChannelOptionsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.kind.is_empty() || req.channel_id < 0 {
                return Err(Status::invalid_argument("invalid channel query"));
            }
            let q = RoleChannelQuery {
                kind: ChannelChangeKind::from(req.kind),
                channel_id: req.channel_id,
            };
            let err_slot = Arc::new(Mutex::new(None::<Status>));
            let err_cb = Arc::clone(&err_slot);
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_channel_state(
                    principal,
                    q,
                    Box::new(move |state| {
                        Box::pin(async move {
                            let s = state.settings;
                            if s.order_index < i64::from(i32::MIN)
                                || s.order_index > i64::from(i32::MAX)
                                || s.max_clients < 0
                                || s.max_clients > i64::from(i32::MAX)
                                || s.slow_mode_seconds < 0
                                || s.slow_mode_seconds > i64::from(i32::MAX)
                                || s.opus_bitrate < 0
                                || s.opus_bitrate > i64::from(i32::MAX)
                            {
                                *err_cb.lock().expect("err_slot") = Some(Status::internal(
                                    "channel settings exceed protobuf range",
                                ));
                                return Ok(());
                            }
                            let resp = GetChannelOptionsResponse {
                                revision: state.revision,
                                channel_id: state.channel_id,
                                name: state.name,
                                affected_channels: state.affected_channels,
                                can_create_permanent: state.can_create_permanent,
                                can_create_temporary: state.can_create_temporary,
                                can_manage_access: state.can_manage_access,
                                everyone_id: state.everyone_id,
                                roles: channel_options_to_proto(&state.roles),
                                grantable_capabilities: capabilities_to_proto(
                                    &state.grantable_capabilities,
                                ),
                                destinations: channel_options_to_proto(&state.destinations),
                                settings: Some(RoleChannelSettings {
                                    name: s.name,
                                    topic: s.topic,
                                    description: s.description,
                                    order_index: s.order_index as i32,
                                    max_clients: s.max_clients as i32,
                                    slow_mode_seconds: s.slow_mode_seconds as i32,
                                    opus_bitrate: s.opus_bitrate as i32,
                                    opus_fec: s.opus_fec,
                                    opus_dtx: s.opus_dtx,
                                    opus_stereo: s.opus_stereo,
                                }),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read_with_err(res, responder, err_slot).await
        }
        CONTROL_CHANGE_CHANNEL => {
            let b = backend
                .role_channels()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ChangeChannelRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.expected_revision <= 0 {
                return Err(Status::invalid_argument(
                    "expected_revision must be positive",
                ));
            }
            let change = channel_change_from_proto(&req);
            let result = run_bounded_op(
                mut_dur_30,
                &mut force_stop_rx,
                b.change_integration_channel(principal, change),
            )
            .await?;
            responder
                .deliver_proto(&ChangeChannelResponse {
                    revision: result.revision,
                    channel_id: result.channel_id,
                    enforcement_pending: result.enforcement_pending,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_SET_MEMBER_VOICE => {
            let b = backend
                .role_voice()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = SetMemberVoiceRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.client_id.is_empty()
                || req.channel_id <= 0
                || (req.muted.is_none() && req.deafened.is_none())
            {
                return Err(Status::invalid_argument(
                    "client_id, channel_id and at least one voice flag are required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.set_integration_member_voice(
                    principal,
                    MemberVoiceSet {
                        client_id: req.client_id,
                        channel_id: req.channel_id,
                        muted: req.muted,
                        deafened: req.deafened,
                    },
                ),
            )
            .await?;
            responder
                .deliver_proto(&SetMemberVoiceResponse {
                    revision: result.revision,
                    client_id: result.client_id,
                    channel_id: result.channel_id,
                    muted: result.muted,
                    deafened: result.deafened,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_MOVE_MEMBER => {
            let b = backend
                .role_member_move()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = MoveMemberRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.client_id.is_empty() || req.channel_id <= 0 {
                return Err(Status::invalid_argument(
                    "client_id and destination channel_id are required",
                ));
            }
            run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.move_integration_member(
                    principal,
                    MoveClient {
                        ack_requested: false,
                        client_id: req.client_id.clone(),
                        channel_id: req.channel_id,
                    },
                ),
            )
            .await?;
            responder
                .deliver_proto(&MoveMemberResponse {
                    client_id: req.client_id,
                    channel_id: req.channel_id,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_DISCONNECT_MEMBER => {
            let b = backend
                .role_member_disconnect()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = DisconnectMemberRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.client_id.is_empty() || req.channel_id <= 0 || req.reason.len() > 4096 {
                return Err(Status::invalid_argument(
                    "client_id, current channel_id and a reason of at most 4096 bytes are required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.disconnect_integration_member(
                    principal,
                    MemberDisconnect {
                        client_id: req.client_id,
                        channel_id: req.channel_id,
                        reason: req.reason,
                    },
                ),
            )
            .await?;
            responder
                .deliver_proto(&DisconnectMemberResponse {
                    client_id: result.client_id,
                    channel_id: result.channel_id,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_KICK_MEMBER => {
            let b = backend
                .role_member_removal()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = KickMemberRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.client_id.is_empty() || req.reason.len() > 4096 {
                return Err(Status::invalid_argument(
                    "client_id and a reason of at most 4096 bytes are required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_30,
                &mut force_stop_rx,
                b.kick_integration_member(
                    principal,
                    MemberKick {
                        client_id: req.client_id,
                        reason: req.reason,
                    },
                ),
            )
            .await?;
            responder
                .deliver_proto(&KickMemberResponse {
                    client_id: result.client_id,
                    cleanup_pending: result.cleanup_pending,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_BAN_MEMBER => {
            let b = backend
                .role_member_removal()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = BanMemberRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.client_id.is_empty()
                || req.reason.len() > 4096
                || req.duration_seconds < 0
                || req.duration_seconds > MAX_BAN_DURATION_SECONDS
            {
                return Err(Status::invalid_argument(
                    "client_id, valid duration_seconds and a reason of at most 4096 bytes are required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_30,
                &mut force_stop_rx,
                b.ban_integration_member(
                    principal,
                    MemberBan {
                        client_id: req.client_id,
                        reason: req.reason,
                        duration_seconds: req.duration_seconds,
                    },
                ),
            )
            .await?;
            let persistence = if result.persistence == BAN_SAVED {
                BanPersistenceProto::Saved as i32
            } else {
                BanPersistenceProto::Unconfirmed as i32
            };
            responder
                .deliver_proto(&BanMemberResponse {
                    unique_id: result.unique_id,
                    persistence,
                    expires_at: result.expires_at,
                    cleanup_pending: result.cleanup_pending,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_GET_SERVER_INFO => {
            let b = backend
                .role_metadata()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let _req = GetServerInfoRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_server_info(
                    principal,
                    Box::new(move |info| {
                        Box::pin(async move {
                            let resp = GetServerInfoResponse {
                                name: info.name,
                                version: info.version,
                                platform: info.platform,
                                uptime_seconds: info.uptime_seconds,
                                clients_online: info.clients_online,
                                channels_online: info.channels_online,
                                max_clients: info.max_clients,
                                motd: info.motd,
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_GET_CLIENT_INFO => {
            let b = backend
                .role_metadata()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = GetClientInfoRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.client_id.is_empty() {
                return Err(Status::invalid_argument("client_id required"));
            }
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_client_info(
                    principal,
                    &req.client_id,
                    Box::new(move |info| {
                        Box::pin(async move {
                            let resp = GetClientInfoResponse {
                                client_id: info.client_id,
                                unique_id: info.unique_id,
                                nickname: info.nickname,
                                channel_id: info.channel_id,
                                connected_at: info.connected_at,
                                idle_seconds: info.idle_seconds,
                                ping_ms: info.ping_ms,
                                ip: info.ip,
                                port: info.port,
                                bytes_in: info.bytes_in,
                                bytes_out: info.bytes_out,
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_GET_SERVER_CONFIG => {
            let b = backend
                .role_metadata()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let _req = GetServerConfigRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_server_config(
                    principal,
                    Box::new(move |info| {
                        Box::pin(async move {
                            let resp = GetServerConfigResponse {
                                max_clients: info.max_clients,
                                client_timeout_seconds: info.client_timeout_seconds,
                                opus_bitrate: info.opus_bitrate,
                                opus_fec: info.opus_fec,
                                opus_dtx: info.opus_dtx,
                                opus_stereo: info.opus_stereo,
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_SET_SERVER_CONFIG => {
            let b = backend
                .role_config()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = SetServerConfigRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.max_clients < 0 || req.client_timeout_seconds < 0 || req.opus_bitrate < 0 {
                return Err(Status::invalid_argument(
                    "invalid server configuration limits",
                ));
            }
            let cfg = ServerConfig {
                max_clients: i64::from(req.max_clients),
                client_timeout_seconds: i64::from(req.client_timeout_seconds),
                opus_bitrate: i64::from(req.opus_bitrate),
                opus_fec: req.opus_fec,
                opus_dtx: req.opus_dtx,
                opus_stereo: req.opus_stereo,
                media_limits_management: false,
            };
            if !cfg.valid_limits() {
                return Err(Status::invalid_argument(
                    "invalid server configuration limits",
                ));
            }
            let saved = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.set_integration_server_config(principal, cfg),
            )
            .await?;
            responder
                .deliver_proto(&SetServerConfigResponse {
                    max_clients: saved.max_clients,
                    client_timeout_seconds: saved.client_timeout_seconds,
                    opus_bitrate: saved.opus_bitrate,
                    opus_fec: saved.opus_fec,
                    opus_dtx: saved.opus_dtx,
                    opus_stereo: saved.opus_stereo,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_GET_MEDIA_LIMITS => {
            let b = backend
                .role_media_limits()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let _req = GetMediaLimitsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_media_limits(
                    principal,
                    Box::new(move |ml| {
                        Box::pin(async move {
                            let resp = GetMediaLimitsResponse {
                                video_max_bitrate: ml.limits.video_max_bitrate,
                                video_max_width: ml.limits.video_max_width,
                                video_max_height: ml.limits.video_max_height,
                                revision: ml.revision.to_string(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_SET_MEDIA_LIMITS => {
            let b = backend
                .role_media_limits()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = SetMediaLimitsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.video_max_bitrate < 0
                || req.video_max_bitrate > 100_000_000
                || req.video_max_width < 0
                || req.video_max_width > 16383
                || req.video_max_height < 0
                || req.video_max_height > 16383
            {
                return Err(Status::invalid_argument("invalid media limits"));
            }
            let limits = MediaLimits {
                video_max_bitrate: req.video_max_bitrate,
                video_max_width: req.video_max_width,
                video_max_height: req.video_max_height,
            };
            if !limits.valid() {
                return Err(Status::invalid_argument("invalid media limits"));
            }
            let saved = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.set_integration_media_limits(principal, limits),
            )
            .await?;
            responder
                .deliver_proto(&SetMediaLimitsResponse {
                    video_max_bitrate: saved.limits.video_max_bitrate,
                    video_max_width: saved.limits.video_max_width,
                    video_max_height: saved.limits.video_max_height,
                    revision: saved.revision.to_string(),
                })
                .await
                .map_err(role_status)
        }
        CONTROL_GET_CHAT_FILTERS => {
            let b = backend
                .role_filters()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let _req = GetChatFiltersRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_chat_filters(
                    principal,
                    Box::new(move |f| {
                        Box::pin(async move {
                            let resp = GetChatFiltersResponse {
                                word_filter: f.word_filter,
                                link_blacklist: f.link_blacklist,
                                link_whitelist: f.link_whitelist,
                                from_config: f.from_config,
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_SET_CHAT_FILTERS => {
            let b = backend
                .role_filters()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = SetChatFiltersRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let patch = ChatFilterSet {
                word_filter: req.word_filter,
                link_blacklist: req.link_blacklist,
                link_whitelist: req.link_whitelist,
            };
            if !patch.valid_lists()
                || (patch.word_filter.is_none()
                    && patch.link_blacklist.is_none()
                    && patch.link_whitelist.is_none())
            {
                return Err(Status::invalid_argument(
                    "at least one filter list required, each at most 4096 bytes",
                ));
            }
            let saved = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.set_integration_chat_filters(principal, patch),
            )
            .await?;
            responder
                .deliver_proto(&SetChatFiltersResponse {
                    word_filter: saved.word_filter,
                    link_blacklist: saved.link_blacklist,
                    link_whitelist: saved.link_whitelist,
                    from_config: saved.from_config,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_SET_SERVER_TEXT => {
            let b = backend
                .role_text()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = SetServerTextRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let request = ServerTextSet {
                key: req.key,
                value: req.value,
            };
            if !request.valid() {
                return Err(Status::invalid_argument(
                    "supported key and valid text required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.set_integration_server_text(principal, request),
            )
            .await?;
            responder
                .deliver_proto(&SetServerTextResponse {
                    key: result.key,
                    content_hash: result.content_hash,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_LIST_CUSTOM_METADATA => {
            let b = backend
                .role_custom_metadata()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ListCustomMetadataRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.limit < 0 {
                return Err(Status::invalid_argument("invalid custom metadata page"));
            }
            let q = CustomMetadataQuery {
                unique_id: req.unique_id,
                after_key: req.after_key,
                limit: i64::from(req.limit),
            };
            if !q.valid() {
                return Err(Status::invalid_argument("invalid custom metadata page"));
            }
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_custom_metadata(
                    principal,
                    q,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let resp = ListCustomMetadataResponse {
                                unique_id: page.unique_id,
                                next_after_key: page.next_after_key,
                                entries: page
                                    .entries
                                    .into_iter()
                                    .map(|e| CustomMetadataEntry {
                                        key: e.key,
                                        value: e.value,
                                    })
                                    .collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_CHANGE_CUSTOM_METADATA => {
            let b = backend
                .role_custom_metadata()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ChangeCustomMetadataRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let change = CustomMetadataChange {
                unique_id: req.unique_id,
                key: req.key,
                value: req.value,
                delete: req.delete,
            };
            if !change.valid() {
                return Err(Status::invalid_argument(
                    "exact subject/key and one metadata action required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.change_integration_custom_metadata(principal, change),
            )
            .await?;
            responder
                .deliver_proto(&ChangeCustomMetadataResponse {
                    unique_id: result.unique_id,
                    key: result.key,
                    deleted: result.deleted,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_LIST_BANS => {
            let b = backend
                .role_bans()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ListBansRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.before_id < 0 || req.limit < 0 || req.limit > 100 {
                return Err(Status::invalid_argument(
                    "before_id must be nonnegative and limit between 0 and 100",
                ));
            }
            let q = BanQuery {
                before_id: req.before_id,
                limit: i64::from(req.limit),
            };
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_bans(
                    principal,
                    q,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let resp = ListBansResponse {
                                next_before_id: page.next_before_id,
                                bans: page
                                    .bans
                                    .into_iter()
                                    .map(|ban| BanRecord {
                                        id: ban.id,
                                        r#type: ban.ban_type,
                                        value: ban.value,
                                        reason: ban.reason,
                                        banned_by: ban.banned_by,
                                        created_at: ban.created_at,
                                        expires_at: ban.expires_at,
                                    })
                                    .collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_LIST_DEVICES => {
            let b = backend
                .role_devices()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ListDevicesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let dev_req = IntegrationDeviceRequest {
                action: "list".into(),
                unique_id: req.unique_id,
                device_id: String::new(),
                keep: String::new(),
            };
            if !dev_req.valid() {
                return Err(Status::invalid_argument(
                    "unique_id is required; revoke also requires device_id",
                ));
            }
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_devices(
                    principal,
                    dev_req,
                    Box::new(move |result| {
                        Box::pin(async move {
                            let resp = ListDevicesResponse {
                                unique_id: result.unique_id,
                                devices: result.devices.iter().map(device_record).collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_REVOKE_DEVICE => {
            let b = backend
                .role_devices()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = RevokeDeviceRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let dev_req = IntegrationDeviceRequest {
                action: "revoke".into(),
                unique_id: req.unique_id,
                device_id: req.device_id,
                keep: String::new(),
            };
            if !dev_req.valid() {
                return Err(Status::invalid_argument(
                    "unique_id is required; revoke also requires device_id",
                ));
            }
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_devices(
                    principal,
                    dev_req,
                    Box::new(move |result| {
                        Box::pin(async move {
                            let resp = RevokeDeviceResponse {
                                unique_id: result.unique_id,
                                devices: result.devices.iter().map(device_record).collect(),
                                revoked: result.revoked.iter().map(device_record).collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_RESET_DEVICES => {
            let b = backend
                .role_devices()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ResetDevicesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let dev_req = IntegrationDeviceRequest {
                action: "reset".into(),
                unique_id: req.unique_id,
                device_id: String::new(),
                keep: req.keep_device_id,
            };
            if !dev_req.valid() {
                return Err(Status::invalid_argument(
                    "unique_id is required; revoke also requires device_id",
                ));
            }
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_devices(
                    principal,
                    dev_req,
                    Box::new(move |result| {
                        Box::pin(async move {
                            let resp = ResetDevicesResponse {
                                unique_id: result.unique_id,
                                devices: result.devices.iter().map(device_record).collect(),
                                revoked: result.revoked.iter().map(device_record).collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_LIST_AUDIT_LOG => {
            let b = backend
                .role_audit()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ListAuditLogRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.before_id < 0 || req.limit < 0 || req.limit > 200 {
                return Err(Status::invalid_argument(
                    "before_id must be nonnegative and limit between 0 and 200",
                ));
            }
            let q = AuditLog {
                before_id: req.before_id,
                limit: i64::from(req.limit),
            };
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_audit(
                    principal,
                    q,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let resp = ListAuditLogResponse {
                                entries: page
                                    .entries
                                    .into_iter()
                                    .map(|e| AuditLogRecord {
                                        id: e.id,
                                        actor: e.actor,
                                        action: e.action,
                                        target: e.target,
                                        detail: e.detail,
                                        created_at: e.created_at,
                                        restricted: e.restricted,
                                        structured: e.structured,
                                    })
                                    .collect(),
                                capabilities: page
                                    .capabilities
                                    .into_iter()
                                    .map(|c| CapabilityDescriptor {
                                        key: c.key.as_str().to_string(),
                                        group: c.group,
                                        english: c.en,
                                        german: c.de,
                                        channel: c.channel,
                                        requires: capabilities_to_proto(&c.requires),
                                    })
                                    .collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_LIST_COMPLAINTS => {
            let b = backend
                .role_complaints()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ListComplaintsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.after_id < 0 || req.limit < 0 || req.limit > 100 {
                return Err(Status::invalid_argument("invalid complaint page"));
            }
            let q = ComplaintQuery {
                after_id: req.after_id,
                limit: i64::from(req.limit),
            };
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_complaints(
                    principal,
                    q,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let resp = ListComplaintsResponse {
                                next_after_id: page.next_after_id,
                                entries: page
                                    .entries
                                    .into_iter()
                                    .map(|e| ComplaintRecord {
                                        id: e.id,
                                        target_unique_id: e.entry.target_unique_id,
                                        target_nickname: e.entry.target_nickname,
                                        from_unique_id: e.entry.from_unique_id,
                                        from_nickname: e.entry.from_nickname,
                                        reason: e.entry.reason,
                                        created_at: e.entry.created_at,
                                    })
                                    .collect(),
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_CLEAR_COMPLAINTS => {
            let b = backend
                .role_complaints()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = ClearComplaintsRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            if req.target_unique_id.is_empty() {
                return Err(Status::invalid_argument("target_unique_id required"));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.clear_integration_complaints(
                    principal,
                    ComplaintClear {
                        target_unique_id: req.target_unique_id,
                        from_unique_id: req.from_unique_id,
                    },
                ),
            )
            .await?;
            responder
                .deliver_proto(&ClearComplaintsResponse {
                    deleted: result.deleted,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_GET_SERVER_RULES => {
            let b = backend
                .role_rules()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let _req = GetServerRulesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let resp_sender = responder.clone();
            let res = run_bounded_op(
                read_dur,
                &mut force_stop_rx,
                b.with_integration_rules(
                    principal,
                    Box::new(move |rules| {
                        Box::pin(async move {
                            let resp = GetServerRulesResponse {
                                text: rules.text,
                                hash: rules.hash,
                                accepted_clients: rules.accepted_clients,
                            };
                            resp_sender.deliver_proto(&resp).await
                        })
                    }),
                ),
            )
            .await;
            finish_delivered_read(res, responder).await
        }
        CONTROL_BULK_DELETE_MESSAGES => {
            let b = backend
                .role_bots()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = BulkDeleteMessagesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let request = MessageBulkDelete {
                channel_id: req.channel_id,
                message_ids: req.message_ids,
            };
            if !request.valid() {
                return Err(Status::invalid_argument(
                    "channel_id and 1-100 unique positive message_ids required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_30,
                &mut force_stop_rx,
                b.bulk_delete_integration_messages(principal, request),
            )
            .await?;
            responder
                .deliver_proto(&BulkDeleteMessagesResponse {
                    deleted_ids: result.deleted,
                    not_found_ids: result.not_found,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_GET_INTEGRATION_SCOPES => {
            let b = backend
                .role_bots()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = GetIntegrationScopesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let request = IntegrationScopesQuery {
                unique_id: req.unique_id,
            };
            if !request.valid() {
                return Err(Status::invalid_argument("unique_id required"));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.get_integration_scopes(principal, request),
            )
            .await?;
            responder
                .deliver_proto(&GetIntegrationScopesResponse {
                    unique_id: result.unique_id,
                    full: result.full,
                    scopes: result.scopes,
                })
                .await
                .map_err(role_status)
        }
        CONTROL_SET_INTEGRATION_SCOPES => {
            let b = backend
                .role_bots()
                .ok_or_else(|| Status::failed_precondition("role integration required"))?;
            let req = SetIntegrationScopesRequest::decode(payload)
                .map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))?;
            let scopes = if req.full && req.scopes.is_empty() {
                None
            } else {
                Some(req.scopes)
            };
            let request = IntegrationScopesSet {
                unique_id: req.unique_id,
                full: req.full,
                scopes,
            };
            if !request.valid() {
                return Err(Status::invalid_argument(
                    "unique_id and either scopes or full required",
                ));
            }
            let result = run_bounded_op(
                mut_dur_10,
                &mut force_stop_rx,
                b.set_integration_scopes(principal, request),
            )
            .await?;
            responder
                .deliver_proto(&SetIntegrationScopesResponse {
                    unique_id: result.unique_id,
                    full: result.full,
                    scopes: result.scopes,
                })
                .await
                .map_err(role_status)
        }
        _ => Err(Status::failed_precondition(
            "RPC unavailable with roles-v1 authorization",
        )),
    }
}
