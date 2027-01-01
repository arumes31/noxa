//! Frames, codec traits and the RTP clock shared by all parts of the engine.

use std::fmt;
use std::time::Instant;

use noxa_client::desktop::{CapturedFrame, EncoderInfo, split_annex_b};

/// The codecs the relay negotiates (`video-codecs.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
    Vp8,
}

impl VideoCodec {
    /// The name used in the stream publication protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Vp8 => "vp8",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "h264" => Some(Self::H264),
            "h265" => Some(Self::H265),
            "vp8" => Some(Self::Vp8),
            _ => None,
        }
    }
}

/// YCbCr conversion matrix; all video is limited range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
}

/// Largest accepted remote picture: 4096x2304 or the same area. A sender names
/// its own size, so this bounds what it makes a viewer allocate.
pub const MAX_PICTURE_PIXELS: u64 = 4096 * 2304;

/// A tightly packed NV12 picture with even dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub matrix: YuvMatrix,
    /// `width * height` luma bytes, then `width * height / 2` interleaved CbCr.
    pub data: Vec<u8>,
}

impl Nv12Frame {
    /// Checks that the dimensions are even and match the buffer.
    pub fn new(width: u32, height: u32, matrix: YuvMatrix, data: Vec<u8>) -> Option<Self> {
        let luma = (width as usize).checked_mul(height as usize)?;
        (width >= 2
            && height >= 2
            && width.is_multiple_of(2)
            && height.is_multiple_of(2)
            && data.len() == luma + luma / 2)
            .then_some(Self {
                width,
                height,
                matrix,
                data,
            })
    }

    /// The picture in the middle of a black one of at least its size.
    pub(crate) fn padded(self, (width, height): (i32, i32)) -> Self {
        let (width, height) = (width as u32, height as u32);
        if (width, height) == (self.width, self.height) {
            return self;
        }
        let (w, area) = (width as usize, width as usize * height as usize);
        let left = (((width - self.width) / 2) & !1) as usize;
        let top = ((height - self.height) / 4) as usize; // in chroma rows
        let mut data = vec![16; area];
        data.resize(area + area / 2, 128);
        let (luma, chroma) = self.planes();
        let mut put = |rows: &[u8], first: usize| {
            for (row, y) in rows.chunks_exact(self.width as usize).zip(first..) {
                data[y * w + left..][..row.len()].copy_from_slice(row);
            }
        };
        put(luma, top * 2);
        put(chroma, height as usize + top);
        Self {
            width,
            height,
            matrix: self.matrix,
            data,
        }
    }

    pub fn planes(&self) -> (&[u8], &[u8]) {
        self.data
            .split_at(self.width as usize * self.height as usize)
    }
}

/// A picture for the UI: tightly packed RGBA8, opaque.
#[derive(Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    /// Counts the pictures of one source; a new value means new pixels.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    /// Size of the video itself; larger than `width` x `height` when the
    /// receiver was told to scale down.
    pub video_width: u32,
    pub video_height: u32,
    pub rtp_timestamp: u32,
    pub rgba: Vec<u8>,
}

/// Without the pixels.
impl fmt::Debug for RgbaFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RgbaFrame({}, {}x{})", self.seq, self.width, self.height)
    }
}

/// One encoded video frame, in clear text: the media engine encrypts it before
/// it packetizes (or has decrypted it, on the way in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    /// 90 kHz.
    pub rtp_timestamp: u32,
    /// H.264/H.265: Annex-B, keyframes with their parameter sets. VP8: one raw frame.
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// When the picture was captured, for audio/video sync.
    pub captured: Instant,
    pub width: u32,
    pub height: u32,
}

impl EncodedFrame {
    /// Adapts a frame of [`noxa_client::desktop::NativeCaptureBackend::start`].
    pub fn from_captured(frame: CapturedFrame, clock: &mut RtpClock) -> Self {
        let data = if frame.keyframe {
            prepend_parameter_sets(VideoCodec::H264, frame.data, &frame.seq_header)
        } else {
            frame.data
        };
        Self {
            codec: VideoCodec::H264,
            rtp_timestamp: clock.timestamp(frame.captured),
            data,
            keyframe: frame.keyframe,
            captured: frame.captured,
            width: frame.width.max(0) as u32,
            height: frame.height.max(0) as u32,
        }
    }
}

/// Puts the encoder's parameter sets before a keyframe that carries none.
pub fn prepend_parameter_sets(codec: VideoCodec, data: Vec<u8>, header: &[u8]) -> Vec<u8> {
    if header.is_empty() || codec == VideoCodec::Vp8 {
        return data;
    }
    let has_sps = split_annex_b(&data).iter().any(|nal| match codec {
        VideoCodec::H264 => nal[0] & 0x1f == 7,
        VideoCodec::H265 => (nal[0] >> 1) & 0x3f == 33,
        VideoCodec::Vp8 => true,
    });
    if has_sps {
        return data;
    }
    let mut out = Vec::with_capacity(header.len() + data.len());
    out.extend_from_slice(header);
    out.extend_from_slice(&data);
    out
}

/// Strictly increasing 90 kHz timestamps for capture times.
#[derive(Debug, Clone)]
pub struct RtpClock {
    start: Instant,
    last: Option<u32>,
}

impl RtpClock {
    pub fn new(start: Instant) -> Self {
        Self { start, last: None }
    }

    pub fn timestamp(&mut self, at: Instant) -> u32 {
        let micros = at.saturating_duration_since(self.start).as_micros();
        let mut ts = (micros * 9 / 100) as u32; // wraps like RTP does
        if let Some(last) = self.last
            && (ts == last || ts.wrapping_sub(last) >= 1 << 31)
        {
            ts = last.wrapping_add(1);
        }
        self.last = Some(ts);
        ts
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// No codec of this kind on this machine.
    Unavailable(String),
    /// The stream cannot be decoded from here: a keyframe is needed.
    NeedKeyframe,
    Failed(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(why) => write!(f, "video codec unavailable: {why}"),
            Self::NeedKeyframe => f.write_str("video decoder needs a keyframe"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for CodecError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    /// Even.
    pub width: u32,
    /// Even.
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// What an encoder returns for one picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedUnit {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The `pts` of the picture, when the encoder reports it.
    pub pts: Option<i64>,
}

/// One open encoder. It stays on the thread that opened it.
pub trait VideoEncoder {
    fn info(&self) -> EncoderInfo;
    /// The matrix pictures must be in.
    fn matrix(&self) -> YuvMatrix;
    /// Whether [`submit`](Self::submit) may be called now.
    fn ready(&mut self) -> Result<bool, CodecError>;
    /// `pts` and `duration` count 100 ns; `pts` strictly increases.
    fn submit(
        &mut self,
        picture: &Nv12Frame,
        pts: i64,
        duration: i64,
        keyframe: bool,
    ) -> Result<(), CodecError>;
    /// The next finished unit, without blocking.
    fn poll(&mut self) -> Result<Option<EncodedUnit>, CodecError>;
    /// Applies new rates in place; `false`: the encoder must be reopened.
    fn set_rates(&mut self, bitrate: u32, fps: u32) -> bool;
    /// This encoder wrote multi-slice H.264 keyframes, which the sender cannot
    /// send. `true`: never open it again, another one may work.
    fn reject_multi_slice(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPicture {
    pub picture: Nv12Frame,
    /// The `pts` given to [`VideoDecoder::decode`] for this picture.
    pub pts: i64,
}

/// One open decoder. It stays on the thread that opened it.
pub trait VideoDecoder {
    fn info(&self) -> EncoderInfo;
    /// Decodes one frame. The picture can be `None` while the decoder starts,
    /// and it can belong to an earlier frame.
    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Option<DecodedPicture>, CodecError>;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Support {
    #[default]
    None,
    Software,
    Hardware,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecSupport {
    pub codec: VideoCodec,
    pub encode: Support,
    pub decode: Support,
}

/// Opens codecs on the calling thread.
pub trait CodecBackend: Send + Sync {
    fn encoder(&self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError>;
    fn decoder(&self, codec: VideoCodec) -> Result<Box<dyn VideoDecoder>, CodecError>;
    fn support(&self) -> Vec<CodecSupport>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rtp_clock_runs_at_90_khz_and_never_repeats_or_goes_back() {
        let start = Instant::now();
        let mut clock = RtpClock::new(start);
        assert_eq!(clock.timestamp(start), 0);
        assert_eq!(clock.timestamp(start), 1);
        assert_eq!(clock.timestamp(start + Duration::from_secs(1)), 90_000);
        assert_eq!(clock.timestamp(start + Duration::from_millis(500)), 90_001);
        // 2^32 / 90000 s is about 13.3 h: the counter wraps and goes on.
        assert_eq!(
            clock.timestamp(start + Duration::from_secs(47_000)),
            90_001 + 1,
            "a jump of more than half the range counts as going back"
        );
        assert_eq!(
            clock.timestamp(start + Duration::from_secs(20_000)),
            1_800_000_000
        );
        assert_eq!(
            clock.timestamp(start + Duration::from_secs(40_000)),
            3_600_000_000
        );
        assert_eq!(
            clock.timestamp(start + Duration::from_secs(50_000)),
            (4_500_000_000u64 - (1 << 32)) as u32
        );
    }

    #[test]
    fn keyframes_get_missing_parameter_sets_once() {
        let header = [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2];
        let idr = vec![0, 0, 0, 1, 0x65, 9];
        let full = prepend_parameter_sets(VideoCodec::H264, idr, &header);
        assert_eq!(split_annex_b(&full).len(), 3);
        assert_eq!(
            prepend_parameter_sets(VideoCodec::H264, full.clone(), &header),
            full
        );
    }
}
