//! The tests of `internal/mediacc/keyframe/gate_test.go`.

use noxa_keyframe::{BACKLOG_LIMIT, FeedbackGate, Time};

const MILLISECOND: i64 = 1_000_000;
const SECOND: i64 = 1000 * MILLISECOND;
/// `time.Unix(100, 0)` and `nanos` after it.
fn at(nanos: i64) -> Time {
    Time::from_unix(100, nanos)
}

#[test]
fn gate_forwards_receivable_requests() {
    let mut gate = FeedbackGate::default();
    for i in 0..20 {
        assert!(
            gate.allow(at(i * 200 * MILLISECOND), BACKLOG_LIMIT),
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
        .filter(|offset| gate.allow(at(*offset), SECOND))
        .collect();
    assert_eq!(forwarded, [0, 2, 6, 14, 30, 46].map(|s| s * SECOND));
    assert_ne!(gate.deferred(), 0, "deferrals not counted");
}

#[test]
fn gate_forwards_at_once_when_backlog_clears() {
    let mut gate = FeedbackGate::default();
    assert!(gate.allow(at(0), SECOND), "first request deferred");
    assert!(
        !gate.allow(at(500 * MILLISECOND), SECOND),
        "backlogged repeat forwarded inside the allowance"
    );
    assert!(
        gate.allow(at(700 * MILLISECOND), 100 * MILLISECOND),
        "request after the backlog cleared was deferred"
    );
    // The allowance restarts from the minimum after recovery.
    assert!(gate.allow(at(3 * SECOND), SECOND));
    assert!(!gate.allow(at(4 * SECOND), SECOND));
    assert!(
        gate.allow(at(5 * SECOND), SECOND),
        "minimum allowance not honoured after recovery"
    );
}

/// Not in `gate_test.go`: a request forwarded at Go's zero time counts as
/// none, so the next backlogged one is forwarded however soon it comes.
#[test]
fn zero_time_stands_for_never() {
    let mut gate = FeedbackGate::default();
    assert!(gate.allow(Time::default(), 0));
    assert!(gate.allow(Time::default().add(1), SECOND));
    assert!(!gate.allow(Time::default().add(2), SECOND));
    assert_eq!(gate.deferred(), 1);
}
