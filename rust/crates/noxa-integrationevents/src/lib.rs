//! Filtered event wire contract shared by role-aware integration transports:
//! port of `internal/integrationevents`. Authorization remains in the native
//! backend.

pub mod proto;

use std::collections::HashSet;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use noxa_broadcast::{ChannelNode, ClientInfo, IntegrationEvent, TreeSnapshot};
use prost::Message as _;
use sha2::{Digest as _, Sha256};

pub use proto::{
    DeviceChangedEvent, DeviceRecord, Event, EventType, GetChannelInfoResponse, RoleSnapshotEvent,
    UserSpeakingEvent, VisibleClient, event,
};

/// Maximum encoded protobuf message size (8 MiB).
pub const MAX_MESSAGE_BYTES: usize = 8 << 20;

const MAX_ITEMS: usize = 10_000;

/// Errors returned by [`DeliveryState::send`] and [`DeliveryState::send_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error<E = String> {
    /// Mirrors Go's `ErrResponseTooLarge` ("integration event exceeds limit").
    ResponseTooLarge,
    /// Caller's cancellation predicate triggered before delivery.
    Cancelled,
    /// Error returned by the caller's delivery callback.
    Deliver(E),
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResponseTooLarge => f.write_str("integration event exceeds limit"),
            Self::Cancelled => f.write_str("context canceled"),
            Self::Deliver(err) => err.fmt(f),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for Error<E> {}

/// Staged delivery produced by [`DeliveryState::prepare`] /
/// [`DeliveryState::prepare_at`] and finalized via [`DeliveryState::commit`]
/// once the transport write succeeds.
#[derive(Debug)]
pub struct PreparedDelivery {
    message: Event,
    kind: PreparedKind,
    digest: [u8; 32],
    activity: HashSet<[u8; 32]>,
    speaking: Option<(String, bool)>,
}

#[derive(Clone, Copy, Debug)]
enum PreparedKind {
    Snapshot,
    Speaking,
    Device,
}

impl PreparedDelivery {
    /// Returns the wire event ready to serialize and transmit.
    #[must_use]
    pub const fn event(&self) -> &Event {
        &self.message
    }
}

/// Belongs to one subscription and must be used serially. It retains only
/// hashes and a local sequence, never protected projection data.
#[derive(Debug, Default)]
pub struct DeliveryState {
    sequence: u64,
    topology: [u8; 32],
    activity: HashSet<[u8; 32]>,
    known: bool,
}

impl DeliveryState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Prepares a projection for delivery without advancing state yet, stamping
    /// `Event::timestamp` from `SystemTime::now()`. Returns `Ok(None)` when an
    /// unchanged snapshot or empty projection is suppressed.
    pub fn prepare(
        &self,
        projection: &IntegrationEvent,
        want_speaking: bool,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<Option<PreparedDelivery>, Error<()>> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.prepare_at(projection, want_speaking, now_ms, is_cancelled)
    }

    /// Like [`Self::prepare`] with an explicit Unix-millisecond timestamp.
    pub fn prepare_at(
        &self,
        projection: &IntegrationEvent,
        want_speaking: bool,
        timestamp_ms: i64,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<Option<PreparedDelivery>, Error<()>> {
        if is_cancelled() {
            return Err(Error::Cancelled);
        }

        let mut message;
        let mut digest = [0u8; 32];
        let mut activity = HashSet::new();
        let mut speaking_delta = None;
        let kind;

        if let Some(snap) = &projection.snapshot {
            let mut snapshot = snapshot_proto(snap, &is_cancelled)?;
            if snapshot.encoded_len() > MAX_MESSAGE_BYTES {
                return Err(Error::ResponseTooLarge);
            }
            activity.reserve(snapshot.speaking_client_ids.len());
            for id in &snapshot.speaking_client_ids {
                activity.insert(sha256(id.as_bytes()));
            }
            // Track topology separately so speaking deltas can update the known
            // baseline without exposing the next hidden structural event's timing.
            let speaking_ids = std::mem::take(&mut snapshot.speaking_client_ids);
            let data = snapshot.encode_to_vec();
            snapshot.speaking_client_ids = speaking_ids;
            digest = sha256(&data);
            if self.known && digest == self.topology && activity == self.activity {
                return Ok(None);
            }
            kind = PreparedKind::Snapshot;
            message = Event {
                id: String::new(),
                r#type: EventType::RoleSnapshot as i32,
                timestamp: 0,
                payload: Some(event::Payload::RoleSnapshot(snapshot)),
            };
        } else if let (Some(speaking), true) = (&projection.speaking, want_speaking) {
            let id_hash = sha256(speaking.client_id.as_bytes());
            if !self.known
                || (speaking.speaking
                    && self.activity.len() >= MAX_ITEMS
                    && !self.activity.contains(&id_hash))
            {
                return Err(Error::ResponseTooLarge);
            }
            kind = PreparedKind::Speaking;
            speaking_delta = Some((speaking.client_id.clone(), speaking.speaking));
            message = Event {
                id: String::new(),
                r#type: EventType::UserSpeaking as i32,
                timestamp: 0,
                payload: Some(event::Payload::UserSpeaking(UserSpeakingEvent {
                    channel_id: speaking.channel_id.to_string(),
                    user_id: speaking.client_id.clone(),
                    speaking: speaking.speaking,
                })),
            };
        } else if let Some(d) = &projection.device {
            kind = PreparedKind::Device;
            message = Event {
                id: String::new(),
                r#type: EventType::DeviceChanged as i32,
                timestamp: 0,
                payload: Some(event::Payload::DeviceChanged(DeviceChangedEvent {
                    action: d.action.clone(),
                    unique_id: d.unique_id.clone(),
                    reason: d.reason.clone(),
                    device: Some(DeviceRecord {
                        device_id: d.device_id.clone(),
                        kind: d.kind.clone(),
                        name: d.name.clone(),
                        fingerprint: d.fingerprint.clone(),
                        first_device: d.first_device,
                        approved_by: d.approved_by.clone(),
                        created_at: d.created_at,
                        last_seen_at: d.last_seen_at,
                        revoked_at: d.revoked_at,
                    }),
                })),
            };
        } else {
            return Ok(None);
        }

        message.id = self.sequence.wrapping_add(1).to_string();
        message.timestamp = timestamp_ms;
        if message.encoded_len() > MAX_MESSAGE_BYTES {
            return Err(Error::ResponseTooLarge);
        }

        Ok(Some(PreparedDelivery {
            message,
            kind,
            digest,
            activity,
            speaking: speaking_delta,
        }))
    }

    /// Commits a [`PreparedDelivery`] after its wire write succeeds.
    pub fn commit(&mut self, prepared: PreparedDelivery) {
        self.sequence = self.sequence.wrapping_add(1);
        match prepared.kind {
            PreparedKind::Snapshot => {
                self.topology = prepared.digest;
                self.known = true;
                self.activity = prepared.activity;
            }
            PreparedKind::Speaking => {
                if let Some((client_id, speaking)) = prepared.speaking {
                    let id = sha256(client_id.as_bytes());
                    if speaking {
                        self.activity.insert(id);
                    } else {
                        self.activity.remove(&id);
                    }
                }
            }
            PreparedKind::Device => {}
        }
    }

    /// Converts a current-policy projection and suppresses unchanged snapshots,
    /// stamping `Event::timestamp` from `SystemTime::now()`.
    ///
    /// State advances only after `deliver` returns `Ok(())`.
    pub fn send<E>(
        &mut self,
        projection: &IntegrationEvent,
        want_speaking: bool,
        is_cancelled: impl Fn() -> bool,
        deliver: impl FnMut(&Event) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.send_at(projection, want_speaking, now_ms, is_cancelled, deliver)
    }

    /// Like [`Self::send`] with an explicit Unix-millisecond timestamp.
    pub fn send_at<E>(
        &mut self,
        projection: &IntegrationEvent,
        want_speaking: bool,
        timestamp_ms: i64,
        is_cancelled: impl Fn() -> bool,
        mut deliver: impl FnMut(&Event) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        let prepared = match self.prepare_at(projection, want_speaking, timestamp_ms, is_cancelled)
        {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(()),
            Err(Error::ResponseTooLarge) => return Err(Error::ResponseTooLarge),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(Error::Deliver(())) => unreachable!(),
        };
        deliver(prepared.event()).map_err(Error::Deliver)?;
        self.commit(prepared);
        Ok(())
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn snapshot_proto<E>(
    snapshot: &TreeSnapshot,
    is_cancelled: &impl Fn() -> bool,
) -> Result<RoleSnapshotEvent, Error<E>> {
    let mut result = RoleSnapshotEvent::default();

    let add = |result: &mut RoleSnapshotEvent, clients: &[ClientInfo]| -> Result<(), Error<E>> {
        for client in clients {
            if is_cancelled() {
                return Err(Error::Cancelled);
            }
            if result.clients.len() + result.channels.len() >= MAX_ITEMS {
                return Err(Error::ResponseTooLarge);
            }
            result.clients.push(VisibleClient {
                client_id: client.client_id.clone(),
                unique_id: client.unique_id.clone(),
                nickname: client.nickname.clone(),
                channel_id: client.channel_id,
            });
            if client.is_speaking {
                result.speaking_client_ids.push(client.client_id.clone());
            }
        }
        Ok(())
    };

    add(&mut result, &snapshot.unassigned_clients)?;

    let mut stack: Vec<&ChannelNode> = snapshot.root_channels.iter().collect();
    while let Some(node) = stack.pop() {
        if is_cancelled() {
            return Err(Error::Cancelled);
        }
        if result.clients.len() + result.channels.len() >= MAX_ITEMS {
            return Err(Error::ResponseTooLarge);
        }
        let ch = &node.channel;
        result.channels.push(GetChannelInfoResponse {
            channel_id: ch.channel_id,
            parent_id: ch.parent_id,
            name: ch.name.clone(),
            topic: ch.topic.clone(),
            channel_type: ch.channel_type,
            max_clients: ch.max_clients,
            current_clients: ch.client_count,
            opus_bitrate: ch.opus_bitrate,
            opus_fec: ch.opus_fec,
            opus_dtx: ch.opus_dtx,
            opus_stereo: ch.opus_stereo,
            slow_mode_seconds: ch.slow_mode_seconds,
        });
        add(&mut result, &node.clients)?;
        stack.extend(node.children.iter());
    }

    result.channels.sort_by_key(|c| c.channel_id);
    result.clients.sort_by(|a, b| a.client_id.cmp(&b.client_id));
    result.speaking_client_ids.sort();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use noxa_broadcast::{
        ChannelNode, ClientInfo, IntegrationDevice, IntegrationEvent, IntegrationSpeaking,
        TreeSnapshot,
    };
    use noxa_state::Channel;

    use super::*;

    fn sample_snapshot(speaking: bool, name: &str) -> TreeSnapshot {
        TreeSnapshot {
            root_channels: vec![ChannelNode {
                channel: Channel {
                    channel_id: 2,
                    name: name.into(),
                    opus_bitrate: 64_000,
                    opus_fec: true,
                    ..Channel::default()
                },
                clients: vec![ClientInfo {
                    client_id: "c1".into(),
                    unique_id: "u1".into(),
                    nickname: "Alice".into(),
                    channel_id: 2,
                    is_speaking: speaking,
                    ..ClientInfo::default()
                }],
                children: vec![],
                access: None,
            }],
            ..TreeSnapshot::default()
        }
    }

    #[test]
    fn suppresses_unchanged_and_tracks_speaking_deltas() {
        let mut state = DeliveryState::new();
        let mut sent = Vec::new();
        let proj = IntegrationEvent {
            snapshot: Some(sample_snapshot(false, "Lobby")),
            ..Default::default()
        };
        state
            .send_at(
                &proj,
                true,
                1000,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].id, "1");
        assert_eq!(sent[0].timestamp, 1000);

        // Duplicate snapshot is suppressed.
        state
            .send_at(
                &proj,
                true,
                1001,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 1);

        // Speaking delta advances activity baseline.
        let spk = IntegrationEvent {
            speaking: Some(IntegrationSpeaking {
                client_id: "c1".into(),
                channel_id: 2,
                speaking: true,
            }),
            ..Default::default()
        };
        state
            .send_at(
                &spk,
                true,
                1002,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].id, "2");

        // Snapshot matching updated speaking baseline is suppressed.
        let proj_spk = IntegrationEvent {
            snapshot: Some(sample_snapshot(true, "Lobby")),
            ..Default::default()
        };
        state
            .send_at(
                &proj_spk,
                true,
                1003,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 2);
    }

    #[test]
    fn delivery_error_does_not_advance_state() {
        let mut state = DeliveryState::new();
        let proj = IntegrationEvent {
            snapshot: Some(sample_snapshot(false, "Lobby")),
            ..Default::default()
        };
        let err = state
            .send_at(&proj, true, 1000, || false, |_| Err("write broken"))
            .unwrap_err();
        assert_eq!(err, Error::Deliver("write broken"));

        let mut got = None;
        state
            .send_at(
                &proj,
                true,
                1001,
                || false,
                |ev| {
                    got = Some(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(got.unwrap().id, "1");
    }

    #[test]
    fn rejects_speaking_before_snapshot_and_oversized_messages() {
        let mut state = DeliveryState::new();
        let spk = IntegrationEvent {
            speaking: Some(IntegrationSpeaking {
                client_id: "c1".into(),
                channel_id: 1,
                speaking: true,
            }),
            ..Default::default()
        };
        assert_eq!(
            state.send_at(&spk, true, 1, || false, |_| Ok::<(), &str>(())),
            Err(Error::ResponseTooLarge)
        );

        let huge_dev = IntegrationEvent {
            device: Some(IntegrationDevice {
                action: "linked".into(),
                unique_id: "u1".into(),
                name: "x".repeat(MAX_MESSAGE_BYTES + 1),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            state.send_at(&huge_dev, false, 1, || false, |_| Ok::<(), &str>(())),
            Err(Error::ResponseTooLarge)
        );
    }

    #[test]
    fn rejects_more_than_max_items() {
        let mut state = DeliveryState::new();
        let mut clients = Vec::with_capacity(MAX_ITEMS + 1);
        for i in 0..=MAX_ITEMS {
            clients.push(ClientInfo {
                client_id: format!("c{i}"),
                ..Default::default()
            });
        }
        let proj = IntegrationEvent {
            snapshot: Some(TreeSnapshot {
                unassigned_clients: clients,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            state.send_at(&proj, false, 1, || false, |_| Ok::<(), &str>(())),
            Err(Error::ResponseTooLarge)
        );
    }

    #[test]
    fn cancelled_before_send_returns_cancelled() {
        let mut state = DeliveryState::new();
        let proj = IntegrationEvent::default();
        assert_eq!(
            state.send_at(&proj, false, 1, || true, |_| Ok::<(), &str>(())),
            Err(Error::Cancelled)
        );
    }

    #[test]
    fn device_event_with_unwanted_speaking_does_not_mutate_activity() {
        let mut state = DeliveryState::new();
        let mut sent = Vec::new();
        let initial = IntegrationEvent {
            snapshot: Some(sample_snapshot(false, "Lobby")),
            ..Default::default()
        };
        state
            .send_at(
                &initial,
                false,
                1000,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 1);

        // Both speaking and device are populated, but want_speaking is false:
        // only DeviceChanged is delivered and activity baseline must stay unchanged.
        let combined = IntegrationEvent {
            speaking: Some(IntegrationSpeaking {
                client_id: "c1".into(),
                channel_id: 2,
                speaking: true,
            }),
            device: Some(IntegrationDevice {
                action: "linked".into(),
                unique_id: "u1".into(),
                device_id: "d1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        state
            .send_at(
                &combined,
                false,
                1001,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].r#type, EventType::DeviceChanged as i32);

        // Because activity was NOT updated to include c1, a snapshot with c1
        // speaking must NOT be suppressed.
        let after = IntegrationEvent {
            snapshot: Some(sample_snapshot(true, "Lobby")),
            ..Default::default()
        };
        state
            .send_at(
                &after,
                false,
                1002,
                || false,
                |ev| {
                    sent.push(ev.clone());
                    Ok::<(), &str>(())
                },
            )
            .unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2].r#type, EventType::RoleSnapshot as i32);
    }
}
