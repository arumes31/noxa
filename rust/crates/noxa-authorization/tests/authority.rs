//! The tests of `authority_test.go`, `authority_packet_gate_test.go` and
//! `lifecycle_test.go`. Where Go looks at the lock of an Authority, a test
//! here asks `try_with_policy`, which fails while a writer holds the gate.

#![allow(clippy::unwrap_used)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use noxa_authorization::{
    Authority, Background, Capability as C, ChannelChangeKind, ChannelPolicy, ChannelTreeChange,
    CommitError, Context, Error, OverrideEffect, PolicyBackend, Role, RoleChange, RoleChangeKind,
    RoleEvaluator, RoleMember, RoleOverride, RolePolicy, apply_channel_tree_change,
    apply_role_change,
};

fn role(id: i64, name: &str, position: i64, permissions: &[C]) -> Role {
    Role {
        id,
        name: name.into(),
        position,
        permissions: permissions.to_vec(),
        ..Role::default()
    }
}

fn member(user_id: i64, role_ids: &[i64]) -> RoleMember {
    RoleMember {
        user_id,
        role_ids: role_ids.to_vec(),
    }
}

fn fixture() -> RolePolicy {
    let on_role = |role_id, effect| RoleOverride {
        role_id,
        user_id: 0,
        capability: C::VIEW_CHANNEL,
        effect,
    };
    let channel = |channel_id, parent_id, synced, overrides| ChannelPolicy {
        system_kind: String::new(),
        channel_id,
        parent_id,
        synced,
        overrides,
    };
    let private = vec![
        on_role(10, OverrideEffect::DENY),
        on_role(20, OverrideEffect::DENY),
        on_role(30, OverrideEffect::ALLOW),
    ];
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        default_member_role_id: 0,
        roles: vec![
            role(10, "@everyone", 0, &[C::VIEW_CHANNEL, C::CONNECT, C::SPEAK]),
            role(20, "Member", 1, &[C::SEND_MESSAGES]),
            role(30, "Moderator", 2, &[C::MANAGE_ROLES, C::KICK_MEMBERS]),
            role(40, "Admin", 3, &[C::ADMINISTRATOR]),
        ],
        members: vec![member(2, &[20, 30]), member(3, &[20]), member(4, &[40])],
        channels: vec![
            channel(100, 0, false, private),
            channel(101, 100, true, Vec::new()),
            channel(102, 100, false, Vec::new()),
        ],
    }
}

/// Storage in memory, as `authorityTestBackend` of the Go tests.
struct Store<'a> {
    policy: &'a Mutex<RolePolicy>,
    /// With it a change is answered by the policy it would save and this
    /// error, and nothing is saved.
    ambiguous: Option<&'a str>,
}

fn store(policy: &Mutex<RolePolicy>) -> Store<'_> {
    Store {
        policy,
        ambiguous: None,
    }
}

impl PolicyBackend for Store<'_> {
    fn role_policy(&self, _: &dyn Context) -> Result<RolePolicy, Error> {
        Ok(self.policy.lock().unwrap().clone())
    }

    fn change_role_policy(
        &self,
        _: &dyn Context,
        actor_id: i64,
        change: &RoleChange,
    ) -> Result<RolePolicy, Error> {
        let mut policy = self.policy.lock().unwrap();
        let next = apply_role_change(&policy, actor_id, change.clone())?;
        if let Some(text) = self.ambiguous {
            return Err(Error::Other(text.into()));
        }
        *policy = next.clone();
        Ok(next)
    }
}

fn delete_member_role() -> RoleChange {
    RoleChange {
        kind: RoleChangeKind::ROLE_DELETE,
        role_id: 20,
        expected_revision: 1,
        ..RoleChange::default()
    }
}

fn delete_channel(policy: &RolePolicy) -> RolePolicy {
    let change = ChannelTreeChange {
        kind: ChannelChangeKind::DELETE,
        expected_revision: 1,
        channel_id: 102,
        ..ChannelTreeChange::default()
    };
    apply_channel_tree_change(policy, 1, &change).unwrap()
}

type Evaluators<'a> = (&'a dyn Context, &'a RoleEvaluator, &'a RoleEvaluator);

fn quiet(_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator) -> Result<(), Error> {
    Ok(())
}

fn sees(e: &RoleEvaluator, user: i64, channel: i64) -> bool {
    e.evaluate(user, channel, &C::VIEW_CHANNEL).allowed
}

fn nothing(_: &RoleEvaluator) -> Result<(), Error> {
    Ok(())
}

// authority_test.go

#[test]
fn refresh_if_changed_publishes_external_registration() {
    let policy = Mutex::new(RolePolicy {
        default_member_role_id: 20,
        ..fixture()
    });
    let reconciliations = AtomicUsize::new(0);
    let count = |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| {
        reconciliations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let a = Authority::new(&Background, store(&policy), count).unwrap();
    let no_session = |_: i64| true;
    assert_eq!(a.refresh_if_changed(&Background, 0, None), Ok(()));
    assert_eq!(reconciliations.load(Ordering::SeqCst), 0);
    policy.lock().unwrap().members.push(member(5, &[20]));
    assert_eq!(
        a.refresh_if_changed(&Background, 5, Some(&no_session)),
        Ok(())
    );
    assert_eq!(reconciliations.load(Ordering::SeqCst), 0);
    // The new member got the default role.
    assert_eq!(
        a.with_access(&Background, 5, 102, &C::SEND_MESSAGES, nothing),
        Ok(())
    );
    assert_eq!(
        a.refresh_if_changed(&Background, 5, Some(&no_session)),
        Ok(())
    );
    assert_eq!(reconciliations.load(Ordering::SeqCst), 0);
    // Another change at the same revision is reconciled.
    policy.lock().unwrap().members[1].role_ids = vec![20, 30];
    assert_eq!(
        a.refresh_if_changed(&Background, 5, Some(&no_session)),
        Ok(())
    );
    assert_eq!(reconciliations.load(Ordering::SeqCst), 1);
}

#[test]
fn refresh_reconciles_default_role_revocation_and_live_member() {
    for (hides, no_session) in [(true, true), (false, false)] {
        let mut first = RolePolicy {
            default_member_role_id: 20,
            ..fixture()
        };
        if hides {
            first.channels[2].overrides = vec![RoleOverride {
                role_id: 20,
                user_id: 0,
                capability: C::VIEW_CHANNEL,
                effect: OverrideEffect::DENY,
            }];
        }
        let policy = Mutex::new(first);
        let reconciliations = AtomicUsize::new(0);
        let count = |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| {
            reconciliations.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let a = Authority::new(&Background, store(&policy), count).unwrap();
        policy.lock().unwrap().members.push(member(5, &[20]));
        let answer = move |_: i64| no_session;
        assert_eq!(a.refresh_if_changed(&Background, 5, Some(&answer)), Ok(()));
        assert_eq!(reconciliations.load(Ordering::SeqCst), 1, "hides {hides}");
    }
}

#[test]
fn validates_integration_before_mutation() {
    let policy = Mutex::new(fixture());
    let reconciled = AtomicBool::new(false);
    let mark = |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| {
        reconciled.store(true, Ordering::SeqCst);
        Ok(())
    };
    let a = Authority::new(&Background, store(&policy), mark).unwrap();
    let change = delete_member_role();
    let denied = Error::Other("integration admission unavailable".into());
    let deny = |_: &dyn Context| {
        // The check runs under the barrier that stops readers.
        assert_eq!(a.try_with_policy(nothing), Err(Error::Busy));
        Err(denied.clone())
    };
    let got = a.change_role_policy_validated(&Background, 1, &change, Some(&deny));
    assert_eq!(got, Err(denied.clone()));
    assert!(policy.lock().unwrap().revision == 1 && !reconciled.load(Ordering::SeqCst));
    assert_eq!(a.role_policy(&Background).map(|p| p.revision), Ok(1));
    let pass = |_: &dyn Context| Ok(());
    let got = a.change_role_policy_validated(&Background, 1, &change, Some(&pass));
    assert!(got.unwrap().revision == 2 && reconciled.load(Ordering::SeqCst));
}

#[test]
fn revocation_waits_for_protected_operation() {
    let policy = Mutex::new(fixture());
    let a = Authority::new(&Background, store(&policy), quiet).unwrap();
    let (entered, is_entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (changed, is_changed) = mpsc::channel();
    let released = Mutex::new(released);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            a.with_access(&Background, 3, 102, &C::VIEW_CHANNEL, |_| {
                entered.send(()).unwrap();
                released.lock().unwrap().recv().unwrap();
                Ok(())
            })
        });
        is_entered.recv().unwrap();
        let writer = scope.spawn(|| {
            let mut everyone = fixture().roles[0].clone();
            everyone.permissions.clear();
            let change = RoleChange {
                kind: RoleChangeKind::ROLE_UPDATE,
                role: everyone,
                expected_revision: 1,
                ..RoleChange::default()
            };
            changed
                .send(a.change_role_policy(&Background, 1, &change).map(|_| ()))
                .unwrap();
        });
        // The writer cannot get in while the protected effect runs.
        assert!(is_changed.recv_timeout(Duration::from_millis(50)).is_err());
        release.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), Ok(()));
        writer.join().unwrap();
        assert_eq!(is_changed.recv().unwrap(), Ok(()));
    });
    let called = AtomicBool::new(false);
    let got = a.with_access(&Background, 3, 102, &C::VIEW_CHANNEL, |_| {
        called.store(true, Ordering::SeqCst);
        Ok(())
    });
    assert!(got == Err(Error::RoleForbidden) && !called.load(Ordering::SeqCst));
}

#[test]
fn failed_reconciliation_closes_access_until_reload() {
    let policy = Mutex::new(fixture());
    let fail = AtomicBool::new(true);
    let reconcile =
        |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| match fail.load(Ordering::SeqCst) {
            true => Err(Error::Other("key rotation failed".into())),
            false => Ok(()),
        };
    let a = Authority::new(&Background, store(&policy), reconcile).unwrap();
    let error = a
        .change_role_policy(&Background, 1, &delete_member_role())
        .unwrap_err();
    assert!(error.is_unavailable());
    let Error::EnforcementPending { committed, .. } = error else {
        panic!("{error:?}");
    };
    assert!(committed.revision == 2 && policy.lock().unwrap().revision == 2);
    // Not even the owner gets past a failed reconciliation.
    let got = a.with_access(&Background, 1, 102, &C::VIEW_CHANNEL, nothing);
    assert!(got.unwrap_err().is_unavailable());
    fail.store(false, Ordering::SeqCst);
    let saved = std::mem::replace(&mut *policy.lock().unwrap(), fixture());
    // A revision older than the saved change does not recover.
    assert!(a.reload(&Background).unwrap_err().is_unavailable());
    *policy.lock().unwrap() = saved;
    assert_eq!(a.reload(&Background), Ok(()));
    assert_eq!(
        a.with_access(&Background, 1, 102, &C::VIEW_CHANNEL, nothing),
        Ok(())
    );
}

/// A context its storage cancels in the middle of a commit, as a caller
/// that closes its connection would.
struct Caller<'a>(&'a AtomicBool);

impl Context for Caller<'_> {
    fn check(&self) -> Result<(), Error> {
        match self.0.load(Ordering::SeqCst) {
            true => Err(Error::Canceled),
            false => Ok(()),
        }
    }
}

struct Cancelling<'a> {
    policy: &'a Mutex<RolePolicy>,
    cancelled: &'a AtomicBool,
}

impl PolicyBackend for Cancelling<'_> {
    fn role_policy(&self, _: &dyn Context) -> Result<RolePolicy, Error> {
        Ok(self.policy.lock().unwrap().clone())
    }

    fn change_role_policy(
        &self,
        ctx: &dyn Context,
        _: i64,
        _: &RoleChange,
    ) -> Result<RolePolicy, Error> {
        self.cancelled.store(true, Ordering::SeqCst);
        ctx.check()?;
        let mut policy = self.policy.lock().unwrap();
        policy.revision += 1;
        Ok(policy.clone())
    }
}

#[test]
fn change_ignores_caller_cancel_after_preflight() {
    let (policy, cancelled) = (Mutex::new(fixture()), AtomicBool::new(false));
    let backend = Cancelling {
        policy: &policy,
        cancelled: &cancelled,
    };
    let reconcile = |ctx: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| ctx.check();
    let a = Authority::new(&Background, backend, reconcile).unwrap();
    let got = a.change_role_policy(&Caller(&cancelled), 1, &delete_member_role());
    assert_eq!(got.map(|p| p.revision), Ok(2));
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(
        a.with_access(&Background, 1, 102, &C::VIEW_CHANNEL, nothing),
        Ok(())
    );
}

// authority_packet_gate_test.go

/// Realtime voice uses `try_with_policy`. A writer that only waits behind a
/// long shared lease must not make packets fail; one that holds the gate
/// must.
#[test]
fn packet_policy_lease_ignores_queued_writer_but_not_active_writer() {
    let policy = Mutex::new(fixture());
    let reconciling = AtomicBool::new(false);
    let (reconcile_entered, is_reconciling) = mpsc::channel();
    let (reconcile_release, reconcile_released) = mpsc::channel::<()>();
    let (reconcile_entered, reconcile_released) = (
        Mutex::new(reconcile_entered),
        Mutex::new(reconcile_released),
    );
    let reconcile = |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| {
        if reconciling.load(Ordering::SeqCst) {
            reconcile_entered.lock().unwrap().send(()).unwrap();
            reconcile_released.lock().unwrap().recv().unwrap();
        }
        Ok(())
    };
    let a = Authority::new(&Background, store(&policy), reconcile).unwrap();
    let (lease_held, is_held) = mpsc::channel();
    let (lease_release, lease_released) = mpsc::channel::<()>();
    let lease_released = Mutex::new(lease_released);
    std::thread::scope(|scope| {
        let lease = scope.spawn(|| {
            a.with_policy(&Background, |_| {
                lease_held.send(()).unwrap();
                lease_released.lock().unwrap().recv().unwrap();
                Ok(())
            })
        });
        is_held.recv().unwrap();
        reconciling.store(true, Ordering::SeqCst);
        policy.lock().unwrap().members[1].role_ids = vec![20, 30];
        let writer = scope.spawn(|| a.reload(&Background));
        std::thread::sleep(Duration::from_millis(20)); // lets the reload queue on the gate
        assert_eq!(
            a.try_with_policy(nothing),
            Ok(()),
            "a queued writer dropped a packet"
        );
        lease_release.send(()).unwrap();
        assert_eq!(lease.join().unwrap(), Ok(()));
        is_reconciling.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(a.try_with_policy(nothing), Err(Error::Busy));
        reconcile_release.send(()).unwrap();
        assert_eq!(writer.join().unwrap(), Ok(()));
    });
    assert_eq!(a.try_with_policy(nothing), Ok(()));
}

struct Blocking<'a> {
    policy: RolePolicy,
    armed: &'a AtomicBool,
    entered: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl PolicyBackend for Blocking<'_> {
    fn role_policy(&self, _: &dyn Context) -> Result<RolePolicy, Error> {
        if self.armed.load(Ordering::SeqCst) {
            self.entered.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        Ok(self.policy.clone())
    }

    fn change_role_policy(
        &self,
        _: &dyn Context,
        _: i64,
        _: &RoleChange,
    ) -> Result<RolePolicy, Error> {
        Err(Error::Unavailable(None))
    }
}

/// Every login refreshes. Without a change of policy it must not take the
/// exclusive gate, also while it reads a slow database.
#[test]
fn unchanged_login_refresh_keeps_packet_gate_open() {
    let armed = AtomicBool::new(false);
    let (entered, is_entered) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let backend = Blocking {
        policy: fixture(),
        armed: &armed,
        entered: Mutex::new(entered),
        release: Mutex::new(released),
    };
    let a = Authority::new(&Background, backend, quiet).unwrap();
    armed.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let refresh = scope.spawn(|| a.refresh_if_changed(&Background, 0, None));
        is_entered.recv().unwrap();
        assert_eq!(a.try_with_policy(nothing), Ok(()));
        armed.store(false, Ordering::SeqCst);
        release.send(()).unwrap();
        assert_eq!(refresh.join().unwrap(), Ok(()));
    });
}

/// A realtime caller must tell a gate that is busy for a moment from a
/// missing policy: only the first may reuse an earlier decision.
#[test]
fn try_with_policy_distinguishes_busy_from_unavailable() {
    let policy = Mutex::new(fixture());
    let fail =
        |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| Err(Error::Other("no".into()));
    let a = Authority::new(&Background, store(&policy), fail).unwrap();
    let busy = a.with_exclusive_policy(&Background, |_| Ok(a.try_with_policy(nothing)));
    let busy = busy.unwrap().unwrap_err();
    assert!(busy == Error::Busy && busy.is_unavailable());
    // Go's second half takes an Authority that was never set up; here one
    // that a failed reconciliation has closed.
    a.change_role_policy(&Background, 1, &delete_member_role())
        .unwrap_err();
    let closed = a.try_with_policy(nothing).unwrap_err();
    assert!(closed.is_unavailable() && closed != Error::Busy);
}

// lifecycle_test.go

#[test]
fn lifecycle_no_op_does_not_commit_or_close_authority() {
    let policy = Mutex::new(fixture());
    let never =
        |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| panic!("no-op was reconciled");
    let a = Authority::new(&Background, store(&policy), never).unwrap();
    let unchanged = |_: &dyn Context| Err(CommitError::from(Error::LifecycleUnchanged));
    assert_eq!(
        a.change_lifecycle_policy(&Background, 1, unchanged),
        Err(Error::LifecycleUnchanged)
    );
    assert_eq!(a.role_policy(&Background).map(|p| p.revision), Ok(1));
}

#[test]
fn lifecycle_commit_and_reconciliation_exclude_protected_readers() {
    let policy = Mutex::new(fixture());
    let reconciled = AtomicBool::new(false);
    let reconcile = |(_, before, after): Evaluators<'_>| {
        assert_ne!(sees(before, 3, 102), sees(after, 3, 102), "wrong policies");
        reconciled.store(true, Ordering::SeqCst);
        Ok(())
    };
    let reconcile = |ctx: &dyn Context, before: &RoleEvaluator, after: &RoleEvaluator| {
        reconcile((ctx, before, after))
    };
    let a = Authority::new(&Background, store(&policy), reconcile).unwrap();
    let commit = |_: &dyn Context| {
        assert_eq!(
            a.try_with_policy(nothing),
            Err(Error::Busy),
            "a reader entered during the commit"
        );
        let mut policy = policy.lock().unwrap();
        *policy = delete_channel(&policy);
        Ok(policy.clone())
    };
    let got = a.change_lifecycle_policy(&Background, 1, commit);
    assert!(got.unwrap().revision == 2 && reconciled.load(Ordering::SeqCst));
    let got = a.with_access(&Background, 3, 102, &C::VIEW_CHANNEL, nothing);
    assert_eq!(got, Err(Error::RoleForbidden));
}

#[test]
fn lifecycle_known_commit_failure_retains_revision_for_recovery() {
    let policy = Mutex::new(fixture());
    let (staged, mirrored) = (AtomicBool::new(false), AtomicBool::new(false));
    let reconcile = |_: &dyn Context, _: &RoleEvaluator, _: &RoleEvaluator| {
        assert!(
            staged.load(Ordering::SeqCst),
            "recovery lost the committed resource"
        );
        mirrored.store(true, Ordering::SeqCst);
        Ok(())
    };
    let a = Authority::new(&Background, store(&policy), reconcile).unwrap();
    let commit = |_: &dyn Context| {
        let mut policy = policy.lock().unwrap();
        *policy = delete_channel(&policy);
        staged.store(true, Ordering::SeqCst);
        Err(CommitError {
            error: Error::Other("state mirroring failed after commit".into()),
            committed: Some(Box::new(policy.clone())),
        })
    };
    let error = a
        .change_lifecycle_policy(&Background, 1, commit)
        .unwrap_err();
    let Error::EnforcementPending { committed, .. } = error else {
        panic!("{error:?}");
    };
    assert!(committed.revision == 2 && !mirrored.load(Ordering::SeqCst));
    assert!(
        a.with_policy(&Background, nothing)
            .unwrap_err()
            .is_unavailable()
    );
    let saved = std::mem::replace(&mut *policy.lock().unwrap(), fixture());
    assert!(
        a.reload(&Background).unwrap_err().is_unavailable(),
        "accepted an old revision"
    );
    *policy.lock().unwrap() = saved;
    assert!(a.reload(&Background) == Ok(()) && mirrored.load(Ordering::SeqCst));
}

/// Not in Go, where a panic in `commit` leaves the evaluator in place
/// (`rust/MAP.md`): here it closes access until a reload, also for a
/// caller that catches the panic.
#[test]
fn panic_in_commit_closes_access_until_reload() {
    let policy = Mutex::new(fixture());
    let a = Authority::new(&Background, store(&policy), quiet).unwrap();
    // A panic before the commit changes nothing.
    let validate = |_: &dyn Context| -> Result<(), Error> { panic!("validation") };
    let change = delete_member_role();
    let early = catch_unwind(AssertUnwindSafe(|| {
        a.change_role_policy_validated(&Background, 1, &change, Some(&validate))
    }));
    assert!(early.is_err());
    assert_eq!(a.with_policy(&Background, nothing), Ok(()));
    assert_eq!(a.try_with_policy(nothing), Ok(()));
    // The commit saves a revocation and panics.
    let commit = |_: &dyn Context| -> Result<RolePolicy, CommitError> {
        let mut policy = policy.lock().unwrap();
        *policy = delete_channel(&policy);
        drop(policy);
        panic!("after the commit")
    };
    let late = catch_unwind(AssertUnwindSafe(|| {
        a.change_lifecycle_policy(&Background, 1, commit)
    }));
    assert!(late.is_err());
    assert!(
        a.with_policy(&Background, nothing)
            .unwrap_err()
            .is_unavailable()
    );
    assert!(a.try_with_policy(nothing).unwrap_err().is_unavailable());
    assert!(a.role_policy(&Background).unwrap_err().is_unavailable());
    assert_eq!(a.reload(&Background), Ok(()));
    assert_eq!(a.role_policy(&Background).map(|p| p.revision), Ok(2));
    assert_eq!(a.try_with_policy(nothing), Ok(()));
}

#[test]
fn lifecycle_stale_revision_does_not_invoke_commit() {
    let policy = Mutex::new(fixture());
    let a = Authority::new(&Background, store(&policy), quiet).unwrap();
    let commit = |_: &dyn Context| -> Result<RolePolicy, CommitError> {
        panic!("a stale change reached the writer")
    };
    assert_eq!(
        a.change_lifecycle_policy(&Background, 0, commit),
        Err(Error::RoleConflict)
    );
}

#[test]
fn ordinary_role_commit_candidate_is_not_acknowledged_as_durable() {
    let policy = Mutex::new(fixture());
    let backend = Store {
        policy: &policy,
        ambiguous: Some("ambiguous commit"),
    };
    let a = Authority::new(&Background, backend, quiet).unwrap();
    let got = a.change_role_policy(&Background, 1, &delete_member_role());
    assert_eq!(got, Err(Error::Other("ambiguous commit".into())));
    assert_eq!(a.reload(&Background), Ok(()));
}
