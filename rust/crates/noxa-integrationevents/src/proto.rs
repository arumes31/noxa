//! Protobuf wire types matching `proto/events.proto` and `proto/control.proto`
//! (`voicx.v1`). Exact field tags and proto3 scalar defaults ensure byte-for-byte
//! wire compatibility with Go's `google.golang.org/protobuf`.

/// Mirrors `voicx.v1.EventType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum EventType {
    Unspecified = 0,
    UserJoined = 1,
    UserLeft = 2,
    UserSpeaking = 3,
    ChannelCreated = 4,
    ChannelDeleted = 5,
    UserMoved = 6,
    UserKicked = 7,
    UserBanned = 8,
    RoleSnapshot = 9,
    DeviceChanged = 10,
}

/// Mirrors `voicx.v1.Event`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Event {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(enumeration = "EventType", tag = "2")]
    pub r#type: i32,
    #[prost(int64, tag = "3")]
    pub timestamp: i64,
    #[prost(oneof = "event::Payload", tags = "12, 18, 19")]
    pub payload: Option<event::Payload>,
}

pub mod event {
    #[derive(Clone, PartialEq, Eq, prost::Oneof)]
    pub enum Payload {
        #[prost(message, tag = "12")]
        UserSpeaking(super::UserSpeakingEvent),
        #[prost(message, tag = "18")]
        RoleSnapshot(super::RoleSnapshotEvent),
        #[prost(message, tag = "19")]
        DeviceChanged(super::DeviceChangedEvent),
    }
}

/// Mirrors `voicx.v1.UserSpeakingEvent`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct UserSpeakingEvent {
    #[prost(string, tag = "1")]
    pub channel_id: String,
    #[prost(string, tag = "2")]
    pub user_id: String,
    #[prost(bool, tag = "3")]
    pub speaking: bool,
}

/// Mirrors `voicx.v1.RoleSnapshotEvent`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct RoleSnapshotEvent {
    #[prost(message, repeated, tag = "1")]
    pub channels: Vec<GetChannelInfoResponse>,
    #[prost(message, repeated, tag = "2")]
    pub clients: Vec<VisibleClient>,
    #[prost(string, repeated, tag = "3")]
    pub speaking_client_ids: Vec<String>,
}

/// Mirrors `voicx.v1.GetChannelInfoResponse`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct GetChannelInfoResponse {
    #[prost(int64, tag = "1")]
    pub channel_id: i64,
    #[prost(int64, tag = "2")]
    pub parent_id: i64,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "4")]
    pub topic: String,
    #[prost(int64, tag = "5")]
    pub channel_type: i64,
    #[prost(int64, tag = "6")]
    pub max_clients: i64,
    #[prost(int64, tag = "7")]
    pub current_clients: i64,
    #[prost(int64, tag = "8")]
    pub opus_bitrate: i64,
    #[prost(bool, tag = "9")]
    pub opus_fec: bool,
    #[prost(bool, tag = "10")]
    pub opus_dtx: bool,
    #[prost(bool, tag = "11")]
    pub opus_stereo: bool,
    #[prost(int64, tag = "12")]
    pub slow_mode_seconds: i64,
}

/// Mirrors `voicx.v1.VisibleClient`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct VisibleClient {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(string, tag = "2")]
    pub unique_id: String,
    #[prost(string, tag = "3")]
    pub nickname: String,
    #[prost(int64, tag = "4")]
    pub channel_id: i64,
}

/// Mirrors `voicx.v1.DeviceChangedEvent`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DeviceChangedEvent {
    #[prost(string, tag = "1")]
    pub action: String,
    #[prost(string, tag = "2")]
    pub unique_id: String,
    #[prost(message, optional, tag = "3")]
    pub device: Option<DeviceRecord>,
    #[prost(string, tag = "4")]
    pub reason: String,
}

/// Mirrors `voicx.v1.DeviceRecord`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DeviceRecord {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(string, tag = "2")]
    pub kind: String,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "4")]
    pub fingerprint: String,
    #[prost(bool, tag = "5")]
    pub first_device: bool,
    #[prost(string, tag = "6")]
    pub approved_by: String,
    #[prost(int64, tag = "7")]
    pub created_at: i64,
    #[prost(int64, tag = "8")]
    pub last_seen_at: i64,
    #[prost(int64, tag = "9")]
    pub revoked_at: i64,
}
