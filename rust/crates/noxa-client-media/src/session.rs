//! What the channel and the call session share: the connection they talk
//! through, end reasons and the delivery of media keys.

use std::future::Future;
use std::sync::Arc;

use noxa_client::e2ee::MediaKeyRequest;
use noxa_netproto::IceServer;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::crypto::Slot;
use crate::keys::{Identity, KeyEngine};

/// Why encrypted media cannot run. The names are those of the web client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaReason {
    ServerOutdated,
    ClientOutdated,
    KeylessGuest,
    NoDevice,
    /// Secure messaging of this session is not ready (yet).
    SecureUnavailable,
    Unavailable,
    Codec,
    /// The server records the channel, which needs clear media.
    Recording,
    WhisperUnavailable,
    Preview,
    Invisible,
    ChannelFull,
    Closed,
}

impl MediaReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ServerOutdated => "server_outdated",
            Self::ClientOutdated => "client_outdated",
            Self::KeylessGuest => "keyless_guest",
            Self::NoDevice => "no_device",
            Self::SecureUnavailable => "secure_unavailable",
            Self::Unavailable => "unavailable",
            Self::Codec => "codec",
            Self::Recording => "recording",
            Self::WhisperUnavailable => "whisper_unavailable",
            Self::Preview => "preview",
            Self::Invisible => "invisible",
            Self::ChannelFull => "channel_full",
            Self::Closed => "closed",
        }
    }

    /// The reason inside a server rejection or a client status.
    pub fn parse(text: &str) -> Option<Self> {
        [
            ("media_e2ee_client_outdated", Self::ClientOutdated),
            ("media_e2ee_keyless_guest", Self::KeylessGuest),
            ("media_e2ee_unavailable", Self::Unavailable),
            ("media_e2ee_codec_unsupported", Self::Codec),
            ("media_e2ee_invisible", Self::Invisible),
            ("media_e2ee_channel_full", Self::ChannelFull),
            ("server_recording_disabled_e2ee", Self::Recording),
            ("whisper_unavailable_e2ee", Self::WhisperUnavailable),
            ("stream_preview_disabled_e2ee", Self::Preview),
            ("server_outdated", Self::ServerOutdated),
            ("keyless_guest", Self::KeylessGuest),
            ("no_device", Self::NoDevice),
            ("secure_unavailable", Self::SecureUnavailable),
        ]
        .into_iter()
        .find(|(code, _)| text.contains(code))
        .map(|(_, reason)| reason)
    }

    /// Trying again cannot help.
    pub fn terminal(self) -> bool {
        !matches!(self, Self::SecureUnavailable | Self::Unavailable)
    }
}

/// How the media path is doing, as it is and not as hoped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Connecting,
    Connected,
    /// It was connected; no media passes at the moment.
    Reconnecting,
    /// Every quick restart failed; whole new connections are tried slowly.
    Unstable,
}

/// The server connection a session belongs to. Every call must fail once that
/// connection is gone, a session never moves to another one.
pub trait MediaLink: Send + Sync + 'static {
    /// Waits until encrypted media can start and says who we are.
    fn identity(&self) -> impl Future<Output = Result<Identity, MediaReason>> + Send;
    /// Whether the connection still is the one the session started on.
    fn current(&self) -> bool;
    fn ice_servers(&self) -> impl Future<Output = Vec<IceServer>> + Send;
    /// Generation of the relay lease; 0 without managed relays.
    fn relay_generation(&self) -> impl Future<Output = Result<u64, String>> + Send;
    /// Delivers one key control; `Err` is the failure code.
    fn send_key(&self, request: MediaKeyRequest)
    -> impl Future<Output = Result<(), String>> + Send;
}

pub(crate) type KeyResult = (u64, Result<(), String>);

/// Delivers what the key engine wants to send.
pub(crate) fn deliver_keys<L: MediaLink>(
    engine: &mut KeyEngine,
    link: &Arc<L>,
    tasks: &mut JoinSet<()>,
    results: &mpsc::UnboundedSender<KeyResult>,
) {
    while let Some(send) = engine.poll_send() {
        let (link, results) = (Arc::clone(link), results.clone());
        tasks.spawn(async move {
            let _ = results.send((send.id, link.send_key(send.request).await));
        });
    }
}

/// A lease check: the generation, and its servers when it is a new one.
pub(crate) async fn fetch_lease<L: MediaLink>(
    link: &L,
    known: u64,
) -> Result<(u64, Vec<IceServer>), String> {
    let generation = link.relay_generation().await?;
    let servers = if generation > known {
        link.ice_servers().await
    } else {
        Vec::new()
    };
    Ok((generation, servers))
}

/// Bits per second for each published video, `limit` 0 is unlimited.
/// shortcut: an even split; weigh camera and screen when both are common.
pub(crate) fn video_targets(
    total: i64,
    limit: i64,
    published: impl Fn(Slot) -> bool,
) -> Vec<(Slot, i64)> {
    let slots: Vec<Slot> = [Slot::Cam, Slot::Screen]
        .into_iter()
        .filter(|s| published(*s))
        .collect();
    let share = total / i64::try_from(slots.len().max(1)).unwrap_or(1);
    let share = if limit > 0 { share.min(limit) } else { share };
    slots.into_iter().map(|s| (s, share)).collect()
}
