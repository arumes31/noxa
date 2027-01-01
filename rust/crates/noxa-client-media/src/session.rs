//! What the channel and the call session share: the connection they talk
//! through, end reasons and the delivery of media keys.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use noxa_client::e2ee::MediaKeyRequest;
use noxa_netproto::IceServer;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::EncodedFrame;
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
    /// Delivers one key control, unless `wanted` ends before its turn; `Err` is
    /// the failure code.
    fn send_key(
        &self,
        request: MediaKeyRequest,
        wanted: Weak<()>,
    ) -> impl Future<Output = Result<(), String>> + Send;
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
            let _ = results.send((send.id, link.send_key(send.request, send.wanted).await));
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

/// How many frames may wait for a session.
pub(crate) const FRAME_QUEUE: usize = 256;

/// Commands and frames of a session's caller. They travel in two queues; the
/// order number says which commands a frame was handed in after.
pub(crate) struct Inlet<C> {
    order: Arc<Mutex<u64>>,
    commands: mpsc::UnboundedSender<(u64, C)>,
    frames: mpsc::Sender<OrderedFrame>,
}

pub(crate) type OrderedFrame = (u64, Slot, EncodedFrame);
pub(crate) type Commands<C> = mpsc::UnboundedReceiver<(u64, C)>;

impl<C> Clone for Inlet<C> {
    fn clone(&self) -> Self {
        Self {
            order: Arc::clone(&self.order),
            commands: self.commands.clone(),
            frames: self.frames.clone(),
        }
    }
}

impl<C> Inlet<C> {
    pub(crate) fn new() -> (Self, Commands<C>, mpsc::Receiver<OrderedFrame>) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (frames, frame_rx) = mpsc::channel(FRAME_QUEUE);
        let inlet = Self {
            order: Arc::default(),
            commands,
            frames,
        };
        (inlet, command_rx, frame_rx)
    }

    pub(crate) fn send(&self, command: C) {
        // Numbering and queueing are one step, also between threads.
        let mut order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        *order += 1;
        let _ = self.commands.send((*order, command));
    }

    pub(crate) fn send_frame(&self, slot: Slot, frame: EncodedFrame) -> bool {
        let order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        self.frames.try_send((*order, slot, frame)).is_ok()
    }
}

/// Decides which queued frames may still go out: none that was meant for
/// another audience or for an earlier publication of its slot.
#[derive(Default)]
pub(crate) struct Admission {
    applied: u64,
    since: [u64; 4],
}

impl Admission {
    /// The session is about to carry out command `order`.
    pub(crate) fn command(&mut self, order: u64) {
        self.applied = order;
    }

    /// Frames of `slot` from before the current command are stale.
    pub(crate) fn restart(&mut self, slot: Slot) {
        self.since[slot as usize] = self.applied;
    }

    /// The current command lets new people listen: what was recorded before
    /// is not for them.
    pub(crate) fn new_audience(&mut self) {
        self.since = [self.applied; 4];
    }

    /// A frame ahead of its command is refused too: it belongs to a state the
    /// session has not reached.
    pub(crate) fn admits(&self, order: u64, slot: Slot) -> bool {
        (self.since[slot as usize]..=self.applied).contains(&order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_go_only_to_the_audience_they_were_handed_in_for() {
        let mut gate = Admission::default();
        assert!(gate.admits(0, Slot::Mic));
        // Handed in after a command that is still waiting.
        assert!(!gate.admits(1, Slot::Mic));
        gate.command(1);
        assert!(gate.admits(0, Slot::Mic) && gate.admits(1, Slot::Mic));
        gate.command(2);
        gate.restart(Slot::Cam);
        assert!(!gate.admits(1, Slot::Cam) && gate.admits(2, Slot::Cam));
        assert!(gate.admits(1, Slot::Mic));
        gate.command(3);
        gate.new_audience();
        for slot in Slot::ALL {
            assert!(!gate.admits(2, slot) && gate.admits(3, slot));
        }
    }
}
