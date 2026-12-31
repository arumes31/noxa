//! Media Foundation video codecs (`mf_windows.go`): H.264 and H.265 encoders,
//! hardware first, and Windows' decoders for both.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use noxa_client::desktop::{EncoderCandidate, EncoderInfo, MultiSliceTracker, rank_encoders};
use noxa_client_video::vp8::{Vp8Decoder, Vp8Encoder};
use noxa_client_video::{
    CodecBackend, CodecError, CodecSupport, DecodedPicture, EncodedUnit, EncoderConfig,
    MAX_PICTURE_PIXELS, Nv12Frame, Support, VideoCodec, VideoDecoder, VideoEncoder, YuvMatrix,
    h264_matrix, h265_size, prepend_parameter_sets, tag_h264_bt709,
};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_DECODER_PROFILE_H264_VLD_NOFGT, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, ID3D11VideoDevice,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HRESULT, Interface};

use super::gpu::video_device;
use super::mf::{self, pair};

/// Coded pictures are padded to whole blocks of at most 64 pixels.
const MAX_CODED_PIXELS: u64 = MAX_PICTURE_PIXELS + 64 * (4096 + 2304);

fn failed(what: &str) -> impl Fn(windows::core::Error) -> CodecError + '_ {
    move |e| CodecError::Failed(format!("{what}: {e}"))
}

fn subtype(codec: VideoCodec) -> Option<GUID> {
    match codec {
        VideoCodec::H264 => Some(MFVideoFormat_H264),
        VideoCodec::H265 => Some(MFVideoFormat_HEVC),
        VideoCodec::Vp8 => None,
    }
}

fn video(subtype: GUID) -> Option<MFT_REGISTER_TYPE_INFO> {
    Some(MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    })
}

/// Hardware encoders budget badly for lower rates; pictures carry their own times.
const MIN_FPS: u32 = 30;

/// Encoders that wrote keyframes of several slices, for the whole process.
fn multi_slice() -> &'static MultiSliceTracker {
    static TRACKER: OnceLock<MultiSliceTracker> = OnceLock::new();
    TRACKER.get_or_init(MultiSliceTracker::new)
}

/// H.264 and H.265 from Windows, VP8 in software.
pub(crate) struct MfCodecBackend;

impl CodecBackend for MfCodecBackend {
    fn encoder(&self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        let Some(format) = subtype(config.codec) else {
            return Ok(Box::new(Vp8Encoder::open(config)?));
        };
        mf::startup().map_err(|e| CodecError::Unavailable(e.to_string()))?;
        let (activates, candidates) = encoders(format);
        let mut last = CodecError::Unavailable(config.codec.as_str().to_owned());
        for i in rank_encoders(&candidates, |c| multi_slice().is_rejected(c)) {
            match MfEncoder::open(&activates[i], &candidates[i], config, format) {
                Ok(encoder) => return Ok(Box::new(encoder)),
                Err(e) => {
                    tracing::info!(encoder = %candidates[i], error = %e, "video encoder skipped");
                    last = e;
                }
            }
        }
        Err(last)
    }

    fn decoder(&self, codec: VideoCodec) -> Result<Box<dyn VideoDecoder>, CodecError> {
        let Some(format) = subtype(codec) else {
            return Ok(Box::new(Vp8Decoder::default()));
        };
        mf::startup().map_err(|e| CodecError::Unavailable(e.to_string()))?;
        if hardware_decodes(codec)
            && let Ok(decoder) = MfDecoder::open(codec, format, true)
        {
            return Ok(Box::new(decoder));
        }
        Ok(Box::new(MfDecoder::open(codec, format, false)?))
    }

    fn support(&self) -> Vec<CodecSupport> {
        static SUPPORT: OnceLock<Vec<CodecSupport>> = OnceLock::new();
        let probe = |codec| {
            let format = subtype(codec)?;
            // Hardware is listed first.
            let encode = match encoders(format).1.first() {
                Some(best) if best.hardware => Support::Hardware,
                Some(_) => Support::Software,
                None => Support::None,
            };
            let decode = if decoders(format).is_empty() {
                Support::None
            } else if hardware_decodes(codec) {
                Support::Hardware
            } else {
                Support::Software
            };
            Some(CodecSupport {
                codec,
                encode,
                decode,
            })
        };
        let find = || {
            let mut out = vec![CodecSupport {
                codec: VideoCodec::Vp8,
                encode: Support::Software,
                decode: Support::Software,
            }];
            if mf::startup().is_ok() {
                out.extend(
                    [VideoCodec::H264, VideoCodec::H265]
                        .into_iter()
                        .filter_map(probe),
                );
            }
            out
        };
        SUPPORT.get_or_init(find).clone()
    }
}

fn encoders(format: GUID) -> (Vec<IMFActivate>, Vec<EncoderCandidate>) {
    let mut activates = Vec::new();
    let mut candidates = Vec::new();
    for (flags, hardware) in [
        (MFT_ENUM_FLAG_HARDWARE, true),
        (MFT_ENUM_FLAG_SYNCMFT, false),
    ] {
        let flags = MFT_ENUM_FLAG(flags.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let (input, output) = (video(MFVideoFormat_NV12), video(format));
        for activate in mf::transforms(MFT_CATEGORY_VIDEO_ENCODER, flags, input, output) {
            let name = mf::string(&activate, &MFT_FRIENDLY_NAME_Attribute);
            let vendor_id = mf::string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
            candidates.push(EncoderCandidate {
                vendor: vendor(&vendor_id, &name).to_owned(),
                name,
                vendor_id,
                hardware,
                async_mft: hardware,
                luid: 0,
                on_adapter: false,
            });
            activates.push(activate);
        }
    }
    (activates, candidates)
}

fn vendor(id: &str, name: &str) -> &'static str {
    let text = format!("{id} {name}").to_lowercase();
    let known = [
        ("ven_10de", "nvidia", "nvidia"),
        ("ven_1002", "amd", "amd"),
        ("ven_8086", "intel", "intel"),
    ];
    known
        .iter()
        .find(|(id, name, _)| text.contains(id) || text.contains(name))
        .map_or("", |known| known.2)
}

fn decoders(format: GUID) -> Vec<IMFActivate> {
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    mf::transforms(MFT_CATEGORY_VIDEO_DECODER, flags, video(format), None)
}

/// Whether the graphics card decodes `codec`.
#[allow(unsafe_code)]
fn hardware_decodes(codec: VideoCodec) -> bool {
    static PROFILES: OnceLock<Vec<GUID>> = OnceLock::new();
    let profiles = PROFILES.get_or_init(|| {
        let Some(device) = video_device().and_then(|d| d.cast::<ID3D11VideoDevice>().ok()) else {
            return Vec::new();
        };
        // SAFETY: plain queries of a live device.
        unsafe {
            (0..device.GetVideoDecoderProfileCount())
                .filter_map(|i| device.GetVideoDecoderProfile(i).ok())
                .collect()
        }
    });
    profiles.contains(&match codec {
        VideoCodec::H264 => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        VideoCodec::H265 => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
        VideoCodec::Vp8 => return false,
    })
}

/// One encoder, fed with pictures in system memory. Hardware encoders are
/// asynchronous: they announce by events when they take input and have output.
struct MfEncoder {
    transform: IMFTransform,
    activate: IMFActivate,
    codec_api: Option<ICodecAPI>,
    events: Option<IMFMediaEventGenerator>,
    candidate: EncoderCandidate,
    codec: VideoCodec,
    wants_input: usize,
    has_output: usize,
    /// A synchronous encoder was given a picture since it was last found empty.
    fed: bool,
    header: Vec<u8>,
}

impl MfEncoder {
    #[allow(unsafe_code)]
    fn open(
        activate: &IMFActivate,
        candidate: &EncoderCandidate,
        config: &EncoderConfig,
        format: GUID,
    ) -> Result<Self, CodecError> {
        // SAFETY: standard Media Foundation set-up; all objects are alive.
        unsafe {
            let transform: IMFTransform =
                activate.ActivateObject().map_err(failed("open encoder"))?;
            let mut encoder = Self {
                codec_api: transform.cast().ok(),
                transform,
                activate: activate.clone(),
                events: None,
                candidate: candidate.clone(),
                codec: config.codec,
                wants_input: 0,
                has_output: 0,
                fed: false,
                header: Vec::new(),
            };
            let transform = &encoder.transform;
            if let Ok(attributes) = transform.GetAttributes() {
                if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    let _ = attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                    encoder.events = transform.cast().ok();
                }
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            // Before the media types: some encoders read these when a type is set.
            let refused = [
                ("CBR", CODECAPI_AVEncCommonRateControlMode, 0u32.into()),
                (
                    "bitrate",
                    CODECAPI_AVEncCommonMeanBitRate,
                    config.bitrate.into(),
                ),
                ("low latency", CODECAPI_AVLowLatencyMode, true.into()),
                (
                    "B frames",
                    CODECAPI_AVEncMPVDefaultBPictureCount,
                    0u32.into(),
                ),
                // Keyframes come on demand.
                (
                    "GOP",
                    CODECAPI_AVEncMPVGOPSize,
                    (config.fps.max(MIN_FPS) * 300).into(),
                ),
            ]
            .into_iter()
            .filter(|(_, key, value)| encoder.set(key, value).is_err())
            .map(|(name, ..)| name)
            .collect::<Vec<_>>();
            if !refused.is_empty() {
                tracing::debug!(encoder = %candidate, ?refused, "video encoder options refused");
            }
            if config.codec == VideoCodec::H264 {
                // All macroblock rows in one slice: the sender rejects pictures
                // of several slices.
                encoder
                    .set(&CODECAPI_AVEncSliceControlMode, &2u32.into())
                    .map_err(failed("slice mode"))?;
                encoder
                    .set(
                        &CODECAPI_AVEncSliceControlSize,
                        &config.height.div_ceil(16).into(),
                    )
                    .map_err(failed("slice size"))?;
            }
            let output = encoder_type(config, format).map_err(failed("encoder type"))?;
            let profile = match config.codec {
                VideoCodec::H265 => eAVEncH265VProfile_Main_420_8.0,
                _ => eAVEncH264VProfile_Base.0,
            };
            output
                .SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)
                .and_then(|()| output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32))
                .and_then(|()| transform.SetOutputType(0, &output, 0))
                .map_err(failed("encoder output type"))?;
            let input = encoder_type(config, MFVideoFormat_NV12).map_err(failed("encoder type"))?;
            transform
                .SetInputType(0, &input, 0)
                .map_err(failed("encoder input type"))?;
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(encoder)
        }
    }

    #[allow(unsafe_code)]
    fn set(&self, key: &GUID, value: &VARIANT) -> windows::core::Result<()> {
        let api = self.codec_api.as_ref().ok_or(E_NOTIMPL)?;
        // SAFETY: both references are valid during the call.
        unsafe { api.SetValue(key, value) }
    }

    /// Counts what an asynchronous encoder asked for and finished.
    #[allow(unsafe_code)]
    fn read_events(&mut self) -> Result<(), CodecError> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        loop {
            // SAFETY: a non-blocking read of a live event queue.
            let (kind, status) = unsafe {
                match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(failed("encoder event")(e)),
                    Ok(event) => (event.GetType(), event.GetStatus()),
                }
            };
            status
                .and_then(HRESULT::ok)
                .map_err(failed("video encoder"))?;
            match kind.map(|kind| MF_EVENT_TYPE(kind as i32)) {
                Ok(kind) if kind == METransformNeedInput => self.wants_input += 1,
                Ok(kind) if kind == METransformHaveOutput => self.has_output += 1,
                _ => {}
            }
        }
    }

    #[allow(unsafe_code)]
    fn read_header(&mut self) {
        // SAFETY: plain attribute read.
        if let Ok(output) = unsafe { self.transform.GetOutputCurrentType(0) } {
            self.header = mf::blob(&output, &MF_MT_MPEG_SEQUENCE_HEADER);
        }
    }
}

#[allow(unsafe_code)]
fn encoder_type(config: &EncoderConfig, format: GUID) -> windows::core::Result<IMFMediaType> {
    let media = mf::media_type()?;
    // SAFETY: plain attribute writes.
    unsafe {
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, &format)?;
        media.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.width, config.height))?;
        media.SetUINT64(&MF_MT_FRAME_RATE, pair(config.fps.max(MIN_FPS), 1))?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(media)
}

enum Output {
    None,
    Changed,
    Sample(IMFSample),
}

/// Takes one output sample from a transform.
#[allow(unsafe_code)]
fn process_output(transform: &IMFTransform) -> windows::core::Result<Output> {
    // SAFETY: the buffer struct is valid during the call, and both of its
    // references are released exactly once by `into_inner`.
    unsafe {
        let info = transform.GetOutputStreamInfo(0)?;
        let provides =
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
        let sample = if info.dwFlags & provides as u32 == 0 {
            Some(mf::empty_sample(info.cbSize.max(4 << 20))?)
        } else {
            None
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let mut status = 0;
        let result = transform.ProcessOutput(0, &mut buffers, &mut status);
        let [buffer] = buffers;
        drop(ManuallyDrop::into_inner(buffer.pEvents));
        let sample = ManuallyDrop::into_inner(buffer.pSample);
        match result {
            Ok(()) => Ok(sample.map_or(Output::None, Output::Sample)),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::Changed),
            Err(e) => Err(e),
        }
    }
}

impl VideoEncoder for MfEncoder {
    fn info(&self) -> EncoderInfo {
        EncoderInfo {
            name: self.candidate.name.clone(),
            vendor: self.candidate.vendor.clone(),
            hardware: self.candidate.hardware,
        }
    }

    fn matrix(&self) -> YuvMatrix {
        YuvMatrix::Bt709
    }

    fn ready(&mut self) -> Result<bool, CodecError> {
        self.read_events()?;
        Ok(self.events.is_none() || self.wants_input > 0)
    }

    #[allow(unsafe_code)]
    fn submit(
        &mut self,
        picture: &Nv12Frame,
        pts: i64,
        duration: i64,
        keyframe: bool,
    ) -> Result<(), CodecError> {
        if keyframe && let Err(e) = self.set(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into()) {
            tracing::debug!(error = %e, "video encoder refused a keyframe");
        }
        let sample = mf::sample(&picture.data, pts, duration).map_err(failed("video sample"))?;
        // SAFETY: the transform keeps its own reference to the sample.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(failed("encode"))?;
        self.wants_input = self.wants_input.saturating_sub(1);
        self.fed = true;
        Ok(())
    }

    #[allow(unsafe_code)]
    fn poll(&mut self) -> Result<Option<EncodedUnit>, CodecError> {
        self.read_events()?;
        if self.events.is_some() {
            if self.has_output == 0 {
                return Ok(None);
            }
            self.has_output -= 1;
        } else if !self.fed {
            return Ok(None); // asking needs a buffer of several MB each time
        }
        loop {
            let sample = match process_output(&self.transform).map_err(failed("encoder output"))? {
                Output::None => {
                    self.fed = false;
                    return Ok(None);
                }
                Output::Changed => {
                    // SAFETY: standard renegotiation of a live transform.
                    unsafe {
                        self.transform
                            .GetOutputAvailableType(0, 0)
                            .and_then(|new| self.transform.SetOutputType(0, &new, 0))
                    }
                    .map_err(failed("encoder output type"))?;
                    self.header.clear(); // the new type brings its own
                    if self.events.is_some() {
                        return Ok(None); // the output is announced again
                    }
                    continue;
                }
                Output::Sample(sample) => sample,
            };
            let data = mf::with_bytes(&sample, <[u8]>::to_vec).map_err(failed("encoder output"))?;
            // SAFETY: plain reads of a live sample.
            let (keyframe, pts) = unsafe {
                (
                    sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
                    sample.GetSampleTime().ok(),
                )
            };
            // Some encoders know their parameter sets only after the first output.
            if self.header.is_empty() {
                self.read_header();
            }
            let data = match (keyframe, self.codec) {
                (false, _) => data,
                (true, VideoCodec::H264) => {
                    tag_h264_bt709(prepend_parameter_sets(self.codec, data, &self.header))
                }
                (true, _) => prepend_parameter_sets(self.codec, data, &self.header),
            };
            return Ok(Some(EncodedUnit {
                data,
                keyframe,
                pts,
            }));
        }
    }

    /// Quick Sync doubled its output when told a new rate: reopen instead.
    fn set_rates(&mut self, _bitrate: u32, _fps: u32) -> bool {
        false
    }

    fn reject_multi_slice(&self) -> bool {
        multi_slice().reject(&self.candidate)
    }
}

impl Drop for MfEncoder {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: ends a live transform; hardware sessions are freed at once.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            if self.events.is_some()
                && let Ok(shutdown) = self.transform.cast::<IMFShutdown>()
            {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// How the decoder lays out its NV12 output, and which part is the picture.
#[derive(Clone, Copy)]
struct Layout {
    stride: usize,
    rows: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    matrix: YuvMatrix,
}

struct MfDecoder {
    codec: VideoCodec,
    /// The matrix the stream names; Windows does not always pass it on.
    matrix: Option<YuvMatrix>,
    transform: IMFTransform,
    activate: IMFActivate,
    name: String,
    hardware: bool,
    layout: Option<Layout>,
}

impl MfDecoder {
    #[allow(unsafe_code)]
    fn open(codec: VideoCodec, format: GUID, hardware: bool) -> Result<Self, CodecError> {
        let activate = decoders(format)
            .into_iter()
            .next()
            .ok_or_else(|| CodecError::Unavailable(codec.as_str().to_owned()))?;
        let e = failed("open decoder");
        // SAFETY: standard Media Foundation set-up; all objects are alive, and
        // the transform keeps its own reference to the device manager.
        let transform = unsafe {
            let transform: IMFTransform = activate.ActivateObject().map_err(&e)?;
            if let Ok(attributes) = transform.GetAttributes() {
                let _ = attributes.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            }
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &true.into());
            }
            if hardware {
                let device = video_device()
                    .ok_or_else(|| CodecError::Unavailable("no video device".to_owned()))?;
                let (manager, token) = mf::device_manager().map_err(&e)?;
                manager.ResetDevice(&device, token).map_err(&e)?;
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                    .map_err(&e)?;
            }
            let input = mf::media_type().map_err(&e)?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| input.SetGUID(&MF_MT_SUBTYPE, &format))
                // A first guess; the stream itself says how large it is.
                .and_then(|()| input.SetUINT64(&MF_MT_FRAME_SIZE, pair(1280, 720)))
                .and_then(|()| {
                    let mixed = MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32;
                    input.SetUINT32(&MF_MT_INTERLACE_MODE, mixed)
                })
                .and_then(|()| transform.SetInputType(0, &input, 0))
                .map_err(failed("decoder input type"))?;
            transform
        };
        let mut decoder = Self {
            codec,
            matrix: None,
            transform,
            name: mf::string(&activate, &MFT_FRIENDLY_NAME_Attribute),
            activate,
            hardware,
            layout: None,
        };
        decoder.negotiate()?;
        // SAFETY: starts a live transform.
        unsafe {
            let transform = &decoder.transform;
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        tracing::debug!(codec = codec.as_str(), name = %decoder.name, hardware, "video decoder");
        Ok(decoder)
    }

    /// Selects NV12 output and reads its layout.
    #[allow(unsafe_code)]
    fn negotiate(&mut self) -> Result<(), CodecError> {
        let e = failed("decoder output type");
        for i in 0.. {
            // SAFETY: plain queries of a live transform; the list ends with an error.
            let media = unsafe { self.transform.GetOutputAvailableType(0, i) }.map_err(&e)?;
            // SAFETY: as above.
            if unsafe { media.GetGUID(&MF_MT_SUBTYPE) } == Ok(MFVideoFormat_NV12) {
                // SAFETY: as above.
                unsafe { self.transform.SetOutputType(0, &media, 0) }.map_err(&e)?;
                self.layout = layout(&media, self.codec);
                return Ok(());
            }
        }
        Err(CodecError::Unavailable("no NV12 output".to_owned()))
    }
}

/// `None` for sizes that cannot be shown. Without a named matrix, H.264 comes
/// from a browser, which uses BT.601, and H.265 from an encoder like ours.
#[allow(unsafe_code)]
fn layout(media: &IMFMediaType, codec: VideoCodec) -> Option<Layout> {
    let (w, rows) = mf::frame_size(media);
    if w == 0 || rows == 0 || u64::from(w) * u64::from(rows) > MAX_CODED_PIXELS {
        return None;
    }
    // SAFETY: plain attribute reads.
    let (stride, matrix) = unsafe {
        (
            media.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(w),
            media.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0),
        )
    };
    let matrix = if matrix == MFVideoTransferMatrix_BT709.0 as u32
        || matrix == 0 && codec == VideoCodec::H265
    {
        YuvMatrix::Bt709
    } else {
        YuvMatrix::Bt601
    };
    let mut out = Layout {
        stride: usize::try_from(stride as i32).ok()?,
        rows: rows as usize,
        x: 0,
        y: 0,
        w: w as usize,
        h: rows as usize,
        matrix,
    };
    // MFVideoArea: two fixed-point offsets (fraction, integer), then the size.
    let area = mf::blob(media, &MF_MT_MINIMUM_DISPLAY_APERTURE);
    if let Ok(area) = <[u8; 16]>::try_from(area) {
        let short = |i: usize| usize::from(u16::from_le_bytes([area[i], area[i + 1]]));
        let long = |i: usize| short(i) | short(i + 2) << 16;
        (out.x, out.y) = (short(2) & !1, short(6) & !1);
        (out.w, out.h) = (long(8), long(12));
    }
    // Colour is stored for pairs of pixels.
    (out.w, out.h) = (out.w & !1, out.h & !1);
    let fits = out.x + out.w <= w as usize && out.y + out.h <= out.rows;
    (fits && out.w > 0 && out.h > 0 && out.stride >= w as usize).then_some(out)
}

impl Layout {
    fn picture(&self, bytes: &[u8]) -> Option<Nv12Frame> {
        let mut data = Vec::with_capacity(self.w * self.h * 3 / 2);
        let chroma = self.rows + self.y / 2;
        for row in (self.y..self.y + self.h).chain(chroma..chroma + self.h / 2) {
            let start = row * self.stride + self.x;
            data.extend_from_slice(bytes.get(start..start + self.w)?);
        }
        Nv12Frame::new(self.w as u32, self.h as u32, self.matrix, data)
    }
}

impl VideoDecoder for MfDecoder {
    fn info(&self) -> EncoderInfo {
        EncoderInfo {
            name: self.name.clone(),
            vendor: String::new(),
            hardware: self.hardware,
        }
    }

    #[allow(unsafe_code)]
    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Option<DecodedPicture>, CodecError> {
        if self.codec == VideoCodec::H264 {
            self.matrix = h264_matrix(data).or(self.matrix);
        }
        if self.codec == VideoCodec::H265
            && let Some((w, h)) = h265_size(data)?
            && u64::from(w) * u64::from(h) > MAX_CODED_PIXELS
        {
            return Err(CodecError::Failed("video picture is too large".to_owned()));
        }
        // The decoder shows a picture only when the next one begins, which this
        // access unit delimiter announces.
        let extended;
        let data = if self.codec == VideoCodec::H265 {
            extended = [data, &[0, 0, 0, 1, 0x46, 0x01, 0x50]].concat();
            &extended
        } else {
            data
        };
        let sample = mf::sample(data, pts, 0).map_err(failed("video sample"))?;
        // SAFETY: the transform keeps its own reference to the sample. It never
        // refuses input here, because every call drains the output.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(failed("decode"))?;
        let mut newest = None;
        loop {
            match process_output(&self.transform).map_err(failed("decoder output"))? {
                Output::None => break,
                Output::Changed => self.negotiate()?,
                Output::Sample(sample) => newest = Some(sample),
            }
        }
        let Some(sample) = newest else {
            return Ok(None);
        };
        let mut layout = self
            .layout
            .ok_or_else(|| CodecError::Failed("unsupported video size".to_owned()))?;
        layout.matrix = self.matrix.unwrap_or(layout.matrix);
        let picture = mf::with_bytes(&sample, |bytes| layout.picture(bytes))
            .map_err(failed("decoded picture"))?
            .ok_or_else(|| CodecError::Failed("decoded picture is too short".to_owned()))?;
        // SAFETY: plain read of a live sample.
        let time = unsafe { sample.GetSampleTime() }.unwrap_or(pts);
        // A frame with two pictures: the second one gets an invented, later time.
        let pts = time.min(pts);
        Ok(Some(DecodedPicture { picture, pts }))
    }
}

impl Drop for MfDecoder {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: ends a live transform.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
