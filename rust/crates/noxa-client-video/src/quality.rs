//! Share presets, bitrates and codec choice (`screen-share-quality.js`,
//! `video-publication.js`, `video-codecs.js`, `video-hevc.js`).

use noxa_client::desktop::native_bitrate_cap;
use noxa_netproto::MediaLimits;

use crate::types::{CodecSupport, Support, VideoCodec};

/// Bitrate ceilings a user can choose; 0 is automatic.
pub const SHARE_BITRATES: [i64; 5] = [0, 2_000_000, 4_000_000, 6_000_000, 8_000_000];
pub const DEFAULT_SHARE_PRESET: SharePreset = SharePreset::Hd;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SharePreset {
    Balanced,
    Text,
    Motion,
    #[default]
    Hd,
    HdMotion,
    Qhd,
    Uhd,
    Original,
    Custom {
        width: i32,
        height: i32,
        fps: i32,
    },
}

impl SharePreset {
    /// `(width, height, fps)`; the source's own size is `(0, 0, fps)`.
    fn profile(self) -> (i32, i32, i32) {
        match self {
            Self::Balanced => (1280, 720, 30),
            Self::Text => (1920, 1080, 15),
            Self::Motion => (1280, 720, 60),
            Self::Hd => (1920, 1080, 30),
            Self::HdMotion => (1920, 1080, 60),
            Self::Qhd => (2560, 1440, 30),
            Self::Uhd => (3840, 2160, 30),
            Self::Original => (0, 0, 30),
            Self::Custom { width, height, fps } => (width, height, fps),
        }
    }
}

/// What a share asks of the capture pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareTarget {
    pub max_width: i32,
    pub max_height: i32,
    pub fps: i32,
    pub bitrate: i64,
}

/// The capture settings of a share. `None`: a custom value or the ceiling is
/// out of range. Shares are at most 1080p, like in the original client. Use
/// default `limits` for a private call: it has no server limits.
pub fn share_target(preset: SharePreset, ceiling: i64, limits: MediaLimits) -> Option<ShareTarget> {
    if !SHARE_BITRATES.contains(&ceiling) {
        return None;
    }
    let (width, height, fps) = preset.profile();
    if matches!(preset, SharePreset::Custom { .. })
        && !((160..=8192).contains(&width)
            && (160..=8192).contains(&height)
            && [15, 30, 60].contains(&fps))
    {
        return None;
    }
    let bound = |value: i64, limit: i64| if limit > 0 { value.min(limit) } else { value };
    let at_most = |value: i32, max: i32| if value == 0 { max } else { value.min(max) };
    let (width, height) = (at_most(width, 1920), at_most(height, 1080));
    let pixels = i64::from(width) * i64::from(height) * i64::from(fps);
    let bitrate = if ceiling > 0 {
        ceiling
    } else {
        8_000_000.min((pixels * 7 + 50) / 100)
    };
    Some(ShareTarget {
        max_width: bound(width.into(), limits.video_max_width) as i32,
        max_height: bound(height.into(), limits.video_max_height) as i32,
        fps,
        bitrate: native_bitrate_cap(bitrate, limits),
    })
}

/// The camera's bitrate: what a browser sends for its size, inside the
/// publisher's budget, which `sources` live videos share.
pub fn camera_bitrate(width: i32, height: i32, limits: MediaLimits, sources: i64) -> i64 {
    // libwebrtc's single-stream ceilings by picture size.
    let wanted = match i64::from(width) * i64::from(height) {
        ..=76_800 => 600_000,
        76_801..=307_200 => 1_700_000,
        307_201..=518_400 => 2_000_000,
        _ => 2_500_000,
    };
    if limits.video_max_bitrate > 0 {
        wanted.min(limits.video_max_bitrate * 85 / 100 / sources.max(1))
    } else {
        wanted
    }
}

/// Codecs to offer for a camera, best first. A codec is offered before VP8 only
/// when hardware encodes it; H.265 also needs the server's consent (`hevc`).
pub fn publication_codecs(support: &[CodecSupport], hevc: bool) -> Vec<VideoCodec> {
    let hardware = |codec| {
        support
            .iter()
            .any(|s| s.codec == codec && s.encode == Support::Hardware)
    };
    let mut out = Vec::new();
    if hevc && hardware(VideoCodec::H265) {
        out.push(VideoCodec::H265);
    }
    if hardware(VideoCodec::H264) {
        out.push(VideoCodec::H264);
    }
    out.push(VideoCodec::Vp8);
    out
}

/// Codecs to offer for a screen, best first: as in the original client H.264 is
/// also encoded without hardware.
pub fn screen_codecs(support: &[CodecSupport]) -> Vec<VideoCodec> {
    let h264 = |s: &CodecSupport| s.codec == VideoCodec::H264 && s.encode > Support::None;
    let mut out = Vec::new();
    if support.iter().any(h264) {
        out.push(VideoCodec::H264);
    }
    out.push(VideoCodec::Vp8);
    out
}

/// Codecs this client can watch, best first; H.265 only with hardware.
pub fn receiver_codecs(support: &[CodecSupport], hevc: bool) -> Vec<VideoCodec> {
    let decodes = |codec, least| {
        support
            .iter()
            .any(|s| s.codec == codec && s.decode >= least)
    };
    let mut out = Vec::new();
    if hevc && decodes(VideoCodec::H265, Support::Hardware) {
        out.push(VideoCodec::H265);
    }
    if decodes(VideoCodec::H264, Support::Software) {
        out.push(VideoCodec::H264);
    }
    out.push(VideoCodec::Vp8);
    out
}

/// The H.265 Main tier `level-id` a stream of this size and rate needs.
pub fn hevc_level_id(width: u32, height: u32, fps: u32) -> Option<u8> {
    // Level, largest luma picture, luma samples per second (H.265 table A.8).
    const LEVELS: [(u8, u64, u64); 8] = [
        (90, 552_960, 16_588_800),
        (93, 983_040, 33_177_600),
        (120, 2_228_224, 66_846_720),
        (123, 2_228_224, 133_693_440),
        (150, 8_912_896, 267_386_880),
        (153, 8_912_896, 534_773_760),
        (156, 8_912_896, 1_069_547_520),
        (180, 35_651_584, 1_069_547_520),
    ];
    let picture = u64::from(width) * u64::from(height);
    let level = LEVELS
        .iter()
        .find(|(_, size, rate)| picture <= *size && picture * u64::from(fps) <= *rate)?;
    Some(level.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_follow_the_presets_and_the_limits() {
        let none = MediaLimits::default();
        let target = |preset, ceiling| share_target(preset, ceiling, none).unwrap();
        let of = |w, h, fps, bitrate| ShareTarget {
            max_width: w,
            max_height: h,
            fps,
            bitrate,
        };
        assert_eq!(target(SharePreset::Hd, 0), of(1920, 1080, 30, 4_354_560));
        assert_eq!(target(SharePreset::HdMotion, 0).bitrate, 8_000_000);
        assert_eq!(target(SharePreset::Text, 0), of(1920, 1080, 15, 2_177_280));
        assert_eq!(target(SharePreset::Balanced, 2_000_000).bitrate, 2_000_000);
        // Larger presets and the source's own size are bounded to 1080p.
        assert_eq!(target(SharePreset::Uhd, 0), of(1920, 1080, 30, 4_354_560));
        assert_eq!(target(SharePreset::Original, 0).max_height, 1080);
        let limits = MediaLimits {
            video_max_bitrate: 2_000_000,
            video_max_width: 1280,
            video_max_height: 720,
        };
        assert_eq!(
            share_target(SharePreset::Hd, 0, limits),
            Some(of(1280, 720, 30, 1_700_000))
        );
        let custom = |width, height, fps| SharePreset::Custom { width, height, fps };
        assert!(share_target(custom(159, 720, 30), 0, none).is_none());
        assert!(share_target(custom(1280, 720, 24), 0, none).is_none());
        assert!(share_target(custom(1280, 720, 60), 3_000_000, none).is_none());
        assert!(share_target(custom(1280, 720, 60), 0, none).is_some());
    }

    #[test]
    fn the_camera_stays_inside_its_part_of_the_budget() {
        let limits = MediaLimits {
            video_max_bitrate: 2_000_000,
            ..MediaLimits::default()
        };
        assert_eq!(
            camera_bitrate(640, 360, MediaLimits::default(), 1),
            1_700_000
        );
        assert_eq!(camera_bitrate(640, 360, limits, 2), 850_000);
    }

    #[test]
    fn codecs_need_hardware_except_vp8() {
        let support = |encode, decode| {
            [VideoCodec::H264, VideoCodec::H265].map(|codec| CodecSupport {
                codec,
                encode,
                decode,
            })
        };
        let soft = support(Support::Software, Support::Software);
        let hard = support(Support::Hardware, Support::Hardware);
        assert_eq!(publication_codecs(&soft, true), [VideoCodec::Vp8]);
        assert_eq!(screen_codecs(&soft), [VideoCodec::H264, VideoCodec::Vp8]);
        assert_eq!(screen_codecs(&[]), [VideoCodec::Vp8]);
        assert_eq!(
            publication_codecs(&hard, true),
            [VideoCodec::H265, VideoCodec::H264, VideoCodec::Vp8]
        );
        assert_eq!(
            publication_codecs(&hard, false),
            [VideoCodec::H264, VideoCodec::Vp8]
        );
        assert_eq!(
            receiver_codecs(&soft, true),
            [VideoCodec::H264, VideoCodec::Vp8]
        );
        assert_eq!(receiver_codecs(&[], true), [VideoCodec::Vp8]);
    }

    #[test]
    fn hevc_levels() {
        assert_eq!(hevc_level_id(1280, 720, 30), Some(93));
        assert_eq!(hevc_level_id(1920, 1080, 30), Some(120));
        assert_eq!(hevc_level_id(1920, 1080, 60), Some(123));
        assert_eq!(hevc_level_id(3840, 2160, 60), Some(153));
        assert_eq!(hevc_level_id(20_000, 20_000, 1), None);
    }
}
