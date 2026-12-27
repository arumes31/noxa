//! Control-channel wire framing, input validation, transcripts and protocol
//! codecs (port of `internal/netproto`).

pub mod close_reason;
pub mod codec_types;
pub mod devices;
pub mod diagnostics;
pub mod frame;
pub mod messaging;
pub mod olm;
pub mod pow;
pub mod roles;
pub mod session;
pub mod text;
pub mod udp;
pub mod wire_json;

use std::fmt;

pub use close_reason::*;
pub use codec_types::*;
pub use devices::*;
pub use diagnostics::*;
pub use frame::*;
pub use messaging::*;
pub use olm::*;
pub use pow::*;
pub use roles::*;
pub use session::*;
pub use text::*;
pub use udp::*;
pub use wire_json::{
    CodecError, WireDecode, WireEncode, WireObject, decode, decode_into, decode_object_strict,
    encode,
};

/// Numeric identifier carried in `Frame::msg_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct MessageType(pub u16);

impl MessageType {
    pub const fn raw(self) -> u16 {
        self.0
    }
}

impl From<u16> for MessageType {
    fn from(v: u16) -> Self {
        Self(v)
    }
}

impl From<MessageType> for u16 {
    fn from(v: MessageType) -> Self {
        v.0
    }
}

// Control-channel message type constants. Keep these stable; clients and
// servers rely on them for dispatch.
pub const MSG_AUTHENTICATE: MessageType = MessageType(1);
pub const MSG_AUTH_RESPONSE: MessageType = MessageType(2);
pub const MSG_CHAT_SEND: MessageType = MessageType(5);
pub const MSG_CHAT_BROADCAST: MessageType = MessageType(6);
pub const MSG_ERROR: MessageType = MessageType(7);
pub const MSG_PING: MessageType = MessageType(8);
pub const MSG_PONG: MessageType = MessageType(9);
pub const MSG_JOIN_CHANNEL: MessageType = MessageType(10);
pub const MSG_MOVE_CLIENT: MessageType = MessageType(12);
pub const MSG_KICK_CLIENT: MessageType = MessageType(13);
pub const MSG_SNAPSHOT: MessageType = MessageType(14);
pub const MSG_EVENT: MessageType = MessageType(15);
pub const MSG_AUTH_CHALLENGE: MessageType = MessageType(16);
pub const MSG_AUTH_SIGNATURE: MessageType = MessageType(17);
pub const MSG_WEBRTC_OFFER: MessageType = MessageType(18);
pub const MSG_WEBRTC_ANSWER: MessageType = MessageType(19);
pub const MSG_ICE_CANDIDATE: MessageType = MessageType(20);
pub const MSG_WHISPER_SET: MessageType = MessageType(21);
pub const MSG_POSITION_UPDATE: MessageType = MessageType(22);
pub const MSG_VIDEO_QUALITY: MessageType = MessageType(23);
pub const MSG_RECORDING_CONTROL: MessageType = MessageType(24);
pub const MSG_FILE_TRANSFER_INIT: MessageType = MessageType(25);
pub const MSG_FILE_TRANSFER_INIT_RESPONSE: MessageType = MessageType(26);
pub const MSG_FILE_LIST: MessageType = MessageType(27);
pub const MSG_FILE_LIST_RESPONSE: MessageType = MessageType(28);
pub const MSG_AVATAR_SET: MessageType = MessageType(29);
pub const MSG_AVATAR_GET: MessageType = MessageType(30);
pub const MSG_AVATAR_DATA: MessageType = MessageType(31);
pub const MSG_CHANNEL_ICON_SET: MessageType = MessageType(32);
pub const MSG_COMPLAINT: MessageType = MessageType(34);
pub const MSG_SCREEN_SHARE: MessageType = MessageType(35);
pub const MSG_CLIENT_INFO_QUERY: MessageType = MessageType(38);
pub const MSG_CLIENT_INFO_RESPONSE: MessageType = MessageType(39);
pub const MSG_PRIORITY_SPEAKER: MessageType = MessageType(41);
pub const MSG_KEY_PUBLISH: MessageType = MessageType(42);
pub const MSG_KEY_REQUEST: MessageType = MessageType(43);
pub const MSG_KEY_RESPONSE: MessageType = MessageType(44);
pub const MSG_CHANNEL_KEY: MessageType = MessageType(45);
pub const MSG_CHAT_HISTORY: MessageType = MessageType(46);
pub const MSG_CHAT_HISTORY_RESPONSE: MessageType = MessageType(47);
pub const MSG_CHAT_EDIT: MessageType = MessageType(48);
pub const MSG_CHAT_DELETE: MessageType = MessageType(49);
pub const MSG_CHAT_PIN: MessageType = MessageType(50);
pub const MSG_CHAT_PINS: MessageType = MessageType(51);
pub const MSG_CHAT_PINS_RESPONSE: MessageType = MessageType(52);
pub const MSG_TYPING: MessageType = MessageType(53);
pub const MSG_CHAT_DELIVERED: MessageType = MessageType(54);
pub const MSG_CHAT_READ: MessageType = MessageType(55);
pub const MSG_EMOJI_UPLOAD: MessageType = MessageType(56);
pub const MSG_EMOJI_LIST: MessageType = MessageType(57);
pub const MSG_EMOJI_LIST_RESPONSE: MessageType = MessageType(58);
pub const MSG_CHAT_REACT: MessageType = MessageType(59);
pub const MSG_EMOJI_GET: MessageType = MessageType(60);
pub const MSG_EMOJI_DATA: MessageType = MessageType(61);
pub const MSG_AUDIT_LOG: MessageType = MessageType(74);
pub const MSG_AUDIT_LOG_RESPONSE: MessageType = MessageType(75);
pub const MSG_BAN_LIST: MessageType = MessageType(81);
pub const MSG_BAN_LIST_RESPONSE: MessageType = MessageType(82);
pub const MSG_FILE_DELETE: MessageType = MessageType(86);
pub const MSG_FILE_RENAME: MessageType = MessageType(87);
pub const MSG_FILE_VERSIONS: MessageType = MessageType(88);
pub const MSG_FILE_VERSIONS_RESPONSE: MessageType = MessageType(89);
pub const MSG_FILE_LINK: MessageType = MessageType(90);
pub const MSG_FILE_LINK_RESPONSE: MessageType = MessageType(91);
pub const MSG_SERVER_ICON_SET: MessageType = MessageType(92);
pub const MSG_SERVER_ICON_GET: MessageType = MessageType(93);
pub const MSG_SERVER_ICON_DATA: MessageType = MessageType(94);
pub const MSG_SET_STATUS: MessageType = MessageType(95);
pub const MSG_POKE: MessageType = MessageType(96);
pub const MSG_SERVER_INFO_QUERY: MessageType = MessageType(97);
pub const MSG_SERVER_INFO_RESPONSE: MessageType = MessageType(98);
pub const MSG_CHAT_KEY_REQUEST: MessageType = MessageType(99);
pub const MSG_CHAT_KEY_BUNDLE: MessageType = MessageType(100);
pub const MSG_CHAT_FILTER_GET: MessageType = MessageType(101);
pub const MSG_CHAT_FILTER_SET: MessageType = MessageType(102);
pub const MSG_CHAT_FILTER_RESPONSE: MessageType = MessageType(103);
pub const MSG_COMPLAINT_LIST: MessageType = MessageType(107);
pub const MSG_COMPLAINTS: MessageType = MessageType(108);
pub const MSG_COMPLAINT_CLEAR: MessageType = MessageType(109);
pub const MSG_CHANNEL_ICON_GET: MessageType = MessageType(114);
pub const MSG_CHANNEL_ICON_DATA: MessageType = MessageType(115);
pub const MSG_SERVER_BANNER_SET: MessageType = MessageType(116);
pub const MSG_SERVER_BANNER_GET: MessageType = MessageType(117);
pub const MSG_SERVER_BANNER_DAT: MessageType = MessageType(118);
pub const MSG_EMOJI_DELETE: MessageType = MessageType(119);
pub const MSG_EMOJI_RENAME: MessageType = MessageType(120);
pub const MSG_SERVER_RULES: MessageType = MessageType(121);
pub const MSG_SERVER_RULES_ACCEPT: MessageType = MessageType(122);
pub const MSG_CHANNEL_SUBSCRIBE: MessageType = MessageType(123);
pub const MSG_SUBSCRIPTION_STATE: MessageType = MessageType(124);
pub const MSG_SERVER_CONFIG_QUERY: MessageType = MessageType(125);
pub const MSG_SERVER_CONFIG_SET: MessageType = MessageType(126);
pub const MSG_SERVER_CONFIG_RESPONSE: MessageType = MessageType(127);
pub const MSG_PRE_KEY_PUBLISH: MessageType = MessageType(128);
pub const MSG_PRE_KEY_QUERY: MessageType = MessageType(129);
pub const MSG_PRE_KEY_BUNDLE: MessageType = MessageType(130);
pub const MSG_ROLE_QUERY: MessageType = MessageType(133);
pub const MSG_ROLE_STATE: MessageType = MessageType(134);
pub const MSG_ROLE_CHANGE: MessageType = MessageType(135);
pub const MSG_ROLE_CHANGE_RESULT: MessageType = MessageType(136);
pub const MSG_ACCESS_CHECK: MessageType = MessageType(137);
pub const MSG_ACCESS_CHECK_RESULT: MessageType = MessageType(138);
pub const MSG_ROLE_MEMBER_QUERY: MessageType = MessageType(139);
pub const MSG_ROLE_MEMBERS: MessageType = MessageType(140);
pub const MSG_MEMBER_VOICE_SET: MessageType = MessageType(141);
pub const MSG_MEMBER_VOICE_STATE: MessageType = MessageType(142);
pub const MSG_ROLE_CHANNEL_QUERY: MessageType = MessageType(143);
pub const MSG_ROLE_CHANNEL_STATE: MessageType = MessageType(144);
pub const MSG_ROLE_CHANNEL_CHANGE: MessageType = MessageType(145);
pub const MSG_ROLE_CHANNEL_RESULT: MessageType = MessageType(146);
pub const MSG_ROLE_BAN_REMOVE: MessageType = MessageType(147);
pub const MSG_ROLE_BAN_REMOVED: MessageType = MessageType(148);
pub const MSG_ROLE_CHANNEL_ICON_SET: MessageType = MessageType(149);
pub const MSG_ROLE_CHANNEL_ICON_SAVED: MessageType = MessageType(150);
pub const MSG_CHANNEL_ACCESS_PREVIEW: MessageType = MessageType(151);
pub const MSG_CHANNEL_ACCESS_IMPACT: MessageType = MessageType(152);
pub const MSG_CHAT_MUTATION_SAVED: MessageType = MessageType(153);
pub const MSG_CHAT_ACCEPTED: MessageType = MessageType(154);
pub const MSG_POKE_ACCEPTED: MessageType = MessageType(155);
pub const MSG_CLIENT_MOVED: MessageType = MessageType(156);
pub const MSG_CLIENT_REMOVED: MessageType = MessageType(157);
pub const MSG_CHANNEL_JOINED: MessageType = MessageType(158);
pub const MSG_ASSET_MUTATION_SAVED: MessageType = MessageType(159);
pub const MSG_FILE_MUTATION_SAVED: MessageType = MessageType(160);
pub const MSG_STATUS_SAVED: MessageType = MessageType(161);
pub const MSG_MEDIA_CONTROL_SAVED: MessageType = MessageType(162);
pub const MSG_MEDIA_LIMITS_CHANGED: MessageType = MessageType(163);
pub const MSG_MEDIA_LIMITS_SET: MessageType = MessageType(164);
pub const MSG_MEDIA_LIMITS_SAVED: MessageType = MessageType(165);
pub const MSG_VIDEO_STREAM_CONTROL: MessageType = MessageType(166);
pub const MSG_VIDEO_STREAM_RESULT: MessageType = MessageType(167);
pub const MSG_POLL_REQUEST: MessageType = MessageType(168);
pub const MSG_POLL_STATE: MessageType = MessageType(169);
pub const MSG_CONVERSATION_REQUEST: MessageType = MessageType(170);
pub const MSG_CONVERSATION_RESULT: MessageType = MessageType(171);
pub const MSG_CALL_REQUEST: MessageType = MessageType(172);
pub const MSG_CALL_RESULT: MessageType = MessageType(173);
pub const MSG_DISCUSSION_REQUEST: MessageType = MessageType(180);
pub const MSG_DISCUSSION_RESULT: MessageType = MessageType(181);
pub const MSG_WEBHOOK_REQUEST: MessageType = MessageType(182);
pub const MSG_WEBHOOK_RESULT: MessageType = MessageType(183);
pub const MSG_DISPLAY_NAME_SET: MessageType = MessageType(184);
pub const MSG_DISPLAY_NAME_SAVED: MessageType = MessageType(185);
pub const MSG_AUDIO_STATE_SET: MessageType = MessageType(186);
pub const MSG_AUDIO_STATE_SAVED: MessageType = MessageType(187);
pub const MSG_VOICE_TELEMETRY: MessageType = MessageType(188);
pub const MSG_CHANNEL_INVITE_REQUEST: MessageType = MessageType(189);
pub const MSG_CHANNEL_INVITE_RESULT: MessageType = MessageType(190);
pub const MSG_VOICE_QUEUE_REQUEST: MessageType = MessageType(191);
pub const MSG_VOICE_QUEUE_RESULT: MessageType = MessageType(192);
pub const MSG_RELAY_REQUEST: MessageType = MessageType(193);
pub const MSG_RELAY_RESPONSE: MessageType = MessageType(194);
pub const MSG_DEVICE_REQUEST: MessageType = MessageType(195);
pub const MSG_DEVICE_RESULT: MessageType = MessageType(196);
pub const MSG_DEVICE_EVENT: MessageType = MessageType(197);
pub const MSG_LINK_PREVIEW_REQUEST: MessageType = MessageType(198);
pub const MSG_LINK_PREVIEW_RESULT: MessageType = MessageType(199);
pub const MSG_OLM_DIRECTORY_REQUEST: MessageType = MessageType(200);
pub const MSG_OLM_DIRECTORY_RESULT: MessageType = MessageType(201);
pub const MSG_OLM_ADMISSION_REQUEST: MessageType = MessageType(202);
pub const MSG_OLM_ADMISSION_RESULT: MessageType = MessageType(203);
pub const MSG_POW_CHALLENGE: MessageType = MessageType(204);
pub const MSG_GOODBYE: MessageType = MessageType(205);
pub const MSG_HANDOVER_COMMIT: MessageType = MessageType(206);
pub const MSG_SPOKEN_NAME_GET: MessageType = MessageType(207);
pub const MSG_SPOKEN_NAME_DATA: MessageType = MessageType(208);
pub const MSG_INGRESS_SHIELD: MessageType = MessageType(209);
pub const MSG_INGRESS_SHIELD_RESULT: MessageType = MessageType(210);

pub const CAPABILITY_GROUP_ASSIGN_ACK: &str = "group_assign_ack";
pub const AUTHORIZATION_MODEL_ROLES_V1: &str = "roles-v1";
pub const AUTH_CHALLENGE_SCHEME_V2: &str = "noxa-auth-challenge-v2";
pub const CLIENT_FEATURE_BOUND_LOGIN: &str = "login-bound-v2";
pub const MAX_WHISPER_TARGETS: usize = 64;

/// Login server binding of a web app session: the origin of the page that
/// opened the connection.
pub fn login_binding_origin(origin: &str) -> String {
    format!("origin:{origin}")
}

impl fmt::Display for MessageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match *self {
            MSG_POW_CHALLENGE => "PowChallenge",
            MSG_GOODBYE => "Goodbye",
            MSG_HANDOVER_COMMIT => "HandoverCommit",
            MSG_LINK_PREVIEW_REQUEST => "LinkPreviewRequest",
            MSG_LINK_PREVIEW_RESULT => "LinkPreviewResult",
            MSG_RELAY_REQUEST => "RelayRequest",
            MSG_RELAY_RESPONSE => "RelayResponse",
            MSG_VOICE_QUEUE_REQUEST => "VoiceQueueRequest",
            MSG_VOICE_QUEUE_RESULT => "VoiceQueueResult",
            MSG_DEVICE_REQUEST => "DeviceRequest",
            MSG_DEVICE_RESULT => "DeviceResult",
            MSG_DEVICE_EVENT => "DeviceEvent",
            MSG_CHANNEL_INVITE_REQUEST => "ChannelInviteRequest",
            MSG_CHANNEL_INVITE_RESULT => "ChannelInviteResult",
            MSG_VOICE_TELEMETRY => "VoiceTelemetry",
            MSG_DISCUSSION_REQUEST => "DiscussionRequest",
            MSG_DISCUSSION_RESULT => "DiscussionResult",
            MSG_CALL_REQUEST => "CallRequest",
            MSG_CALL_RESULT => "CallResult",
            MSG_CONVERSATION_REQUEST => "ConversationRequest",
            MSG_CONVERSATION_RESULT => "ConversationResult",
            MSG_POLL_REQUEST => "PollRequest",
            MSG_POLL_STATE => "PollState",
            MSG_CHAT_MUTATION_SAVED => "ChatMutationSaved",
            MSG_CHAT_ACCEPTED => "ChatAccepted",
            MSG_POKE_ACCEPTED => "PokeAccepted",
            MSG_CLIENT_MOVED => "ClientMoved",
            MSG_CLIENT_REMOVED => "ClientRemoved",
            MSG_CHANNEL_JOINED => "ChannelJoined",
            MSG_ASSET_MUTATION_SAVED => "AssetMutationSaved",
            MSG_FILE_MUTATION_SAVED => "FileMutationSaved",
            MSG_STATUS_SAVED => "StatusSaved",
            MSG_DISPLAY_NAME_SET => "DisplayNameSet",
            MSG_DISPLAY_NAME_SAVED => "DisplayNameSaved",
            MSG_AUDIO_STATE_SET => "AudioStateSet",
            MSG_AUDIO_STATE_SAVED => "AudioStateSaved",
            MSG_MEDIA_CONTROL_SAVED => "MediaControlSaved",
            MSG_VIDEO_STREAM_CONTROL => "VideoStreamControl",
            MSG_VIDEO_STREAM_RESULT => "VideoStreamResult",
            MSG_MEDIA_LIMITS_CHANGED => "MediaLimitsChanged",
            MSG_MEDIA_LIMITS_SET => "MediaLimitsSet",
            MSG_MEDIA_LIMITS_SAVED => "MediaLimitsSaved",
            MSG_INGRESS_SHIELD => "IngressShield",
            MSG_INGRESS_SHIELD_RESULT => "IngressShieldResult",
            MSG_ROLE_BAN_REMOVE => "RoleBanRemove",
            MSG_ROLE_BAN_REMOVED => "RoleBanRemoved",
            MSG_ROLE_CHANNEL_ICON_SET => "RoleChannelIconSet",
            MSG_ROLE_CHANNEL_ICON_SAVED => "RoleChannelIconSaved",
            MSG_ROLE_CHANNEL_QUERY => "RoleChannelQuery",
            MSG_ROLE_CHANNEL_STATE => "RoleChannelState",
            MSG_ROLE_CHANNEL_CHANGE => "RoleChannelChange",
            MSG_ROLE_CHANNEL_RESULT => "RoleChannelResult",
            MSG_ROLE_QUERY => "RoleQuery",
            MSG_ROLE_STATE => "RoleState",
            MSG_ROLE_CHANGE => "RoleChange",
            MSG_ROLE_CHANGE_RESULT => "RoleChangeResult",
            MSG_ACCESS_CHECK => "AccessCheck",
            MSG_CHANNEL_ACCESS_PREVIEW => "ChannelAccessPreview",
            MSG_CHANNEL_ACCESS_IMPACT => "ChannelAccessImpact",
            MSG_ACCESS_CHECK_RESULT => "AccessCheckResult",
            MSG_ROLE_MEMBER_QUERY => "RoleMemberQuery",
            MSG_ROLE_MEMBERS => "RoleMembers",
            MSG_MEMBER_VOICE_SET => "MemberVoiceSet",
            MSG_MEMBER_VOICE_STATE => "MemberVoiceState",
            MSG_AUTHENTICATE => "Authenticate",
            MSG_AUTH_RESPONSE => "AuthResponse",
            MSG_CHAT_SEND => "ChatSend",
            MSG_CHAT_BROADCAST => "ChatBroadcast",
            MSG_ERROR => "Error",
            MSG_PING => "Ping",
            MSG_PONG => "Pong",
            MSG_SERVER_CONFIG_QUERY => "ServerConfigQuery",
            MSG_SERVER_CONFIG_SET => "ServerConfigSet",
            MSG_SERVER_CONFIG_RESPONSE => "ServerConfigResponse",
            MSG_PRE_KEY_PUBLISH => "PreKeyPublish",
            MSG_PRE_KEY_QUERY => "PreKeyQuery",
            MSG_PRE_KEY_BUNDLE => "PreKeyBundle",
            MSG_JOIN_CHANNEL => "JoinChannel",
            MSG_MOVE_CLIENT => "MoveClient",
            MSG_KICK_CLIENT => "KickClient",
            MSG_SNAPSHOT => "Snapshot",
            MSG_EVENT => "Event",
            MSG_AUTH_CHALLENGE => "AuthChallenge",
            MSG_AUTH_SIGNATURE => "AuthSignature",
            MSG_WEBRTC_OFFER => "WebRTCOffer",
            MSG_WEBRTC_ANSWER => "WebRTCAnswer",
            MSG_ICE_CANDIDATE => "ICECandidate",
            MSG_WHISPER_SET => "WhisperSet",
            MSG_POSITION_UPDATE => "PositionUpdate",
            MSG_VIDEO_QUALITY => "VideoQuality",
            MSG_RECORDING_CONTROL => "RecordingControl",
            MSG_FILE_TRANSFER_INIT => "FileTransferInit",
            MSG_FILE_TRANSFER_INIT_RESPONSE => "FileTransferInitResponse",
            MSG_FILE_LIST => "FileList",
            MSG_FILE_LIST_RESPONSE => "FileListResponse",
            MSG_AVATAR_SET => "AvatarSet",
            MSG_AVATAR_GET => "AvatarGet",
            MSG_AVATAR_DATA => "AvatarData",
            MSG_CHANNEL_ICON_SET => "ChannelIconSet",
            MSG_COMPLAINT => "Complaint",
            MSG_SCREEN_SHARE => "ScreenShare",
            MSG_CLIENT_INFO_QUERY => "ClientInfoQuery",
            MSG_CLIENT_INFO_RESPONSE => "ClientInfoResponse",
            MSG_PRIORITY_SPEAKER => "PrioritySpeaker",
            MSG_OLM_DIRECTORY_REQUEST => "OlmDirectoryRequest",
            MSG_OLM_DIRECTORY_RESULT => "OlmDirectoryResult",
            MSG_KEY_PUBLISH => "KeyPublish",
            MSG_KEY_REQUEST => "KeyRequest",
            MSG_KEY_RESPONSE => "KeyResponse",
            MSG_CHANNEL_KEY => "ChannelKey",
            MSG_CHAT_HISTORY => "ChatHistory",
            MSG_CHAT_HISTORY_RESPONSE => "ChatHistoryResponse",
            MSG_CHAT_EDIT => "ChatEdit",
            MSG_CHAT_DELETE => "ChatDelete",
            MSG_CHAT_PIN => "ChatPin",
            MSG_CHAT_PINS => "ChatPins",
            MSG_CHAT_PINS_RESPONSE => "ChatPinsResponse",
            MSG_TYPING => "Typing",
            MSG_CHAT_DELIVERED => "ChatDelivered",
            MSG_CHAT_READ => "ChatRead",
            MSG_EMOJI_UPLOAD => "EmojiUpload",
            MSG_EMOJI_LIST => "EmojiList",
            MSG_EMOJI_LIST_RESPONSE => "EmojiListResponse",
            MSG_CHAT_REACT => "ChatReact",
            MSG_EMOJI_GET => "EmojiGet",
            MSG_EMOJI_DATA => "EmojiData",
            MSG_AUDIT_LOG => "AuditLog",
            MSG_AUDIT_LOG_RESPONSE => "AuditLogResponse",
            MSG_BAN_LIST => "BanList",
            MSG_BAN_LIST_RESPONSE => "BanListResponse",
            MSG_FILE_DELETE => "FileDelete",
            MSG_FILE_RENAME => "FileRename",
            MSG_FILE_VERSIONS => "FileVersions",
            MSG_FILE_VERSIONS_RESPONSE => "FileVersionsResponse",
            MSG_FILE_LINK => "FileLink",
            MSG_FILE_LINK_RESPONSE => "FileLinkResponse",
            MSG_SERVER_ICON_SET => "ServerIconSet",
            MSG_SERVER_ICON_GET => "ServerIconGet",
            MSG_SERVER_ICON_DATA => "ServerIconData",
            MSG_SET_STATUS => "SetStatus",
            MSG_POKE => "Poke",
            MSG_SERVER_INFO_QUERY => "ServerInfoQuery",
            MSG_SERVER_INFO_RESPONSE => "ServerInfoResponse",
            MSG_CHAT_KEY_REQUEST => "ChatKeyRequest",
            MSG_CHAT_KEY_BUNDLE => "ChatKeyBundle",
            MSG_CHAT_FILTER_GET => "ChatFilterGet",
            MSG_CHAT_FILTER_SET => "ChatFilterSet",
            MSG_CHAT_FILTER_RESPONSE => "ChatFilterResponse",
            MSG_COMPLAINT_LIST => "ComplaintList",
            MSG_COMPLAINTS => "Complaints",
            MSG_COMPLAINT_CLEAR => "ComplaintClear",
            MSG_CHANNEL_ICON_GET => "ChannelIconGet",
            MSG_CHANNEL_ICON_DATA => "ChannelIconData",
            MSG_SERVER_BANNER_SET => "ServerBannerSet",
            MSG_SERVER_BANNER_GET => "ServerBannerGet",
            MSG_SERVER_BANNER_DAT => "ServerBannerData",
            MSG_EMOJI_DELETE => "EmojiDelete",
            MSG_EMOJI_RENAME => "EmojiRename",
            MSG_SERVER_RULES => "ServerRules",
            MSG_SERVER_RULES_ACCEPT => "ServerRulesAccept",
            MSG_CHANNEL_SUBSCRIBE => "ChannelSubscribe",
            MSG_SUBSCRIPTION_STATE => "SubscriptionState",
            _ => return write!(f, "Unknown({})", self.0),
        };
        f.write_str(name)
    }
}
