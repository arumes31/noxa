//! Video engine of the native client, in safe Rust.
//!
//! - [`pipeline`]: picture source to encoder to [`EncodedFrame`]s, for screens,
//!   Studio programs and cameras (`client/internal/nativecapture/pipeline_windows.go`).
//! - [`camera`]: camera settings, background effects and publishing
//!   (`client/frontend/src/camera-capture.js`).
//! - [`receive`]: one decoder per remote stream, newest picture only.
//! - [`quality`]: share presets, bitrates and codec choice.
//! - [`vp8`]: the software VP8 codec every peer must be able to use.
//!
//! Platform parts (Windows capture, Media Foundation codecs) live in
//! `noxa-client-win32` behind [`CodecBackend`], [`camera::CameraBackend`] and
//! [`pipeline::PictureSource`]. This crate knows no network and no keys: it
//! hands out clear encoded frames and takes decrypted ones.

pub mod camera;
pub mod convert;
pub mod effects;
pub mod pipeline;
pub mod quality;
pub mod receive;
mod segment;
mod sps;
pub mod thread;
mod types;
pub mod vp8;

pub use camera::{
    CameraBackend, CameraEffect, CameraFeed, CameraFormat, CameraPicture, CameraSettings,
    NoCameraBackend, start_camera,
};
pub use pipeline::{EncodeSession, PictureSource, PipelineConfig};
pub use receive::{ReceiverStats, VideoReceiver};
pub use sps::{h264_matrix, h265_size, tag_h264_bt709};
pub use types::{
    CodecBackend, CodecError, CodecSupport, DecodedPicture, EncodedFrame, EncodedUnit,
    EncoderConfig, MAX_PICTURE_PIXELS, Nv12Frame, RgbaFrame, RtpClock, Support, VideoCodec,
    VideoDecoder, VideoEncoder, YuvMatrix, prepend_parameter_sets,
};
