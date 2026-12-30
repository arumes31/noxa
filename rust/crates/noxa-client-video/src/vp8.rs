//! Software VP8: the codec every relay peer accepts, so the fallback for
//! cameras and what browsers without an H.264 encoder send.

use noxa_client::desktop::EncoderInfo;
use vp8_decoder::{DecodeError, Decoder};
use vp8_encoder::{Encoder, EncoderConfig as Vp8Config, Picture};

use crate::types::{
    CodecBackend, CodecError, CodecSupport, DecodedPicture, EncodedUnit, EncoderConfig, Nv12Frame,
    Support, VideoCodec, VideoDecoder, VideoEncoder, YuvMatrix,
};

/// Largest accepted remote picture: 4096x2304 or the same area.
const MAX_PIXELS: u64 = 4096 * 2304;

/// VP8 only, for platforms without other codecs.
pub struct Vp8Backend;

impl CodecBackend for Vp8Backend {
    fn encoder(&self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        match config.codec {
            VideoCodec::Vp8 => Ok(Box::new(Vp8Encoder::open(config)?)),
            other => Err(CodecError::Unavailable(other.as_str().to_owned())),
        }
    }

    fn decoder(&self, codec: VideoCodec) -> Result<Box<dyn VideoDecoder>, CodecError> {
        match codec {
            VideoCodec::Vp8 => Ok(Box::new(Vp8Decoder::default())),
            other => Err(CodecError::Unavailable(other.as_str().to_owned())),
        }
    }

    fn support(&self) -> Vec<CodecSupport> {
        vec![CodecSupport {
            codec: VideoCodec::Vp8,
            encode: Support::Software,
            decode: Support::Software,
        }]
    }
}

pub struct Vp8Encoder {
    encoder: Encoder,
    i420: Vec<u8>,
    done: Option<EncodedUnit>,
}

impl Vp8Encoder {
    pub fn open(config: &EncoderConfig) -> Result<Self, CodecError> {
        let encoder = Encoder::new(Vp8Config::new(
            config.width,
            config.height,
            config.fps,
            config.bitrate,
        ))
        .map_err(|e| CodecError::Failed(e.to_string()))?;
        Ok(Self {
            encoder,
            i420: Vec::new(),
            done: None,
        })
    }
}

fn info() -> EncoderInfo {
    EncoderInfo {
        name: "vp8".to_owned(),
        vendor: String::new(),
        hardware: false,
    }
}

impl VideoEncoder for Vp8Encoder {
    fn info(&self) -> EncoderInfo {
        info()
    }

    /// RFC 6386 defines BT.601 only.
    fn matrix(&self) -> YuvMatrix {
        YuvMatrix::Bt601
    }

    fn ready(&mut self) -> Result<bool, CodecError> {
        Ok(self.done.is_none())
    }

    fn submit(
        &mut self,
        picture: &Nv12Frame,
        pts: i64,
        _duration: i64,
        keyframe: bool,
    ) -> Result<(), CodecError> {
        let (luma, chroma) = picture.planes();
        self.i420.clear();
        self.i420.extend_from_slice(luma);
        let pairs = chroma.as_chunks::<2>().0;
        self.i420.extend(pairs.iter().map(|uv| uv[0]));
        self.i420.extend(pairs.iter().map(|uv| uv[1]));
        let fail = |e: vp8_encoder::EncodeError| CodecError::Failed(e.to_string());
        let view = Picture::from_i420(&self.i420, picture.width, picture.height)
            .ok_or(vp8_encoder::EncodeError::InvalidPicture)
            .map_err(fail)?;
        if keyframe {
            // Also survives a picture that rate control skips.
            self.encoder.request_keyframe();
        }
        self.done = self
            .encoder
            .encode(&view, false)
            .map_err(fail)?
            .map(|frame| EncodedUnit {
                data: frame.data,
                keyframe: frame.keyframe,
                pts: Some(pts),
            });
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<EncodedUnit>, CodecError> {
        Ok(self.done.take())
    }

    fn set_rates(&mut self, bitrate: u32, fps: u32) -> bool {
        self.encoder.set_rates(bitrate, fps);
        true
    }
}

pub struct Vp8Decoder(Decoder);

impl Default for Vp8Decoder {
    fn default() -> Self {
        let mut decoder = Decoder::new();
        decoder.set_max_pixels(MAX_PIXELS);
        Self(decoder)
    }
}

impl VideoDecoder for Vp8Decoder {
    fn info(&self) -> EncoderInfo {
        info()
    }

    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Option<DecodedPicture>, CodecError> {
        let picture = match self.0.decode(data) {
            Ok(Some(picture)) => picture,
            Ok(None) => return Ok(None),
            Err(DecodeError::NeedKeyframe) => return Err(CodecError::NeedKeyframe),
            Err(e) => return Err(CodecError::Failed(e.to_string())),
        };
        // NV12 here has even sizes: an odd last row or column is left out.
        let (w, h) = (picture.width & !1, picture.height & !1);
        let (wide, high) = (w as usize, h as usize);
        let mut out = Vec::with_capacity(wide * high * 3 / 2);
        for y in 0..high {
            out.extend_from_slice(&picture.y[y * picture.y_stride..][..wide]);
        }
        for y in 0..high / 2 {
            let u = &picture.u[y * picture.uv_stride..][..wide / 2];
            let v = &picture.v[y * picture.uv_stride..][..wide / 2];
            out.extend(u.iter().zip(v).flat_map(|(&u, &v)| [u, v]));
        }
        Ok(Nv12Frame::new(w, h, YuvMatrix::Bt601, out)
            .map(|picture| DecodedPicture { picture, pts }))
    }
}
