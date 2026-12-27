//! Echo isolation scope, whisper scope, publisher access & SDP sanitization,
//! and video recording consumer audience helpers (`echo_scope.go`,
//! `whisper_scope.go`, `publisher_access.go`, `video_audience.go`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::RwLock;
use std::sync::atomic::Ordering;

use crate::media_delivery::MediaWriteError;
use crate::media_egress::MediaDelivery;
use crate::rtp::SLOT_MIC;
use crate::video_watch::watch_slot;

/// How a final-write scope gate treats a pending control update
/// (`echo_scope.go:mediaScopeMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaScopeMode {
    Try,
    Wait,
}

/// Echo channel isolation state (`echo_scope.go`).
#[derive(Debug, Default)]
pub struct EchoScope {
    echo_channel: i64,
    scope_epoch: u64,
    members: RwLock<HashMap<String, u64>>,
}

impl EchoScope {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn echo_channel(&self) -> i64 {
        self.echo_channel
    }

    pub fn set_echo_channel(&mut self, channel_id: i64) {
        self.echo_channel = channel_id;
    }

    pub fn in_echo(&self, client: &str, client_chan: &HashMap<String, i64>) -> bool {
        self.echo_channel != 0 && client_chan.get(client).copied().unwrap_or(0) == self.echo_channel
    }

    /// Reports whether `subscriber` may receive tracks from `publisher` under
    /// echo isolation (`echo_scope.go:echoPublisherAllowedLocked`).
    pub fn echo_publisher_allowed(
        &self,
        subscriber: &str,
        publisher: &str,
        client_chan: &HashMap<String, i64>,
    ) -> bool {
        subscriber == publisher
            || (!self.in_echo(subscriber, client_chan) && !self.in_echo(publisher, client_chan))
    }

    /// Reports whether `sender`'s whisper is active (whispers are suppressed in
    /// the echo channel) (`echo_scope.go:whisperActiveLocked`).
    pub fn whisper_active(
        &self,
        sender: &str,
        cfg_active: bool,
        client_chan: &HashMap<String, i64>,
    ) -> bool {
        cfg_active && !self.in_echo(sender, client_chan)
    }

    /// Returns the echo epoch assigned to `client` (0 if not in echo).
    pub fn member_epoch(&self, client: &str) -> u64 {
        self.members
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(client)
            .copied()
            .unwrap_or(0)
    }

    /// Recomputes echo membership epochs only when membership actually changes
    /// (`echo_scope.go:refreshEchoScopeLocked`). Returns `true` if updated.
    pub fn refresh(
        &mut self,
        channel_members: &HashMap<i64, BTreeSet<String>>,
        client_chan: &HashMap<String, i64>,
    ) -> bool {
        if !self.needs_refresh(channel_members, client_chan) {
            return false;
        }
        let mut members = self.members.write().unwrap_or_else(|e| e.into_inner());
        let echo_channel = self.echo_channel;
        members.retain(|client, _| {
            echo_channel != 0 && client_chan.get(client).copied().unwrap_or(0) == echo_channel
        });
        if echo_channel == 0 {
            return true;
        }
        if let Some(ch_members) = channel_members.get(&echo_channel) {
            for client in ch_members {
                if members.get(client).copied().unwrap_or(0) == 0 {
                    self.scope_epoch += 1;
                    members.insert(client.clone(), self.scope_epoch);
                }
            }
        }
        true
    }

    fn needs_refresh(
        &self,
        channel_members: &HashMap<i64, BTreeSet<String>>,
        client_chan: &HashMap<String, i64>,
    ) -> bool {
        let members = self.members.read().unwrap_or_else(|e| e.into_inner());
        for client in members.keys() {
            if !self.in_echo(client, client_chan) {
                return true;
            }
        }
        if self.echo_channel == 0 {
            return false;
        }
        if let Some(ch_members) = channel_members.get(&self.echo_channel) {
            for client in ch_members {
                if members.get(client).copied().unwrap_or(0) == 0 {
                    return true;
                }
            }
        }
        false
    }

    /// Validates `delivery` against the current echo scope (`echoAllowedLocked`).
    pub fn echo_allowed(&self, delivery: &MediaDelivery) -> bool {
        let members = self.members.read().unwrap_or_else(|e| e.into_inner());
        Self::echo_allowed_map(&members, delivery)
    }

    fn echo_allowed_map(members: &HashMap<String, u64>, delivery: &MediaDelivery) -> bool {
        let sender_epoch = members.get(&delivery.sender_id).copied().unwrap_or(0);
        if delivery.echo_epoch != sender_epoch {
            return false;
        }
        if (sender_epoch != 0 || members.get(&delivery.recipient_id).copied().unwrap_or(0) != 0)
            && (delivery.tap || delivery.sender_id != delivery.recipient_id)
        {
            return false;
        }
        true
    }

    /// Executes `write` under a shared echo-scope lock (`withEchoScope`).
    /// Returns `(busy, result)`.
    pub fn gated<F>(
        &self,
        delivery: &MediaDelivery,
        mode: MediaScopeMode,
        write: F,
    ) -> (bool, Result<(), MediaWriteError>)
    where
        F: FnOnce() -> Result<(), MediaWriteError>,
    {
        let guard = match mode {
            MediaScopeMode::Wait => self.members.read().unwrap_or_else(|e| e.into_inner()),
            MediaScopeMode::Try => match self.members.try_read() {
                Ok(g) => g,
                Err(_) => return (true, Ok(())),
            },
        };
        if !Self::echo_allowed_map(&guard, delivery) {
            return (false, Ok(()));
        }
        (false, write())
    }
}

/// Per-sender whisper configuration (`router.go:whisperConfig`).
#[derive(Debug, Clone, Default)]
pub struct WhisperConfig {
    pub active: bool,
    pub revision: u64,
    pub clients: BTreeSet<String>,
    pub channels: BTreeSet<i64>,
}

/// Snapshot of a sender's whisper authorization scope (`whisper_scope.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhisperScope {
    pub active: bool,
    pub revision: u64,
    pub targets: BTreeSet<String>,
}

/// Final-write whisper authorization table (`whisper_scope.go`).
#[derive(Debug, Default)]
pub struct WhisperScopeTable {
    scope_epoch: u64,
    scopes: RwLock<BTreeMap<String, WhisperScope>>,
}

impl WhisperScopeTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes the set of whisper recipients for `sender` (`whisperTargetsLocked`).
    pub fn whisper_targets(
        sender: &str,
        cfg: &WhisperConfig,
        channel_members: &HashMap<i64, BTreeSet<String>>,
    ) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for client in &cfg.clients {
            if client != sender {
                out.insert(client.clone());
            }
        }
        for &ch in &cfg.channels {
            if let Some(members) = channel_members.get(&ch) {
                for client in members {
                    if client != sender {
                        out.insert(client.clone());
                    }
                }
            }
        }
        out
    }

    /// Recomputes whisper scope epochs and target sets (`refreshWhisperScopesLocked`).
    pub fn refresh(
        &mut self,
        whispers: &mut BTreeMap<String, WhisperConfig>,
        echo: &EchoScope,
        channel_members: &HashMap<i64, BTreeSet<String>>,
        client_chan: &HashMap<String, i64>,
    ) {
        let mut scopes = self.scopes.write().unwrap_or_else(|e| e.into_inner());
        scopes.retain(|sender, _| whispers.contains_key(sender));
        for (sender, cfg) in whispers.iter_mut() {
            let active = echo.whisper_active(sender, cfg.active, client_chan);
            let mut targets = BTreeSet::new();
            if active {
                for recipient in Self::whisper_targets(sender, cfg, channel_members) {
                    if client_chan.get(&recipient).copied().unwrap_or(0) > 0 {
                        targets.insert(recipient);
                    }
                }
            }
            if let Some(previous) = scopes.get(sender)
                && previous.active == active
                && previous.targets == targets
            {
                cfg.revision = previous.revision;
                continue;
            }
            self.scope_epoch += 1;
            cfg.revision = self.scope_epoch;
            scopes.insert(
                sender.clone(),
                WhisperScope {
                    active,
                    revision: cfg.revision,
                    targets,
                },
            );
        }
    }

    /// Returns a copy of `sender`'s current whisper scope, if any.
    pub fn scope_of(&self, sender: &str) -> Option<WhisperScope> {
        self.scopes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(sender)
            .cloned()
    }

    /// Validates `delivery` against the current whisper scope (`whisperAllowedLocked`).
    pub fn whisper_allowed(&self, delivery: &MediaDelivery) -> bool {
        let scopes = self.scopes.read().unwrap_or_else(|e| e.into_inner());
        Self::whisper_allowed_map(&scopes, delivery)
    }

    fn whisper_allowed_map(
        scopes: &BTreeMap<String, WhisperScope>,
        delivery: &MediaDelivery,
    ) -> bool {
        let scope = scopes.get(&delivery.sender_id);
        let (revision, active) = match scope {
            Some(s) => (s.revision, s.active),
            None => (0, false),
        };
        if revision != delivery.whisper_revision || active != delivery.whisper {
            return false;
        }
        !active
            || (!delivery.tap && scope.is_some_and(|s| s.targets.contains(&delivery.recipient_id)))
    }

    /// Executes `write` under the whisper scope lock for `mic` deliveries
    /// (`withWhisperScope`). Returns `(busy, result)`.
    pub fn gated<F>(
        &self,
        delivery: &MediaDelivery,
        mode: MediaScopeMode,
        write: F,
    ) -> (bool, Result<(), MediaWriteError>)
    where
        F: FnOnce() -> Result<(), MediaWriteError>,
    {
        if delivery.slot != SLOT_MIC {
            return (false, write());
        }
        let guard = match mode {
            MediaScopeMode::Wait => self.scopes.read().unwrap_or_else(|e| e.into_inner()),
            MediaScopeMode::Try => match self.scopes.try_read() {
                Ok(g) => g,
                Err(_) => return (true, Ok(())),
            },
        };
        if !Self::whisper_allowed_map(&guard, delivery) {
            return (false, Ok(()));
        }
        (false, write())
    }
}

/// Evaluates echo, whisper, optional watch, and `source_live` gates together
/// (`echo_scope.go:gatedMediaScope`). `watch_gate` holds any watch read lock
/// across `write` (matching [`EchoScope::gated`] and [`WhisperScopeTable::gated`])
/// and may return `(true, Ok(()))` under [`MediaScopeMode::Try`] when contended.
pub fn gated_media_scope<W, F>(
    echo: &EchoScope,
    whisper: &WhisperScopeTable,
    watch_gate: W,
    delivery: &MediaDelivery,
    mode: MediaScopeMode,
    write: F,
) -> (bool, Result<(), MediaWriteError>)
where
    W: FnOnce(
        &MediaDelivery,
        MediaScopeMode,
        &mut dyn FnMut() -> Result<(), MediaWriteError>,
    ) -> (bool, Result<(), MediaWriteError>),
    F: FnOnce() -> Result<(), MediaWriteError>,
{
    let echo_guard = match mode {
        MediaScopeMode::Wait => echo.members.read().unwrap_or_else(|e| e.into_inner()),
        MediaScopeMode::Try => match echo.members.try_read() {
            Ok(g) => g,
            Err(_) => return (true, Ok(())),
        },
    };
    if !EchoScope::echo_allowed_map(&echo_guard, delivery) {
        return (false, Ok(()));
    }
    let _whisper_guard = if delivery.slot == SLOT_MIC {
        let g = match mode {
            MediaScopeMode::Wait => whisper.scopes.read().unwrap_or_else(|e| e.into_inner()),
            MediaScopeMode::Try => match whisper.scopes.try_read() {
                Ok(g) => g,
                Err(_) => return (true, Ok(())),
            },
        };
        if !WhisperScopeTable::whisper_allowed_map(&g, delivery) {
            return (false, Ok(()));
        }
        Some(g)
    } else {
        None
    };
    let mut write_opt = Some(write);
    let mut run_write = || -> Result<(), MediaWriteError> {
        if let Some(ref live) = delivery.source_live
            && !live.load(Ordering::Relaxed)
        {
            return Ok(());
        }
        if let Some(w) = write_opt.take() {
            w()
        } else {
            Ok(())
        }
    };
    if !delivery.tap && !watch_slot(&delivery.slot).is_empty() {
        return watch_gate(delivery, mode, &mut run_write);
    }
    (false, run_write())
}

/// Counts output tracks whose `"<stream_id> <track_id>"` MSID is absent from
/// `local_sdp` (`publisher_access.go:unannouncedOutputs`).
pub fn unannounced_outputs<'a, I>(msids: I, local_sdp: &str) -> usize
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut missing = 0usize;
    for (stream_id, track_id) in msids {
        let crlf = format!("a=msid:{stream_id} {track_id}\r\n");
        let lf = format!("a=msid:{stream_id} {track_id}\n");
        if !local_sdp.contains(&crlf) && !local_sdp.contains(&lf) {
            missing += 1;
        }
    }
    missing
}

/// Strips `a=msid:`, `a=ssrc:`, and `a=ssrc-group:` attributes from media
/// sections in `offer_sdp` whose `noxa-` MSID is no longer in `current_msids`
/// (`publisher_access.go:sanitizeOffer`). Returns `(sanitized_sdp, removed)`.
pub fn sanitize_offer(current_msids: &HashSet<String>, offer_sdp: &str) -> (String, bool) {
    let mut sections: Vec<Vec<&str>> = Vec::new();
    for raw in offer_sdp.split_inclusive('\n') {
        if raw.starts_with("m=") || sections.is_empty() {
            sections.push(Vec::new());
        }
        if let Some(last) = sections.last_mut() {
            last.push(raw);
        }
    }
    let mut out = String::with_capacity(offer_sdp.len());
    let mut removed = false;
    for (i, section) in sections.iter().enumerate() {
        let mut stale = false;
        for &raw in section {
            let line = raw.trim_end_matches(['\r', '\n']);
            let mut value = line.strip_prefix("a=msid:");
            if value.is_none()
                && line.starts_with("a=ssrc:")
                && let Some((_, attr)) = line.split_once(' ')
            {
                value = attr.strip_prefix("msid:");
            }
            if i > 0
                && let Some(v) = value
                && v.starts_with("noxa-")
                && !current_msids.contains(v)
            {
                stale = true;
            }
        }
        for &raw in section {
            if stale
                && (raw.starts_with("a=msid:")
                    || raw.starts_with("a=ssrc:")
                    || raw.starts_with("a=ssrc-group:"))
            {
                removed = true;
                continue;
            }
            out.push_str(raw);
        }
    }
    (out, removed)
}

/// Reports whether a registered recording tap consumes `(publisher, slot)`
/// (`video_audience.go:videoRecordingConsumerLocked`).
pub fn video_recording_consumer(
    tap_id: &str,
    slot: &str,
    echo_allowed: bool,
    has_video_output: bool,
    is_scoped_tap: bool,
    recording_video_slot: &str,
) -> bool {
    if tap_id.is_empty() || !echo_allowed || !has_video_output {
        return false;
    }
    is_scoped_tap || slot == recording_video_slot
}
