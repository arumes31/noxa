//! Video publication/watch consent state machine, quality/codec selection, and
//! watch startup keyframe sequencing (`video_watch.go`,
//! `video_watch_startup.go`, `video_quality.go`, `video_codec_selection.go`,
//! `router_keyframe.go`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use noxa_gocompat_time::Time;
use serde::{Deserialize, Serialize};

use crate::codec::{
    VIDEO_CODEC_H264, VIDEO_CODEC_H265, VideoBounds, valid_hevc_level, video_format_capabilities,
};
use crate::media_egress::MediaDelivery;
use crate::rtp::{KEYFRAME_REQUEST_WINDOW, SLOT_CAM, SLOT_SCREEN, SLOT_SCREEN_AUDIO};
use crate::video_gop_cache::GOP_REFILL_TIMEOUT;

/// Maximum upstream keyframe requests attempted for a single watch startup
/// (`video_watch_startup.go`).
pub const WATCH_STARTUP_TRIES: u8 = 5;

/// Maps a client-facing quality name to its simulcast RID (`router_video_forward.go`).
pub fn quality_to_rid(quality: &str) -> Option<&'static str> {
    match quality {
        "high" => Some("f"),
        "mid" => Some("h"),
        "low" => Some("q"),
        _ => None,
    }
}

/// Returns the ordered simulcast RID fallback list for `pref`
/// (`router_video_forward.go:layerFallback`).
pub fn layer_fallback(pref: &str) -> &'static [&'static str] {
    match pref {
        "f" => &["f", "h", "q"],
        "q" => &["q", "h", "f"],
        _ => &["h", "q", "f"],
    }
}

/// Normalizes `slot` to the watched video slot (`screenaudio` -> `screen`,
/// `cam`/`screen` unchanged, others empty) (`video_watch.go:watchSlot`).
pub fn watch_slot(slot: &str) -> &str {
    if slot == SLOT_SCREEN_AUDIO {
        return SLOT_SCREEN;
    }
    if slot == SLOT_SCREEN || slot == SLOT_CAM {
        return slot;
    }
    ""
}

/// Errors returned by [`VideoWatchManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoWatchError {
    PublicationUnavailable,
    WatchStaleOrUnavailable,
    InvalidQuality(String),
    PublisherSelectedQuality,
}

impl fmt::Display for VideoWatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PublicationUnavailable => write!(f, "video publication is no longer available"),
            Self::WatchStaleOrUnavailable => {
                write!(f, "video watch request is stale or unavailable")
            }
            Self::InvalidQuality(q) => {
                write!(
                    f,
                    "invalid video quality {q:?} (want high, mid, low, or default)"
                )
            }
            Self::PublisherSelectedQuality => {
                write!(f, "video quality is selected by the publisher")
            }
        }
    }
}

impl std::error::Error for VideoWatchError {}

/// Access context passed to the publisher visibility guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherAccess {
    pub subscriber_id: String,
    pub publisher_id: String,
    pub channel_id: i64,
    pub subscriber_channel_id: i64,
}

/// Pair `(client_id, slot)` returned by [`VideoWatchManager::video_watch_pairs`].
pub type WatchPair = (String, String);

/// Lists active `(publisher, slot)` pairs watched by `client_id` and active
/// `(subscriber, slot)` pairs watching `client_id` (`videoWatchPairs`).
pub type VideoWatchPairs = (Vec<WatchPair>, Vec<WatchPair>);

/// Publication key `(publisher, slot)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicationKey {
    pub publisher: String,
    pub slot: String,
}

/// Watch key `(subscriber, publisher, slot)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchKey {
    pub subscriber: String,
    pub publisher: String,
    pub slot: String,
}

/// Exported video publication descriptor matching Go's `VideoPublication`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPublication {
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub preview_at: i64,
    pub watch_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewer_count: Option<usize>,
    #[serde(skip)]
    pub viewers: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub quality_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_active: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub codec: String,
    #[serde(skip_serializing_if = "is_zero_u8", default)]
    pub hevc_level_id: u8,
    #[serde(skip_serializing_if = "is_zero_u64", default, with = "opt_string_u64")]
    pub codec_revision: u64,
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

mod opt_string_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(v: &u64, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(d)?;
        if text.is_empty() {
            return Ok(0);
        }
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Default)]
struct VideoWatch {
    publication: u64,
    revision: u64,
    epoch: u64,
    session: u64,
    active: bool,
    startup_pending: bool,
    quality_rid: String,
    codecs: u8,
    hevc_level: u8,
    cache_start: Time,
    startup_tries: u8,
    startup_retry: Time,
}

/// A watch of the current publication and session.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CurrentWatch {
    pub(crate) revision: u64,
    pub(crate) epoch: u64,
    pub(crate) active: bool,
}

/// Transport/output readiness input for [`VideoWatchManager::flush_watch_startup`].
#[derive(Debug, Clone, Default)]
pub struct StartupOutputState {
    /// True for managed peers (with egress); false for direct router outputs.
    pub managed_egress: bool,
    /// True when the subscriber's ICE/DTLS peer connection is connected.
    pub peer_connected: bool,
    /// True for each `(publisher, slot)` whose output track egress is bound.
    pub output_bound: HashMap<(String, String), bool>,
    /// Current `videoStartupEpoch` reported by each `(publisher, slot)` output.
    pub output_startup_epoch: HashMap<(String, String), u64>,
    /// Active source SSRCs by `(publisher, slot, rid)`.
    pub video_sources: HashMap<(String, String, String), u32>,
    /// True if `(publisher, slot, rid)` has an RTCP writer available.
    pub has_rtcp_writer: HashMap<(String, String, String), bool>,
    /// True if `(publisher, slot, rid)` has a servable GOP cache for this viewer.
    pub gop_servable: HashMap<(String, String, String), bool>,
}

/// Action emitted by [`VideoWatchManager::flush_watch_startup`] to request an
/// upstream keyframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupKeyframeRequest {
    pub publisher: String,
    pub slot: String,
    pub rid: String,
    pub ssrc: u32,
}

/// Result of [`VideoWatchManager::flush_watch_startup`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupFlushResult {
    pub requests: Vec<StartupKeyframeRequest>,
    pub stuck: Vec<WatchKey>,
    pub retry_ns: i64,
}

type PublisherGuardFn = Box<dyn Fn(PublisherAccess) -> bool + Send + Sync>;

/// Deterministic state machine for video publications, viewer watch consent,
/// quality/codec negotiation, and watch-startup keyframe sequencing
/// (`video_watch.go`, `video_watch_startup.go`, `video_quality.go`,
/// `video_codec_selection.go`).
#[derive(Default)]
pub struct VideoWatchManager {
    client_chan: HashMap<String, i64>,
    layer_prefs: HashMap<String, String>,
    watch_epoch: u64,
    watch_sessions: HashMap<String, u64>,
    publications: BTreeMap<PublicationKey, u64>,
    publication_modes: HashMap<PublicationKey, String>,
    publication_codec_caps: HashMap<PublicationKey, u8>,
    publication_hevc_levels: HashMap<PublicationKey, u8>,
    publication_codec_revisions: HashMap<PublicationKey, u64>,
    preview_captured_ms: HashMap<PublicationKey, i64>,
    watches: BTreeMap<WatchKey, VideoWatch>,
    keyframe_last: HashMap<u32, Time>,
    video_bounds: VideoBounds,
    e2ee: bool,
    publisher_guard: Option<PublisherGuardFn>,
}

impl VideoWatchManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn join_channel(&mut self, channel_id: i64, client_id: &str) {
        self.client_chan.insert(client_id.to_owned(), channel_id);
    }

    pub fn leave_channel(&mut self, client_id: &str) {
        self.client_chan.remove(client_id);
        self.invalidate_client(client_id);
    }

    pub fn set_layer_pref(&mut self, client_id: &str, rid: &str) {
        self.layer_prefs
            .insert(client_id.to_owned(), rid.to_owned());
    }

    pub fn layer_pref(&self, client_id: &str) -> &str {
        self.layer_prefs
            .get(client_id)
            .map(String::as_str)
            .unwrap_or("h")
    }

    pub fn set_video_policy(&mut self, bounds: VideoBounds, e2ee: bool) {
        self.video_bounds = bounds;
        self.e2ee = e2ee;
    }

    pub fn set_publisher_guard<F>(&mut self, guard: Option<F>)
    where
        F: Fn(PublisherAccess) -> bool + Send + Sync + 'static,
    {
        self.publisher_guard = guard.map(|f| Box::new(f) as PublisherGuardFn);
    }

    pub fn set_preview_timestamp_ms(
        &mut self,
        publisher: &str,
        slot: &str,
        generation: u64,
        captured_ms: i64,
    ) {
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        if self.publications.get(&key).copied() == Some(generation) {
            self.preview_captured_ms.insert(key, captured_ms);
        }
    }

    fn publisher_allowed(&self, subscriber: &str, publisher: &str) -> bool {
        let Some(ref guard) = self.publisher_guard else {
            return true;
        };
        let channel_id = self.client_chan.get(publisher).copied().unwrap_or(0);
        let subscriber_channel_id = self.client_chan.get(subscriber).copied().unwrap_or(0);
        guard(PublisherAccess {
            subscriber_id: subscriber.to_owned(),
            publisher_id: publisher.to_owned(),
            channel_id,
            subscriber_channel_id,
        })
    }

    /// Whether `generation` is the running publication of this slot.
    pub fn publication_current(&self, publisher: &str, slot: &str, generation: u64) -> bool {
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        generation != 0 && self.publications.get(&key) == Some(&generation)
    }

    /// Whether an active watch matches `denied(subscriber, publisher)`.
    pub fn has_active_watch(&self, denied: impl Fn(&str, &str) -> bool) -> bool {
        self.watches
            .iter()
            .any(|(key, watch)| watch.active && denied(&key.subscriber, &key.publisher))
    }

    /// Deactivates every watch that matches `denied(subscriber, publisher)`.
    pub fn end_watches(&mut self, denied: impl Fn(&str, &str) -> bool) {
        for (key, watch) in &mut self.watches {
            if denied(&key.subscriber, &key.publisher) {
                watch.active = false;
            }
        }
    }

    /// Announces, updates, or stops a video publication (`PublishVideoWithFormats`).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_video_with_formats(
        &mut self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
        hevc_level: u8,
        codec_revision: u64,
    ) -> Result<u64, VideoWatchError> {
        let capabilities = video_format_capabilities(codecs, hevc_level)
            .ok_or(VideoWatchError::PublicationUnavailable)?;
        if (slot != SLOT_CAM && slot != SLOT_SCREEN) || (!mode.is_empty() && mode != "source") {
            return Err(VideoWatchError::PublicationUnavailable);
        }
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let current = self.publications.get(&key).copied().unwrap_or(0);
        if !active {
            if generation == 0 || current != generation {
                return Err(VideoWatchError::PublicationUnavailable);
            }
            self.remove_publication(&key);
            return Ok(generation);
        }
        if self.client_chan.get(publisher).copied().unwrap_or(0) <= 0 {
            return Err(VideoWatchError::PublicationUnavailable);
        }
        if current != 0 {
            let stored_revision = self
                .publication_codec_revisions
                .get(&key)
                .copied()
                .unwrap_or(0);
            let stored_mode = self
                .publication_modes
                .get(&key)
                .map(String::as_str)
                .unwrap_or("");
            let stored_caps = self.publication_codec_caps.get(&key).copied().unwrap_or(0);
            let stored_level = self.publication_hevc_levels.get(&key).copied().unwrap_or(0);

            if codec_revision != 0 || stored_revision != 0 {
                if generation != current
                    || mode != stored_mode
                    || codec_revision < stored_revision
                    || codec_revision == 0
                {
                    return Err(VideoWatchError::PublicationUnavailable);
                }
                if codec_revision == stored_revision {
                    if capabilities != stored_caps || hevc_level != stored_level {
                        return Err(VideoWatchError::PublicationUnavailable);
                    }
                    return Ok(current);
                }
                self.publication_codec_caps
                    .insert(key.clone(), capabilities);
                self.publication_hevc_levels.insert(key.clone(), hevc_level);
                self.publication_codec_revisions.insert(key, codec_revision);
                return Ok(current);
            }
            if generation == current
                && mode == "source"
                && stored_mode == "source"
                && (capabilities | stored_caps) == capabilities
                && (stored_level == 0 || hevc_level == stored_level)
            {
                self.publication_codec_caps
                    .insert(key.clone(), capabilities);
                self.publication_hevc_levels.insert(key, hevc_level);
                return Ok(current);
            }
            if generation == current
                && (mode.is_empty() || mode == stored_mode)
                && capabilities == stored_caps
                && hevc_level == stored_level
            {
                return Ok(current);
            }
            return Err(VideoWatchError::PublicationUnavailable);
        }
        if generation != 0 || self.watch_epoch == u64::MAX {
            return Err(VideoWatchError::PublicationUnavailable);
        }
        self.watch_epoch += 1;
        let new_gen = self.watch_epoch;
        self.publications.insert(key.clone(), new_gen);
        self.publication_codec_caps
            .insert(key.clone(), capabilities);
        self.publication_hevc_levels.insert(key.clone(), hevc_level);
        self.publication_codec_revisions
            .insert(key.clone(), codec_revision);
        if !mode.is_empty() {
            self.publication_modes.insert(key, mode.to_owned());
        }
        Ok(new_gen)
    }

    pub fn publish_video(
        &mut self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
    ) -> Result<u64, VideoWatchError> {
        self.publish_video_with_formats(publisher, slot, generation, active, "", &[], 0, 0)
    }

    pub fn publish_video_with_mode(
        &mut self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
    ) -> Result<u64, VideoWatchError> {
        self.publish_video_with_formats(publisher, slot, generation, active, mode, &[], 0, 0)
    }

    pub fn publish_video_with_codecs(
        &mut self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
    ) -> Result<u64, VideoWatchError> {
        self.publish_video_with_formats(publisher, slot, generation, active, mode, codecs, 0, 0)
    }

    /// Returns or allocates the recipient's watch session ID (`VideoWatchSession`).
    pub fn video_watch_session(&mut self, subscriber: &str) -> u64 {
        if self.client_chan.get(subscriber).copied().unwrap_or(0) <= 0 {
            return 0;
        }
        if let Some(&session) = self.watch_sessions.get(subscriber)
            && session != 0
        {
            return session;
        }
        if self.watch_epoch != u64::MAX {
            self.watch_epoch += 1;
            self.watch_sessions
                .insert(subscriber.to_owned(), self.watch_epoch);
        }
        self.watch_sessions.get(subscriber).copied().unwrap_or(0)
    }

    /// Records explicit viewer watch intent (`WatchVideoWithFormats`).
    #[allow(clippy::too_many_arguments)]
    pub fn watch_video_with_formats(
        &mut self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
        codecs: &[&str],
        hevc_level: u8,
    ) -> Result<bool, VideoWatchError> {
        let capabilities = video_format_capabilities(codecs, hevc_level)
            .ok_or(VideoWatchError::WatchStaleOrUnavailable)?;
        if (slot != SLOT_CAM && slot != SLOT_SCREEN) || generation == 0 || revision == 0 {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        }
        let channel = self.client_chan.get(subscriber).copied().unwrap_or(0);
        if channel <= 0
            || channel != self.client_chan.get(publisher).copied().unwrap_or(0)
            || !self.publisher_allowed(subscriber, publisher)
        {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        }
        let key = WatchKey {
            subscriber: subscriber.to_owned(),
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let pub_key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let old = self.watches.get(&key).cloned().unwrap_or_default();
        let current_session = self.watch_sessions.get(subscriber).copied().unwrap_or(0);
        let current_pub = self.publications.get(&pub_key).copied().unwrap_or(0);
        if session == 0
            || current_session != session
            || current_pub != generation
            || (old.session == session
                && old.publication == generation
                && (revision < old.revision
                    || (revision == old.revision
                        && (active != old.active
                            || capabilities != old.codecs
                            || hevc_level != old.hevc_level))))
            || self.watch_epoch == u64::MAX
        {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        }
        if old.session != session || old.publication != generation || revision != old.revision {
            self.watch_epoch += 1;
            let mut quality_rid = String::new();
            let mut tries = 0u8;
            if active && old.active && old.publication == generation && old.session == session {
                quality_rid = old.quality_rid.clone();
                tries = old.startup_tries.min(WATCH_STARTUP_TRIES);
            }
            self.watches.insert(
                key,
                VideoWatch {
                    publication: generation,
                    revision,
                    epoch: self.watch_epoch,
                    session,
                    active,
                    startup_pending: active,
                    quality_rid,
                    codecs: capabilities,
                    hevc_level,
                    cache_start: Time::default(),
                    startup_tries: tries,
                    startup_retry: Time::default(),
                },
            );
        }
        let started = active
            && (!old.active
                || old.session != session
                || old.publication != generation
                || revision > old.revision);
        Ok(started)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn watch_video(
        &mut self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
    ) -> Result<bool, VideoWatchError> {
        self.watch_video_with_formats(
            subscriber,
            publisher,
            slot,
            generation,
            revision,
            session,
            active,
            &[],
            0,
        )
    }

    /// Computes the negotiated codec for a publication (`publicationCodecLocked`).
    fn publication_codec(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        recorded: bool,
    ) -> &'static str {
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        if (!self.video_bounds.is_zero() && !self.e2ee) || recorded {
            return "vp8";
        }
        let mut common = self.publication_codec_caps.get(&key).copied().unwrap_or(0);
        let level = self.publication_hevc_levels.get(&key).copied().unwrap_or(0);
        if !valid_hevc_level(level) {
            common &= !VIDEO_CODEC_H265;
        }
        let pub_chan = self.client_chan.get(publisher).copied().unwrap_or(0);
        for (recipient, watch) in &self.watches {
            if recipient.publisher == publisher
                && recipient.slot == slot
                && watch.active
                && watch.publication == generation
                && Some(watch.session) == self.watch_sessions.get(&recipient.subscriber).copied()
                && self
                    .client_chan
                    .get(&recipient.subscriber)
                    .copied()
                    .unwrap_or(0)
                    == pub_chan
                && self.publisher_allowed(&recipient.subscriber, publisher)
            {
                common &= watch.codecs;
                if watch.hevc_level < level {
                    common &= !VIDEO_CODEC_H265;
                }
            }
        }
        if common & VIDEO_CODEC_H265 != 0 {
            return "h265";
        }
        if common & VIDEO_CODEC_H264 != 0 {
            return "h264";
        }
        "vp8"
    }

    /// Lists video publications visible to `subscriber` (`VideoPublications`).
    pub fn video_publications(&self, subscriber: &str) -> Vec<VideoPublication> {
        self.recorded_video_publications(subscriber, |_, _| false)
    }

    /// [`Self::video_publications`] with `recorded(publisher, slot)`: a recording
    /// consumes video like a viewer, but is not counted as one.
    pub fn recorded_video_publications(
        &self,
        subscriber: &str,
        recorded: impl Fn(&str, &str) -> bool,
    ) -> Vec<VideoPublication> {
        let sub_chan = self.client_chan.get(subscriber).copied().unwrap_or(0);
        if sub_chan <= 0 {
            return Vec::new();
        }
        let mut list = Vec::new();
        for (key, &generation) in &self.publications {
            let pub_chan = self.client_chan.get(&key.publisher).copied().unwrap_or(0);
            if sub_chan != pub_chan || !self.publisher_allowed(subscriber, &key.publisher) {
                continue;
            }
            let preview_at = self.preview_captured_ms.get(key).copied().unwrap_or(0);
            let sub_session = self.watch_sessions.get(subscriber).copied().unwrap_or(0);
            let watch_key = WatchKey {
                subscriber: subscriber.to_owned(),
                publisher: key.publisher.clone(),
                slot: key.slot.clone(),
            };
            let watch_revision = self
                .watches
                .get(&watch_key)
                .filter(|w| w.session == sub_session)
                .map(|w| w.revision)
                .unwrap_or(0);
            let mut viewers = Vec::new();
            for (watcher, watch) in &self.watches {
                if watcher.publisher == key.publisher
                    && watcher.slot == key.slot
                    && watcher.subscriber != key.publisher
                    && watch.active
                    && watch.publication == generation
                    && Some(watch.session) == self.watch_sessions.get(&watcher.subscriber).copied()
                    && self
                        .client_chan
                        .get(&watcher.subscriber)
                        .copied()
                        .unwrap_or(0)
                        == pub_chan
                    && self.publisher_allowed(&watcher.subscriber, &key.publisher)
                {
                    viewers.push(watcher.subscriber.clone());
                }
            }
            viewers.sort();
            let mut stream = VideoPublication {
                publisher_id: key.publisher.clone(),
                slot: key.slot.clone(),
                generation,
                preview_at,
                watch_revision,
                viewer_count: None,
                viewers,
                quality_mode: self.publication_modes.get(key).cloned().unwrap_or_default(),
                upload_active: None,
                codec: String::new(),
                hevc_level_id: 0,
                codec_revision: 0,
            };
            if subscriber == key.publisher {
                let count = stream.viewers.len();
                stream.viewer_count = Some(count);
                let recorded = recorded(&key.publisher, &key.slot);
                stream.upload_active = Some(count > 0 || recorded);
                let codec = self.publication_codec(&key.publisher, &key.slot, generation, recorded);
                stream.codec = codec.to_owned();
                stream.codec_revision = self
                    .publication_codec_revisions
                    .get(key)
                    .copied()
                    .unwrap_or(0);
                if codec == "h265" {
                    stream.hevc_level_id =
                        self.publication_hevc_levels.get(key).copied().unwrap_or(0);
                }
            }
            list.push(stream);
        }
        list
    }

    fn remove_publication(&mut self, key: &PublicationKey) {
        self.publications.remove(key);
        self.publication_modes.remove(key);
        self.publication_codec_caps.remove(key);
        self.publication_hevc_levels.remove(key);
        self.publication_codec_revisions.remove(key);
        self.preview_captured_ms.remove(key);
        self.watches
            .retain(|w, _| !(w.publisher == key.publisher && w.slot == key.slot));
    }

    /// Invalidates sessions, publications, and watches for `client` (e.g., on
    /// peer detach/rebuild) (`invalidateVideoLocked`).
    pub fn invalidate_client(&mut self, client: &str) {
        self.watch_sessions.remove(client);
        let pub_keys: Vec<PublicationKey> = self
            .publications
            .keys()
            .filter(|k| k.publisher == client)
            .cloned()
            .collect();
        for key in pub_keys {
            self.remove_publication(&key);
        }
        self.watches.retain(|k, _| k.subscriber != client);
    }

    /// Revokes one publication slot (`RevokeVideo`).
    pub fn revoke_video(&mut self, publisher: &str, slot: &str) {
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        self.remove_publication(&key);
    }

    /// Captures active watch publication & epoch into `delivery` (`captureWatch`).
    pub fn capture_watch(&self, delivery: &mut MediaDelivery) {
        if delivery.tap || watch_slot(&delivery.slot).is_empty() {
            return;
        }
        let key = WatchKey {
            subscriber: delivery.recipient_id.clone(),
            publisher: delivery.sender_id.clone(),
            slot: watch_slot(&delivery.slot).to_owned(),
        };
        if let Some(watch) = self.watches.get(&key)
            && watch.active
        {
            delivery.publication = watch.publication;
            delivery.watch_epoch = watch.epoch;
        }
    }

    /// Checks whether `delivery` matches the currently active publication and
    /// watch epoch (`watchAllowedLocked`).
    pub fn watch_allowed(&self, delivery: &MediaDelivery) -> bool {
        if delivery.tap || watch_slot(&delivery.slot).is_empty() {
            return true;
        }
        let slot = watch_slot(&delivery.slot).to_owned();
        let watch_key = WatchKey {
            subscriber: delivery.recipient_id.clone(),
            publisher: delivery.sender_id.clone(),
            slot: slot.clone(),
        };
        let pub_key = PublicationKey {
            publisher: delivery.sender_id.clone(),
            slot,
        };
        let Some(watch) = self.watches.get(&watch_key) else {
            return false;
        };
        delivery.publication != 0
            && delivery.watch_epoch != 0
            && watch.active
            && watch.publication == delivery.publication
            && watch.epoch == delivery.watch_epoch
            && self.publications.get(&pub_key).copied() == Some(delivery.publication)
    }

    /// Reports whether `subscriber` holds exactly this active watch on the
    /// current publication (`video_receiver_recovery.go`).
    pub fn watch_current(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        revision: u64,
    ) -> bool {
        let publication = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        self.watches
            .get(&WatchKey {
                subscriber: subscriber.to_owned(),
                publisher: publisher.to_owned(),
                slot: slot.to_owned(),
            })
            .is_some_and(|watch| {
                watch.active
                    && watch.publication == generation
                    && watch.session == session
                    && watch.revision == revision
            })
            && self.publications.get(&publication) == Some(&generation)
            && self.watch_sessions.get(subscriber) == Some(&session)
    }

    /// Lists the `(publisher, slot, preferred RID)` streams `subscriber` watches
    /// right now (`video_startup.go:videoStartupDemand`).
    pub fn watched_streams(&self, subscriber: &str) -> Vec<(String, String, String)> {
        self.watches
            .iter()
            .filter(|(key, watch)| {
                key.subscriber == subscriber
                    && self.watch_current(
                        subscriber,
                        &key.publisher,
                        &key.slot,
                        watch.publication,
                        watch.session,
                        watch.revision,
                    )
            })
            .map(|(key, _)| {
                let preferred = self.stream_layer_pref(subscriber, &key.publisher, &key.slot);
                (key.publisher.clone(), key.slot.clone(), preferred)
            })
            .collect()
    }

    /// Lists active `(publisher, slot)` pairs watched by `client_id` and active
    /// `(subscriber, slot)` pairs watching `client_id` (`videoWatchPairs`).
    pub(crate) fn current_session(&self, subscriber: &str) -> u64 {
        self.watch_sessions.get(subscriber).copied().unwrap_or(0)
    }

    pub(crate) fn current_publications(&self) -> impl Iterator<Item = (&str, &str, u64)> {
        self.publications
            .iter()
            .map(|(key, &generation)| (key.publisher.as_str(), key.slot.as_str(), generation))
    }

    pub(crate) fn current_publication(&self, publisher: &str, slot: &str) -> u64 {
        self.publications
            .get(&PublicationKey {
                publisher: publisher.to_owned(),
                slot: slot.to_owned(),
            })
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn current_watch(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
    ) -> Option<CurrentWatch> {
        let watch = self.watches.get(&WatchKey {
            subscriber: subscriber.to_owned(),
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        })?;
        (watch.publication == self.current_publication(publisher, slot)
            && watch.session == self.current_session(subscriber))
        .then_some(CurrentWatch {
            revision: watch.revision,
            epoch: watch.epoch,
            active: watch.active,
        })
    }

    pub fn video_watch_pairs(&self, client_id: &str) -> VideoWatchPairs {
        let mut watching = Vec::new();
        let mut watchers = Vec::new();
        for (key, watch) in &self.watches {
            if !watch.active || key.subscriber == key.publisher {
                continue;
            }
            if key.subscriber == client_id {
                watching.push((key.publisher.clone(), key.slot.clone()));
            } else if key.publisher == client_id {
                watchers.push((key.subscriber.clone(), key.slot.clone()));
            }
        }
        let sort_key = |pair: &(String, String)| format!("{}|{}", pair.0, pair.1);
        watching.sort_by_key(sort_key);
        watchers.sort_by_key(sort_key);
        (watching, watchers)
    }

    /// Updates per-stream quality preference on an active watch
    /// (`SetStreamVideoQuality`). Returns `Ok(Some(effective_rid))` when the
    /// preference changed and a keyframe should be requested.
    pub fn set_stream_video_quality(
        &mut self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        quality: &str,
    ) -> Result<Option<String>, VideoWatchError> {
        let rid = match quality_to_rid(quality) {
            Some(r) => r,
            None if quality == "default" => "",
            None => return Err(VideoWatchError::InvalidQuality(quality.to_owned())),
        };
        if (slot != SLOT_CAM && slot != SLOT_SCREEN) || generation == 0 || session == 0 {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        }
        let channel = self.client_chan.get(subscriber).copied().unwrap_or(0);
        if channel <= 0
            || channel != self.client_chan.get(publisher).copied().unwrap_or(0)
            || !self.publisher_allowed(subscriber, publisher)
        {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        }
        let key = WatchKey {
            subscriber: subscriber.to_owned(),
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let pub_key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let Some(watch) = self.watches.get(&key) else {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        };
        if !watch.active
            || watch.publication != generation
            || watch.session != session
            || self.publications.get(&pub_key).copied() != Some(generation)
            || self.watch_sessions.get(subscriber).copied() != Some(session)
        {
            return Err(VideoWatchError::WatchStaleOrUnavailable);
        }
        if self
            .publication_modes
            .get(&pub_key)
            .is_some_and(|m| m == "source")
            && (quality == "low" || quality == "mid")
        {
            return Err(VideoWatchError::PublisherSelectedQuality);
        }
        let changed = watch.quality_rid != rid;
        let effective = if rid.is_empty() {
            self.layer_pref(subscriber).to_owned()
        } else {
            rid.to_owned()
        };
        if let Some(w) = self.watches.get_mut(&key) {
            w.quality_rid = rid.to_owned();
        }
        Ok(if changed { Some(effective) } else { None })
    }

    /// Resolves the effective simulcast RID preference for `(subscriber, publisher, slot)`.
    pub fn stream_layer_pref(&self, subscriber: &str, publisher: &str, slot: &str) -> String {
        let key = WatchKey {
            subscriber: subscriber.to_owned(),
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let pub_key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        if let Some(watch) = self.watches.get(&key)
            && watch.active
            && Some(watch.session) == self.watch_sessions.get(subscriber).copied()
            && Some(watch.publication) == self.publications.get(&pub_key).copied()
            && !watch.quality_rid.is_empty()
        {
            return watch.quality_rid.clone();
        }
        self.layer_pref(subscriber).to_owned()
    }

    /// Reports whether `(publisher, slot)`'s active publication supports H.265
    /// at exact `level` (`video_codec.go:setVideoCodec`).
    pub fn publication_supports_h265(&self, publisher: &str, slot: &str, level: u8) -> bool {
        let key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let caps = self.publication_codec_caps.get(&key).copied().unwrap_or(0);
        let stored_level = self.publication_hevc_levels.get(&key).copied().unwrap_or(0);
        caps & VIDEO_CODEC_H265 != 0 && stored_level == level
    }

    /// Reports whether `subscriber`'s current watch session declares H.264
    /// support for `(publisher, slot)` (`video_codec.go:subscriberVideoCodecLocked`).
    pub fn watch_supports_h264(&self, subscriber: &str, publisher: &str, slot: &str) -> bool {
        let key = WatchKey {
            subscriber: subscriber.to_owned(),
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let Some(watch) = self.watches.get(&key) else {
            return false;
        };
        watch.session != 0
            && Some(watch.session) == self.watch_sessions.get(subscriber).copied()
            && watch.codecs & VIDEO_CODEC_H264 != 0
    }

    /// Reports whether `subscriber`'s active watch declares H.265 support at
    /// `level` or higher for `(publisher, slot)` (`video_codec.go:subscriberVideoCodecLocked`).
    pub fn watch_supports_h265(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        level: u8,
    ) -> bool {
        let key = WatchKey {
            subscriber: subscriber.to_owned(),
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let pub_key = PublicationKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        };
        let Some(watch) = self.watches.get(&key) else {
            return false;
        };
        watch.active
            && watch.session != 0
            && Some(watch.session) == self.watch_sessions.get(subscriber).copied()
            && self.publications.get(&pub_key).copied() == Some(watch.publication)
            && watch.codecs & VIDEO_CODEC_H265 != 0
            && watch.hevc_level >= level
    }

    /// Reports whether `subscriber` has any pending startup watch.
    pub fn watch_startup_pending(&self, subscriber: &str) -> bool {
        self.watches
            .iter()
            .any(|(k, w)| k.subscriber == subscriber && w.startup_pending)
    }

    /// Claims a coalesced upstream keyframe request slot for `ssrc` at `now`
    /// (`router_keyframe.go:claimKeyframeRequest`). Returns `Ok(())` when
    /// claimed or `Err(remaining_ns)` when coalesced.
    pub fn claim_keyframe_request(&mut self, ssrc: u32, now: Time) -> Result<(), i64> {
        // Intentional backwards-clock guard: `now < last` bypasses throttling and evicts future entries since `Time` carries no monotonic clock.
        if let Some(&last) = self.keyframe_last.get(&ssrc)
            && !last.is_zero()
            && now >= last
            && now.sub(last) < KEYFRAME_REQUEST_WINDOW
        {
            return Err(KEYFRAME_REQUEST_WINDOW - now.sub(last));
        }
        self.keyframe_last
            .retain(|_, &mut last| now >= last && now.sub(last) < KEYFRAME_REQUEST_WINDOW);
        self.keyframe_last.insert(ssrc, now);
        Ok(())
    }

    /// Clears the keyframe throttle history (for tests).
    pub fn clear_keyframe_throttle(&mut self) {
        self.keyframe_last.clear();
    }

    /// Evaluates all pending startup watches for `subscriber` at `now`
    /// (`video_watch_startup.go:flushWatchStartup`).
    pub fn flush_watch_startup(
        &mut self,
        subscriber: &str,
        state: &StartupOutputState,
        now: Time,
    ) -> StartupFlushResult {
        let mut result = StartupFlushResult::default();
        if !self.watch_startup_pending(subscriber) {
            return result;
        }
        let keys: Vec<WatchKey> = self
            .watches
            .iter()
            .filter(|(k, w)| k.subscriber == subscriber && w.startup_pending)
            .map(|(k, _)| k.clone())
            .collect();
        let sub_chan = self.client_chan.get(subscriber).copied().unwrap_or(0);
        let sub_session = self.watch_sessions.get(subscriber).copied().unwrap_or(0);
        let default_pref = self.layer_pref(subscriber).to_owned();

        for key in keys {
            let mut watch = match self.watches.get(&key) {
                Some(w) => w.clone(),
                None => continue,
            };
            let pub_key = PublicationKey {
                publisher: key.publisher.clone(),
                slot: key.slot.clone(),
            };
            let valid = watch.active
                && watch.session == sub_session
                && self.publications.get(&pub_key).copied() == Some(watch.publication)
                && sub_chan > 0
                && sub_chan == self.client_chan.get(&key.publisher).copied().unwrap_or(0)
                && self.publisher_allowed(subscriber, &key.publisher);
            if !valid {
                if !watch.active {
                    watch.startup_pending = false;
                    self.watches.insert(key, watch);
                }
                continue;
            }
            let slot_key = (key.publisher.clone(), key.slot.clone());
            if state
                .output_startup_epoch
                .get(&slot_key)
                .copied()
                .unwrap_or(0)
                == watch.epoch
            {
                watch.startup_pending = false;
                watch.startup_tries = 0;
                self.watches.insert(key, watch);
                continue;
            }
            if state.managed_egress
                && (!state.peer_connected
                    || !state.output_bound.get(&slot_key).copied().unwrap_or(false))
            {
                continue;
            }
            let mut rid = String::new();
            let mut ssrc = state
                .video_sources
                .get(&(key.publisher.clone(), key.slot.clone(), String::new()))
                .copied()
                .unwrap_or(0);
            if ssrc == 0 {
                let pref = if watch.quality_rid.is_empty() {
                    default_pref.as_str()
                } else {
                    watch.quality_rid.as_str()
                };
                for &candidate in layer_fallback(pref) {
                    if let Some(&src) = state.video_sources.get(&(
                        key.publisher.clone(),
                        key.slot.clone(),
                        candidate.to_owned(),
                    )) && src != 0
                    {
                        rid = candidate.to_owned();
                        ssrc = src;
                        break;
                    }
                }
            }
            let has_writer = state
                .has_rtcp_writer
                .get(&(key.publisher.clone(), key.slot.clone(), rid.clone()))
                .copied()
                .unwrap_or(false);
            if !has_writer || ssrc == 0 {
                watch.startup_pending = false;
                self.watches.insert(key, watch);
                continue;
            }
            let servable = state.managed_egress
                && state
                    .gop_servable
                    .get(&(key.publisher.clone(), key.slot.clone(), rid.clone()))
                    .copied()
                    .unwrap_or(false);
            if servable {
                if watch.cache_start.is_zero() {
                    watch.cache_start = now;
                    self.watches.insert(key.clone(), watch.clone());
                }
                let waited = now.sub(watch.cache_start);
                if waited < GOP_REFILL_TIMEOUT {
                    let delay = GOP_REFILL_TIMEOUT - waited;
                    if result.retry_ns == 0 || delay < result.retry_ns {
                        result.retry_ns = delay;
                    }
                    continue;
                }
            }
            let wait = watch.startup_retry.sub(now);
            if wait > 0 {
                if result.retry_ns == 0 || wait < result.retry_ns {
                    result.retry_ns = wait;
                }
                continue;
            }
            if let Err(delay) = self.claim_keyframe_request(ssrc, now) {
                if result.retry_ns == 0 || delay < result.retry_ns {
                    result.retry_ns = delay;
                }
                continue;
            }
            watch.startup_tries += 1;
            if !state.managed_egress || watch.startup_tries >= WATCH_STARTUP_TRIES {
                watch.startup_pending = false;
                if state.managed_egress {
                    result.stuck.push(key.clone());
                }
            } else {
                let delay = KEYFRAME_REQUEST_WINDOW << (watch.startup_tries - 1);
                watch.startup_retry = now.add(delay);
                watch.cache_start = Time::default();
                if result.retry_ns == 0 || delay < result.retry_ns {
                    result.retry_ns = delay;
                }
            }
            self.watches.insert(key.clone(), watch);
            result.requests.push(StartupKeyframeRequest {
                publisher: key.publisher,
                slot: key.slot,
                rid,
                ssrc,
            });
        }
        result
    }
}
