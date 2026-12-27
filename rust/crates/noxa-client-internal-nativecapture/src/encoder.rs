//! H.264 Media Foundation encoder candidate matching, ranking, multi-slice
//! rejection tracking, and Annex-B coded slice counting. Port of `encoder.go`.

use std::collections::HashSet;
use std::fmt;
use std::sync::RwLock;

use noxa_framecrypt::split_annex_b;

/// Describes one H.264 encoder MFT candidate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncoderCandidate {
    pub name: String,
    pub vendor: String,
    /// `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute`, e.g. `"VEN_1002"`.
    pub vendor_id: String,
    pub hardware: bool,
    pub async_mode: bool,
    /// `MFT_ENUM_ADAPTER_LUID` when the activate carries it.
    pub luid: u64,
    /// Whether the MFT belongs to the capture device's adapter.
    pub on_adapter: bool,
}

impl fmt::Display for EncoderCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let vendor = if self.vendor.is_empty() {
            "?"
        } else {
            &self.vendor
        };
        let kind = if self.hardware { "hw" } else { "sw" };
        write!(
            f,
            "{:?} vendor={vendor} {kind} async={}",
            self.name, self.async_mode
        )?;
        if self.luid != 0 {
            write!(f, " luid={:016X}", self.luid)?;
        }
        if self.on_adapter {
            f.write_str(" on-adapter")?;
        }
        Ok(())
    }
}

/// Reports whether a hardware MFT from global enumeration belongs to the
/// capture device's adapter (`luid`, PCI `vendor_id`): by its
/// `MFT_ENUM_ADAPTER_LUID` when present, else (only when per-adapter
/// `MFTEnum2` was unavailable, `by_vendor == true`) by hardware vendor ID.
pub fn matches_adapter(
    info: &EncoderCandidate,
    luid: u64,
    vendor_id: u32,
    by_vendor: bool,
) -> bool {
    if !info.hardware {
        return false;
    }
    if info.luid != 0 {
        return info.luid == luid;
    }
    by_vendor
        && vendor_id != 0
        && info
            .vendor_id
            .eq_ignore_ascii_case(&format!("VEN_{vendor_id:04X}"))
}

/// Returns candidate indices in try order: hardware MFTs of the capture
/// device's adapter, other hardware MFTs, then software MFTs as last resort,
/// preserving Media Foundation's merit order within each tier and skipping
/// rejected candidates.
pub fn rank_encoders(
    infos: &[EncoderCandidate],
    rejected: impl Fn(&EncoderCandidate) -> bool,
) -> Vec<usize> {
    let tier = |i: &EncoderCandidate| -> u8 {
        if i.hardware && i.on_adapter {
            0
        } else if i.hardware {
            1
        } else {
            2
        }
    };
    let mut order = Vec::with_capacity(infos.len());
    for t in 0..3u8 {
        for (idx, info) in infos.iter().enumerate() {
            if tier(info) == t && !rejected(info) {
                order.push(idx);
            }
        }
    }
    order
}

/// Tracks hardware encoders whose keyframes came out in multiple coded slices
/// so the pipeline skips them for the rest of the process. Software encoders
/// are the last resort and are never rejected.
#[derive(Debug, Default)]
pub struct MultiSliceTracker {
    rejected: RwLock<HashSet<String>>,
}

impl MultiSliceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a hardware encoder that ignored the single-slice setting and
    /// reports whether the pipeline should reopen another encoder.
    pub fn reject(&self, info: &EncoderCandidate) -> bool {
        if !info.hardware {
            return false;
        }
        if let Ok(mut guard) = self.rejected.write() {
            guard.insert(info.name.clone());
        }
        true
    }

    /// Reports whether `info` was previously rejected for multi-slice output.
    pub fn is_rejected(&self, info: &EncoderCandidate) -> bool {
        info.hardware
            && self
                .rejected
                .read()
                .ok()
                .is_some_and(|guard| guard.contains(&info.name))
    }

    /// Removes `name` from the rejected set.
    pub fn remove(&self, name: &str) {
        if let Ok(mut guard) = self.rejected.write() {
            guard.remove(name);
        }
    }
}

/// Counts coded slices (H.264 NAL types 1 and 5) in an Annex-B access unit.
pub fn slice_count(au: &[u8]) -> usize {
    split_annex_b(au)
        .into_iter()
        .filter(|nal| matches!(nal.first().map(|b| b & 0x1f), Some(1 | 5)))
        .count()
}
