//! The one place of a serving process that holds the current policy and
//! serializes its changes against protected operations.

use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use std::time::{Duration, Instant};

use crate::capabilities::{Capability, capabilities};
use crate::error::{Context, Error};
use crate::role_changes::RoleChange;
use crate::roles::{RoleEvaluator, RoleMember, RolePolicy};

/// The storage of the policy.
pub trait PolicyBackend {
    fn role_policy(&self, ctx: &dyn Context) -> Result<RolePolicy, Error>;
    fn change_role_policy(
        &self,
        ctx: &dyn Context,
        actor_id: i64,
        change: &RoleChange,
    ) -> Result<RolePolicy, Error>;
}

/// What a commit callback answers when it fails. `committed` is the policy
/// the database holds if the commit is known to have happened all the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitError {
    pub error: Error,
    pub committed: Option<Box<RolePolicy>>,
}

impl From<Error> for CommitError {
    fn from(error: Error) -> Self {
        Self {
            error,
            committed: None,
        }
    }
}

/// A check a transport repeats under the writer barrier before a change. It
/// changes no state and releases its own locks before it returns.
pub type Validate<'a> = Option<&'a dyn Fn(&dyn Context) -> Result<(), Error>>;

/// How long a commit and its reconciliation may take once they have begun.
const MUTATION_TIMEOUT: Duration = Duration::from_secs(15);

/// Commit and publication no longer follow the caller: a client that closes
/// its socket must not leave the server without a policy.
struct Detached(Instant);

impl Context for Detached {
    fn check(&self) -> Result<(), Error> {
        if Instant::now() < self.0 {
            Ok(())
        } else {
            Err(Error::DeadlineExceeded)
        }
    }
}

struct State {
    /// The last published snapshot, kept for conservative revocation.
    policy: RolePolicy,
    /// Includes a known commit whose reconciliation has not finished.
    revision: i64,
    /// Missing while protected operations are closed.
    evaluator: Option<RoleEvaluator>,
}

/// Serializes policy changes against bounded protected operations. The gate
/// covers the protected effect itself (encrypting or relaying one message,
/// transferring one chunk of a file), never a whole stream, session or an
/// unbounded network wait. All writers of a serving process use this
/// authority; no refresh in the background can publish stale state.
///
/// `reconcile` revokes sessions and transfers and rotates keys from the two
/// snapshots. It runs after the commit and before new protected operations.
/// Neither it nor any callback may call the authority again. Its error closes
/// the authority until a `reload` succeeds; not even the owner gets past that.
pub struct Authority<B, R> {
    gate: RwLock<()>,
    /// The realtime packet side of `gate`. A writer takes it only once it
    /// holds `gate`, so a writer that waits behind long leases does not make
    /// `try_with_policy` fail for every voice packet meanwhile.
    packet_gate: RwLock<State>,
    backend: B,
    reconcile: R,
}

/// Closes protected operations when it is dropped. `commit` may have saved
/// a revocation before it panicked, and the locks are taken again after a
/// panic (`sound`), so the evaluator must not outlive an unwinding commit.
struct CloseOnUnwind<'a>(&'a mut Option<RoleEvaluator>);

impl Drop for CloseOnUnwind<'_> {
    fn drop(&mut self) {
        *self.0 = None;
    }
}

fn sound<T>(lock: Result<T, PoisonError<T>>) -> T {
    lock.unwrap_or_else(PoisonError::into_inner)
}

impl<B, R> Authority<B, R>
where
    B: PolicyBackend,
    R: Fn(&dyn Context, &RoleEvaluator, &RoleEvaluator) -> Result<(), Error>,
{
    pub fn new(ctx: &dyn Context, backend: B, reconcile: R) -> Result<Self, Error> {
        let policy = backend.role_policy(ctx)?;
        let evaluator = Some(RoleEvaluator::new(policy.clone())?);
        let state = State {
            revision: policy.revision,
            policy,
            evaluator,
        };
        Ok(Self {
            gate: RwLock::new(()),
            packet_gate: RwLock::new(state),
            backend,
            reconcile,
        })
    }

    fn shared(&self) -> (RwLockReadGuard<'_, ()>, RwLockReadGuard<'_, State>) {
        let gate = sound(self.gate.read());
        (gate, sound(self.packet_gate.read()))
    }

    /// Takes the policy gate and then its packet side. Packet leases are
    /// single bounded writes, so the second wait is short.
    fn exclusive(&self) -> (RwLockWriteGuard<'_, ()>, RwLockWriteGuard<'_, State>) {
        let gate = sound(self.gate.write());
        (gate, sound(self.packet_gate.write()))
    }

    /// Checks a concrete scope and holds its revision through the effect,
    /// which can make further checks on the same evaluator.
    pub fn with_access<T>(
        &self,
        ctx: &dyn Context,
        actor_id: i64,
        channel_id: i64,
        capability: &Capability,
        effect: impl FnOnce(&RoleEvaluator) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.with_policy(ctx, |e| match e.allows(actor_id, channel_id, capability) {
            true => effect(e),
            false => Err(Error::RoleForbidden),
        })
    }

    /// Pins a revision for fan-out, snapshots and maintenance. The effect
    /// authorizes each protected recipient or action with its evaluator.
    pub fn with_policy<T>(
        &self,
        ctx: &dyn Context,
        effect: impl FnOnce(&RoleEvaluator) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let (_gate, state) = self.shared();
        ctx.check()?;
        effect(state.evaluator.as_ref().ok_or(Error::Unavailable(None))?)
    }

    /// Pins the current policy for one realtime packet, which must not wait
    /// for reconciliation. Contention drops the packet; it never gets past
    /// the check.
    pub fn try_with_policy<T>(
        &self,
        effect: impl FnOnce(&RoleEvaluator) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let state = match self.packet_gate.try_read() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(state)) => state.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(Error::Busy),
        };
        effect(state.evaluator.as_ref().ok_or(Error::Unavailable(None))?)
    }

    /// Stops protected effects for a trusted revocation of sessions without
    /// changing the policy or its revision. The effect checks the actor.
    pub fn with_exclusive_policy<T>(
        &self,
        ctx: &dyn Context,
        effect: impl FnOnce(&RoleEvaluator) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let (_gate, state) = self.exclusive();
        ctx.check()?;
        effect(state.evaluator.as_ref().ok_or(Error::Unavailable(None))?)
    }

    pub fn role_policy(&self, ctx: &dyn Context) -> Result<RolePolicy, Error> {
        let (_gate, state) = self.shared();
        ctx.check()?;
        state
            .evaluator
            .as_ref()
            .map(|_| state.policy.clone())
            .ok_or(Error::Unavailable(None))
    }

    pub fn change_role_policy(
        &self,
        ctx: &dyn Context,
        actor_id: i64,
        change: &RoleChange,
    ) -> Result<RolePolicy, Error> {
        self.change_role_policy_validated(ctx, actor_id, change, None)
    }

    /// `change_role_policy` after `validate` has passed under the barrier.
    /// An error of `validate` means that no commit was tried.
    pub fn change_role_policy_validated(
        &self,
        ctx: &dyn Context,
        actor_id: i64,
        change: &RoleChange,
        validate: Validate<'_>,
    ) -> Result<RolePolicy, Error> {
        // Storage may answer an ambiguous commit error together with its
        // candidate. It does not promise that the candidate is durable.
        let commit =
            |ctx: &dyn Context| Ok(self.backend.change_role_policy(ctx, actor_id, change)?);
        self.change_lifecycle_policy_validated(ctx, change.expected_revision, validate, commit)
    }

    /// Lets a lifecycle adapter commit channel resources and policy under the
    /// gate of ordinary role changes. `commit` is trusted server code: it
    /// authorizes the actor in its storage transaction and releases its locks
    /// before it returns, because reconciliation may call the channel manager.
    /// If mirroring state fails after a known commit, it answers that policy
    /// with the error: the revision stays acknowledged and access closed.
    pub fn change_lifecycle_policy(
        &self,
        ctx: &dyn Context,
        expected_revision: i64,
        commit: impl FnOnce(&dyn Context) -> Result<RolePolicy, CommitError>,
    ) -> Result<RolePolicy, Error> {
        self.change_lifecycle_policy_validated(ctx, expected_revision, None, commit)
    }

    pub fn change_lifecycle_policy_validated(
        &self,
        ctx: &dyn Context,
        expected_revision: i64,
        validate: Validate<'_>,
        commit: impl FnOnce(&dyn Context) -> Result<RolePolicy, CommitError>,
    ) -> Result<RolePolicy, Error> {
        let (_gate, mut state) = self.exclusive();
        ctx.check()?;
        if state.evaluator.is_none() {
            return Err(Error::Unavailable(None));
        }
        if let Some(validate) = validate {
            validate(ctx)?;
        }
        if expected_revision != state.policy.revision {
            return Err(Error::RoleConflict);
        }
        let mutation = Detached(Instant::now() + MUTATION_TIMEOUT);
        let closing = CloseOnUnwind(&mut state.evaluator);
        let answer = commit(&mutation);
        std::mem::forget(closing); // `commit` returned: its answer decides
        let committed = match answer {
            Ok(committed) => committed,
            Err(CommitError { error, committed }) => {
                let revision = committed.as_ref().map_or(0, |p| p.revision);
                if error == Error::LifecycleUnchanged && revision == 0 {
                    return Err(error);
                }
                if let Some(committed) = committed.filter(|_| revision > state.revision) {
                    state.revision = revision;
                    state.evaluator = None;
                    return Err(Error::EnforcementPending {
                        committed,
                        cause: Some(Box::new(error)),
                    });
                }
                if !matches!(error, Error::RoleForbidden | Error::RoleInvalid(_)) {
                    // The commit may have happened, or another writer changed
                    // the revision. Never go on serving the old grants.
                    state.evaluator = None;
                }
                return Err(error);
            }
        };
        if committed.revision <= state.revision {
            state.evaluator = None;
            return Err(Error::Unavailable(None));
        }
        state.revision = committed.revision;
        match self.publish(&mut state, &mutation, committed.clone()) {
            Ok(()) => Ok(state.policy.clone()),
            Err(cause) => Err(Error::EnforcementPending {
                committed: Box::new(committed),
                cause: Some(Box::new(cause)),
            }),
        }
    }

    /// The recovery after a failed or ambiguous commit or reconciliation. It
    /// reconciles again before protected operations reopen.
    pub fn reload(&self, ctx: &dyn Context) -> Result<(), Error> {
        self.refresh(ctx, true, 0, None)
    }

    /// Whether the published policy is open and equals the stored one.
    pub fn is_current(&self, ctx: &dyn Context) -> bool {
        if ctx.check().is_err() {
            return false;
        }
        let Ok(p) = self.backend.role_policy(ctx) else {
            return false;
        };
        let (_gate, state) = self.shared();
        state.evaluator.is_some() && p.revision == state.revision && p == state.policy
    }

    /// Takes in a registration made offline before an account is admitted.
    /// One assignment of the default role skips reconciliation only when
    /// `no_live_session` says the admitted user has no live native session
    /// and no capability is revoked. It runs under the exclusive gate.
    pub fn refresh_if_changed(
        &self,
        ctx: &dyn Context,
        admitted_user_id: i64,
        no_live_session: Option<&dyn Fn(i64) -> bool>,
    ) -> Result<(), Error> {
        self.refresh(ctx, false, admitted_user_id, no_live_session)
    }

    fn refresh(
        &self,
        ctx: &dyn Context,
        force: bool,
        admitted_user_id: i64,
        no_live_session: Option<&dyn Fn(i64) -> bool>,
    ) -> Result<(), Error> {
        // A login refresh is frequent and mostly finds nothing new. Compare
        // under a shared lease first, so it does not close the packet gate
        // (and drop voice for every session) just to read the database.
        if !force && self.is_current(ctx) {
            return Ok(());
        }
        let (_gate, mut state) = self.exclusive();
        ctx.check()?;
        let p = self
            .backend
            .role_policy(ctx)
            .inspect_err(|_| state.evaluator = None)?;
        if p.revision < state.revision {
            state.evaluator = None;
            return Err(Error::Unavailable(None));
        }
        if !force && state.evaluator.is_some() && p == state.policy {
            return Ok(());
        }
        if let (false, Some(current), Some(no_live_session)) =
            (force, &state.evaluator, no_live_session)
            && admitted_user_id > 0
            && default_role_registration_only(&state.policy, &p, admitted_user_id)
            && no_live_session(admitted_user_id)
        {
            let next = RoleEvaluator::new(p.clone());
            if next
                .as_ref()
                .is_ok_and(|next| !revokes_member_access(current, next, admitted_user_id))
            {
                state.policy = p;
                state.evaluator = next.ok();
                return Ok(());
            }
            if let Err(error) = next {
                state.evaluator = None;
                return Err(Error::unavailable(error));
            }
        }
        state.revision = p.revision;
        self.publish(&mut state, ctx, p)
    }

    fn publish(&self, state: &mut State, ctx: &dyn Context, p: RolePolicy) -> Result<(), Error> {
        state.evaluator = None;
        let previous = RoleEvaluator::new(state.policy.clone()).map_err(Error::unavailable)?;
        let next = RoleEvaluator::new(p.clone()).map_err(Error::unavailable)?;
        (self.reconcile)(ctx, &previous, &next).map_err(Error::unavailable)?;
        state.policy = p;
        state.evaluator = Some(next);
        Ok(())
    }
}

/// An override of a role can turn a grant of @everyone into a denial, also
/// when the only difference is a new membership in the default role. Every
/// capability and scope is checked, so that no transfer or recording that
/// runs offline keeps access that was revoked.
fn revokes_member_access(before: &RoleEvaluator, after: &RoleEvaluator, user_id: i64) -> bool {
    let scopes = [0]
        .into_iter()
        .chain(after.policy.channels.iter().map(|ch| ch.channel_id));
    let revoked = |scope: i64| {
        let lost = |key: &Capability| {
            before.allows(user_id, scope, key) && !after.allows(user_id, scope, key)
        };
        capabilities().iter().any(|info| lost(&info.key))
    };
    scopes.into_iter().any(revoked)
}

/// Whether `after` is `before` plus one member: `user_id` with the default
/// member role and nothing else.
fn default_role_registration_only(before: &RolePolicy, after: &RolePolicy, user_id: i64) -> bool {
    let same = (
        before.revision,
        before.owner_id,
        before.everyone_id,
        before.default_member_role_id,
    ) == (
        after.revision,
        after.owner_id,
        after.everyone_id,
        after.default_member_role_id,
    );
    if !same
        || before.default_member_role_id <= 0
        || before.roles != after.roles
        || before.channels != after.channels
        || after.members.len() != before.members.len() + 1
    {
        return false;
    }
    let mut old: std::collections::HashMap<i64, &RoleMember> =
        before.members.iter().map(|m| (m.user_id, m)).collect();
    let mut added = false;
    for member in &after.members {
        if let Some(previous) = old.remove(&member.user_id) {
            if previous != member {
                return false;
            }
        } else if added
            || member.user_id != user_id
            || member.role_ids != [after.default_member_role_id]
        {
            return false;
        } else {
            added = true;
        }
    }
    added && old.is_empty()
}
