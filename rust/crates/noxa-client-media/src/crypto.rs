//! The frame keys of one media session: an encryptor per own slot and a
//! decryptor per publication ("client|slot").

use std::collections::HashMap;
use std::time::{Duration, Instant};

use noxa_framecrypt::{Codec, Decryptor, DropReason, Encryptor, Error};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Publications kept for their retired-epoch mark after their keys are gone.
const MAX_PUBLICATIONS: usize = 4096;
/// A longer silence starts the watch for a missing key again.
const MISSING_GAP: Duration = Duration::from_secs(5);

/// What a track carries. Each slot has its own key in every epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    Mic,
    Cam,
    Screen,
    ScreenAudio,
}

impl Slot {
    pub const ALL: [Self; 4] = [Self::Mic, Self::Cam, Self::Screen, Self::ScreenAudio];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::Cam => "cam",
            Self::Screen => "screen",
            Self::ScreenAudio => "screenaudio",
        }
    }

    /// The microphone track carries the bare client ID, so "" is the mic.
    pub fn parse(slot: &str) -> Option<Self> {
        if slot.is_empty() {
            return Some(Self::Mic);
        }
        Self::ALL.into_iter().find(|s| s.as_str() == slot)
    }

    pub fn is_video(self) -> bool {
        matches!(self, Self::Cam | Self::Screen)
    }
}

/// One epoch's key material, indexed by [`Slot`].
pub type SlotKeys = [Zeroizing<[u8; 32]>; 4];

#[derive(Default)]
struct Watch {
    /// The first and the last frame since one opened.
    unreadable: Option<(Instant, Instant)>,
    /// A frame opened since [`MediaCrypto::watch_again`].
    opened: bool,
}

/// All keys of one session. Own frames are also decryptable under the own
/// client ID, for the server's echo test.
pub struct MediaCrypto {
    send: [Encryptor; 4],
    receive: HashMap<(String, Slot), Decryptor>,
    /// Clients that sent something we could not open.
    watched: HashMap<String, Watch>,
}

impl Default for MediaCrypto {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaCrypto {
    pub fn new() -> Self {
        Self {
            send: std::array::from_fn(|_| Encryptor::new()),
            receive: HashMap::new(),
            watched: HashMap::new(),
        }
    }

    /// Installs a send epoch; frames use it only after [`Self::activate`].
    pub(crate) fn set_send_keys(
        &mut self,
        own_client: &str,
        epoch: u64,
        kid: u8,
        keys: &SlotKeys,
        now: Instant,
    ) -> Result<(), Error> {
        for slot in Slot::ALL {
            self.send[slot as usize].set_key(epoch, kid, &keys[slot as usize][..])?;
        }
        self.set_receive_keys(own_client, epoch, kid, keys, now)
    }

    pub(crate) fn activate(&mut self, epoch: u64) -> Result<(), Error> {
        self.send.iter_mut().try_for_each(|e| e.activate(epoch))
    }

    pub(crate) fn set_receive_keys(
        &mut self,
        client: &str,
        epoch: u64,
        kid: u8,
        keys: &SlotKeys,
        now: Instant,
    ) -> Result<(), Error> {
        if self.receive.len() >= MAX_PUBLICATIONS {
            self.receive.retain(|_, d| d.has_keys());
        }
        for slot in Slot::ALL {
            self.receive
                .entry((client.to_owned(), slot))
                .or_default()
                .set_key(epoch, kid, &keys[slot as usize][..], now)?;
        }
        Ok(())
    }

    fn receivers(&mut self, client: &str, each: impl Fn(&mut Decryptor)) {
        for slot in Slot::ALL {
            if let Some(d) = self.receive.get_mut(&(client.to_owned(), slot)) {
                each(d);
            }
        }
    }

    pub(crate) fn retire_send(&mut self, own_client: &str, through: u64) {
        self.send.iter_mut().for_each(|e| e.retire(through));
        self.receivers(own_client, |d| d.retire(through));
    }

    pub(crate) fn retire_one_send(&mut self, own_client: &str, epoch: u64) {
        self.send.iter_mut().for_each(|e| e.retire_one(epoch));
        self.receivers(own_client, |d| d.retire_one(epoch));
    }

    pub(crate) fn retire_receive(&mut self, client: &str, through: u64) {
        self.receivers(client, |d| d.retire(through));
    }

    pub(crate) fn retire_one_receive(&mut self, client: &str, epoch: u64) {
        self.receivers(client, |d| d.retire_one(epoch));
    }

    pub(crate) fn forget_receive(&mut self, client: &str) {
        self.receivers(client, Decryptor::forget);
        self.watched.remove(client);
    }

    /// Removes every key; retired epochs can still never return.
    pub(crate) fn forget_all(&mut self) {
        self.send.iter_mut().for_each(Encryptor::forget);
        self.receive.values_mut().for_each(Decryptor::forget);
        self.watched.clear();
    }

    /// Clients that have been sending for `long` without one frame we can open.
    pub(crate) fn unreadable_for(&self, long: Duration) -> impl Iterator<Item = &str> {
        self.watched.iter().filter_map(move |(client, w)| {
            let (first, last) = w.unreadable?;
            (last - first >= long).then_some(client.as_str())
        })
    }

    /// Whether a frame of a watched client has opened since.
    pub(crate) fn opened(&self, client: &str) -> bool {
        self.watched.get(client).is_some_and(|w| w.opened)
    }

    /// Starts the watch of `client` again.
    pub(crate) fn watch_again(&mut self, client: &str) {
        if let Some(watch) = self.watched.get_mut(client) {
            *watch = Watch::default();
        }
    }

    fn note_unreadable(&mut self, client: &str, now: Instant) {
        if !self.watched.contains_key(client) {
            if self.watched.len() >= MAX_PUBLICATIONS {
                return;
            }
            self.watched.insert(client.to_owned(), Watch::default());
        }
        let watch = self.watched.get_mut(client).expect("just added");
        // Old frames of another conversation do not count.
        let first = match watch.unreadable {
            Some((first, last)) if now.saturating_duration_since(last) <= MISSING_GAP => first,
            _ => now,
        };
        watch.unreadable = Some((first, now));
    }

    /// Whether own frames can currently be encrypted.
    pub fn can_send(&self) -> bool {
        self.send[0].active().is_some()
    }

    /// Encrypts one own frame. Without an active key the frame must be
    /// dropped; there is no clear mode.
    pub fn encrypt(
        &mut self,
        slot: Slot,
        codec: Codec,
        frame: &[u8],
        ssrc: u32,
        rtp_timestamp: u32,
    ) -> Result<Vec<u8>, Error> {
        self.send[slot as usize].encrypt(codec, frame, ssrc, rtp_timestamp)
    }

    /// Decrypts one frame of `client`'s publication.
    pub fn decrypt(
        &mut self,
        client: &str,
        slot: Slot,
        codec: Codec,
        frame: &[u8],
        now: Instant,
    ) -> Result<Vec<u8>, DropReason> {
        let publication = self.receive.get_mut(&(client.to_owned(), slot));
        let result = publication
            .ok_or(DropReason::NoKey)
            .and_then(|d| d.decrypt(codec, frame, now));
        match &result {
            // A publisher that started over numbers its keys from the start
            // again: our old key in that place fails, or is too old.
            Err(DropReason::NoKey | DropReason::Unauthenticated | DropReason::Stale) => {
                self.note_unreadable(client, now);
            }
            Ok(_) => {
                if let Some(watch) = self.watched.get_mut(client) {
                    *watch = Watch {
                        unreadable: None,
                        opened: true,
                    };
                }
            }
            _ => {}
        }
        result
    }
}
