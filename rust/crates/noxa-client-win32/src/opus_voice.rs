//! Voice encoder and decoder on the verified `opus.dll` of
//! [`crate::opus_loader`]. 48 kHz `f32` samples, 20 ms frames, set up the way
//! the browser client's WebRTC stack configures libopus.

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::opus_loader::OpusLibrary;

/// Samples per channel in one 20 ms frame.
pub const FRAME_SAMPLES: usize = 960;
/// Samples per channel in the longest Opus packet (120 ms).
pub const MAX_FRAME_SAMPLES: usize = 5760;

/// Encoder options; the last four come from the channel's audio settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceEncoderConfig {
    /// Expected packet loss in percent; sets how much FEC data is added.
    pub packet_loss: u8,
    /// Bits per second.
    pub bitrate: i32,
    pub fec: bool,
    pub dtx: bool,
    pub stereo: bool,
}

/// One libopus encoder for a microphone.
pub struct VoiceEncoder {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Encoder,
    config: VoiceEncoderConfig,
    _not_sync: PhantomData<Cell<()>>,
}

impl VoiceEncoder {
    pub fn new(lib: Arc<OpusLibrary>, config: VoiceEncoderConfig) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32_impl::Encoder::new(lib, config)?,
                config,
                _not_sync: PhantomData,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (lib, config);
            Err("the Opus encoder is only supported on Windows".to_owned())
        }
    }

    pub fn config(&self) -> VoiceEncoderConfig {
        self.config
    }

    /// Encodes one 20 ms frame: 960 samples per channel, interleaved when the
    /// encoder is stereo.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, String> {
        let expected = FRAME_SAMPLES * if self.config.stereo { 2 } else { 1 };
        if pcm.len() != expected {
            return Err(format!(
                "opus: wrong frame size {} (expected {expected})",
                pcm.len()
            ));
        }
        #[cfg(target_os = "windows")]
        {
            self.inner.encode(pcm)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("the Opus encoder is only supported on Windows".to_owned())
        }
    }
}

/// One libopus decoder for a remote track. Always decodes to stereo.
pub struct VoiceDecoder {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Decoder,
    _not_sync: PhantomData<Cell<()>>,
}

impl VoiceDecoder {
    pub fn new(lib: Arc<OpusLibrary>) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32_impl::Decoder::new(lib)?,
                _not_sync: PhantomData,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = lib;
            Err("the Opus decoder is only supported on Windows".to_owned())
        }
    }

    /// Decodes a packet and appends its interleaved stereo samples to `out`.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), String> {
        if packet.is_empty() {
            return Err("opus: empty packet".to_owned());
        }
        self.run(Some(packet), MAX_FRAME_SAMPLES, false, out)
    }

    /// Rebuilds the lost frame before `next` from that packet's FEC data.
    /// libopus conceals the loss when the packet carries none.
    pub fn decode_fec(
        &mut self,
        next: &[u8],
        samples: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        if next.is_empty() {
            return Err("opus: empty packet".to_owned());
        }
        self.run(Some(next), samples, true, out)
    }

    /// Conceals a loss of `samples` samples per channel.
    pub fn conceal(&mut self, samples: usize, out: &mut Vec<f32>) -> Result<(), String> {
        self.run(None, samples, false, out)
    }

    fn run(
        &mut self,
        packet: Option<&[u8]>,
        samples: usize,
        fec: bool,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        if samples == 0 || samples > MAX_FRAME_SAMPLES || !samples.is_multiple_of(120) {
            return Err(format!("opus: invalid frame length {samples}"));
        }
        #[cfg(target_os = "windows")]
        {
            self.inner.run(packet, samples, fec, out)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (packet, fec, out);
            Err("the Opus decoder is only supported on Windows".to_owned())
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::ffi::c_void;
    use std::mem;
    use std::ptr::{self, NonNull};
    use std::sync::Arc;

    use super::{FRAME_SAMPLES, VoiceEncoderConfig};
    use crate::opus_loader::{MAX_OPUS_PACKET_BYTES, OpusLibrary};

    const RATE: i32 = 48_000;
    const OPUS_APPLICATION_VOIP: i32 = 2048;
    const OPUS_APPLICATION_AUDIO: i32 = 2049;
    const OPUS_SET_BITRATE: i32 = 4002;
    const OPUS_SET_VBR: i32 = 4006;
    const OPUS_SET_COMPLEXITY: i32 = 4010;
    const OPUS_SET_INBAND_FEC: i32 = 4012;
    const OPUS_SET_PACKET_LOSS_PERC: i32 = 4014;
    const OPUS_SET_DTX: i32 = 4016;

    type Raw = unsafe extern "system" fn() -> isize;
    type EncoderCreate = unsafe extern "C" fn(i32, i32, i32, *mut i32) -> *mut c_void;
    type EncoderCtl = unsafe extern "C" fn(*mut c_void, i32, ...) -> i32;
    type EncodeFloat = unsafe extern "C" fn(*mut c_void, *const f32, i32, *mut u8, i32) -> i32;
    type DecoderCreate = unsafe extern "C" fn(i32, i32, *mut i32) -> *mut c_void;
    type DecodeFloat = unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut f32, i32, i32) -> i32;
    type Destroy = unsafe extern "C" fn(*mut c_void);

    pub(super) struct Encoder {
        state: NonNull<c_void>,
        encode: EncodeFloat,
        destroy: Destroy,
        packet: Vec<u8>,
        _lib: Arc<OpusLibrary>,
    }

    // SAFETY: Exclusively owned libopus state without thread affinity; every
    // use needs `&mut self`.
    #[allow(unsafe_code)]
    unsafe impl Send for Encoder {}

    impl Encoder {
        #[allow(unsafe_code)]
        pub(super) fn new(
            lib: Arc<OpusLibrary>,
            config: VoiceEncoderConfig,
        ) -> Result<Self, String> {
            // SAFETY: Each export of the verified DLL has the C signature that
            // `opus.h` declares for its name; `_lib` keeps the DLL loaded.
            let (create, ctl, encode, destroy) = unsafe {
                (
                    mem::transmute::<Raw, EncoderCreate>(lib.symbol(c"opus_encoder_create")?),
                    mem::transmute::<Raw, EncoderCtl>(lib.symbol(c"opus_encoder_ctl")?),
                    mem::transmute::<Raw, EncodeFloat>(lib.symbol(c"opus_encode_float")?),
                    mem::transmute::<Raw, Destroy>(lib.symbol(c"opus_encoder_destroy")?),
                )
            };
            // WebRTC picks the speech mode for mono and the music mode for stereo.
            let (channels, application) = if config.stereo {
                (2, OPUS_APPLICATION_AUDIO)
            } else {
                (1, OPUS_APPLICATION_VOIP)
            };
            let mut code = 0;
            // SAFETY: Valid parameters and out pointer.
            let state = unsafe { create(RATE, channels, application, &mut code) };
            let state = NonNull::new(state)
                .ok_or_else(|| format!("opus_encoder_create failed (code={code})"))?;
            let encoder = Self {
                state,
                encode,
                destroy,
                packet: vec![0; MAX_OPUS_PACKET_BYTES],
                _lib: lib,
            };
            for (request, value) in [
                (OPUS_SET_BITRATE, config.bitrate.clamp(6_000, 510_000)),
                (OPUS_SET_VBR, 1),
                (OPUS_SET_COMPLEXITY, 9),
                (OPUS_SET_INBAND_FEC, i32::from(config.fec)),
                (
                    OPUS_SET_PACKET_LOSS_PERC,
                    i32::from(config.packet_loss.min(100)),
                ),
                (OPUS_SET_DTX, i32::from(config.dtx)),
            ] {
                // SAFETY: Live encoder; these requests take one `opus_int32`.
                let code = unsafe { ctl(encoder.state.as_ptr(), request, value) };
                if code != 0 {
                    return Err(format!("opus_encoder_ctl({request}) failed (code={code})"));
                }
            }
            Ok(encoder)
        }

        /// `pcm` holds one frame for the channel count (checked by the caller).
        #[allow(unsafe_code)]
        pub(super) fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, String> {
            // SAFETY: Live encoder, `FRAME_SAMPLES` samples per channel in
            // `pcm`, and `packet.len()` writable bytes.
            let written = unsafe {
                (self.encode)(
                    self.state.as_ptr(),
                    pcm.as_ptr(),
                    FRAME_SAMPLES as i32,
                    self.packet.as_mut_ptr(),
                    self.packet.len() as i32,
                )
            };
            match usize::try_from(written) {
                Ok(length) if length > 0 => Ok(self.packet[..length].to_vec()),
                _ => Err(format!("opus_encode_float failed (code={written})")),
            }
        }
    }

    impl Drop for Encoder {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Owned state, destroyed once, before the DLL is released.
            unsafe { (self.destroy)(self.state.as_ptr()) };
        }
    }

    pub(super) struct Decoder {
        state: NonNull<c_void>,
        decode: DecodeFloat,
        destroy: Destroy,
        _lib: Arc<OpusLibrary>,
    }

    // SAFETY: See `Encoder`.
    #[allow(unsafe_code)]
    unsafe impl Send for Decoder {}

    impl Decoder {
        #[allow(unsafe_code)]
        pub(super) fn new(lib: Arc<OpusLibrary>) -> Result<Self, String> {
            // SAFETY: See `Encoder::new`.
            let (create, decode, destroy) = unsafe {
                (
                    mem::transmute::<Raw, DecoderCreate>(lib.symbol(c"opus_decoder_create")?),
                    mem::transmute::<Raw, DecodeFloat>(lib.symbol(c"opus_decode_float")?),
                    mem::transmute::<Raw, Destroy>(lib.symbol(c"opus_decoder_destroy")?),
                )
            };
            let mut code = 0;
            // SAFETY: Valid parameters and out pointer.
            let state = unsafe { create(RATE, 2, &mut code) };
            let state = NonNull::new(state)
                .ok_or_else(|| format!("opus_decoder_create failed (code={code})"))?;
            Ok(Self {
                state,
                decode,
                destroy,
                _lib: lib,
            })
        }

        /// `samples` is at most `MAX_FRAME_SAMPLES` (checked by the caller).
        #[allow(unsafe_code)]
        pub(super) fn run(
            &mut self,
            packet: Option<&[u8]>,
            samples: usize,
            fec: bool,
            out: &mut Vec<f32>,
        ) -> Result<(), String> {
            let (data, length) = match packet {
                Some(packet) => (
                    packet.as_ptr(),
                    i32::try_from(packet.len()).map_err(|_| "opus: packet too large".to_owned())?,
                ),
                None => (ptr::null(), 0),
            };
            let start = out.len();
            out.resize(start + samples * 2, 0.0);
            // SAFETY: Live decoder; `data` is null or points to `length` bytes;
            // `out` has room for `samples` stereo frames from `start` on.
            let decoded = unsafe {
                (self.decode)(
                    self.state.as_ptr(),
                    data,
                    length,
                    out[start..].as_mut_ptr(),
                    samples as i32,
                    i32::from(fec),
                )
            };
            let frames = usize::try_from(decoded).unwrap_or(0);
            out.truncate(start + frames * 2);
            if frames == 0 {
                return Err(format!("opus_decode_float failed (code={decoded})"));
            }
            Ok(())
        }
    }

    impl Drop for Decoder {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Owned state, destroyed once, before the DLL is released.
            unsafe { (self.destroy)(self.state.as_ptr()) };
        }
    }
}
