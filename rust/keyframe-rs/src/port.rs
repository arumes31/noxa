//! Adapter between the rust-anything bridge and `noxa_keyframe`.
//! The port itself lives in `rust/crates/noxa-keyframe`.
//!
//! The Go side of the bridge is `testdata/keyframe`. The bridge carries no
//! methods, so one call is one life of a `FeedbackGate`: the list of its
//! `Allow` calls, with the time as Go's `time.Unix(NowSec, NowNsec)` and the
//! backlog as nanoseconds. The exported constants cross as functions.

#![forbid(unsafe_code)]

use noxa_keyframe::{FeedbackGate, Time};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Step {
    now_sec: i64,
    now_nsec: i64,
    backlog: i64,
}

/// Port of `FeedbackGate` (`keyframe/adapter.go:36`).
///
/// `steps` is `None` for Go's nil slice, which is a life without calls.
pub fn feedback_gate(steps: Option<Vec<serde_json::Value>>) -> Result<serde_json::Value, String> {
    let mut gate = FeedbackGate::default();
    let initial = gate.deferred();
    let mut results = Vec::new();
    for step in steps.unwrap_or_default() {
        let step: Step = serde_json::from_value(step).map_err(|e| format!("bridge: {e}"))?;
        let allowed = gate.allow(Time::from_unix(step.now_sec, step.now_nsec), step.backlog);
        results.push(json!({"Allowed": allowed, "Deferred": gate.deferred()}));
    }
    Ok(json!({"Initial": initial, "Steps": Value::Array(results)}))
}

/// Port of `BacklogLimit` (`keyframe/adapter.go:47`).
pub fn backlog_limit() -> Result<i64, String> {
    Ok(noxa_keyframe::BACKLOG_LIMIT)
}

/// Port of `MinBackloggedInterval` (`keyframe/adapter.go:50`).
pub fn min_backlogged_interval() -> Result<i64, String> {
    Ok(noxa_keyframe::MIN_BACKLOGGED_INTERVAL)
}

/// Port of `MaxBackloggedInterval` (`keyframe/adapter.go:53`).
pub fn max_backlogged_interval() -> Result<i64, String> {
    Ok(noxa_keyframe::MAX_BACKLOGGED_INTERVAL)
}
