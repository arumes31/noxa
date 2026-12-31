//! Core control-channel message structs (port of `codec.go`, `asset_mutations.go`,
//! `audio_state.go`, `ban_query.go`, `channel_join.go`, `chat_mutations.go`,
//! `complaint_query.go`, `file_mutations.go`, `native_media.go`, `poke.go`,
//! `rules_query.go`, `server_overview.go`).

use std::collections::BTreeMap;

use noxa_gocompat_time::Time;
use noxa_traffic::Summary;

use crate::diagnostics::VoiceDiagnostics;
use crate::roles::CapabilityInfo;
use crate::wire_json::wire_struct;
use crate::{DeviceRevocation, DmDevice, IceServer, MediaLimits, MessageType};

// --- Constants ---

pub const ASSET_CHUNK_SIZE: usize = 16 * 1024;
pub const CAPABILITY_AUDIO_STATE: &str = "audio-state-v1";
pub const CAPABILITY_NATIVE_MEDIA_PEER: &str = "native-media-peer-v1";
pub const PEER_NATIVE: &str = "native";

// --- Authentication & Control ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Authenticate {
    pub hide_lobby_presence: bool,
    pub client_features: Vec<String>,
    pub pow_prefix: Vec<u8>,
    pub pow_nonce: u64,
    pub client_version: String,
    pub authorization_models: Vec<String>,
    pub username: String,
    pub password: String,
    pub server_password: String,
    pub nickname: String,
    pub anonymous: bool,
    pub public_key: String,
    pub public_key_proof: Vec<u8>,
    pub token: String,
    pub x25519_public_key: String,
    pub resume_token: String,
    pub handover: bool,
}

wire_struct!(Authenticate {
    hide_lobby_presence: "hide_lobby_presence"(omit),
    client_features: "client_features"(omit),
    pow_prefix: "pow_prefix"(bytes_omit),
    pow_nonce: "pow_nonce"(str_u64_omit),
    client_version: "client_version"(omit),
    authorization_models: "authorization_models"(omit),
    username: "username",
    password: "password"(omit),
    server_password: "server_password"(omit),
    nickname: "nickname"(omit),
    anonymous: "anonymous"(omit),
    public_key: "public_key"(omit),
    public_key_proof: "public_key_proof"(bytes_omit),
    token: "token"(omit),
    x25519_public_key: "x25519_public_key"(omit),
    resume_token: "resume_token"(omit),
    handover: "handover"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthResponse {
    pub authorization_model: String,
    pub capabilities: Vec<String>,
    pub media_limits: Option<MediaLimits>,
    pub media_limits_revision: u64,
    pub ok: bool,
    pub guest: bool,
    pub client_id: String,
    pub device_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub reason: String,
    pub client_min_version: String,
    pub client_recommended_version: String,
    pub ice_servers: Vec<IceServer>,
    pub tls_fingerprint: String,
    pub motd: String,
    pub motd_enc: bool,
    pub motd_key_id: u32,
    pub chat_keys: Vec<ChannelKey>,
    pub resume_token: String,
    pub resumed: bool,
    pub standby: bool,
}

wire_struct!(AuthResponse {
    authorization_model: "authorization_model"(omit),
    capabilities: "capabilities"(omit),
    media_limits: "media_limits"(omit),
    media_limits_revision: "media_limits_revision"(str_u64_omit),
    ok: "ok",
    guest: "guest"(omit),
    client_id: "client_id"(omit),
    device_id: "device_id"(omit),
    unique_id: "unique_id"(omit),
    nickname: "nickname"(omit),
    reason: "reason"(omit),
    client_min_version: "client_min_version"(omit),
    client_recommended_version: "client_recommended_version"(omit),
    ice_servers: "ice_servers"(omit),
    tls_fingerprint: "tls_fingerprint"(omit),
    motd: "motd"(omit),
    motd_enc: "motd_enc"(omit),
    motd_key_id: "motd_key_id"(omit),
    chat_keys: "chat_keys"(omit),
    resume_token: "resume_token"(omit),
    resumed: "resumed"(omit),
    standby: "standby"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthChallenge {
    pub challenge: Vec<u8>,
    pub scheme: String,
}

wire_struct!(AuthChallenge {
    challenge: "challenge"(bytes),
    scheme: "scheme"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthSignature {
    pub unique_id: String,
    pub public_key: String,
    pub signature: Vec<u8>,
    pub x25519_public_key: String,
}

wire_struct!(AuthSignature {
    unique_id: "unique_id",
    public_key: "public_key"(omit),
    signature: "signature"(bytes),
    x25519_public_key: "x25519_public_key"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrioritySpeaker {
    pub active: bool,
    pub ack_requested: bool,
}

wire_struct!(PrioritySpeaker {
    active: "active",
    ack_requested: "ack_requested"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Error {
    pub code: u16,
    pub message: String,
    pub origin_type: u16,
    pub retry_after_ms: i64,
    pub recipient_key_stale: bool,
    pub recipient_devices_stale: bool,
}

wire_struct!(Error {
    code: "code",
    message: "message",
    origin_type: "origin_type"(omit),
    retry_after_ms: "retry_after_ms"(omit),
    recipient_key_stale: "recipient_key_stale"(omit),
    recipient_devices_stale: "recipient_devices_stale"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ping;

wire_struct!(Ping {});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pong;

wire_struct!(Pong {});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinChannel {
    pub ack_requested: bool,
    pub channel_id: i64,
    pub password: String,
}

wire_struct!(JoinChannel {
    ack_requested: "ack_requested"(omit),
    channel_id: "channel_id",
    password: "password"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelJoined {
    pub client_id: String,
    pub channel_id: i64,
}

wire_struct!(ChannelJoined {
    client_id: "client_id",
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveClient {
    pub ack_requested: bool,
    pub client_id: String,
    pub channel_id: i64,
}

wire_struct!(MoveClient {
    ack_requested: "ack_requested"(omit),
    client_id: "client_id",
    channel_id: "channel_id",
});

// --- WebRTC & Media Control ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackSlot {
    pub track_id: String,
    pub slot: String,
}

wire_struct!(TrackSlot {
    track_id: "track_id",
    slot: "slot",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebRTCOffer {
    pub sdp: String,
    pub tracks: Vec<TrackSlot>,
    pub media_e2ee: String,
    pub peer: String,
}

wire_struct!(WebRTCOffer {
    sdp: "sdp",
    tracks: "tracks"(omit),
    media_e2ee: "media_e2ee"(omit),
    peer: "peer"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebRTCAnswer {
    pub sdp: String,
    pub peer: String,
}

wire_struct!(WebRTCAnswer {
    sdp: "sdp",
    peer: "peer"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IceCandidate {
    pub candidate: String,
    pub sdp_mid: String,
    pub sdp_mline_index: u16,
    pub peer: String,
}

wire_struct!(IceCandidate {
    candidate: "candidate",
    sdp_mid: "sdp_mid"(omit),
    sdp_mline_index: "sdp_mline_index"(omit),
    peer: "peer"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhisperSet {
    pub ack_requested: bool,
    pub unique_ids: Vec<String>,
    pub channel_ids: Vec<i64>,
    pub active: bool,
}

wire_struct!(WhisperSet {
    ack_requested: "ack_requested"(omit),
    unique_ids: "unique_ids"(omit),
    channel_ids: "channel_ids"(omit),
    active: "active",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoQuality {
    pub quality: String,
    pub ack_requested: bool,
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub session: u64,
}

wire_struct!(VideoQuality {
    quality: "quality",
    ack_requested: "ack_requested"(omit),
    publisher_id: "publisher_id"(omit),
    slot: "slot"(omit),
    generation: "generation"(str_u64_omit),
    session: "session"(str_u64_omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingControl {
    pub channel_id: i64,
    pub action: String,
}

wire_struct!(RecordingControl {
    channel_id: "channel_id",
    action: "action",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenShare {
    pub ack_requested: bool,
    pub active: bool,
    pub max_height: i64,
}

wire_struct!(ScreenShare {
    ack_requested: "ack_requested"(omit),
    active: "active",
    max_height: "max_height"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStateSet {
    pub muted: bool,
    pub deafened: bool,
}

wire_struct!(AudioStateSet {
    muted: "muted",
    deafened: "deafened",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStateSaved {
    pub client_id: String,
    pub muted: bool,
    pub deafened: bool,
}

wire_struct!(AudioStateSaved {
    client_id: "client_id",
    muted: "muted",
    deafened: "deafened",
});

// --- Files ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileTransferInit {
    pub channel_id: i64,
    pub direction: String,
    pub name: String,
    pub size: i64,
    pub folder: String,
    pub sha256: String,
}

wire_struct!(FileTransferInit {
    channel_id: "channel_id",
    direction: "direction",
    name: "name",
    size: "size"(omit),
    folder: "folder"(omit),
    sha256: "sha256"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileTransferInitResponse {
    pub transfer_id: String,
    pub token: String,
    pub port: i64,
    pub tls: bool,
    pub tls_fingerprint: String,
    pub resumable: bool,
    pub resume_offset: i64,
}

wire_struct!(FileTransferInitResponse {
    transfer_id: "transfer_id",
    token: "token",
    port: "port",
    tls: "tls"(omit),
    tls_fingerprint: "tls_fingerprint"(omit),
    resumable: "resumable"(omit),
    resume_offset: "resume_offset"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileList {
    pub channel_id: i64,
    pub path: String,
    pub folder: String,
}

wire_struct!(FileList {
    channel_id: "channel_id",
    path: "path"(omit),
    folder: "folder"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub folder: String,
    pub size: i64,
    pub sha256: String,
    pub uploader: String,
    pub uploaded_at: Time,
    pub encrypted: bool,
}

wire_struct!(FileEntry {
    name: "name",
    folder: "folder"(omit),
    size: "size",
    sha256: "sha256",
    uploader: "uploader"(omit),
    uploaded_at: "uploaded_at",
    encrypted: "encrypted"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileListResponse {
    pub entries: Vec<FileEntry>,
    pub folders: Vec<String>,
    pub used_bytes: i64,
    pub quota_bytes: i64,
}

wire_struct!(FileListResponse {
    entries: "entries"(array),
    folders: "folders"(omit),
    used_bytes: "used_bytes",
    quota_bytes: "quota_bytes",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDelete {
    pub ack_requested: bool,
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
}

wire_struct!(FileDelete {
    ack_requested: "ack_requested"(omit),
    channel_id: "channel_id",
    folder: "folder"(omit),
    name: "name",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRename {
    pub ack_requested: bool,
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
    pub new_name: String,
    pub new_folder: String,
    pub new_channel_id: i64,
}

wire_struct!(FileRename {
    ack_requested: "ack_requested"(omit),
    channel_id: "channel_id",
    folder: "folder"(omit),
    name: "name",
    new_name: "new_name",
    new_folder: "new_folder"(omit),
    new_channel_id: "new_channel_id"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileVersions {
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
}

wire_struct!(FileVersions {
    channel_id: "channel_id",
    folder: "folder"(omit),
    name: "name",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileVersionsResponse {
    pub entries: Vec<FileEntry>,
}

wire_struct!(FileVersionsResponse {
    entries: "entries"(array)
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileLink {
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
}

wire_struct!(FileLink {
    channel_id: "channel_id",
    folder: "folder"(omit),
    name: "name",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileLinkResponse {
    pub public_origin: String,
    pub session_bound: bool,
    pub path: String,
    pub scheme: String,
    pub health_port: i64,
    pub expires_at: i64,
}

wire_struct!(FileLinkResponse {
    public_origin: "public_origin"(omit),
    session_bound: "session_bound"(omit),
    path: "path",
    scheme: "scheme"(omit),
    health_port: "health_port",
    expires_at: "expires_at",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileMutationSaved {
    pub operation: MessageType,
    pub client_id: String,
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
    pub new_channel_id: i64,
    pub new_folder: String,
    pub new_name: String,
}

wire_struct!(FileMutationSaved {
    operation: "operation",
    client_id: "client_id",
    channel_id: "channel_id",
    folder: "folder",
    name: "name",
    new_channel_id: "new_channel_id",
    new_folder: "new_folder",
    new_name: "new_name",
});

// --- Assets, Icons, Banners, Avatars, Emojis ---

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssetChunkRequest {
    pub chunked: bool,
    pub offset: i64,
}

wire_struct!(AssetChunkRequest {
    chunked: "chunked"(omit),
    offset: "offset"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetChunk {
    pub offset: i64,
    pub total: i64,
    pub sha256: String,
}

wire_struct!(AssetChunk {
    offset: "offset"(omit),
    total: "total"(omit),
    sha256: "sha256"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetMutationSaved {
    pub operation: MessageType,
    pub client_id: String,
    pub name: String,
    pub new_name: String,
}

wire_struct!(AssetMutationSaved {
    operation: "operation",
    client_id: "client_id",
    name: "name"(omit),
    new_name: "new_name"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChannelIconGet {
    pub channel_id: i64,
}

wire_struct!(ChannelIconGet {
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelIconData {
    pub channel_id: i64,
    pub data_base64: String,
    pub content_type: String,
}

wire_struct!(ChannelIconData {
    channel_id: "channel_id",
    data_base64: "data_base64",
    content_type: "content_type"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelIconSet {
    pub channel_id: i64,
    pub data_base64: String,
    pub copy_from_channel_id: i64,
}

wire_struct!(ChannelIconSet {
    channel_id: "channel_id",
    data_base64: "data_base64",
    copy_from_channel_id: "copy_from_channel_id"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerBannerSet {
    pub ack_requested: bool,
    pub data_base64: String,
}

wire_struct!(ServerBannerSet {
    ack_requested: "ack_requested"(omit),
    data_base64: "data_base64",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerBannerGet;

wire_struct!(ServerBannerGet {});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerBannerData {
    pub data_base64: String,
    pub content_type: String,
}

wire_struct!(ServerBannerData {
    data_base64: "data_base64",
    content_type: "content_type"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerIconSet {
    pub ack_requested: bool,
    pub data_base64: String,
}

wire_struct!(ServerIconSet {
    ack_requested: "ack_requested"(omit),
    data_base64: "data_base64",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerIconGet {
    pub chunk: AssetChunkRequest,
}

wire_struct!(ServerIconGet { chunk: embed });

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerIconData {
    pub data_base64: String,
    pub content_type: String,
    pub chunk: AssetChunk,
}

wire_struct!(ServerIconData {
    data_base64: "data_base64"(omit),
    content_type: "content_type"(omit),
    chunk: embed,
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvatarSet {
    pub ack_requested: bool,
    pub data_base64: String,
    pub sha256: String,
}

wire_struct!(AvatarSet {
    ack_requested: "ack_requested"(omit),
    data_base64: "data_base64",
    sha256: "sha256"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvatarGet {
    pub unique_id: String,
    pub chunk: AssetChunkRequest,
}

wire_struct!(AvatarGet {
    unique_id: "unique_id",
    chunk: embed,
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvatarData {
    pub unique_id: String,
    pub data_base64: String,
    pub content_type: String,
    pub chunk: AssetChunk,
}

wire_struct!(AvatarData {
    unique_id: "unique_id",
    data_base64: "data_base64",
    content_type: "content_type",
    chunk: embed,
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiUpload {
    pub ack_requested: bool,
    pub name: String,
    pub data_base64: String,
}

wire_struct!(EmojiUpload {
    ack_requested: "ack_requested"(omit),
    name: "name",
    data_base64: "data_base64",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmojiList;

wire_struct!(EmojiList {});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiEntry {
    pub name: String,
    pub file_name: String,
}

wire_struct!(EmojiEntry {
    name: "name",
    file_name: "file_name",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiListResponse {
    pub emojis: Vec<EmojiEntry>,
}

wire_struct!(EmojiListResponse {
    emojis: "emojis"(array)
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiGet {
    pub name: String,
}

wire_struct!(EmojiGet { name: "name" });

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiData {
    pub name: String,
    pub data_base64: String,
    pub content_type: String,
}

wire_struct!(EmojiData {
    name: "name",
    data_base64: "data_base64",
    content_type: "content_type",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiDelete {
    pub ack_requested: bool,
    pub name: String,
}

wire_struct!(EmojiDelete {
    ack_requested: "ack_requested"(omit),
    name: "name",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmojiRename {
    pub ack_requested: bool,
    pub name: String,
    pub new_name: String,
}

wire_struct!(EmojiRename {
    ack_requested: "ack_requested"(omit),
    name: "name",
    new_name: "new_name",
});

// --- Chat, Keys & Moderation ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatBroadcast {
    pub channel_id: String,
    pub direct: bool,
    pub to_unique_id: String,
    pub enc_verified: bool,
    pub enc_mode: String,
    pub from_client_id: String,
    pub from_unique_id: String,
    pub from: String,
    pub text: String,
    pub offline: bool,
    pub enc: bool,
    pub key_id: u32,
    pub e2e: bool,
    pub id: i64,
    pub reply_to_id: i64,
    pub version: u64,
    pub mentions: Vec<String>,
    pub role_mentions: Vec<String>,
    pub client_msg_id: String,
    pub sender_public_key: String,
    pub recipient_public_key: String,
    pub sender_device_id: String,
    pub sender_device_key: String,
    pub recipient_device_id: String,
    pub dm_action: String,
    pub ref_client_msg_id: String,
}

wire_struct!(ChatBroadcast {
    channel_id: "channel_id"(omit),
    direct: "direct"(omit),
    to_unique_id: "to_unique_id"(omit),
    enc_verified: "enc_verified"(omit),
    enc_mode: "enc_mode"(omit),
    from_client_id: "from_client_id"(omit),
    from_unique_id: "from_unique_id"(omit),
    from: "from",
    text: "text",
    offline: "offline"(omit),
    enc: "enc"(omit),
    key_id: "key_id"(omit),
    e2e: "e2e"(omit),
    id: "id"(omit),
    reply_to_id: "reply_to_id"(omit),
    version: "version"(omit),
    mentions: "mentions"(omit),
    role_mentions: "role_mentions"(omit),
    client_msg_id: "client_msg_id"(omit),
    sender_public_key: "sender_public_key"(omit),
    recipient_public_key: "recipient_public_key"(omit),
    sender_device_id: "sender_device_id"(omit),
    sender_device_key: "sender_device_key"(omit),
    recipient_device_id: "recipient_device_id"(omit),
    dm_action: "dm_action"(omit),
    ref_client_msg_id: "ref_client_msg_id"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyPublish {
    pub public_key: String,
}

wire_struct!(KeyPublish {
    public_key: "public_key",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyRequest {
    pub unique_id: String,
    pub devices: bool,
}

wire_struct!(KeyRequest {
    unique_id: "unique_id",
    devices: "devices"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyResponse {
    pub unique_id: String,
    pub public_key: String,
    pub devices: Vec<DmDevice>,
    pub revocations: Vec<DeviceRevocation>,
}

wire_struct!(KeyResponse {
    unique_id: "unique_id",
    public_key: "public_key"(omit),
    devices: "devices"(omit),
    revocations: "revocations"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelKey {
    pub channel_id: i64,
    pub key_id: u32,
    pub sealed_key: String,
}

wire_struct!(ChannelKey {
    channel_id: "channel_id",
    key_id: "key_id",
    sealed_key: "sealed_key",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OneTimePreKey {
    pub key_id: u32,
    pub public_key: Vec<u8>,
}

wire_struct!(OneTimePreKey {
    key_id: "key_id",
    public_key: "public_key"(bytes),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreKeyPublish {
    pub identity_dh: Vec<u8>,
    pub signing_public: Vec<u8>,
    pub signed_prekey_id: u32,
    pub signed_prekey: Vec<u8>,
    pub signature: Vec<u8>,
    pub one_time_prekeys: Vec<OneTimePreKey>,
}

wire_struct!(PreKeyPublish {
    identity_dh: "identity_dh"(bytes),
    signing_public: "signing_public"(bytes),
    signed_prekey_id: "signed_prekey_id",
    signed_prekey: "signed_prekey"(bytes),
    signature: "signature"(bytes),
    one_time_prekeys: "one_time_prekeys"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreKeyQuery {
    pub unique_id: String,
}

wire_struct!(PreKeyQuery {
    unique_id: "unique_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreKeyBundle {
    pub unique_id: String,
    pub identity_dh: Vec<u8>,
    pub signing_public: Vec<u8>,
    pub signed_prekey_id: u32,
    pub signed_prekey: Vec<u8>,
    pub signature: Vec<u8>,
    pub one_time_key_id: u32,
    pub one_time_prekey: Vec<u8>,
}

wire_struct!(PreKeyBundle {
    unique_id: "unique_id",
    identity_dh: "identity_dh"(bytes),
    signing_public: "signing_public"(bytes),
    signed_prekey_id: "signed_prekey_id",
    signed_prekey: "signed_prekey"(bytes),
    signature: "signature"(bytes),
    one_time_key_id: "one_time_key_id"(omit),
    one_time_prekey: "one_time_prekey"(bytes_omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatHistory {
    pub channel_id: i64,
    pub before_id: i64,
    pub around_id: i64,
    pub after_id: i64,
    pub limit: i64,
}

wire_struct!(ChatHistory {
    channel_id: "channel_id",
    before_id: "before_id"(omit),
    around_id: "around_id"(omit),
    after_id: "after_id"(omit),
    limit: "limit"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatHistoryEntry {
    pub id: i64,
    pub from_unique_id: String,
    pub from_nickname: String,
    pub reply_to_id: i64,
    pub version: u64,
    pub body_enc: String,
    pub key_id: u32,
    pub body: String,
    pub enc_verified: bool,
    pub enc_mode: String,
    pub protocol: String,
    pub sent_at: i64,
    pub edited_at: i64,
    pub deleted: bool,
    pub reactions: BTreeMap<String, i64>,
}

wire_struct!(ChatHistoryEntry {
    id: "id",
    from_unique_id: "from_unique_id",
    from_nickname: "from_nickname",
    reply_to_id: "reply_to_id"(omit),
    version: "version",
    body_enc: "body_enc"(omit),
    key_id: "key_id"(omit),
    body: "body"(omit),
    enc_verified: "enc_verified"(omit),
    enc_mode: "enc_mode"(omit),
    protocol: "protocol"(omit),
    sent_at: "sent_at",
    edited_at: "edited_at"(omit),
    deleted: "deleted"(omit),
    reactions: "reactions"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatHistoryResponse {
    pub channel_id: i64,
    pub messages: Vec<ChatHistoryEntry>,
    pub around_id: i64,
    pub after_id: i64,
    pub keys: Vec<ChannelKey>,
    pub refused: Vec<u32>,
    pub truncated: bool,
}

wire_struct!(ChatHistoryResponse {
    channel_id: "channel_id",
    messages: "messages"(array),
    around_id: "around_id"(omit),
    after_id: "after_id"(omit),
    keys: "keys"(omit),
    refused: "refused"(omit),
    truncated: "truncated"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatEdit {
    pub ack_requested: bool,
    pub message_id: i64,
    pub new_text: String,
    pub enc: bool,
    pub key_id: u32,
    pub expected_version: u64,
}

wire_struct!(ChatEdit {
    ack_requested: "ack_requested"(omit),
    message_id: "message_id",
    new_text: "new_text",
    enc: "enc"(omit),
    key_id: "key_id"(omit),
    expected_version: "expected_version"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatDelete {
    pub ack_requested: bool,
    pub message_id: i64,
}

wire_struct!(ChatDelete {
    ack_requested: "ack_requested"(omit),
    message_id: "message_id",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatPin {
    pub ack_requested: bool,
    pub channel_id: i64,
    pub message_id: i64,
    pub pinned: bool,
}

wire_struct!(ChatPin {
    ack_requested: "ack_requested"(omit),
    channel_id: "channel_id",
    message_id: "message_id",
    pinned: "pinned",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatPins {
    pub channel_id: i64,
}

wire_struct!(ChatPins {
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatPinEntry {
    pub message_id: i64,
    pub pinned_by: String,
    pub pinned_at: i64,
    pub message: Option<ChatHistoryEntry>,
}

wire_struct!(ChatPinEntry {
    message_id: "message_id",
    pinned_by: "pinned_by",
    pinned_at: "pinned_at",
    message: "message"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatPinsResponse {
    pub channel_id: i64,
    pub pins: Vec<ChatPinEntry>,
    pub keys: Vec<ChannelKey>,
    pub refused: Vec<u32>,
    pub truncated: bool,
}

wire_struct!(ChatPinsResponse {
    channel_id: "channel_id",
    pins: "pins"(array),
    keys: "keys"(omit),
    refused: "refused"(omit),
    truncated: "truncated"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatKeyRequest {
    pub channel_id: i64,
    pub key_ids: Vec<u32>,
}

wire_struct!(ChatKeyRequest {
    channel_id: "channel_id",
    key_ids: "key_ids",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatKeyBundle {
    pub channel_id: i64,
    pub keys: Vec<ChannelKey>,
    pub refused: Vec<u32>,
    pub truncated: bool,
}

wire_struct!(ChatKeyBundle {
    channel_id: "channel_id",
    keys: "keys"(array),
    refused: "refused"(omit),
    truncated: "truncated"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatMutationSaved {
    pub operation: MessageType,
    pub message_id: i64,
}

wire_struct!(ChatMutationSaved {
    operation: "operation",
    message_id: "message_id",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatFilterGet;

wire_struct!(ChatFilterGet {});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatFilterResponse {
    pub word_filter: String,
    pub link_blacklist: String,
    pub link_whitelist: String,
    pub from_config: bool,
}

wire_struct!(ChatFilterResponse {
    word_filter: "word_filter",
    link_blacklist: "link_blacklist",
    link_whitelist: "link_whitelist",
    from_config: "from_config"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Typing {
    pub channel_id: i64,
    pub to_unique_id: String,
    pub conversation_id: String,
}

wire_struct!(Typing {
    channel_id: "channel_id"(omit),
    to_unique_id: "to_unique_id"(omit),
    conversation_id: "conversation_id"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatDelivered {
    pub to_unique_id: String,
    pub client_msg_id: String,
}

wire_struct!(ChatDelivered {
    to_unique_id: "to_unique_id",
    client_msg_id: "client_msg_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatRead {
    pub to_unique_id: String,
    pub client_msg_id: String,
}

wire_struct!(ChatRead {
    to_unique_id: "to_unique_id",
    client_msg_id: "client_msg_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatReact {
    pub ack_requested: bool,
    pub message_id: i64,
    pub emoji: String,
}

wire_struct!(ChatReact {
    ack_requested: "ack_requested"(omit),
    message_id: "message_id",
    emoji: "emoji",
});

// --- Rules, Subscriptions, Presence, Server Info, Audit, Bans, Complaints, Client Info ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerRules {
    pub text: String,
    pub hash: String,
}

wire_struct!(ServerRules {
    text: "text",
    hash: "hash",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerRulesAccept {
    pub hash: String,
}

wire_struct!(ServerRulesAccept { hash: "hash" });

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RulesInspection {
    pub text: String,
    pub hash: String,
    pub accepted_clients: i64,
}

wire_struct!(RulesInspection {
    text: "text",
    hash: "hash",
    accepted_clients: "accepted_clients",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelSubscribe {
    pub channel_ids: Vec<i64>,
    pub subscribe: bool,
}

wire_struct!(ChannelSubscribe {
    channel_ids: "channel_ids",
    subscribe: "subscribe",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionState {
    pub channel_ids: Vec<i64>,
}

wire_struct!(SubscriptionState {
    channel_ids: "channel_ids"(array),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetStatus {
    pub hide_lobby_presence: Option<bool>,
    pub privacy_only: bool,
    pub ack_requested: bool,
    pub status: String,
    pub message: String,
}

wire_struct!(SetStatus {
    hide_lobby_presence: "hide_lobby_presence"(omit),
    privacy_only: "privacy_only"(omit),
    ack_requested: "ack_requested"(omit),
    status: "status",
    message: "message"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Poke {
    pub ack_requested: bool,
    pub client_id: String,
    pub message: String,
}

wire_struct!(Poke {
    ack_requested: "ack_requested"(omit),
    client_id: "client_id",
    message: "message"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PokeAccepted {
    pub client_id: String,
}

wire_struct!(PokeAccepted {
    client_id: "client_id",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerInfoQuery;

wire_struct!(ServerInfoQuery {});

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerOverview {
    pub observed_at: i64,
    pub clients: i64,
    pub latency_ms: Option<f64>,
    pub latency_samples: i64,
    pub loss_percent: Option<f64>,
    pub loss_samples: i64,
    pub jitter_ms: Option<f64>,
    pub jitter_samples: i64,
    pub traffic: Option<Summary>,
}

wire_struct!(ServerOverview {
    observed_at: "observed_at",
    clients: "clients",
    latency_ms: "latency_ms",
    latency_samples: "latency_samples",
    loss_percent: "loss_percent",
    loss_samples: "loss_samples",
    jitter_ms: "jitter_ms",
    jitter_samples: "jitter_samples",
    traffic: "traffic"(omit),
});

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerInfoResponse {
    pub overview: Option<ServerOverview>,
    pub echo_channel_id: i64,
    pub echo_private: bool,
    pub chat_max_bytes: i64,
    pub name: String,
    pub version: String,
    pub platform: String,
    pub uptime_seconds: i64,
    pub clients_online: i64,
    pub channels_online: i64,
    pub max_clients: i64,
    pub motd: String,
}

wire_struct!(ServerInfoResponse {
    overview: "overview"(omit),
    echo_channel_id: "echo_channel_id"(omit),
    echo_private: "echo_private"(omit),
    chat_max_bytes: "chat_max_bytes"(omit),
    name: "name",
    version: "version",
    platform: "platform"(omit),
    uptime_seconds: "uptime_seconds",
    clients_online: "clients_online",
    channels_online: "channels_online",
    max_clients: "max_clients",
    motd: "motd"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerConfigQuery;

wire_struct!(ServerConfigQuery {});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditLog {
    pub before_id: i64,
    pub limit: i64,
}

wire_struct!(AuditLog {
    before_id: "before_id"(omit),
    limit: "limit"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub created_at: i64,
    pub restricted: bool,
    pub structured: bool,
}

wire_struct!(AuditEntry {
    id: "id",
    actor: "actor",
    action: "action",
    target: "target",
    detail: "detail",
    created_at: "created_at",
    restricted: "restricted"(omit),
    structured: "structured"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditLogResponse {
    pub entries: Vec<AuditEntry>,
    pub capabilities: Vec<CapabilityInfo>,
}

wire_struct!(AuditLogResponse {
    entries: "entries"(array),
    capabilities: "capabilities"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BanList;

wire_struct!(BanList {});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BanEntry {
    pub id: i64,
    pub ban_type: i64,
    pub value: String,
    pub reason: String,
    pub banned_by: String,
    pub created_at: i64,
    pub expires_at: i64,
}

wire_struct!(BanEntry {
    id: "id",
    ban_type: "type",
    value: "value",
    reason: "reason"(omit),
    banned_by: "banned_by"(omit),
    created_at: "created_at",
    expires_at: "expires_at"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BanListResponse {
    pub bans: Vec<BanEntry>,
}

wire_struct!(BanListResponse {
    bans: "bans"(array)
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BanRemove {
    pub ban_id: i64,
}

wire_struct!(BanRemove { ban_id: "ban_id" });

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BanQuery {
    pub before_id: i64,
    pub limit: i64,
}

wire_struct!(BanQuery {
    before_id: "before_id"(omit),
    limit: "limit"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BanPage {
    pub bans: Vec<BanEntry>,
    pub next_before_id: i64,
}

wire_struct!(BanPage {
    bans: "bans"(array),
    next_before_id: "next_before_id"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Complaint {
    pub target_unique_id: String,
    pub reason: String,
}

wire_struct!(Complaint {
    target_unique_id: "target_unique_id",
    reason: "reason",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComplaintList;

wire_struct!(ComplaintList {});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComplaintEntry {
    pub target_unique_id: String,
    pub target_nickname: String,
    pub from_unique_id: String,
    pub from_nickname: String,
    pub reason: String,
    pub created_at: i64,
}

wire_struct!(ComplaintEntry {
    target_unique_id: "target_unique_id",
    target_nickname: "target_nickname"(omit),
    from_unique_id: "from_unique_id",
    from_nickname: "from_nickname"(omit),
    reason: "reason",
    created_at: "created_at",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Complaints {
    pub entries: Vec<ComplaintEntry>,
}

wire_struct!(Complaints {
    entries: "entries"(array)
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComplaintClear {
    pub target_unique_id: String,
    pub from_unique_id: String,
}

wire_struct!(ComplaintClear {
    target_unique_id: "target_unique_id",
    from_unique_id: "from_unique_id"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComplaintQuery {
    pub after_id: i64,
    pub limit: i64,
}

wire_struct!(ComplaintQuery {
    after_id: "after_id"(omit),
    limit: "limit"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComplaintPageEntry {
    pub id: i64,
    pub entry: ComplaintEntry,
}

wire_struct!(ComplaintPageEntry {
    id: "id",
    entry: embed,
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComplaintPage {
    pub entries: Vec<ComplaintPageEntry>,
    pub next_after_id: i64,
}

wire_struct!(ComplaintPage {
    entries: "entries"(array),
    next_after_id: "next_after_id"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComplaintClearResult {
    pub deleted: i64,
}

wire_struct!(ComplaintClearResult { deleted: "deleted" });

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientInfoQuery {
    pub client_id: String,
}

wire_struct!(ClientInfoQuery {
    client_id: "client_id",
});

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientInfoResponse {
    pub client_version: String,
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub channel_id: i64,
    pub connected_at: i64,
    pub idle_seconds: i64,
    pub ping_ms: i64,
    pub ip: String,
    pub port: i64,
    pub transport: String,
    pub bytes_in: i64,
    pub bytes_out: i64,
    pub voice_diagnostics: Option<VoiceDiagnostics>,
}

wire_struct!(ClientInfoResponse {
    client_version: "client_version"(omit),
    client_id: "client_id",
    unique_id: "unique_id",
    nickname: "nickname",
    channel_id: "channel_id",
    connected_at: "connected_at",
    idle_seconds: "idle_seconds",
    ping_ms: "ping_ms",
    ip: "ip"(omit),
    port: "port"(omit),
    transport: "transport"(omit),
    bytes_in: "bytes_in",
    bytes_out: "bytes_out",
    voice_diagnostics: "voice_diagnostics"(omit),
});
