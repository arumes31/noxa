//! ICE server deduplication and remote ICE candidate budgeting (port of
//! `internal/connectionbenchmark/candidate_budget.go`).

use std::collections::HashSet;
use std::fmt;

use noxa_netproto::IceServer;

/// Maximum distinct discovery URLs kept across all server-supplied ICE servers.
pub const MAX_ICE_SERVER_URLS: usize = 16;

/// Maximum distinct remote ICE candidates admitted across answer, offers and
/// trickled candidates.
pub const MAX_REMOTE_ICE_CANDIDATE: usize = 64;

/// Mirrors Go's `errTooManyCandidates` ("server sent too many media candidates").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyCandidatesError;

impl fmt::Display for TooManyCandidatesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("server sent too many media candidates")
    }
}

impl std::error::Error for TooManyCandidatesError {}

/// Deduplicates server-supplied discovery URLs and keeps at most
/// [`MAX_ICE_SERVER_URLS`] across all entries.
#[must_use]
pub fn bounded_ice_servers(servers: &[IceServer]) -> Vec<IceServer> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for server in servers {
        let mut urls = Vec::new();
        for url in &server.urls {
            if seen.contains(url.as_str()) || seen.len() >= MAX_ICE_SERVER_URLS {
                continue;
            }
            seen.insert(url.as_str());
            urls.push(url.clone());
        }
        if !urls.is_empty() {
            out.push(IceServer {
                urls,
                username: server.username.clone(),
                credential: server.credential.clone(),
            });
        }
    }
    out
}

/// Counts distinct remote candidates across the initial answer, later offers
/// and trickled candidates without double-charging repeated candidates.
#[derive(Debug, Default)]
pub struct CandidateBudget {
    seen: HashSet<String>,
}

impl CandidateBudget {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn admit(&mut self, candidate: &str) -> Result<(), TooManyCandidatesError> {
        let trimmed = candidate.trim();
        let normalized = trimmed.strip_prefix("a=").unwrap_or(trimmed).trim();
        if normalized.is_empty() {
            return Ok(());
        }
        if self.seen.contains(normalized) {
            return Ok(());
        }
        if self.seen.len() >= MAX_REMOTE_ICE_CANDIDATE {
            return Err(TooManyCandidatesError);
        }
        self.seen.insert(normalized.to_owned());
        Ok(())
    }

    /// Charges every `a=candidate:` attribute line in a remote SDP description.
    pub fn admit_sdp(&mut self, sdp: &str) -> Result<(), TooManyCandidatesError> {
        for line in sdp.lines() {
            let line = line.trim();
            if line.starts_with("a=candidate:") {
                self.admit(line)?;
            }
        }
        Ok(())
    }
}
