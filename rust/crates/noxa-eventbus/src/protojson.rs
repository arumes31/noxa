//! Proto3 JSON serialization (`protojson.MarshalOptions{EmitUnpopulated: true}`)
//! for `noxa_integrationevents::Event` sent over the roles-v1 WebSocket stream.

use noxa_integrationevents::{
    DeviceChangedEvent, DeviceRecord, Event, EventType, GetChannelInfoResponse, RoleSnapshotEvent,
    UserSpeakingEvent, VisibleClient, event,
};
use serde_json::{Map, Value};

fn event_type_name(raw: i32) -> Value {
    let name = match EventType::try_from(raw) {
        Ok(EventType::Unspecified) => "EVENT_TYPE_UNSPECIFIED",
        Ok(EventType::UserJoined) => "EVENT_TYPE_USER_JOINED",
        Ok(EventType::UserLeft) => "EVENT_TYPE_USER_LEFT",
        Ok(EventType::UserSpeaking) => "EVENT_TYPE_USER_SPEAKING",
        Ok(EventType::ChannelCreated) => "EVENT_TYPE_CHANNEL_CREATED",
        Ok(EventType::ChannelDeleted) => "EVENT_TYPE_CHANNEL_DELETED",
        Ok(EventType::UserMoved) => "EVENT_TYPE_USER_MOVED",
        Ok(EventType::UserKicked) => "EVENT_TYPE_USER_KICKED",
        Ok(EventType::UserBanned) => "EVENT_TYPE_USER_BANNED",
        Ok(EventType::RoleSnapshot) => "EVENT_TYPE_ROLE_SNAPSHOT",
        Ok(EventType::DeviceChanged) => "EVENT_TYPE_DEVICE_CHANGED",
        Err(_) => return Value::Number(raw.into()),
    };
    Value::String(name.to_owned())
}

fn channel_to_value(ch: &GetChannelInfoResponse) -> Value {
    let mut m = Map::new();
    m.insert("channelId".into(), Value::String(ch.channel_id.to_string()));
    m.insert("parentId".into(), Value::String(ch.parent_id.to_string()));
    m.insert("name".into(), Value::String(ch.name.clone()));
    m.insert("topic".into(), Value::String(ch.topic.clone()));
    m.insert(
        "channelType".into(),
        Value::String(ch.channel_type.to_string()),
    );
    m.insert(
        "maxClients".into(),
        Value::String(ch.max_clients.to_string()),
    );
    m.insert(
        "currentClients".into(),
        Value::String(ch.current_clients.to_string()),
    );
    m.insert(
        "opusBitrate".into(),
        Value::String(ch.opus_bitrate.to_string()),
    );
    m.insert("opusFec".into(), Value::Bool(ch.opus_fec));
    m.insert("opusDtx".into(), Value::Bool(ch.opus_dtx));
    m.insert("opusStereo".into(), Value::Bool(ch.opus_stereo));
    m.insert(
        "slowModeSeconds".into(),
        Value::String(ch.slow_mode_seconds.to_string()),
    );
    Value::Object(m)
}

fn client_to_value(c: &VisibleClient) -> Value {
    let mut m = Map::new();
    m.insert("clientId".into(), Value::String(c.client_id.clone()));
    m.insert("uniqueId".into(), Value::String(c.unique_id.clone()));
    m.insert("nickname".into(), Value::String(c.nickname.clone()));
    m.insert("channelId".into(), Value::String(c.channel_id.to_string()));
    Value::Object(m)
}

fn role_snapshot_to_value(snap: &RoleSnapshotEvent) -> Value {
    let mut m = Map::new();
    m.insert(
        "channels".into(),
        Value::Array(snap.channels.iter().map(channel_to_value).collect()),
    );
    m.insert(
        "clients".into(),
        Value::Array(snap.clients.iter().map(client_to_value).collect()),
    );
    m.insert(
        "speakingClientIds".into(),
        Value::Array(
            snap.speaking_client_ids
                .iter()
                .map(|s| Value::String(s.clone()))
                .collect(),
        ),
    );
    Value::Object(m)
}

fn speaking_to_value(spk: &UserSpeakingEvent) -> Value {
    let mut m = Map::new();
    m.insert("channelId".into(), Value::String(spk.channel_id.clone()));
    m.insert("userId".into(), Value::String(spk.user_id.clone()));
    m.insert("speaking".into(), Value::Bool(spk.speaking));
    Value::Object(m)
}

fn device_record_to_value(rec: &DeviceRecord) -> Value {
    let mut m = Map::new();
    m.insert("deviceId".into(), Value::String(rec.device_id.clone()));
    m.insert("kind".into(), Value::String(rec.kind.clone()));
    m.insert("name".into(), Value::String(rec.name.clone()));
    m.insert("fingerprint".into(), Value::String(rec.fingerprint.clone()));
    m.insert("firstDevice".into(), Value::Bool(rec.first_device));
    m.insert("approvedBy".into(), Value::String(rec.approved_by.clone()));
    m.insert(
        "createdAt".into(),
        Value::String(rec.created_at.to_string()),
    );
    m.insert(
        "lastSeenAt".into(),
        Value::String(rec.last_seen_at.to_string()),
    );
    m.insert(
        "revokedAt".into(),
        Value::String(rec.revoked_at.to_string()),
    );
    Value::Object(m)
}

fn device_changed_to_value(dev: &DeviceChangedEvent) -> Value {
    let mut m = Map::new();
    m.insert("action".into(), Value::String(dev.action.clone()));
    m.insert("uniqueId".into(), Value::String(dev.unique_id.clone()));
    m.insert(
        "device".into(),
        dev.device
            .as_ref()
            .map_or(Value::Null, device_record_to_value),
    );
    m.insert("reason".into(), Value::String(dev.reason.clone()));
    Value::Object(m)
}

/// Encodes `message` as Proto3 JSON matching Go's
/// `(protojson.MarshalOptions{EmitUnpopulated: true}).Marshal(message)`.
#[must_use]
pub fn event_to_protojson(message: &Event) -> String {
    let mut m = Map::new();
    m.insert("id".into(), Value::String(message.id.clone()));
    m.insert("type".into(), event_type_name(message.r#type));
    m.insert(
        "timestamp".into(),
        Value::String(message.timestamp.to_string()),
    );
    match &message.payload {
        Some(event::Payload::RoleSnapshot(snap)) => {
            m.insert("roleSnapshot".into(), role_snapshot_to_value(snap));
        }
        Some(event::Payload::UserSpeaking(spk)) => {
            m.insert("userSpeaking".into(), speaking_to_value(spk));
        }
        Some(event::Payload::DeviceChanged(dev)) => {
            m.insert("deviceChanged".into(), device_changed_to_value(dev));
        }
        None => {}
    }
    serde_json::to_string(&Value::Object(m)).expect("serializing serde_json::Value cannot fail")
}
