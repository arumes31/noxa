//! Per-channel Opus audio configuration and SDP `a=fmtp` rewriting (`opus.go`).

use std::collections::{HashMap, HashSet};

/// Default Opus bitrate when a channel configures `bitrate == 0` (`opus.go`).
pub const DEFAULT_OPUS_BITRATE: i64 = 32_000;
/// Bitrate at or above which a stereo channel counts as a music channel (`opus.go`).
pub const MUSIC_MIN_BITRATE: i64 = 96_000;

/// Per-channel Opus audio configuration (`opus.go:ChannelAudio`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChannelAudio {
    pub bitrate: i64,
    pub fec: bool,
    pub dtx: bool,
    pub stereo: bool,
}

impl ChannelAudio {
    /// Reports whether the configuration is the server default.
    pub fn is_zero(self) -> bool {
        self.bitrate == 0 && !self.fec && !self.dtx && !self.stereo
    }

    /// Reports whether the configuration is a music channel (stereo >= 96 kbps).
    pub fn is_music(self) -> bool {
        self.stereo && self.bitrate >= MUSIC_MIN_BITRATE
    }

    /// Builds the Opus fmtp parameter string for SDP munging (`ChannelAudio.fmtp`).
    pub fn fmtp(self) -> String {
        let bitrate = if self.bitrate <= 0 {
            DEFAULT_OPUS_BITRATE
        } else {
            self.bitrate
        };
        let b = |v: bool| if v { "1" } else { "0" };
        format!(
            "minptime=10;maxaveragebitrate={bitrate};useinbandfec={};usedtx={};stereo={};sprop-stereo={}",
            b(self.fec),
            b(self.dtx),
            b(self.stereo),
            b(self.stereo),
        )
    }
}

/// Rewrites the Opus `a=fmtp` line in every `m=audio` section of `sdp`
/// according to `cfg`, preserving line endings and non-Opus lines byte for byte
/// (`opus.go:RewriteOpusFMTP`).
pub fn rewrite_opus_fmtp(sdp: &str, cfg: ChannelAudio) -> String {
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = sdp.split(eol).collect();

    let mut replace: HashMap<usize, String> = HashMap::new();
    let mut insert_after: HashMap<usize, String> = HashMap::new();
    let mut in_audio = false;
    let mut opus_pts: HashSet<String> = HashSet::new();
    let mut rtpmap_idx: HashMap<String, usize> = HashMap::new();
    let mut fmtp_idx: HashMap<String, usize> = HashMap::new();

    let flush = |opus_pts: &mut HashSet<String>,
                 rtpmap_idx: &mut HashMap<String, usize>,
                 fmtp_idx: &mut HashMap<String, usize>,
                 replace: &mut HashMap<usize, String>,
                 insert_after: &mut HashMap<usize, String>| {
        for pt in opus_pts.iter() {
            let new_line = format!("a=fmtp:{pt} {}", cfg.fmtp());
            if let Some(&idx) = fmtp_idx.get(pt) {
                replace.insert(idx, new_line);
            } else if let Some(&idx) = rtpmap_idx.get(pt) {
                insert_after.insert(idx, new_line);
            }
        }
        opus_pts.clear();
        rtpmap_idx.clear();
        fmtp_idx.clear();
    };

    for (i, &raw) in lines.iter().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.starts_with("m=") {
            if in_audio {
                flush(
                    &mut opus_pts,
                    &mut rtpmap_idx,
                    &mut fmtp_idx,
                    &mut replace,
                    &mut insert_after,
                );
            }
            in_audio = line.starts_with("m=audio");
            continue;
        }
        if !in_audio {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            let (pt, enc) = rest.split_once(' ').unwrap_or((rest, ""));
            if enc.starts_with("opus/48000") {
                opus_pts.insert(pt.to_owned());
                rtpmap_idx.insert(pt.to_owned(), i);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=fmtp:") {
            let (pt, _) = rest.split_once(' ').unwrap_or((rest, ""));
            if opus_pts.contains(pt) {
                fmtp_idx.insert(pt.to_owned(), i);
            }
        }
    }
    if in_audio {
        flush(
            &mut opus_pts,
            &mut rtpmap_idx,
            &mut fmtp_idx,
            &mut replace,
            &mut insert_after,
        );
    }

    if replace.is_empty() && insert_after.is_empty() {
        return sdp.to_owned();
    }
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + insert_after.len());
    for (i, &raw) in lines.iter().enumerate() {
        if let Some(new_line) = replace.get(&i) {
            out.push(new_line.clone());
        } else {
            out.push(raw.to_owned());
        }
        if let Some(new_line) = insert_after.get(&i) {
            out.push(new_line.clone());
        }
    }
    out.join(eol)
}
