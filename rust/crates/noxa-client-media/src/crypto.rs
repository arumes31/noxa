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

/// All keys of one session. Own frames are also decryptable under the own
/// client ID, for the server's echo test.
pub struct MediaCrypto {
    send: [Encryptor; 4],
    receive: HashMap<(String, Slot), Decryptor>,
    /// When frames without a key came from a client: the first and the last.
    missing: HashMap<String, (Instant, Instant)>,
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
            missing: HashMap::new(),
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
        self.missing.remove(client);
    }

    /// Removes every key; retired epochs can still never return.
    pub(crate) fn forget_all(&mut self) {
        self.send.iter_mut().for_each(Encryptor::forget);
        self.receive.values_mut().for_each(Decryptor::forget);
        self.missing.clear();
    }

    /// Clients that have been sending for `long` without a key we know.
    pub(crate) fn missing_for(&self, long: Duration) -> impl Iterator<Item = &str> {
        let missing = self.missing.iter();
        missing
            .filter(move |(_, (first, last))| *last - *first >= long)
            .map(|(client, _)| client.as_str())
    }

    /// Starts the watch for missing keys again.
    pub(crate) fn forget_missing(&mut self) {
        self.missing.clear();
    }

    fn note_missing(&mut self, client: &str, now: Instant) {
        if let Some((first, last)) = self.missing.get_mut(client) {
            // Old frames of another conversation do not count.
            if now.saturating_duration_since(*last) > MISSING_GAP {
                *first = now;
            }
            *last = now;
        } else if self.missing.len() < MAX_PUBLICATIONS {
            self.missing.insert(client.to_owned(), (now, now));
        }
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
            Err(DropReason::NoKey) => self.note_missing(client, now),
            Ok(_) if !self.missing.is_empty() => {
                self.missing.remove(client);
            }
            _ => {}
        }
        result
    }
}
