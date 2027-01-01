//! The user's own camera and screen on their way to the others: the media
//! session's side of it. The sources open the devices.

use std::collections::BTreeMap;
use std::sync::Arc;

use noxa_client::desktop::{CaptureError, NativeCaptureSession};
use noxa_client_media::{Codec, EncodedFrame, LinkState, Slot};
use noxa_client_video::VideoCodec;
use noxa_client_video::quality::publication_codecs;
use noxa_netproto::{VideoStream, VideoStreamControl};
use noxa_ui::ToastTone;

use super::voice_session::{Actor, Note, Place, Target, lock};
use super::voice_video::control;

/// Takes the encoded pictures of a source.
pub type VideoSink = Box<dyn Fn(noxa_client_video::EncodedFrame) + Send + Sync>;

/// Opens a camera or a screen and encodes it with this codec at this many bits
/// per second. It is opened again when the codec or the connection changes.
pub type VideoSource = Arc<
    dyn Fn(VideoCodec, i64, VideoSink) -> Result<Box<dyn NativeCaptureSession>, CaptureError>
        + Send
        + Sync,
>;

/// Until the first estimate of the connection.
const FIRST_BITRATE: i64 = 2_500_000;

struct Share {
    source: VideoSource,
    /// Names this start in the answers to it.
    number: u64,
    /// The server's number of this publication; 0 while it knows none.
    generation: u64,
    codec: Option<Codec>,
    running: Option<Arc<dyn NativeCaptureSession>>,
    bitrate: i64,
    /// Whether anybody watches.
    wanted: bool,
}

impl Share {
    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            // Waits for the thread of the encoder.
            tokio::task::spawn_blocking(move || running.close());
        }
    }
}

#[derive(Default)]
pub(super) struct Shares {
    shares: BTreeMap<Slot, Share>,
    numbers: u64,
}

fn title(slot: Slot) -> &'static str {
    match slot {
        Slot::Cam => "Camera",
        _ => "Screen sharing",
    }
}

impl Actor {
    /// Starts to send a camera or screen, or stops it.
    pub(super) fn share_video(&mut self, slot: Slot, source: Option<VideoSource>) {
        self.stop_share(slot);
        if let Some(source) = source
            && self.session.is_some()
        {
            self.shares.shares.insert(
                slot,
                Share {
                    source,
                    number: 0,
                    generation: 0,
                    codec: None,
                    running: None,
                    bitrate: FIRST_BITRATE,
                    wanted: true,
                },
            );
            self.publish_share(slot);
        }
    }

    fn stop_share(&mut self, slot: Slot) {
        let Some(mut share) = self.shares.shares.remove(&slot) else {
            return;
        };
        share.stop();
        match self.session.as_ref().and_then(|s| s.target.as_ref()) {
            Some(Target::Voice(handle)) => handle.unpublish(slot),
            Some(Target::Call(handle)) => handle.unpublish(slot),
            _ => {}
        }
        if share.generation != 0
            && let Some(cm) = self.cm()
        {
            let request = VideoStreamControl {
                action: "publish".to_owned(),
                slot: slot.as_str().to_owned(),
                generation: share.generation,
                ..VideoStreamControl::default()
            };
            tokio::spawn(async move {
                if let Err(error) = control(&cm, request).await {
                    tracing::debug!(%error, "the end of a stream was not told");
                }
            });
        }
    }

    /// The place is left: nothing is sent any more.
    pub(super) fn end_shares(&mut self) {
        for slot in [Slot::Cam, Slot::Screen] {
            self.stop_share(slot);
        }
    }

    /// The connection is gone, the shares start again on the next one.
    pub(super) fn shares_interrupted(&mut self) {
        for share in self.shares.shares.values_mut() {
            share.stop();
            (share.generation, share.codec, share.number) = (0, None, 0);
        }
    }

    pub(super) fn shares_connected(&mut self, state: LinkState) {
        if state == LinkState::Connected {
            let waiting = self.shares.shares.iter().filter(|(_, s)| s.number == 0);
            let waiting: Vec<Slot> = waiting.map(|(slot, _)| *slot).collect();
            for slot in waiting {
                self.publish_share(slot);
            }
        }
    }

    /// Announces the share and learns the codec that everybody can watch.
    fn publish_share(&mut self, slot: Slot) {
        let Some(session) = self.session.as_ref().filter(|s| s.connected()) else {
            return; // `shares_connected` comes back to it
        };
        let channel = matches!(session.place, Place::Channel(_));
        let Some(cm) = self.cm() else {
            return;
        };
        self.shares.numbers += 1;
        let number = self.shares.numbers;
        if let Some(share) = self.shares.shares.get_mut(&slot) {
            share.number = number;
        }
        let (codecs, notes) = (Arc::clone(&self.codecs), self.notes.clone());
        tokio::spawn(async move {
            let found =
                tokio::task::spawn_blocking(move || publication_codecs(&codecs.support(), false));
            let found = found.await.unwrap_or_else(|_| vec![VideoCodec::Vp8]);
            let result = if channel {
                let caps = cm.session_snapshot().caps;
                let source = caps.stream_source_quality;
                let request = VideoStreamControl {
                    action: "publish".to_owned(),
                    slot: slot.as_str().to_owned(),
                    active: true,
                    quality_mode: if source { "source" } else { "" }.to_owned(),
                    codecs: if source && caps.stream_codec {
                        found.iter().map(|c| c.as_str().to_owned()).collect()
                    } else {
                        Vec::new()
                    },
                    ..VideoStreamControl::default()
                };
                let answer = control(&cm, request).await;
                answer.map(|a| {
                    let wanted = a.upload_active.unwrap_or(true);
                    (a.generation, codec(&a.codec), wanted)
                })
            } else {
                // shortcut: a call sends what this computer encodes best; every
                // app opens H.264 or VP8, ask the others when H.265 is added.
                Ok((0, codec(found[0].as_str()), true))
            };
            let _ = notes.send(Note::Published(number, slot, result));
        });
    }

    pub(super) fn published(
        &mut self,
        number: u64,
        slot: Slot,
        result: Result<(u64, Codec, bool), String>,
    ) {
        let share = self.shares.shares.get_mut(&slot);
        let Some(share) = share.filter(|s| s.number == number) else {
            // Stopped meanwhile: the server has to forget it, too.
            if let (Ok((generation, ..)), Some(cm)) = (result, self.cm())
                && generation != 0
            {
                let request = VideoStreamControl {
                    action: "publish".to_owned(),
                    slot: slot.as_str().to_owned(),
                    generation,
                    ..VideoStreamControl::default()
                };
                tokio::spawn(async move { control(&cm, request).await });
            }
            return;
        };
        match result {
            Ok((generation, codec, wanted)) => {
                (share.generation, share.wanted) = (generation, wanted);
                self.run_share(slot, codec);
            }
            Err(error) => {
                self.shares.shares.remove(&slot);
                self.tell(title(slot), error, ToastTone::Error);
            }
        }
    }

    /// Opens the source, anew if it runs with another codec.
    fn run_share(&mut self, slot: Slot, codec: Codec) {
        let target = self.session.as_ref().and_then(|s| s.target.clone());
        let (Some(share), Some(target)) = (self.shares.shares.get_mut(&slot), target) else {
            return;
        };
        share.stop();
        share.codec = Some(codec);
        self.shares.numbers += 1;
        share.number = self.shares.numbers;
        match &target {
            Target::Voice(handle) => handle.publish(slot, codec),
            Target::Call(handle) => handle.publish(slot, codec),
            #[cfg(test)]
            Target::Test(_) => {}
        }
        let (source, bitrate) = (Arc::clone(&share.source), share.bitrate);
        let (number, notes) = (share.number, self.notes.clone());
        let outlet = Arc::clone(&self.outlet);
        let sink: VideoSink = Box::new(move |frame| {
            let video = EncodedFrame {
                codec,
                rtp_timestamp: frame.rtp_timestamp,
                data: frame.data.into(),
                keyframe: frame.keyframe,
                audio_level: None,
            };
            if let Some(target) = &*lock(&outlet) {
                target.send(slot, video);
            }
        });
        let format = match codec {
            Codec::H264 => VideoCodec::H264,
            _ => VideoCodec::Vp8,
        };
        // Some cameras take seconds.
        tokio::task::spawn_blocking(move || {
            let result = source(format, bitrate, sink).map(Arc::from);
            if let Err(unread) = notes.send(Note::Capturing(number, slot, result))
                && let Note::Capturing(_, _, Ok(running)) = unread.0
            {
                running.close();
            }
        });
    }

    pub(super) fn capturing(
        &mut self,
        number: u64,
        slot: Slot,
        result: Result<Arc<dyn NativeCaptureSession>, CaptureError>,
    ) {
        let share = self.shares.shares.get_mut(&slot);
        let share = share.filter(|s| s.number == number);
        match (share, result) {
            (Some(share), Ok(running)) => {
                running.set_paused(!share.wanted);
                running.set_bitrate(share.bitrate);
                share.running = Some(running);
            }
            (Some(_), Err(error)) => {
                self.stop_share(slot);
                self.tell(title(slot), error.to_string(), ToastTone::Error);
            }
            (None, Ok(running)) => {
                tokio::task::spawn_blocking(move || running.close());
            }
            (None, Err(_)) => {}
        }
    }

    pub(super) fn keyframe_needed(&self, slot: Slot) {
        let share = self.shares.shares.get(&slot);
        if let Some(running) = share.and_then(|s| s.running.as_ref()) {
            running.request_keyframe();
        }
    }

    pub(super) fn target_bitrate(&mut self, slot: Slot, bitrate: i64) {
        if let Some(share) = self.shares.shares.get_mut(&slot) {
            share.bitrate = bitrate;
            if let Some(running) = &share.running {
                running.set_bitrate(bitrate);
            }
        }
    }

    /// What the server says about our own streams: whether anybody watches,
    /// and with which codec all of them can.
    pub(super) fn own_streams_listed(&mut self, own: &str, streams: &[VideoStream]) {
        let mut changed = Vec::new();
        for (slot, share) in &mut self.shares.shares {
            let mut ours = streams.iter().filter(|s| s.publisher_id == own);
            let ours = ours.find(|s| s.slot == slot.as_str() && s.generation == share.generation);
            let Some(ours) = ours else {
                continue;
            };
            let wanted = ours.upload_active.unwrap_or(true);
            if std::mem::replace(&mut share.wanted, wanted) != wanted
                && let Some(running) = &share.running
            {
                running.set_paused(!wanted);
            }
            let now = codec(&ours.codec);
            if share.codec.is_some_and(|codec| codec != now) {
                changed.push((*slot, now));
            }
        }
        for (slot, codec) in changed {
            self.run_share(slot, codec);
        }
    }

    /// A camera that was unplugged or a window that was closed ends its share.
    pub(super) fn shares_tick(&mut self) {
        let shares = self.shares.shares.iter();
        let failed: Vec<_> = shares
            .filter_map(|(slot, s)| Some((*slot, s.running.as_ref()?.take_failure()?)))
            .collect();
        for (slot, error) in failed {
            self.stop_share(slot);
            self.tell(title(slot), error.to_string(), ToastTone::Warn);
        }
    }
}

fn codec(name: &str) -> Codec {
    match name {
        "h264" => Codec::H264,
        _ => Codec::Vp8,
    }
}
