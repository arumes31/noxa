//! WebRTC transport, media keys and frame encryption of the native client.
//!
//! The crate takes encoded frames and gives back decrypted encoded frames;
//! capture, codecs, jitter buffering and playback live elsewhere. Every frame
//! is encrypted end to end: without a key, with a bad tag or from an unbound
//! publication it is dropped, there is no clear mode.

pub mod call;
pub mod crypto;
mod gcc;
pub mod keys;
pub mod link;
mod peer;
pub mod quality;
mod recovery;
mod session;
pub mod stats;
mod turn;
mod video;
pub mod voice;

use std::time::Instant;

pub use crypto::Slot;
pub use noxa_framecrypt::Codec;
pub use session::{LinkState, MediaLink, MediaReason};
pub use stats::{TrackStats, TransportStats};

/// Loudness of an audio frame, sent along for the server's speech detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioLevel {
    /// -dBov: 0 is the loudest, 127 is silence.
    pub level: u8,
    pub voice: bool,
}

/// One encoded frame to send. H.264 is Annex B with 4-byte start codes.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: Codec,
    /// 48 kHz for audio, 90 kHz for video.
    pub rtp_timestamp: u32,
    pub data: bytes::Bytes,
    pub keyframe: bool,
    /// Only for audio.
    pub audio_level: Option<AudioLevel>,
}

/// One decrypted encoded frame.
#[derive(Debug, Clone)]
pub struct ReceivedFrame {
    /// The publisher's client ID.
    pub client: String,
    pub slot: Slot,
    pub codec: Codec,
    /// RTP sequence number; of the last packet for a video frame.
    pub sequence: u16,
    pub rtp_timestamp: u32,
    pub data: Vec<u8>,
    /// Video starts with a keyframe and continues with one after a loss.
    pub keyframe: bool,
    pub received: Instant,
}

/// Why a frame was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDrop {
    NotConnected,
    NotPublished,
    /// Keys are not exchanged yet.
    NoKey,
    /// The far side does not take this codec.
    Codec,
}
