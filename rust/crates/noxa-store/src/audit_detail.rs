//! Server-authored audit detail envelope (port of `internal/store/audit_detail.go`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Current schema version of [`AuditDetail`].
pub const AUDIT_DETAIL_VERSION: i32 = 1;

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Server-authored audit envelope carrying explicit channel IDs so readers can
/// authorize the complete record without guessing scope from free-form text.
/// An empty `channels` vector explicitly marks a server-wide record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditDetail {
    pub version: i32,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub revision: i64,
    #[serde(rename = "channel_ids")]
    pub channels: Vec<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

impl AuditDetail {
    /// Creates a new version-1 server-scoped detail envelope.
    #[must_use]
    pub fn new(revision: i64, channels: Vec<i64>) -> Self {
        Self {
            version: AUDIT_DETAIL_VERSION,
            revision,
            channels,
            text: String::new(),
            before: None,
            after: None,
        }
    }
}
