//! Role management, inspection, audit projection, ban removal, guest enrollment,
//! client metadata, and avatar visibility handlers (ports `roles.go`,
//! `role_access.go`, `role_audit.go`, `role_ban_remove.go`, `role_guest.go`,
//! `role_metadata.go`, and `role_assets.go`).

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use noxa_authorization::{
    Authority, Background, Capability, CommitError, Context as AuthContext, Error as AuthzError,
    MemberIdentity, MemberPage, MemberQuery, PolicyBackend, RoleChange, RoleChangeKind,
    RoleEvaluator, RolePolicy, apply_role_change, capabilities as authz_capabilities,
};
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditEntry as WireAuditEntry, AuditLog, AuditLogResponse,
    AvatarGet, BanRemove, ClientInfoQuery, ClientInfoResponse, Frame, MSG_ACCESS_CHECK_RESULT,
    MSG_AUDIT_LOG_RESPONSE, MSG_CLIENT_INFO_RESPONSE, MSG_ROLE_BAN_REMOVED, MSG_ROLE_CHANGE_RESULT,
    MSG_ROLE_MEMBERS, MSG_ROLE_STATE, MessageType, RoleBanRemoved, RoleChangeResult, RoleQuery,
    RoleState, VoiceDiagnostics, decode,
};
use noxa_store::{AuditEntry as StoreAuditEntry, BanRecord, Complaint, CustomEntry, Device, Store};
use time::OffsetDateTime;
use tokio::sync::RwLock as AsyncRwLock;

use crate::deps::{BackendError, RoleAuthorityBackend};
use crate::hub::{
    Client, DispatchError, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, TcpServer,
};
use crate::role_admin_ext::RolesAdminExtension;

/// Boxed async future used by authority mutation hooks.
pub type RoleFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Synchronous non-blocking policy check closure (`TryWithPolicy`).
pub type PolicyEffectFn<'a> = Box<dyn FnOnce(&RoleEvaluator) -> Result<(), AuthzError> + Send + 'a>;

/// Validation callback invoked under the exclusive policy barrier before any
/// storage mutation is attempted.
pub type PolicyValidateFn<'a> =
    Box<dyn FnOnce() -> RoleFuture<'a, Result<(), AuthzError>> + Send + 'a>;

/// Lifecycle commit callback invoked under the exclusive policy barrier.
pub type PolicyCommitFn<'a> =
    Box<dyn FnOnce() -> RoleFuture<'a, Result<RolePolicy, CommitError>> + Send + 'a>;

/// Timeout for bounded role mutations (`roles.go`).
pub const ROLE_MUTATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for one policy read lease (`role_access.go`).
pub const ROLE_POLICY_LEASE_TIMEOUT: Duration = Duration::from_secs(10);

struct DeadlineAuthContext(Instant);

impl DeadlineAuthContext {
    fn new(timeout: Duration) -> Self {
        Self(Instant::now() + timeout)
    }
}

impl AuthContext for DeadlineAuthContext {
    fn check(&self) -> Result<(), AuthzError> {
        if Instant::now() < self.0 {
            Ok(())
        } else {
            Err(AuthzError::DeadlineExceeded)
        }
    }
}

/// Full role-policy authority contract supporting shared reads, non-blocking
/// packet checks (`try_with_policy`), exclusive revocation leases, validated
/// role mutations, and lifecycle policy commits (mirrors Go's
/// `*authorization.Authority`).
#[async_trait]
pub trait RolePolicyAuthority: RoleAuthorityBackend + Send + Sync {
    /// Non-blocking snapshot check for real-time media packets (`TryWithPolicy`).
    fn try_with_policy(&self, effect: PolicyEffectFn<'_>) -> Result<(), AuthzError>;

    /// Acquires the exclusive policy gate to execute a revocation or session
    /// teardown without advancing the policy revision.
    async fn acquire_exclusive_policy(
        &self,
    ) -> Result<(RoleEvaluator, ExclusivePolicyGuard), AuthzError>;

    /// Commits a `RoleChange` after running optional `validate` under the
    /// exclusive policy gate.
    async fn change_role_policy_validated<'a>(
        &'a self,
        actor_id: i64,
        change: RoleChange,
        validate: Option<PolicyValidateFn<'a>>,
    ) -> Result<RolePolicy, AuthzError>;

    /// Commits an arbitrary lifecycle mutation (channel tree change or guest
    /// enrollment) under the exclusive policy gate.
    async fn change_lifecycle_policy_validated<'a>(
        &'a self,
        expected_revision: i64,
        validate: Option<PolicyValidateFn<'a>>,
        commit: PolicyCommitFn<'a>,
    ) -> Result<RolePolicy, AuthzError>;

    /// Reloads the policy from backing storage and re-runs reconciliation.
    async fn reload(&self) -> Result<(), AuthzError>;
}

/// RAII guard keeping an exclusive policy lease active until dropped.
pub struct ExclusivePolicyGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// Production [`RolePolicyAuthority`] bridging `Arc<noxa_authorization::Authority<B, R>>`
/// with async handlers without holding a sync lock across `.await`.
pub struct FullAuthorityHandle<B, R> {
    inner: Arc<Authority<B, R>>,
    exclusive_gate: Arc<tokio::sync::Semaphore>,
}

impl<B, R> FullAuthorityHandle<B, R> {
    #[must_use]
    pub fn new(inner: Arc<Authority<B, R>>) -> Self {
        Self {
            inner,
            exclusive_gate: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    #[must_use]
    pub fn inner(&self) -> &Arc<Authority<B, R>> {
        &self.inner
    }
}

#[async_trait]
impl<B, R> RoleAuthorityBackend for FullAuthorityHandle<B, R>
where
    B: PolicyBackend + Send + Sync + 'static,
    R: Fn(&dyn AuthContext, &RoleEvaluator, &RoleEvaluator) -> Result<(), AuthzError>
        + Send
        + Sync
        + 'static,
{
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        self.inner.with_policy(&Background, |e| {
            RoleEvaluator::new(e.policy().clone()).map_err(AuthzError::from)
        })
    }

    async fn refresh_if_changed(
        &self,
        user_id: i64,
        no_live_session: bool,
    ) -> Result<(), AuthzError> {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let ctx = DeadlineAuthContext::new(ROLE_POLICY_LEASE_TIMEOUT);
            let check = move |_: i64| no_live_session;
            inner.refresh_if_changed(&ctx, user_id, Some(&check))
        })
        .await
        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
    }
}

#[async_trait]
impl<B, R> RolePolicyAuthority for FullAuthorityHandle<B, R>
where
    B: PolicyBackend + Send + Sync + 'static,
    R: Fn(&dyn AuthContext, &RoleEvaluator, &RoleEvaluator) -> Result<(), AuthzError>
        + Send
        + Sync
        + 'static,
{
    fn try_with_policy(&self, effect: PolicyEffectFn<'_>) -> Result<(), AuthzError> {
        self.inner.try_with_policy(effect)
    }

    async fn acquire_exclusive_policy(
        &self,
    ) -> Result<(RoleEvaluator, ExclusivePolicyGuard), AuthzError> {
        let permit = tokio::time::timeout(
            ROLE_POLICY_LEASE_TIMEOUT,
            Arc::clone(&self.exclusive_gate).acquire_owned(),
        )
        .await
        .map_err(|_| AuthzError::DeadlineExceeded)?
        .map_err(|_| AuthzError::Unavailable(None))?;
        let inner = Arc::clone(&self.inner);
        let evaluator = tokio::task::spawn_blocking(move || {
            let ctx = DeadlineAuthContext::new(ROLE_POLICY_LEASE_TIMEOUT);
            inner.with_exclusive_policy(&ctx, |e| {
                RoleEvaluator::new(e.policy().clone()).map_err(AuthzError::from)
            })
        })
        .await
        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))??;
        Ok((evaluator, ExclusivePolicyGuard { _permit: permit }))
    }

    async fn change_role_policy_validated<'a>(
        &'a self,
        actor_id: i64,
        change: RoleChange,
        validate: Option<PolicyValidateFn<'a>>,
    ) -> Result<RolePolicy, AuthzError> {
        let _permit = tokio::time::timeout(
            ROLE_MUTATION_TIMEOUT,
            Arc::clone(&self.exclusive_gate).acquire_owned(),
        )
        .await
        .map_err(|_| AuthzError::DeadlineExceeded)?
        .map_err(|_| AuthzError::Unavailable(None))?;
        if let Some(validate_fn) = validate {
            validate_fn().await?;
        }
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let ctx = DeadlineAuthContext::new(ROLE_MUTATION_TIMEOUT);
            inner.change_role_policy_validated(&ctx, actor_id, &change, None)
        })
        .await
        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
    }

    async fn change_lifecycle_policy_validated<'a>(
        &'a self,
        expected_revision: i64,
        validate: Option<PolicyValidateFn<'a>>,
        commit: PolicyCommitFn<'a>,
    ) -> Result<RolePolicy, AuthzError> {
        let _permit = tokio::time::timeout(
            ROLE_MUTATION_TIMEOUT,
            Arc::clone(&self.exclusive_gate).acquire_owned(),
        )
        .await
        .map_err(|_| AuthzError::DeadlineExceeded)?
        .map_err(|_| AuthzError::Unavailable(None))?;
        if let Some(validate_fn) = validate {
            validate_fn().await?;
        }
        // Check revision before invoking the async commit closure, then hand
        // the committed policy to `Authority` so reconciliation & publication
        // run atomically under `Authority`'s gate.
        let current_rev = self.evaluator()?.policy().revision;
        if current_rev != expected_revision {
            return Err(AuthzError::RoleConflict);
        }
        let commit_res = commit().await;
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let ctx = DeadlineAuthContext::new(ROLE_MUTATION_TIMEOUT);
            inner.change_lifecycle_policy_validated(&ctx, expected_revision, None, |_| commit_res)
        })
        .await
        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
    }

    async fn reload(&self) -> Result<(), AuthzError> {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let ctx = DeadlineAuthContext::new(ROLE_POLICY_LEASE_TIMEOUT);
            inner.reload(&ctx)
        })
        .await
        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
    }
}

/// Optional synchronous reconciliation hook for [`InMemoryRoleAuthority`].
pub type InMemoryReconcileFn =
    Arc<dyn Fn(&RoleEvaluator, &RoleEvaluator) -> Result<(), AuthzError> + Send + Sync>;

struct InMemoryAuthorityState {
    policy: RolePolicy,
    closed: bool,
}

/// Mutable, fail-closed in-memory [`RolePolicyAuthority`] (and
/// [`RoleAuthorityBackend`]) for unit/integration tests and embedded setups.
pub struct InMemoryRoleAuthority {
    state: StdRwLock<InMemoryAuthorityState>,
    write_gate: Arc<tokio::sync::Semaphore>,
    reconcile: AsyncRwLock<Option<InMemoryReconcileFn>>,
}

impl InMemoryRoleAuthority {
    #[must_use]
    pub fn new(policy: RolePolicy) -> Self {
        Self {
            state: StdRwLock::new(InMemoryAuthorityState {
                policy,
                closed: false,
            }),
            write_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            reconcile: AsyncRwLock::new(None),
        }
    }

    /// Installs an optional reconciliation callback invoked on every mutation.
    pub async fn set_reconcile(&self, hook: Option<InMemoryReconcileFn>) {
        *self.reconcile.write().await = hook;
    }

    /// Replaces the stored policy and re-opens the authority.
    pub fn set_policy(&self, policy: RolePolicy) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.policy = policy;
        st.closed = false;
    }

    /// Returns a clone of the current stored policy.
    #[must_use]
    pub fn policy(&self) -> RolePolicy {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .policy
            .clone()
    }

    /// Marks the authority closed/unavailable (simulating failed reconciliation).
    pub fn set_closed(&self, closed: bool) {
        self.state.write().unwrap_or_else(|e| e.into_inner()).closed = closed;
    }
}

#[async_trait]
impl RoleAuthorityBackend for InMemoryRoleAuthority {
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(AuthzError::Unavailable(None));
        }
        RoleEvaluator::new(st.policy.clone()).map_err(AuthzError::from)
    }

    async fn refresh_if_changed(
        &self,
        _user_id: i64,
        _no_live_session: bool,
    ) -> Result<(), AuthzError> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(AuthzError::Unavailable(None));
        }
        Ok(())
    }
}

#[async_trait]
impl RolePolicyAuthority for InMemoryRoleAuthority {
    fn try_with_policy(&self, effect: PolicyEffectFn<'_>) -> Result<(), AuthzError> {
        let Ok(st) = self.state.try_read() else {
            return Err(AuthzError::Busy);
        };
        if st.closed {
            return Err(AuthzError::Unavailable(None));
        }
        let eval = RoleEvaluator::new(st.policy.clone()).map_err(AuthzError::from)?;
        effect(&eval)
    }

    async fn acquire_exclusive_policy(
        &self,
    ) -> Result<(RoleEvaluator, ExclusivePolicyGuard), AuthzError> {
        let permit = Arc::clone(&self.write_gate)
            .acquire_owned()
            .await
            .map_err(|_| AuthzError::Unavailable(None))?;
        let eval = self.evaluator()?;
        Ok((eval, ExclusivePolicyGuard { _permit: permit }))
    }

    async fn change_role_policy_validated<'a>(
        &'a self,
        actor_id: i64,
        mut change: RoleChange,
        validate: Option<PolicyValidateFn<'a>>,
    ) -> Result<RolePolicy, AuthzError> {
        let _permit = Arc::clone(&self.write_gate)
            .acquire_owned()
            .await
            .map_err(|_| AuthzError::Unavailable(None))?;
        let before_policy = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return Err(AuthzError::Unavailable(None));
            }
            st.policy.clone()
        };
        if let Some(validate_fn) = validate {
            validate_fn().await?;
        }
        if change.expected_revision != before_policy.revision {
            return Err(AuthzError::RoleConflict);
        }
        if change.kind == RoleChangeKind::ROLE_CREATE && change.role.id == 0 {
            change.role.id = before_policy.roles.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        }
        let next = apply_role_change(&before_policy, actor_id, change)?;
        let before_eval = RoleEvaluator::new(before_policy).map_err(AuthzError::from)?;
        let after_eval = RoleEvaluator::new(next.clone()).map_err(AuthzError::from)?;
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.policy = next.clone();
        }
        if let Some(hook) = self.reconcile.read().await.as_ref()
            && let Err(cause) = hook(&before_eval, &after_eval)
        {
            self.set_closed(true);
            return Err(AuthzError::EnforcementPending {
                committed: Box::new(next),
                cause: Some(Box::new(cause)),
            });
        }
        Ok(next)
    }

    async fn change_lifecycle_policy_validated<'a>(
        &'a self,
        expected_revision: i64,
        validate: Option<PolicyValidateFn<'a>>,
        commit: PolicyCommitFn<'a>,
    ) -> Result<RolePolicy, AuthzError> {
        let _permit = Arc::clone(&self.write_gate)
            .acquire_owned()
            .await
            .map_err(|_| AuthzError::Unavailable(None))?;
        let before_policy = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return Err(AuthzError::Unavailable(None));
            }
            st.policy.clone()
        };
        if let Some(validate_fn) = validate {
            validate_fn().await?;
        }
        if expected_revision != before_policy.revision {
            return Err(AuthzError::RoleConflict);
        }
        let next = match commit().await {
            Ok(p) => p,
            Err(CommitError { error, committed }) => {
                if let Some(p) = committed.filter(|p| p.revision > before_policy.revision) {
                    let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
                    st.policy = (*p).clone();
                    st.closed = true;
                    return Err(AuthzError::EnforcementPending {
                        committed: p,
                        cause: Some(Box::new(error)),
                    });
                }
                if !matches!(
                    error,
                    AuthzError::RoleForbidden
                        | AuthzError::RoleInvalid(_)
                        | AuthzError::LifecycleUnchanged
                ) {
                    self.set_closed(true);
                }
                return Err(error);
            }
        };
        if next.revision <= before_policy.revision {
            self.set_closed(true);
            return Err(AuthzError::Unavailable(None));
        }
        let before_eval = RoleEvaluator::new(before_policy).map_err(AuthzError::from)?;
        let after_eval = RoleEvaluator::new(next.clone()).map_err(AuthzError::from)?;
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.policy = next.clone();
        }
        if let Some(hook) = self.reconcile.read().await.as_ref()
            && let Err(cause) = hook(&before_eval, &after_eval)
        {
            self.set_closed(true);
            return Err(AuthzError::EnforcementPending {
                committed: Box::new(next),
                cause: Some(Box::new(cause)),
            });
        }
        Ok(next)
    }

    async fn reload(&self) -> Result<(), AuthzError> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        RoleEvaluator::new(st.policy.clone()).map_err(AuthzError::from)?;
        st.closed = false;
        Ok(())
    }
}

// --- Storage traits & production PgRoleStore adapter ---

/// Roster pagination store (`RoleMemberStore` in `roles.go`).
#[async_trait]
pub trait RoleMemberStore: Send + Sync {
    async fn role_members(
        &self,
        actor_id: i64,
        query: &MemberQuery,
    ) -> Result<MemberPage, AuthzError>;
}

/// Atomic guest-enrollment store (`roleGuestStore` in `role_guest.go`).
#[async_trait]
pub trait RoleGuestStore: Send + Sync {
    async fn assign_guest_roles(
        &self,
        actor_id: i64,
        unique_id: &str,
        public_key: &str,
        nickname: &str,
        change: RoleChange,
    ) -> Result<(RolePolicy, i64), AuthzError>;
}

/// Paginated ban store (`banPageStore` in `role_integration_bans.go`).
#[async_trait]
pub trait BanPageStore: Send + Sync {
    async fn list_ban_page(
        &self,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<BanRecord>, BackendError>;
}

/// Ban insertion store used by `ban_role_member`.
#[async_trait]
pub trait BanInsertStore: Send + Sync {
    async fn insert_ban(
        &self,
        unique_id: &str,
        ip: &str,
        reason: &str,
        banned_by: Option<i64>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<(), BackendError>;
}

/// Complaints persistence store (`role_integration_complaints.go`).
#[async_trait]
pub trait ComplaintStore: Send + Sync {
    async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<Complaint>, BackendError>;

    async fn delete_complaints_against(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<i64, BackendError>;
}

/// Custom metadata store (`CustomMetadataStore` in `role_integration_custom.go`).
#[async_trait]
pub trait CustomMetadataStore: Send + Sync {
    async fn list_custom_page(
        &self,
        unique_id: &str,
        after_key: &str,
        limit: i64,
    ) -> Result<Vec<CustomEntry>, BackendError>;

    async fn custom_set(&self, unique_id: &str, key: &str, value: &str)
    -> Result<(), BackendError>;

    async fn custom_del(&self, unique_id: &str, key: &str) -> Result<(), BackendError>;
}

/// Bulk chat message deletion store (`bulkChatStore` in `role_integration_bots.go`).
#[async_trait]
pub trait BulkChatDeleteStore: Send + Sync {
    async fn bulk_delete_chat_messages(
        &self,
        channel_id: i64,
        ids: &[i64],
        authorize: Box<dyn FnOnce(&HashMap<i64, String>) -> Result<(), AuthzError> + Send>,
    ) -> Result<Vec<i64>, AuthzError>;
}

/// Linked device inspection/revocation store (`role_integration_devices.go`).
#[async_trait]
pub trait IntegrationDeviceStore: Send + Sync {
    async fn revoke_device(
        &self,
        unique_id: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, AuthzError>;

    async fn reset_devices(
        &self,
        unique_id: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, AuthzError>;

    async fn list_devices(
        &self,
        unique_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, AuthzError>;

    /// Optional callback invoked after devices are revoked (notifications,
    /// eventbus publication, and audit trail — plugged by Wave 6B).
    async fn after_devices_revoked(
        &self,
        _server: &TcpServer,
        _principal: &str,
        _revoked: &[Device],
        _reason: &str,
        _actor: &str,
    ) {
    }
}

/// Avatar read hook for `role_assets.go` (plugged by assets/Wave 6B).
#[async_trait]
pub trait AvatarReadHook: Send + Sync {
    async fn read_avatar(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        msg: AvatarGet,
    ) -> Result<(), DispatchError>;
}

/// Voice diagnostics provider for `role_metadata.go` (plugged by Wave 6D).
pub trait VoiceDiagnosticsHook: Send + Sync {
    fn voice_diagnostics(&self, target: &Client) -> Option<VoiceDiagnostics>;
}

/// Production store adapter implementing all Wave 6E-1 store traits on
/// `Arc<noxa_store::Store>`.
pub struct PgRoleStore {
    inner: Arc<Store>,
}

impl PgRoleStore {
    #[must_use]
    pub fn new(inner: Arc<Store>) -> Self {
        Self { inner }
    }

    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.inner
    }
}

fn map_store_authz_error(err: noxa_store::Error) -> AuthzError {
    if let Some(auth_err) = err.as_authorization() {
        return auth_err.clone();
    }
    AuthzError::Unavailable(Some(err.to_string()))
}

#[async_trait]
impl RoleMemberStore for PgRoleStore {
    async fn role_members(
        &self,
        actor_id: i64,
        query: &MemberQuery,
    ) -> Result<MemberPage, AuthzError> {
        self.inner
            .role_members(actor_id, query)
            .await
            .map_err(map_store_authz_error)
    }
}

#[async_trait]
impl RoleGuestStore for PgRoleStore {
    async fn assign_guest_roles(
        &self,
        actor_id: i64,
        unique_id: &str,
        public_key: &str,
        nickname: &str,
        change: RoleChange,
    ) -> Result<(RolePolicy, i64), AuthzError> {
        self.inner
            .assign_guest_roles(actor_id, unique_id, public_key, nickname, change)
            .await
            .map_err(map_store_authz_error)
    }
}

#[async_trait]
impl BanPageStore for PgRoleStore {
    async fn list_ban_page(
        &self,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<BanRecord>, BackendError> {
        self.inner
            .list_ban_page(before_id, limit)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl BanInsertStore for PgRoleStore {
    async fn insert_ban(
        &self,
        unique_id: &str,
        ip: &str,
        reason: &str,
        banned_by: Option<i64>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<(), BackendError> {
        let client = self
            .inner
            .pool()
            .get()
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        client
            .execute(
                "INSERT INTO bans (ban_type, ban_value, reason, banned_by, expires_at) \
                 VALUES (1, $1, $2, $3, $4)",
                &[&unique_id, &reason, &banned_by, &expires_at],
            )
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        if !ip.is_empty() {
            client
                .execute(
                    "INSERT INTO bans (ban_type, ban_value, reason, banned_by, expires_at) \
                     VALUES (0, $1, $2, $3, $4)",
                    &[&ip, &reason, &banned_by, &expires_at],
                )
                .await
                .map_err(|e| BackendError::Internal(e.to_string()))?;
        }
        Ok(())
    }
}

#[async_trait]
impl ComplaintStore for PgRoleStore {
    async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<Complaint>, BackendError> {
        self.inner
            .list_complaint_page(after_id, limit)
            .await
            .map_err(BackendError::from)
    }

    async fn delete_complaints_against(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<i64, BackendError> {
        self.inner
            .delete_complaints_against(target_unique_id, from_unique_id)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl CustomMetadataStore for PgRoleStore {
    async fn list_custom_page(
        &self,
        unique_id: &str,
        after_key: &str,
        limit: i64,
    ) -> Result<Vec<CustomEntry>, BackendError> {
        self.inner
            .list_custom_page(unique_id, after_key, limit)
            .await
            .map_err(BackendError::from)
    }

    async fn custom_set(
        &self,
        unique_id: &str,
        key: &str,
        value: &str,
    ) -> Result<(), BackendError> {
        self.inner
            .custom_set(unique_id, key, value)
            .await
            .map_err(BackendError::from)
    }

    async fn custom_del(&self, unique_id: &str, key: &str) -> Result<(), BackendError> {
        self.inner
            .custom_del(unique_id, key)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl BulkChatDeleteStore for PgRoleStore {
    async fn bulk_delete_chat_messages(
        &self,
        channel_id: i64,
        ids: &[i64],
        authorize: Box<dyn FnOnce(&HashMap<i64, String>) -> Result<(), AuthzError> + Send>,
    ) -> Result<Vec<i64>, AuthzError> {
        self.inner
            .bulk_delete_chat_messages(
                channel_id,
                ids,
                Some(move |authors: &HashMap<i64, String>| {
                    authorize(authors).map_err(noxa_store::Error::Authorization)
                }),
            )
            .await
            .map_err(map_store_authz_error)
    }
}

#[async_trait]
impl IntegrationDeviceStore for PgRoleStore {
    async fn revoke_device(
        &self,
        unique_id: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, AuthzError> {
        match self.inner.revoke_device(unique_id, device_id, reason).await {
            Ok(d) => Ok(d),
            Err(noxa_store::Error::DeviceNotFound) => Err(AuthzError::RoleInvalid(None)),
            Err(err) => Err(map_store_authz_error(err)),
        }
    }

    async fn reset_devices(
        &self,
        unique_id: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, AuthzError> {
        self.inner
            .reset_devices(unique_id, keep, reason)
            .await
            .map_err(map_store_authz_error)
    }

    async fn list_devices(
        &self,
        unique_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, AuthzError> {
        self.inner
            .list_devices(unique_id, include_revoked)
            .await
            .map_err(map_store_authz_error)
    }
}

// --- Pure helpers & exact Go error mapping ---

/// Sends a role-management error with Go's exact `roleError` error codes and
/// messages (`roles.go`).
pub async fn send_role_mgmt_error(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    err: AuthzError,
) -> Result<(), DispatchError> {
    let (code, message) = match &err {
        AuthzError::RoleForbidden => (
            ERR_CODE_PERMISSION_DENIED,
            "you cannot manage this role or channel",
        ),
        AuthzError::RoleConflict => (
            ERR_CODE_CONFLICT,
            "permissions changed; refresh before saving",
        ),
        AuthzError::RoleInvalid(_) => (ERR_CODE_MALFORMED, "invalid role change"),
        AuthzError::RolesNotConfigured => (
            ERR_CODE_UNAVAILABLE,
            "role authorization has not been set up",
        ),
        other => {
            tracing::warn!(error = %other, "role authorization failed");
            (ERR_CODE_UNAVAILABLE, "role authorization unavailable")
        }
    };
    server.send_error_for(client, origin, code, message).await
}

/// Checks `ManageRoles` (server scope) or `ManageChannelAccess` (channel scope)
/// against the current evaluator (`roleInspectionAllowed` in `roles.go`).
pub fn role_inspection_allowed(
    evaluator: &RoleEvaluator,
    client: &Client,
    channel_id: i64,
) -> Result<(), AuthzError> {
    if channel_id < 0 {
        return Err(AuthzError::RoleInvalid(None));
    }
    if client.user_id() < 1 || client.session_revoked() {
        return Err(AuthzError::RoleForbidden);
    }
    let cap = if channel_id > 0 {
        &Capability::MANAGE_CHANNEL_ACCESS
    } else {
        &Capability::MANAGE_ROLES
    };
    if !evaluator
        .evaluate(client.user_id(), channel_id, cap)
        .allowed
    {
        return Err(AuthzError::RoleForbidden);
    }
    Ok(())
}

/// Builds the role-management projection (`buildRoleState` in `roles.go`).
pub fn build_role_state(
    mut policy: RolePolicy,
    evaluator: &RoleEvaluator,
    actor_id: i64,
    channel_id: i64,
) -> Result<RoleState, AuthzError> {
    if channel_id < 0 {
        return Err(AuthzError::RoleInvalid(None));
    }
    let capability = if channel_id > 0 {
        &Capability::MANAGE_CHANNEL_ACCESS
    } else {
        &Capability::MANAGE_ROLES
    };
    if actor_id < 1 || !evaluator.evaluate(actor_id, channel_id, capability).allowed {
        return Err(AuthzError::RoleForbidden);
    }
    // A scoped editor sees only that channel; the roles editor receives only
    // policies the actor can manage. Neither path exposes hidden resource IDs.
    let mut visible = Vec::new();
    let mut parent_id = 0i64;
    for mut ch in policy.channels {
        if (channel_id > 0 && ch.channel_id != channel_id)
            || !evaluator
                .evaluate(actor_id, ch.channel_id, &Capability::MANAGE_CHANNEL_ACCESS)
                .allowed
        {
            continue;
        }
        if ch.channel_id == channel_id {
            parent_id = ch.parent_id;
        }
        if ch.parent_id != 0
            && !evaluator
                .evaluate(actor_id, ch.parent_id, &Capability::VIEW_CHANNEL)
                .allowed
        {
            ch.parent_id = 0;
        }
        visible.push(ch);
    }
    policy.channels = visible;

    let caps: Vec<noxa_netproto::CapabilityInfo> = authz_capabilities()
        .iter()
        .map(noxa_netproto::CapabilityInfo::from)
        .collect();
    let mut resp = RoleState {
        actor_id,
        policy: policy.clone(),
        capabilities: caps,
        manageable_role_ids: Vec::new(),
        grantable_capabilities: Vec::new(),
        ..Default::default()
    };

    if channel_id > 0 {
        resp.impact_channel_ids =
            evaluator.impact_descendants(&Background, actor_id, channel_id)?;
    }
    if channel_id > 0 && policy.channels.len() == 1 {
        resp.effective_overrides = evaluator.effective_overrides(channel_id).to_vec();
        resp.parent_access_available = parent_id > 0
            && evaluator
                .evaluate(actor_id, parent_id, &Capability::MANAGE_CHANNEL_ACCESS)
                .allowed;
        if resp.parent_access_available {
            resp.parent_overrides = evaluator.effective_overrides(parent_id).to_vec();
        }
    }
    for c in &resp.capabilities {
        if c.key == Capability::ADMINISTRATOR && actor_id != policy.owner_id {
            continue;
        }
        if evaluator.evaluate(actor_id, channel_id, &c.key).allowed {
            resp.grantable_capabilities.push(c.key.clone());
        }
    }
    for role in &policy.roles {
        let manageable = if channel_id == 0 {
            evaluator.can_manage_role(actor_id, role.id)
        } else {
            evaluator.can_manage_channel_role(actor_id, channel_id, role.id)
        };
        if manageable {
            resp.manageable_role_ids.push(role.id);
        }
    }
    Ok(resp)
}

/// Builds a role change acknowledgement (`roleChangeResult` in `roles.go`).
#[must_use]
pub fn role_change_result(
    policy: &RolePolicy,
    change: &RoleChange,
    enforcement_pending: bool,
) -> RoleChangeResult {
    let mut resp = RoleChangeResult {
        revision: policy.revision,
        created_role_id: 0,
        enforcement_pending,
    };
    if change.kind == RoleChangeKind::ROLE_CREATE {
        // Creation inserts immediately above @everyone, independent of IDs.
        for r in &policy.roles {
            if r.position == 1 {
                resp.created_role_id = r.id;
                break;
            }
        }
    }
    resp
}

/// Evaluates a saved-policy access check (`buildAccessCheck` in `roles.go`).
pub fn build_access_check(
    evaluator: &RoleEvaluator,
    actor_id: i64,
    query: &AccessCheck,
) -> Result<AccessCheckResult, AuthzError> {
    if query.user_id < 0 || query.channel_id < 0 {
        return Err(AuthzError::RoleInvalid(None));
    }
    let capability = if query.channel_id > 0 {
        &Capability::MANAGE_CHANNEL_ACCESS
    } else {
        &Capability::MANAGE_ROLES
    };
    let actor = evaluator.evaluate(actor_id, query.channel_id, capability);
    if actor_id < 1 || !actor.allowed {
        return Err(AuthzError::RoleForbidden);
    }
    if query.expected_revision != actor.revision {
        return Err(AuthzError::RoleConflict);
    }
    Ok(AccessCheckResult {
        decision: evaluator.evaluate(query.user_id, query.channel_id, &query.capability),
        can_manage_member: evaluator.can_manage_member(actor_id, query.user_id),
    })
}

/// Projects an audit row using ONLY trusted storage `channel_ids` — embedded
/// JSON text can never establish authorization scope (`projectAuditEntry` in
/// `role_audit.go`).
#[must_use]
pub fn project_audit_entry<F>(
    entry: &StoreAuditEntry,
    administrator: bool,
    mut visible: F,
) -> WireAuditEntry
where
    F: FnMut(i64) -> bool,
{
    let created_at = entry.created_at.unix_timestamp();
    let structured = entry.channel_ids.is_some();
    let row = WireAuditEntry {
        id: entry.id,
        actor: entry.actor.clone(),
        action: entry.action.clone(),
        target: entry.target.clone(),
        detail: entry.detail.clone(),
        created_at,
        restricted: false,
        structured,
    };
    if administrator {
        return row;
    }
    if let Some(channels) = entry.channel_ids.as_ref() {
        let all_visible = channels.iter().all(|&ch| ch >= 0 && visible(ch));
        if all_visible {
            return row;
        }
    }
    // Older unscoped audit text cannot safely establish its authorization scope.
    WireAuditEntry {
        id: entry.id,
        created_at,
        restricted: true,
        ..Default::default()
    }
}

/// Reports whether `actor` may remove a ban issued by `issuer`
/// (`canRemoveIssuedBan` in `role_ban_remove.go`).
#[must_use]
pub fn can_remove_issued_ban(evaluator: &RoleEvaluator, actor: i64, issuer: i64) -> bool {
    actor > 0
        && (actor == evaluator.policy().owner_id
            || actor == issuer
            || (issuer > 0 && evaluator.can_manage_member(actor, issuer)))
}

/// Finds a live key-verified guest session for `unique_id` (`roleGuest` in
/// `role_guest.go`). Every live session is checked because a guest may also
/// hold linked-device sessions without a verified key.
#[must_use]
pub fn role_guest(server: &TcpServer, unique_id: &str) -> Option<Arc<Client>> {
    if unique_id.is_empty() {
        return None;
    }
    server.all_clients().into_iter().find(|c| {
        c.unique_id() == unique_id
            && c.is_authed()
            && !c.session_revoked()
            && c.user_id() == 0
            && !c.verified_guest_key().is_empty()
    })
}

/// Checks whether a chat message is accessible before running a mutation;
/// returns `ERR_CODE_NOT_FOUND` on `RoleForbidden` so guessed message IDs never
/// disclose hidden channel existence (`messageRoleAction` in `role_access.go`).
pub fn check_message_role_access(
    evaluator: &RoleEvaluator,
    client: &Client,
    channel_id: Option<i64>,
    capability: &Capability,
) -> Result<(), u16> {
    let Some(scope) = channel_id else {
        return Err(ERR_CODE_NOT_FOUND);
    };
    if client.session_revoked()
        || !evaluator
            .evaluate(client.user_id(), scope, capability)
            .allowed
    {
        return Err(ERR_CODE_NOT_FOUND);
    }
    Ok(())
}

/// Builds a role-filtered `ClientInfoResponse` (`buildRoleClientInfo` in
/// `role_metadata.go`). Callers MUST hold `role_metadata_mu` through delivery.
/// Only native sessions supply a non-empty `self_session_id`; integrations
/// never receive a self-session exemption.
pub fn build_role_client_info(
    server: &TcpServer,
    evaluator: &RoleEvaluator,
    actor_id: i64,
    actor_uid: &str,
    self_session_id: &str,
    target_id: &str,
    voice_diagnostics: Option<&Arc<dyn VoiceDiagnosticsHook>>,
) -> Result<ClientInfoResponse, AuthzError> {
    let Some(target) = server.client_by_id(target_id) else {
        return Err(AuthzError::RoleForbidden);
    };
    if !target.is_authed() {
        return Err(AuthzError::RoleForbidden);
    }
    let Some(sm) = server.deps.state.as_ref() else {
        return Err(AuthzError::RoleForbidden);
    };
    let Some(member) = sm.get_client(target_id) else {
        return Err(AuthzError::RoleForbidden);
    };
    let is_self = !self_session_id.is_empty() && target_id == self_session_id;
    let show_stats = is_self
        || evaluator
            .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed;
    if !is_self
        && (!evaluator
            .evaluate(actor_id, member.channel_id, &Capability::VIEW_CHANNEL)
            .allowed
            || (sm.presence_hidden(&member) && member.unique_id != actor_uid && !show_stats))
    {
        return Err(AuthzError::RoleForbidden);
    }

    let st = target.stats();
    let mut resp = ClientInfoResponse {
        client_id: member.client_id.clone(),
        unique_id: member.unique_id.clone(),
        nickname: member.nickname.clone(),
        channel_id: member.channel_id,
        client_version: target.client_version(),
        ping_ms: if st.rtt_known {
            st.rtt_ns / 1_000_000
        } else {
            -1
        },
        ..Default::default()
    };

    if show_stats {
        if let Some(connected_at) = member.connected_at {
            resp.connected_at = connected_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
        }
        if !member.is_speaking {
            let idle_since = member.last_spoke_at.or(member.connected_at);
            if let Some(since) = idle_since {
                let secs = SystemTime::now()
                    .duration_since(since)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                resp.idle_seconds = secs.max(0);
            }
        }
        resp.bytes_in = st.bytes_in;
        resp.bytes_out = st.bytes_out;
        resp.transport = target.transport_label().to_string();
    }

    if is_self
        || evaluator
            .evaluate(actor_id, 0, &Capability::VIEW_REMOTE_ADDRESSES)
            .allowed
    {
        if let Ok(addr) = target.remote_addr().parse::<SocketAddr>() {
            resp.ip = addr.ip().to_string();
            resp.port = i64::from(addr.port());
        } else if let Some((host, port_str)) = target.remote_addr().rsplit_once(':') {
            resp.ip = host.trim_matches(['[', ']']).to_string();
            resp.port = port_str.parse::<i64>().unwrap_or(0);
        }
    }

    if evaluator
        .evaluate(actor_id, 0, &Capability::ADMINISTRATOR)
        .allowed
        && let Some(hook) = voice_diagnostics
    {
        resp.voice_diagnostics = hook.voice_diagnostics(&target);
    }

    Ok(resp)
}

// --- Extension handlers ---

impl RolesAdminExtension {
    /// Reads the current evaluator from our full authority (if wired) or falls
    /// back to `server.deps.authority`.
    pub fn current_evaluator(&self, server: &TcpServer) -> Result<RoleEvaluator, AuthzError> {
        if let Some(auth) = self.authority.as_ref() {
            return auth.evaluator();
        }
        server.role_evaluator()
    }

    /// Requires an active, non-revoked role session and returns its evaluator.
    pub fn require_session(
        &self,
        server: &TcpServer,
        client: &Client,
    ) -> Result<RoleEvaluator, AuthzError> {
        let eval = self.current_evaluator(server)?;
        if client.session_revoked() {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(eval)
    }

    /// Checks role capability preflight under a shared policy snapshot before
    /// queueing on the exclusive write barrier (`roleChangePreflight`).
    pub fn role_change_preflight(
        &self,
        server: &TcpServer,
        actor_id: i64,
        change: &RoleChange,
        revoked_or_blocked: bool,
    ) -> Result<(), AuthzError> {
        let eval = self.current_evaluator(server)?;
        if revoked_or_blocked {
            return Err(AuthzError::RoleForbidden);
        }
        let (cap, channel_id) = if change.kind == RoleChangeKind::CHANNEL_ACCESS_SET {
            (
                &Capability::MANAGE_CHANNEL_ACCESS,
                change.channel.channel_id,
            )
        } else {
            (&Capability::MANAGE_ROLES, 0)
        };
        if actor_id < 1 || !eval.evaluate(actor_id, channel_id, cap).allowed {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(())
    }

    /// Handles `MsgRoleQuery` (`handleRoleQuery` in `roles.go`).
    pub async fn handle_role_query(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(query) = decode::<RoleQuery>(Some(frame)) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        if query.channel_id < 0 {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        }
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        if let Err(err) = role_inspection_allowed(&evaluator, client, query.channel_id) {
            return send_role_mgmt_error(server, client, origin, err).await;
        }
        let policy = evaluator.policy().clone();
        let resp = match build_role_state(policy, &evaluator, client.user_id(), query.channel_id) {
            Ok(r) => r,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        server.write_message(client, MSG_ROLE_STATE, &resp).await
    }

    /// Handles `MsgRoleMemberQuery` (`handleRoleMembers` in `roles.go`).
    pub async fn handle_role_members(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(query_str) = std::str::from_utf8(&frame.payload) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        let Ok(query) = noxa_query::json_codec::decode_member_query(query_str) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        let Some(roster) = self.member_store.as_ref() else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RolesNotConfigured)
                .await;
        };
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        if let Err(err) = role_inspection_allowed(&evaluator, client, query.channel_id) {
            return send_role_mgmt_error(server, client, origin, err).await;
        }
        let mut page = match roster.role_members(client.user_id(), &query).await {
            Ok(p) => p,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        // Exact identity lookups from the member menu may select an online guest.
        // Merely opening the menu never registers the guest or changes permissions.
        if self.guest_store.is_some()
            && query.channel_id == 0
            && query.after_id == 0
            && page.entries.is_empty()
            && let Some(target) = role_guest(server, &query.search)
        {
            page.entries.push(MemberIdentity {
                user_id: 0,
                unique_id: query.search.clone(),
                nickname: target.nickname(),
                role_ids: Vec::new(),
                manageable: true,
            });
        }
        let payload =
            serde_json::to_vec(&page).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        let reply = Frame::new(MSG_ROLE_MEMBERS.raw(), payload);
        server
            .write_frame_with_ceiling(client, &reply, crate::hub::ROLE_WRITE_CEILING)
            .await
    }

    /// Handles `MsgRoleChange` (`handleRoleChange` in `roles.go` and
    /// `assignGuestRoles` in `role_guest.go`).
    pub async fn handle_role_change(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(change) = decode::<RoleChange>(Some(frame)) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        let Some(authority) = self.authority.as_ref() else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RolesNotConfigured)
                .await;
        };
        let blocked = client.session_revoked() || client.rules_blocked();
        if let Err(err) = self.role_change_preflight(server, client.user_id(), &change, blocked) {
            return send_role_mgmt_error(server, client, origin, err).await;
        }

        let client_validate = Arc::clone(client);
        let validate: PolicyValidateFn<'_> = Box::new(move || {
            Box::pin(async move {
                if client_validate.session_revoked() || client_validate.rules_blocked() {
                    return Err(AuthzError::RoleForbidden);
                }
                Ok(())
            })
        });

        let outcome = if !change.member_unique_id.is_empty() {
            self.assign_guest_roles(server, client, change.clone(), validate)
                .await
        } else {
            authority
                .change_role_policy_validated(client.user_id(), change.clone(), Some(validate))
                .await
        };

        let (policy, enforcement_pending) = match outcome {
            Ok(p) => (p, false),
            Err(AuthzError::EnforcementPending { committed, .. }) => (*committed, true),
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        let result = role_change_result(&policy, &change, enforcement_pending);
        server
            .write_message(client, MSG_ROLE_CHANGE_RESULT, &result)
            .await
    }

    /// Atomically enrolls an online key-verified guest and assigns its initial
    /// roles (`assignGuestRoles` in `role_guest.go`).
    pub async fn assign_guest_roles<'a>(
        &'a self,
        server: &'a TcpServer,
        actor: &'a Client,
        change: RoleChange,
        validate: PolicyValidateFn<'a>,
    ) -> Result<RolePolicy, AuthzError> {
        let Some(authority) = self.authority.as_ref() else {
            return Err(AuthzError::RolesNotConfigured);
        };
        let Some(guest_store) = self.guest_store.as_ref() else {
            return Err(AuthzError::RoleInvalid(None));
        };
        if change.kind != RoleChangeKind::MEMBER_ROLES_SET
            || change.user_id != 0
            || change.role_ids.is_empty()
        {
            return Err(AuthzError::RoleInvalid(None));
        }
        let expected_rev = change.expected_revision;
        let actor_id = actor.user_id();
        let guest_store = Arc::clone(guest_store);

        let commit: PolicyCommitFn<'a> = Box::new(move || {
            Box::pin(async move {
                let _meta = server.role_metadata_mu.lock().await;
                let Some(target) = role_guest(server, &change.member_unique_id) else {
                    return Err(CommitError::from(AuthzError::RoleInvalid(None)));
                };
                let public_key = target.verified_guest_key();
                let nickname = target.nickname();
                let target_uid = change.member_unique_id.clone();
                let (policy, user_id) = guest_store
                    .assign_guest_roles(actor_id, &target_uid, &public_key, &nickname, change)
                    .await
                    .map_err(CommitError::from)?;
                // Publish the new account ID before ordinary role reconciliation runs.
                if let Some(sm) = server.deps.state.as_ref() {
                    for member in sm.list_clients() {
                        if member.unique_id != target_uid || member.user_id != 0 {
                            continue;
                        }
                        if let Some(session) = server.client_by_id(&member.client_id)
                            && session.is_authed()
                        {
                            session.set_identity(
                                &member.unique_id,
                                &session.nickname(),
                                user_id,
                                false,
                            );
                            sm.enroll_client(&member.client_id, &member.unique_id, user_id);
                        }
                    }
                }
                Ok(policy)
            })
        });

        authority
            .change_lifecycle_policy_validated(expected_rev, Some(validate), commit)
            .await
    }

    /// Handles `MsgAccessCheck` (`handleAccessCheck` in `roles.go`).
    pub async fn handle_access_check(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(query) = decode::<AccessCheck>(Some(frame)) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        if query.user_id < 0 || query.channel_id < 0 {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        }
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        let resp = match build_access_check(&evaluator, client.user_id(), &query) {
            Ok(r) => r,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        server
            .write_message(client, MSG_ACCESS_CHECK_RESULT, &resp)
            .await
    }

    /// Handles `MsgAuditLog` (`handleAuditLog` in `role_audit.go`).
    pub async fn handle_audit_log(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<AuditLog>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed audit_log: {err}"),
                    )
                    .await;
            }
        };
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        if !evaluator
            .evaluate(client.user_id(), 0, &Capability::VIEW_AUDIT_LOG)
            .allowed
        {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let Some(audit_store) = server.deps.audit.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "audit store unavailable",
                )
                .await;
        };
        let Ok(entries) = audit_store.audit_list(msg.before_id, msg.limit).await else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "audit query failed")
                .await;
        };
        // Re-check session & evaluate against current policy through delivery.
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        if !evaluator
            .evaluate(client.user_id(), 0, &Capability::VIEW_AUDIT_LOG)
            .allowed
        {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let admin = evaluator
            .evaluate(client.user_id(), 0, &Capability::ADMINISTRATOR)
            .allowed;
        let actor_id = client.user_id();
        let projected: Vec<WireAuditEntry> = entries
            .iter()
            .map(|e| {
                project_audit_entry(e, admin, |ch| {
                    evaluator
                        .evaluate(actor_id, ch, &Capability::VIEW_CHANNEL)
                        .allowed
                })
            })
            .collect();
        let resp = AuditLogResponse {
            entries: projected,
            capabilities: authz_capabilities()
                .iter()
                .map(noxa_netproto::CapabilityInfo::from)
                .collect(),
        };
        server
            .write_message(client, MSG_AUDIT_LOG_RESPONSE, &resp)
            .await
    }

    /// Handles `MsgRoleBanRemove` (`handleRoleBanRemove` in `role_ban_remove.go`).
    pub async fn handle_role_ban_remove(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(request) = decode::<BanRemove>(Some(frame)) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        if request.ban_id < 1 {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        }
        if self.authority.is_none() && server.deps.authority.is_none() {
            return send_role_mgmt_error(server, client, origin, AuthzError::RolesNotConfigured)
                .await;
        }
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        if !evaluator
            .evaluate(client.user_id(), 0, &Capability::BAN_MEMBERS)
            .allowed
        {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let Some(ban_admin) = server.deps.ban_admin.as_ref() else {
            return send_role_mgmt_error(server, client, origin, AuthzError::Unavailable(None))
                .await;
        };
        let issuer = match ban_admin.ban_issuer(request.ban_id).await {
            Ok(v) => v,
            Err(err) => {
                return send_role_mgmt_error(
                    server,
                    client,
                    origin,
                    AuthzError::Unavailable(Some(err.to_string())),
                )
                .await;
            }
        };
        if let Some(issuer_id) = issuer {
            // Re-check current policy before deleting.
            let evaluator = match self.require_session(server, client) {
                Ok(e) => e,
                Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
            };
            if !evaluator
                .evaluate(client.user_id(), 0, &Capability::BAN_MEMBERS)
                .allowed
                || !can_remove_issued_ban(&evaluator, client.user_id(), issuer_id)
            {
                return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            if let Err(err) = self
                .remove_role_ban(server, &client.unique_id(), request.ban_id)
                .await
            {
                return send_role_mgmt_error(server, client, origin, err).await;
            }
        }
        // Already absent remains idempotent; a committed deletion stays
        // acknowledged with its own 5-second reply window.
        server
            .write_committed_reply(
                client,
                MSG_ROLE_BAN_REMOVED,
                &RoleBanRemoved {
                    ban_id: request.ban_id,
                },
            )
            .await
    }

    /// Deletes a ban record and records the `"ban_remove"` audit entry
    /// (`removeRoleBan` in `role_ban_remove.go`).
    pub async fn remove_role_ban(
        &self,
        server: &TcpServer,
        actor_uid: &str,
        ban_id: i64,
    ) -> Result<(), AuthzError> {
        if ban_id < 1 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(ban_admin) = server.deps.ban_admin.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        ban_admin
            .delete_ban(ban_id)
            .await
            .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        server
            .audit(actor_uid, "ban_remove", &ban_id.to_string(), "")
            .await;
        Ok(())
    }

    /// Handles `MsgClientInfoQuery` (`roleClientInfo` in `role_metadata.go`).
    pub async fn handle_client_info_query(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ClientInfoQuery>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed client_info_query: {err}"),
                    )
                    .await;
            }
        };
        let _meta = server.role_metadata_mu.lock().await;
        let evaluator = match self.require_session(server, client) {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        let resp = match build_role_client_info(
            server,
            &evaluator,
            client.user_id(),
            &client.unique_id(),
            &client.id(),
            &msg.client_id,
            self.voice_diagnostics.as_ref(),
        ) {
            Ok(r) => r,
            Err(AuthzError::RoleForbidden) => {
                return server
                    .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "client not found")
                    .await;
            }
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        server
            .write_metadata_reply(client, MSG_CLIENT_INFO_RESPONSE, &resp)
            .await
    }

    /// Handles `MsgAvatarGet` (`roleAvatarGet` in `role_assets.go`): checks live
    /// member visibility under `role_metadata_mu`, then releases the metadata
    /// lock before disk I/O and large reply writes.
    pub async fn handle_role_avatar_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Some(hook) = self.avatar_hook.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "avatar store unavailable",
                )
                .await;
        };
        let msg = match decode::<AvatarGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed avatar_get: {err}"),
                    )
                    .await;
            }
        };
        let (visible, unavailable) = {
            let _meta = server.role_metadata_mu.lock().await;
            let evaluator = match self.require_session(server, client) {
                Ok(e) => e,
                Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
            };
            if msg.unique_id == client.unique_id() {
                (true, false)
            } else if let Some(sm) = server.deps.state.as_ref() {
                let mut found = false;
                for c in server.all_clients() {
                    if c.unique_id() != msg.unique_id {
                        continue;
                    }
                    if let Some(member) = sm.get_client(&c.id())
                        && evaluator
                            .evaluate(
                                client.user_id(),
                                member.channel_id,
                                &Capability::VIEW_CHANNEL,
                            )
                            .allowed
                        && (!sm.presence_hidden(&member)
                            || evaluator
                                .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                                .allowed)
                    {
                        found = true;
                        break;
                    }
                }
                (found, false)
            } else {
                (false, true)
            }
        };
        if unavailable {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        }
        if !visible {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    "no avatar for this user",
                )
                .await;
        }
        hook.read_avatar(server, client, origin, msg).await
    }
}
