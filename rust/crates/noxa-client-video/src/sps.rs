//! The colour matrix in H.264 parameter sets. Windows' software encoder does not
//! write it although it is told to, and viewers then guess the wrong colours.

use noxa_client::desktop::split_annex_b;

use crate::types::YuvMatrix;

/// Reads a parameter set without its emulation prevention bytes.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<bool> {
        let byte = self.bytes.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1 == 1;
        self.at += 1;
        Some(bit)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0u32, |value, _| Some(value << 1 | u32::from(self.bit()?)))
    }

    /// Exp-Golomb, unsigned.
    fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        (1u32 << zeros)
            .checked_add(self.bits(zeros)?)?
            .checked_sub(1)
    }
}

enum Colour {
    /// No VUI: the bit at this position, `vui_parameters_present_flag`, is 0.
    NoVui(usize),
    /// The bit at this position, `video_signal_type_present_flag`, is 0.
    NoSignalType(usize),
    /// The matrix number, if one is given.
    Matrix(Option<u32>),
}

/// Finds the colour information of a baseline or main profile parameter set
/// (H.264 7.3.2.1.1 and E.1.1).
fn colour(sps: &[u8]) -> Option<Colour> {
    let mut b = Bits { bytes: sps, at: 8 };
    if ![66, 77, 88].contains(&b.bits(8)?) {
        return None;
    }
    b.bits(16)?; // constraints, level
    b.number()?; // id
    b.number()?; // log2_max_frame_num
    match b.number()? {
        0 => drop(b.number()?),
        2 => {}
        _ => return None, // no known encoder uses picture order type 1
    }
    b.number()?; // reference frames
    b.bit()?;
    b.number()?; // width
    b.number()?; // height
    if !b.bit()? {
        b.bit()?; // interlaced
    }
    b.bit()?;
    if b.bit()? {
        for _ in 0..4 {
            b.number()?; // cropping
        }
    }
    let flag = b.at;
    if !b.bit()? {
        return Some(Colour::NoVui(flag));
    }
    if b.bit()? && b.bits(8)? == 255 {
        b.bits(32)?; // aspect ratio
    }
    if b.bit()? {
        b.bit()?; // overscan
    }
    let flag = b.at;
    if !b.bit()? {
        return Some(Colour::NoSignalType(flag));
    }
    b.bits(4)?; // format, full range
    let given = b.bit()?;
    let codes = if given { b.bits(24)? } else { 0 };
    Some(Colour::Matrix(given.then_some(codes & 255)))
}

/// Removes emulation prevention bytes: 0 0 3 stands for 0 0.
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

fn escape(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 4);
    let mut zeros = 0;
    for &byte in raw {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// The parameter set with BT.709, limited range, written into it; `None` when it
/// already has colour information or is not understood.
fn tag(nal: &[u8]) -> Option<Vec<u8>> {
    let sps = unescape(nal);
    // Signal type: present, unspecified format, limited range, then 709 three times.
    let signal = "1 101 0 1 00000001 00000001 00000001";
    let (flag, insert) = match colour(&sps)? {
        Colour::NoSignalType(flag) => (flag, signal.to_owned()),
        // No aspect ratio or overscan before it, and nothing else after it.
        Colour::NoVui(flag) => (flag, format!("1 0 0 {signal} 000000")),
        Colour::Matrix(_) => return None,
    };
    let bit = |i: usize| sps[i / 8] >> (7 - i % 8) & 1 == 1;
    let mut bits: Vec<bool> = (0..flag).map(bit).collect();
    bits.extend(insert.chars().filter(|c| *c != ' ').map(|c| c == '1'));
    bits.extend((flag + 1..sps.len() * 8).map(bit));
    // The last 1 is the stop bit; zeros fill the byte after it.
    bits.truncate(bits.iter().rposition(|b| *b)? + 1);
    let bytes: Vec<u8> = bits
        .chunks(8)
        .map(|bits| (0..8).fold(0, |v, i| v << 1 | u8::from(bits.get(i) == Some(&true))))
        .collect();
    Some(escape(&bytes))
}

/// Writes BT.709 into the H.264 parameter sets of a keyframe that lack it.
pub fn tag_h264_bt709(data: Vec<u8>) -> Vec<u8> {
    let nals = split_annex_b(&data);
    let tagged: Vec<_> = nals
        .iter()
        .map(|nal| (nal.first().is_some_and(|b| b & 31 == 7)).then(|| tag(nal))?)
        .collect();
    if tagged.iter().all(Option::is_none) {
        return data;
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    for (nal, tagged) in nals.iter().zip(tagged) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(tagged.as_deref().unwrap_or(nal));
    }
    out
}

/// The colour matrix that a keyframe's H.264 parameter set names.
pub fn h264_matrix(data: &[u8]) -> Option<YuvMatrix> {
    let sps = split_annex_b(data)
        .into_iter()
        .find(|nal| nal.first().is_some_and(|b| b & 31 == 7))?;
    match colour(&unescape(sps))? {
        Colour::Matrix(Some(1)) => Some(YuvMatrix::Bt709),
        Colour::Matrix(Some(5 | 6)) => Some(YuvMatrix::Bt601),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 640x360 from Windows' software encoder.
    const SPS: [u8; 24] = [
        0x67, 0x42, 0xc0, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x5c, 0x04, 0x40, 0, 0, 3, 0, 0x40,
        0, 0, 0x0f, 3, 0x68, 0x22, 0x11,
    ];

    #[test]
    fn untagged_parameter_sets_get_a_matrix_once() {
        let slice = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        let mut data = vec![0, 0, 0, 1];
        data.extend(SPS);
        data.push(0xa8);
        data.extend(slice);
        assert_eq!(h264_matrix(&data), None);
        let tagged = tag_h264_bt709(data.clone());
        assert_eq!(h264_matrix(&tagged), Some(YuvMatrix::Bt709));
        assert!(tagged.ends_with(&slice));
        assert_eq!(tag_h264_bt709(tagged.clone()), tagged);
        // All other bits stay: the timing information follows the new part.
        let sps = |d: &[u8]| unescape(split_annex_b(d)[0]);
        let text = |d: &[u8]| {
            let bits = sps(d)
                .iter()
                .map(|b| format!("{b:08b}"))
                .collect::<String>();
            bits.trim_end_matches('0').to_owned()
        };
        let (old, new) = (text(&data), text(&tagged));
        assert_eq!(new.len(), old.len() + 29);
        let Some(Colour::NoSignalType(flag)) = colour(&sps(&data)) else {
            panic!("the encoder's set has no colours")
        };
        assert_eq!(new[..flag], old[..flag]);
        assert_eq!(new[flag + 30..], old[flag + 1..]);
        // Without VUI, and cut short.
        let bare = [
            0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0xda, 0x02, 0x80, 0xbe, 0x40,
        ];
        if let Some(Colour::NoVui(_)) = colour(&sps(&bare)) {
            assert_eq!(
                h264_matrix(&tag_h264_bt709(bare.to_vec())),
                Some(YuvMatrix::Bt709)
            );
        } else {
            panic!("unexpected parse of the bare set");
        }
        for end in 5..20 {
            let cut = data[..end].to_vec();
            assert!(tag_h264_bt709(cut.clone()).len() >= cut.len());
        }
    }

    #[test]
    fn escaping_round_trips() {
        let raw = [0, 0, 0, 0, 1, 0, 0, 3, 0, 0, 4, 0];
        let escaped = escape(&raw);
        assert_eq!(unescape(&escaped), raw);
        assert!(!escaped.windows(3).any(|w| w[..2] == [0, 0] && w[2] < 3));
    }
}
