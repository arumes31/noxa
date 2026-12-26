//! The tests of `internal/mediacc/keyframe/gate_test.go`.

use noxa_keyframe::{BACKLOG_LIMIT, FeedbackGate};

const MILLISECOND: i64 = 1_000_000;
const SECOND: i64 = 1000 * MILLISECOND;
/// `time.Unix(100, 0)`.
const START: i64 = 100 * SECOND;

#[test]
fn gate_forwards_receivable_requests() {
    let mut gate = FeedbackGate::default();
    for i in 0..20 {
        assert!(
            gate.allow(START + i * 200 * MILLISECOND, BACKLOG_LIMIT),
            "request {i} with a receivable backlog was deferred"
        );
    }
    assert_eq!(gate.deferred(), 0, "deferred count without deferral");
}

#[test]
fn gate_backs_off_while_backlogged() {
    let mut gate = FeedbackGate::default();
    // A receiver repeating its request every 200 ms for a minute while its
    // relay queue stays backlogged.
    let forwarded: Vec<i64> = (0..=60 * SECOND)
        .step_by(200_000_000)
        .filter(|at| gate.allow(START + at, SECOND))
        .collect();
    assert_eq!(forwarded, [0, 2, 6, 14, 30, 46].map(|s| s * SECOND));
    assert_ne!(gate.deferred(), 0, "deferrals not counted");
}

#[test]
fn gate_forwards_at_once_when_backlog_clears() {
    let mut gate = FeedbackGate::default();
    assert!(gate.allow(START, SECOND), "first request deferred");
    assert!(
        !gate.allow(START + 500 * MILLISECOND, SECOND),
        "backlogged repeat forwarded inside the allowance"
    );
    assert!(
        gate.allow(START + 700 * MILLISECOND, 100 * MILLISECOND),
        "request after the backlog cleared was deferred"
    );
    // The allowance restarts from the minimum after recovery.
    assert!(gate.allow(START + 3 * SECOND, SECOND));
    assert!(!gate.allow(START + 4 * SECOND, SECOND));
    assert!(
        gate.allow(START + 5 * SECOND, SECOND),
        "minimum allowance not honoured after recovery"
    );
}
