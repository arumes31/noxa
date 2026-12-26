//! H.264 Annex-B access units: splitting and the canonical form the SFU
//! admits. Port of `internal/framecrypt/annexb.go`.

use crate::Error;

pub(crate) const START_CODE: [u8; 4] = [0, 0, 0, 1];
const SHORT_START_CODE: [u8; 3] = [0, 0, 1];

fn find_start_code(b: &[u8]) -> Option<usize> {
    b.windows(3).position(|w| w == SHORT_START_CODE)
}

fn trim_trailing_zeros(b: &[u8]) -> &[u8] {
    &b[..b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1)]
}

/// Returns the NAL units of an Annex-B stream without start codes or
/// trailing_zero_8bits. It is empty when data precedes the first start code
/// or the stream holds no NAL unit.
pub fn split_annex_b(b: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let Some(first) = find_start_code(b) else {
        return nals;
    };
    if b[..first].iter().any(|&x| x != 0) {
        return nals;
    }
    let mut rest = &b[first + 3..];
    loop {
        let next = find_start_code(rest);
        // Baseline (CAVLC) slices end with the RBSP stop bit, so trailing
        // zero bytes are never NAL payload.
        let nal = trim_trailing_zeros(&rest[..next.unwrap_or(rest.len())]);
        if !nal.is_empty() {
            nals.push(nal);
        }
        match next {
            Some(next) => rest = &rest[next + 3..],
            None => return nals,
        }
    }
}

/// Rewrites one encoder access unit into the form the SFU admits and
/// receivers rebuild: 4-byte start codes, exactly one slice, and on a
/// keyframe SPS, PPS, IDR (`sps` and `pps` fill in when the encoder omitted
/// them). SEI, AUD, filler and prefix NALs are dropped. The flag tells
/// whether the unit is a keyframe.
pub fn canonical_h264(au: &[u8], sps: &[u8], pps: &[u8]) -> Result<(Vec<u8>, bool), Error> {
    let nals = split_annex_b(au);
    if nals.is_empty() {
        return Err(Error::NotAnnexB);
    }
    let (mut slice, mut in_sps, mut in_pps) = (None, None, None);
    for nal in nals {
        if nal[0] & 0x80 != 0 {
            return Err(Error::ForbiddenZeroBit);
        }
        let (slot, duplicate) = match nal[0] & 0x1f {
            1 | 5 => (&mut slice, Error::MultipleSlices),
            7 => (&mut in_sps, Error::DuplicateSps),
            8 => (&mut in_pps, Error::DuplicatePps),
            6 | 9 | 12 | 14 => continue,
            _ => return Err(Error::UnsupportedNal),
        };
        if slot.replace(nal).is_some() {
            return Err(duplicate);
        }
    }
    let slice = slice.ok_or(Error::NoSlice)?;
    if slice[0] & 0x1f != 5 {
        return Ok(([&START_CODE[..], slice].concat(), false));
    }
    let sps = in_sps.unwrap_or_else(|| trim_trailing_zeros(sps));
    let pps = in_pps.unwrap_or_else(|| trim_trailing_zeros(pps));
    if sps.first().is_none_or(|b| b & 0x1f != 7) || pps.first().is_none_or(|b| b & 0x1f != 8) {
        return Err(Error::KeyframeWithoutParameterSets);
    }
    let out = [&START_CODE[..], sps, &START_CODE, pps, &START_CODE, slice].concat();
    Ok((out, true))
}
