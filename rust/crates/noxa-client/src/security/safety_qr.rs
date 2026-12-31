//! Safety number QR payload formatting, account-pair digest, and PNG rendering
//! (port of `client/safety_qr.go`).

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use image::{GrayImage, ImageFormat, Luma};
use sha2::{Digest, Sha256};

/// Protocol prefix matching `shared/safety-qr.js` and `client/safety_qr.go`.
pub const SAFETY_QR_PREFIX: &str = "noxa-sn:v1";
/// Pairwise safety number scheme tag.
pub const SAFETY_QR_SCHEME_PAIRWISE: &str = "o";
/// Account signing-key pair scheme tag.
pub const SAFETY_QR_SCHEME_ACCOUNT: &str = "k";

/// Validates a safety QR unique ID (`^[A-Za-z0-9+/=_-]{1,128}$`).
pub fn is_valid_safety_qr_unique_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
}

/// Builds the QR text payload for one scheme's 32-byte digest.
pub fn safety_qr_payload(
    scheme: &str,
    me: &str,
    peer: &str,
    digest: &[u8],
) -> Result<String, String> {
    if (scheme != SAFETY_QR_SCHEME_PAIRWISE && scheme != SAFETY_QR_SCHEME_ACCOUNT)
        || !is_valid_safety_qr_unique_id(me)
        || !is_valid_safety_qr_unique_id(peer)
        || digest.len() != 32
    {
        return Err("invalid safety QR payload".to_string());
    }
    Ok(format!(
        "{SAFETY_QR_PREFIX}:{scheme}:{me}:{peer}:{}",
        hex::encode(digest)
    ))
}

/// Computes `accountPairDigest` matching `shared/safety-qr.js` and Go's
/// `safetyAccountDigest`: symmetric SHA-256 over sorted `uid=sha256(key)` entries.
pub fn safety_account_digest(me: &str, mine: &[u8], peer: &str, theirs: &[u8]) -> [u8; 32] {
    let hash = |key: &[u8]| hex::encode(Sha256::digest(key));
    fingerprint_digest(me, &hash(mine), peer, &hash(theirs))
}

/// [`safety_account_digest`] from the SHA-256 (hex) of each signing key.
fn fingerprint_digest(me: &str, mine: &str, peer: &str, theirs: &str) -> [u8; 32] {
    let mut entries = [format!("{me}={mine}"), format!("{peer}={theirs}")];
    entries.sort();
    let combined = format!("noxa-safety-key:v1|{}|{}", entries[0], entries[1]);
    Sha256::digest(combined.as_bytes()).into()
}

/// The safety number of two accounts and the digest it is cut from, which is
/// also the one in the QR code. `mine` and `theirs` are the SHA-256 (hex) of
/// the signing keys. `None` when an input is missing or malformed: a number
/// over anything else must never be shown.
#[must_use]
pub fn safety_number(me: &str, mine: &str, peer: &str, theirs: &str) -> Option<(String, [u8; 32])> {
    let is_hash = |hash: &str| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    if !is_valid_safety_qr_unique_id(me)
        || !is_valid_safety_qr_unique_id(peer)
        || !is_hash(mine)
        || !is_hash(theirs)
    {
        return None;
    }
    let digest = fingerprint_digest(me, mine, peer, theirs);
    Some((number_of(&digest), digest))
}

fn number_of(digest: &[u8; 32]) -> String {
    let groups: Vec<String> = digest[..24]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| format!("{:05}", u16::from_be_bytes(*pair)))
        .collect();
    groups.join(" ")
}

/// The number of one device: what the user compares before linking or confirming
/// it. It covers the full signing key and is the same as `deviceNumber` in
/// `shared/safety-qr.js`.
#[must_use]
pub fn device_number(signing_key: &[u8; 32]) -> String {
    let hash = hex::encode(Sha256::digest(signing_key));
    let text = format!("noxa-device-key:v1|{hash}");
    number_of(&Sha256::digest(text.as_bytes()).into())
}

/// Result of comparing a scanned code (`SafetyScan` in `shared/safety-qr.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafetyScan {
    Match,
    /// The code belongs to this pair but was made from other keys.
    Mismatch,
    WrongPair,
    OtherScheme,
    Invalid,
}

/// The pair and digest a scanned code has to carry.
#[derive(Debug, Clone, Copy)]
pub struct SafetyScanExpect<'a> {
    pub scheme: &'a str,
    pub me: &'a str,
    pub peer: &'a str,
    pub digest: &'a str,
}

/// Checks a scanned text (`checkSafetyScan`): the code must be shown by the
/// peer, for this account, in the same scheme; only then the digests decide.
#[must_use]
pub fn check_safety_scan(text: &str, expect: &SafetyScanExpect<'_>) -> SafetyScan {
    let is_digest = |d: &str| {
        d.len() == 64
            && d.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    let parts: Vec<&str> = text.trim().split(':').collect();
    let [app, version, scheme, from, to, digest] = parts[..] else {
        return SafetyScan::Invalid;
    };
    if text.len() > 400
        || format!("{app}:{version}") != SAFETY_QR_PREFIX
        || !matches!(scheme, "o" | "f" | "k")
        || !is_valid_safety_qr_unique_id(from)
        || !is_valid_safety_qr_unique_id(to)
        || !is_digest(digest)
    {
        return SafetyScan::Invalid;
    }
    if scheme != expect.scheme {
        return SafetyScan::OtherScheme;
    }
    if from != expect.peer || to != expect.me {
        return SafetyScan::WrongPair;
    }
    if digest == expect.digest {
        SafetyScan::Match
    } else {
        SafetyScan::Mismatch
    }
}

/// Renders `payload` as a Medium-EC QR code PNG data URL (`scale = 6`, quiet
/// zone = 4 modules), matching Go's `safetyQRImage`.
pub fn safety_qr_image(payload: &str) -> Result<String, String> {
    let qr = QrMatrix::encode_medium(payload.as_bytes())?;
    let scale: u32 = 6;
    let quiet: u32 = 4;
    let total_modules = qr.size as u32 + quiet * 2;
    let img_dim = total_modules * scale;
    let mut img = GrayImage::from_pixel(img_dim, img_dim, Luma([255u8]));
    for y in 0..qr.size {
        for x in 0..qr.size {
            if qr.get(x, y) {
                let px0 = (x as u32 + quiet) * scale;
                let py0 = (y as u32 + quiet) * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        img.put_pixel(px0 + dx, py0 + dy, Luma([0u8]));
                    }
                }
            }
        }
    }
    let mut png_bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|e| format!("encode QR PNG: {e}"))?;
    Ok(format!(
        "data:image/png;base64,{}",
        BASE64_STD.encode(&png_bytes)
    ))
}

// --- Pure-Rust ISO/IEC 18004 Byte-Mode QR Encoder (EC Level M, Versions 1..15) ---

struct QrVersionSpec {
    version: usize,
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data: usize,
    g2_blocks: usize,
    g2_data: usize,
    align: &'static [usize],
}

const QR_M_SPECS: &[QrVersionSpec] = &[
    QrVersionSpec {
        version: 1,
        ec_per_block: 10,
        g1_blocks: 1,
        g1_data: 16,
        g2_blocks: 0,
        g2_data: 0,
        align: &[],
    },
    QrVersionSpec {
        version: 2,
        ec_per_block: 16,
        g1_blocks: 1,
        g1_data: 28,
        g2_blocks: 0,
        g2_data: 0,
        align: &[6, 18],
    },
    QrVersionSpec {
        version: 3,
        ec_per_block: 26,
        g1_blocks: 1,
        g1_data: 44,
        g2_blocks: 0,
        g2_data: 0,
        align: &[6, 22],
    },
    QrVersionSpec {
        version: 4,
        ec_per_block: 18,
        g1_blocks: 2,
        g1_data: 32,
        g2_blocks: 0,
        g2_data: 0,
        align: &[6, 26],
    },
    QrVersionSpec {
        version: 5,
        ec_per_block: 24,
        g1_blocks: 2,
        g1_data: 43,
        g2_blocks: 0,
        g2_data: 0,
        align: &[6, 30],
    },
    QrVersionSpec {
        version: 6,
        ec_per_block: 16,
        g1_blocks: 4,
        g1_data: 27,
        g2_blocks: 0,
        g2_data: 0,
        align: &[6, 34],
    },
    QrVersionSpec {
        version: 7,
        ec_per_block: 18,
        g1_blocks: 4,
        g1_data: 31,
        g2_blocks: 0,
        g2_data: 0,
        align: &[6, 22, 38],
    },
    QrVersionSpec {
        version: 8,
        ec_per_block: 22,
        g1_blocks: 2,
        g1_data: 38,
        g2_blocks: 2,
        g2_data: 39,
        align: &[6, 24, 42],
    },
    QrVersionSpec {
        version: 9,
        ec_per_block: 22,
        g1_blocks: 3,
        g1_data: 36,
        g2_blocks: 2,
        g2_data: 37,
        align: &[6, 26, 46],
    },
    QrVersionSpec {
        version: 10,
        ec_per_block: 26,
        g1_blocks: 4,
        g1_data: 43,
        g2_blocks: 1,
        g2_data: 44,
        align: &[6, 28, 50],
    },
    QrVersionSpec {
        version: 11,
        ec_per_block: 30,
        g1_blocks: 1,
        g1_data: 50,
        g2_blocks: 4,
        g2_data: 51,
        align: &[6, 30, 54],
    },
    QrVersionSpec {
        version: 12,
        ec_per_block: 22,
        g1_blocks: 6,
        g1_data: 36,
        g2_blocks: 2,
        g2_data: 37,
        align: &[6, 32, 58],
    },
    QrVersionSpec {
        version: 13,
        ec_per_block: 22,
        g1_blocks: 8,
        g1_data: 37,
        g2_blocks: 1,
        g2_data: 38,
        align: &[6, 34, 62],
    },
    QrVersionSpec {
        version: 14,
        ec_per_block: 24,
        g1_blocks: 4,
        g1_data: 40,
        g2_blocks: 5,
        g2_data: 41,
        align: &[6, 26, 46, 66],
    },
    QrVersionSpec {
        version: 15,
        ec_per_block: 24,
        g1_blocks: 5,
        g1_data: 41,
        g2_blocks: 5,
        g2_data: 42,
        align: &[6, 26, 48, 70],
    },
];

struct QrMatrix {
    size: usize,
    modules: Vec<bool>,
    function: Vec<bool>,
}

impl QrMatrix {
    fn new(size: usize) -> Self {
        Self {
            size,
            modules: vec![false; size * size],
            function: vec![false; size * size],
        }
    }

    fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }

    fn set_function(&mut self, x: usize, y: usize, dark: bool) {
        let idx = y * self.size + x;
        self.modules[idx] = dark;
        self.function[idx] = true;
    }

    fn encode_medium(data: &[u8]) -> Result<Self, String> {
        let spec = QR_M_SPECS
            .iter()
            .find(|s| {
                let total_data = s.g1_blocks * s.g1_data + s.g2_blocks * s.g2_data;
                let count_bits = if s.version <= 9 { 8 } else { 16 };
                let needed_bits = 4 + count_bits + data.len() * 8;
                needed_bits <= total_data * 8
            })
            .ok_or_else(|| "QR payload exceeds maximum supported length".to_string())?;

        let total_data = spec.g1_blocks * spec.g1_data + spec.g2_blocks * spec.g2_data;
        let codewords = build_interleaved_codewords(data, spec, total_data);

        let size = spec.version * 4 + 17;
        let mut base = Self::new(size);
        base.draw_function_patterns(spec);
        base.draw_codewords(&codewords);

        // Evaluate all 8 masks and pick the lowest penalty.
        let mut best_mask = 0u8;
        let mut best_penalty = u32::MAX;
        for mask in 0u8..8 {
            let mut candidate = Self {
                size: base.size,
                modules: base.modules.clone(),
                function: base.function.clone(),
            };
            candidate.apply_mask(mask);
            candidate.draw_format_bits(mask);
            let penalty = candidate.penalty_score();
            if penalty < best_penalty {
                best_penalty = penalty;
                best_mask = mask;
            }
        }
        base.apply_mask(best_mask);
        base.draw_format_bits(best_mask);
        Ok(base)
    }

    fn draw_function_patterns(&mut self, spec: &QrVersionSpec) {
        let s = self.size;
        // Timing patterns.
        for i in 0..s {
            self.set_function(6, i, i % 2 == 0);
            self.set_function(i, 6, i % 2 == 0);
        }
        // Finder patterns + separators.
        self.draw_finder(3, 3);
        self.draw_finder(s - 4, 3);
        self.draw_finder(3, s - 4);
        // Alignment patterns.
        let coords = spec.align;
        for (i, &cy) in coords.iter().enumerate() {
            for (j, &cx) in coords.iter().enumerate() {
                let in_finder = (i == 0 && j == 0)
                    || (i == 0 && j + 1 == coords.len())
                    || (i + 1 == coords.len() && j == 0);
                if !in_finder {
                    self.draw_alignment(cx, cy);
                }
            }
        }
        // Reserve format bits (written after masking).
        self.draw_format_bits(0);
        // Version info for version >= 7.
        if spec.version >= 7 {
            self.draw_version_bits(spec.version);
        }
    }

    fn draw_finder(&mut self, cx: usize, cy: usize) {
        let s = self.size as isize;
        for dy in -4..=4isize {
            for dx in -4..=4isize {
                let x = cx as isize + dx;
                let y = cy as isize + dy;
                if x >= 0 && x < s && y >= 0 && y < s {
                    let dist = dx.abs().max(dy.abs());
                    let dark = dist != 2 && dist != 4;
                    self.set_function(x as usize, y as usize, dark);
                }
            }
        }
    }

    fn draw_alignment(&mut self, cx: usize, cy: usize) {
        for dy in -2..=2isize {
            for dx in -2..=2isize {
                let dist = dx.abs().max(dy.abs());
                self.set_function(
                    (cx as isize + dx) as usize,
                    (cy as isize + dy) as usize,
                    dist != 1,
                );
            }
        }
    }

    fn draw_format_bits(&mut self, mask: u8) {
        // EC Level M indicator = 0b00.
        let data = u32::from(mask & 7);
        let mut rem = data;
        for _ in 0..10 {
            rem = (rem << 1) ^ ((rem >> 9) * 0x537);
        }
        let bits = ((data << 10) | rem) ^ 0x5412;
        let s = self.size;
        for i in 0..=5 {
            self.set_function(8, i, ((bits >> i) & 1) != 0);
        }
        self.set_function(8, 7, ((bits >> 6) & 1) != 0);
        self.set_function(8, 8, ((bits >> 7) & 1) != 0);
        self.set_function(7, 8, ((bits >> 8) & 1) != 0);
        for i in 9..15 {
            self.set_function(14 - i, 8, ((bits >> i) & 1) != 0);
        }
        for i in 0..8 {
            self.set_function(s - 1 - i, 8, ((bits >> i) & 1) != 0);
        }
        for i in 8..15 {
            self.set_function(8, s - 15 + i, ((bits >> i) & 1) != 0);
        }
        // Dark module.
        self.set_function(8, s - 8, true);
    }

    fn draw_version_bits(&mut self, version: usize) {
        let mut rem = version as u32;
        for _ in 0..12 {
            rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
        }
        let bits = ((version as u32) << 12) | rem;
        let s = self.size;
        for i in 0..18 {
            let dark = ((bits >> i) & 1) != 0;
            let a = s - 11 + i % 3;
            let b = i / 3;
            self.set_function(a, b, dark);
            self.set_function(b, a, dark);
        }
    }

    fn draw_codewords(&mut self, data: &[u8]) {
        let s = self.size;
        let mut bit_idx = 0usize;
        let total_bits = data.len() * 8;
        let mut right = s as isize - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            for vert in 0..s {
                for j in 0..2isize {
                    let x = (right - j) as usize;
                    let upward = ((right + 1) & 2) == 0;
                    let y = if upward { s - 1 - vert } else { vert };
                    let idx = y * s + x;
                    if !self.function[idx] && bit_idx < total_bits {
                        let dark = ((data[bit_idx >> 3] >> (7 - (bit_idx & 7))) & 1) != 0;
                        self.modules[idx] = dark;
                        bit_idx += 1;
                    }
                }
            }
            right -= 2;
        }
    }

    fn apply_mask(&mut self, mask: u8) {
        let s = self.size;
        for y in 0..s {
            for x in 0..s {
                let idx = y * s + x;
                if self.function[idx] {
                    continue;
                }
                let invert = match mask {
                    0 => (x + y).is_multiple_of(2),
                    1 => y.is_multiple_of(2),
                    2 => x.is_multiple_of(3),
                    3 => (x + y).is_multiple_of(3),
                    4 => ((x / 3) + (y / 2)).is_multiple_of(2),
                    5 => (x * y).is_multiple_of(2) && (x * y).is_multiple_of(3),
                    6 => (((x * y) % 2) + ((x * y) % 3)).is_multiple_of(2),
                    _ => (((x + y) % 2) + ((x * y) % 3)).is_multiple_of(2),
                };
                if invert {
                    self.modules[idx] = !self.modules[idx];
                }
            }
        }
    }

    fn penalty_score(&self) -> u32 {
        let s = self.size;
        let mut penalty = 0u32;
        // Rule 1: runs of 5+ same-colored modules.
        for y in 0..s {
            let mut run_color = self.get(0, y);
            let mut run_len = 1u32;
            for x in 1..s {
                let c = self.get(x, y);
                if c == run_color {
                    run_len += 1;
                } else {
                    if run_len >= 5 {
                        penalty += run_len - 2;
                    }
                    run_color = c;
                    run_len = 1;
                }
            }
            if run_len >= 5 {
                penalty += run_len - 2;
            }
        }
        for x in 0..s {
            let mut run_color = self.get(x, 0);
            let mut run_len = 1u32;
            for y in 1..s {
                let c = self.get(x, y);
                if c == run_color {
                    run_len += 1;
                } else {
                    if run_len >= 5 {
                        penalty += run_len - 2;
                    }
                    run_color = c;
                    run_len = 1;
                }
            }
            if run_len >= 5 {
                penalty += run_len - 2;
            }
        }
        // Rule 2: 2x2 blocks.
        for y in 0..(s - 1) {
            for x in 0..(s - 1) {
                let c = self.get(x, y);
                if c == self.get(x + 1, y) && c == self.get(x, y + 1) && c == self.get(x + 1, y + 1)
                {
                    penalty += 3;
                }
            }
        }
        // Rule 3: finder-like patterns 10111010000 or 00001011101 (+40 each).
        const PAT_A: [bool; 11] = [
            true, false, true, true, true, false, true, false, false, false, false,
        ];
        const PAT_B: [bool; 11] = [
            false, false, false, false, true, false, true, true, true, false, true,
        ];
        if s >= 11 {
            for y in 0..s {
                for x in 0..=(s - 11) {
                    if (0..11).all(|k| self.get(x + k, y) == PAT_A[k])
                        || (0..11).all(|k| self.get(x + k, y) == PAT_B[k])
                    {
                        penalty += 40;
                    }
                }
            }
            for x in 0..s {
                for y in 0..=(s - 11) {
                    if (0..11).all(|k| self.get(x, y + k) == PAT_A[k])
                        || (0..11).all(|k| self.get(x, y + k) == PAT_B[k])
                    {
                        penalty += 40;
                    }
                }
            }
        }
        // Rule 4: dark ratio balance.
        let dark = self.modules.iter().filter(|&&m| m).count();
        let total = s * s;
        let k = ((dark as isize * 20 - total as isize * 10).abs() / total as isize) as u32;
        penalty += k * 10;
        penalty
    }
}

fn build_interleaved_codewords(data: &[u8], spec: &QrVersionSpec, total_data: usize) -> Vec<u8> {
    let mut bits: Vec<u8> = Vec::with_capacity(total_data * 8);
    let push_bits = |bits: &mut Vec<u8>, val: u32, len: usize| {
        for i in (0..len).rev() {
            bits.push(((val >> i) & 1) as u8);
        }
    };
    // Byte mode indicator = 0100.
    push_bits(&mut bits, 0b0100, 4);
    let count_bits = if spec.version <= 9 { 8 } else { 16 };
    push_bits(&mut bits, data.len() as u32, count_bits);
    for &b in data {
        push_bits(&mut bits, u32::from(b), 8);
    }
    let cap_bits = total_data * 8;
    let term = (cap_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term);
    while !bits.len().is_multiple_of(8) {
        bits.push(0);
    }
    let mut data_cw = Vec::with_capacity(total_data);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | bit;
        }
        data_cw.push(byte);
    }
    let mut pad_idx = 0usize;
    while data_cw.len() < total_data {
        data_cw.push(if pad_idx.is_multiple_of(2) {
            0xEC
        } else {
            0x11
        });
        pad_idx += 1;
    }

    let rs_div = rs_compute_divisor(spec.ec_per_block);
    let mut blocks: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(spec.g1_blocks + spec.g2_blocks);
    let mut offset = 0usize;
    for _ in 0..spec.g1_blocks {
        let slice = data_cw[offset..offset + spec.g1_data].to_vec();
        let ec = rs_compute_remainder(&slice, &rs_div);
        blocks.push((slice, ec));
        offset += spec.g1_data;
    }
    for _ in 0..spec.g2_blocks {
        let slice = data_cw[offset..offset + spec.g2_data].to_vec();
        let ec = rs_compute_remainder(&slice, &rs_div);
        blocks.push((slice, ec));
        offset += spec.g2_data;
    }

    let max_data_len = spec.g1_data.max(spec.g2_data);
    let mut out = Vec::with_capacity(total_data + blocks.len() * spec.ec_per_block);
    for i in 0..max_data_len {
        for (block_data, _) in &blocks {
            if i < block_data.len() {
                out.push(block_data[i]);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for (_, block_ec) in &blocks {
            out.push(block_ec[i]);
        }
    }
    out
}

fn gf_mul(mut x: u8, mut y: u8) -> u8 {
    let mut z = 0u8;
    for _ in 0..8 {
        if (y & 1) != 0 {
            z ^= x;
        }
        let hi = x & 0x80;
        x <<= 1;
        if hi != 0 {
            x ^= 0x1D;
        }
        y >>= 1;
    }
    z
}

fn rs_compute_divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];
    result[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            result[j] = gf_mul(result[j], root);
            if j + 1 < degree {
                result[j] ^= result[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    result
}

fn rs_compute_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0u8; divisor.len()];
    for &b in data {
        let factor = b ^ result[0];
        result.rotate_left(1);
        *result.last_mut().unwrap() = 0;
        for (r, &d) in result.iter_mut().zip(divisor.iter()) {
            *r ^= gf_mul(d, factor);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scanned_code_counts_only_for_this_pair_and_these_keys() {
        let digest = [0xab; 32];
        let hex = hex::encode(digest);
        let expect = SafetyScanExpect {
            scheme: SAFETY_QR_SCHEME_ACCOUNT,
            me: "ada",
            peer: "ben",
            digest: &hex,
        };
        let check = |scheme, from, to, digest: &[u8]| {
            let code = safety_qr_payload(scheme, from, to, digest).unwrap();
            check_safety_scan(&code, &expect)
        };
        let account = SAFETY_QR_SCHEME_ACCOUNT;
        assert_eq!(check(account, "ben", "ada", &digest), SafetyScan::Match);
        assert_eq!(check(account, "ben", "ada", &[1; 32]), SafetyScan::Mismatch);
        // The user's own code, and one of somebody else.
        assert_eq!(check(account, "ada", "ben", &digest), SafetyScan::WrongPair);
        assert_eq!(check(account, "eve", "ada", &digest), SafetyScan::WrongPair);
        let pairwise = SAFETY_QR_SCHEME_PAIRWISE;
        assert_eq!(
            check(pairwise, "ben", "ada", &digest),
            SafetyScan::OtherScheme
        );
        let upper = format!("noxa-sn:v1:k:ben:ada:{}", hex.to_uppercase());
        let longer = format!("noxa-sn:v1:k:ben:ada:{hex}:");
        for text in ["", "https://example.test", &upper, &longer] {
            assert_eq!(check_safety_scan(text, &expect), SafetyScan::Invalid);
        }
    }
}
