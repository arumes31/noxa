//! Go's `image/png` behaviour that ported code must keep: which byte strings
//! `png.DecodeConfig` and `png.Decode` accept.
//!
//! No image is built. What Go accepts depends on its decompressor and on how
//! far its buffered reader has read ahead when the picture is complete, so
//! `compress/zlib`, `compress/flate` and the `bufio.Reader` between them are
//! followed in private modules. Not reproduced: Go fails to allocate a picture
//! of very many pixels, and its reader stops after 100 reads without a byte.

mod inflate;

use inflate::Source;

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The size of a `bufio.Reader`.
const BUFFER: usize = 4096;

/// `hash/crc32` with the IEEE polynomial.
fn crc32(crc: u32, data: &[u8]) -> u32 {
    let step = |crc: u32, _| {
        if crc & 1 == 1 {
            (crc >> 1) ^ 0xedb8_8320
        } else {
            crc >> 1
        }
    };
    !data
        .iter()
        .fold(!crc, |crc, byte| (0..8).fold(crc ^ u32::from(*byte), step))
}

/// `hash/adler32`.
fn adler32(data: &[u8]) -> u32 {
    let sum = |(a, b): (u32, u32), byte: &u8| {
        (
            (a + u32::from(*byte)) % 65521,
            (b + a + u32::from(*byte)) % 65521,
        )
    };
    let (a, b) = data.iter().fold((1, 0), sum);
    (b << 16) | a
}

/// `image.Config` as far as it is used: the size in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub width: i64,
    pub height: i64,
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Stage {
    Start,
    SeenIhdr,
    SeenPlte,
    SeenTrns,
    SeenIdat,
    SeenIend,
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Gray,
    GrayAlpha,
    TrueColor,
    TrueColorAlpha,
    Paletted,
}

struct Decoder<'a> {
    data: &'a [u8],
    stage: Stage,
    crc: u32,
    width: usize,
    height: usize,
    color: Option<Format>,
    depth: usize,
    interlaced: bool,
    /// What is left of the IDAT chunk being read.
    idat_left: usize,
    /// A `bufio.Reader` over the IDAT chunks: what it holds and has not given out.
    buffered: &'a [u8],
}

impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.data.split_at_checked(n)?;
        self.data = rest;
        Some(taken)
    }

    /// Takes `n` bytes of the chunk and adds them to its checksum.
    fn chunk_bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let bytes = self.take(n)?;
        self.crc = crc32(self.crc, bytes);
        Some(bytes)
    }

    fn verify_checksum(&mut self) -> Option<()> {
        let stored = self.take(4)?;
        (stored == self.crc.to_be_bytes()).then_some(())
    }

    /// The length and the type of the next chunk.
    fn chunk_header(&mut self) -> Option<(usize, &'a [u8])> {
        let header = self.take(8)?;
        self.crc = crc32(0, &header[4..]);
        Some((
            u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize,
            &header[4..],
        ))
    }

    fn parse_ihdr(&mut self, length: usize) -> Option<()> {
        let ihdr = self.chunk_bytes(if length == 13 { 13 } else { return None })?;
        let dimension =
            |at: usize| i32::from_be_bytes([ihdr[at], ihdr[at + 1], ihdr[at + 2], ihdr[at + 3]]);
        let (width, height) = (dimension(0), dimension(4));
        if ihdr[10] != 0 || ihdr[11] != 0 || ihdr[12] > 1 || width <= 0 || height <= 0 {
            return None;
        }
        // Go's "dimension overflow": a pixel can be 8 bytes, and their
        // number times 8 must fit its `int`, of 64 bits here.
        (i64::from(width) * i64::from(height)).checked_mul(8)?;
        self.color = Some(match (ihdr[8], ihdr[9]) {
            (1 | 2 | 4 | 8 | 16, 0) => Format::Gray,
            (8 | 16, 2) => Format::TrueColor,
            (1 | 2 | 4 | 8, 3) => Format::Paletted,
            (8 | 16, 4) => Format::GrayAlpha,
            (8 | 16, 6) => Format::TrueColorAlpha,
            _ => return None,
        });
        (self.depth, self.interlaced) = (usize::from(ihdr[8]), ihdr[12] == 1);
        (self.width, self.height) = (width as usize, height as usize);
        self.verify_checksum()
    }

    fn parse_plte(&mut self, length: usize) -> Option<()> {
        let entries = length / 3;
        if !length.is_multiple_of(3) || entries == 0 || entries > 256 || entries > 1 << self.depth {
            return None;
        }
        self.chunk_bytes(length)?;
        let used = matches!(
            self.color?,
            Format::Paletted | Format::TrueColor | Format::TrueColorAlpha
        );
        if used { self.verify_checksum() } else { None }
    }

    fn parse_trns(&mut self, length: usize) -> Option<()> {
        let valid = match self.color? {
            Format::Gray => length == 2,
            Format::TrueColor => length == 6,
            Format::Paletted => length <= 256,
            Format::GrayAlpha | Format::TrueColorAlpha => false,
        };
        self.chunk_bytes(if valid { length } else { return None })?;
        self.verify_checksum()
    }

    /// `decoder.Read`: up to `max` bytes of the IDAT chunks, never across the
    /// end of a chunk. A chunk that is used up is checked and the next one
    /// must be an IDAT chunk too.
    fn read_idat(&mut self, max: usize) -> Option<&'a [u8]> {
        while self.idat_left == 0 {
            self.verify_checksum()?;
            let (length, kind) = self.chunk_header()?;
            if kind != b"IDAT" {
                return None;
            }
            self.idat_left = length;
        }
        let n = max.min(self.idat_left).min(self.data.len());
        let bytes = self.chunk_bytes(if n > 0 { n } else { return None })?;
        self.idat_left -= n;
        Some(bytes)
    }

    /// The bytes of the scan lines of every pass: one for the filter and
    /// the pixels of a row, for each row.
    fn pixel_bytes(&self) -> Vec<(usize, usize)> {
        let samples = match self.color {
            Some(Format::Gray | Format::Paletted) | None => 1,
            Some(Format::GrayAlpha) => 2,
            Some(Format::TrueColor) => 3,
            Some(Format::TrueColorAlpha) => 4,
        };
        let row = |width: usize| 1 + (samples * self.depth * width).div_ceil(8);
        if !self.interlaced {
            return vec![(row(self.width), self.height)];
        }
        // Adam7: the offset and the step of each pass, across and down.
        let passes = [
            (0, 8, 0, 8),
            (4, 8, 0, 8),
            (0, 4, 4, 8),
            (2, 4, 0, 4),
            (0, 2, 2, 4),
            (1, 2, 0, 2),
            (0, 1, 1, 2),
        ];
        let size = |length: usize, offset: usize, step: usize| {
            (length + step - 1).saturating_sub(offset) / step
        };
        let pass = |(x, dx, y, dy): (usize, usize, usize, usize)| {
            (size(self.width, x, dx), size(self.height, y, dy))
        };
        let visible = passes
            .into_iter()
            .map(pass)
            .filter(|(width, height)| *width != 0 && *height != 0);
        visible
            .map(|(width, height)| (row(width), height))
            .collect()
    }

    /// `decoder.decode` and `parseIDAT`: the zlib stream of the IDAT chunks.
    fn parse_idat(&mut self, length: usize) -> Option<()> {
        self.idat_left = length;
        self.buffered = &[];
        let mut header = Vec::new();
        self.read_full(&mut header, 2)?;
        let method = header[0] & 0x0f != 8 || header[0] >> 4 > 7;
        if method || u16::from_be_bytes([header[0], header[1]]) % 31 != 0 {
            return None;
        }
        if header[1] & 0x20 != 0 {
            // Go has no dictionary to offer, and the checksum of none is 1.
            let mut dictionary = Vec::new();
            self.read_full(&mut dictionary, 4)?;
            if dictionary != [0, 0, 0, 1] {
                return None;
            }
        }
        let rows = self.pixel_bytes();
        let expected: usize = rows.iter().map(|(row, height)| row * height).sum();
        let pixels = inflate::inflate(self, expected)?;
        let mut checksum = Vec::new();
        self.read_full(&mut checksum, 4)?;
        if pixels.len() != expected || checksum != adler32(&pixels).to_be_bytes() {
            return None;
        }
        let mut at = 0;
        for (row, height) in rows {
            for _ in 0..height {
                if pixels[at] > 4 {
                    return None;
                }
                at += row;
            }
        }
        // Too much pixel data, unless the buffered reader has taken it all.
        if self.idat_left != 0 {
            return None;
        }
        self.verify_checksum()
    }

    /// `parseChunk`.
    fn parse_chunk(&mut self, config_only: bool) -> Option<()> {
        let (length, kind) = self.chunk_header()?;
        let (stage, paletted) = (self.stage, self.color == Some(Format::Paletted));
        match kind {
            b"IHDR" if stage == Stage::Start => {
                self.stage = Stage::SeenIhdr;
                self.parse_ihdr(length)
            }
            b"PLTE" if stage == Stage::SeenIhdr => {
                self.stage = Stage::SeenPlte;
                self.parse_plte(length)
            }
            b"tRNS" => {
                let in_order = match self.color {
                    Some(Format::Paletted) => stage == Stage::SeenPlte,
                    Some(Format::TrueColor | Format::TrueColorAlpha) => {
                        stage == Stage::SeenIhdr || stage == Stage::SeenPlte
                    }
                    _ => stage == Stage::SeenIhdr,
                };
                self.stage = Stage::SeenTrns;
                if in_order {
                    self.parse_trns(length)
                } else {
                    None
                }
            }
            b"IDAT" if stage < Stage::SeenIhdr || stage > Stage::SeenIdat => None,
            b"IDAT" if stage == Stage::SeenIhdr && paletted => None,
            b"IDAT" if stage != Stage::SeenIdat => {
                self.stage = Stage::SeenIdat;
                if config_only {
                    Some(())
                } else {
                    self.parse_idat(length)
                }
            }
            b"IEND" if stage == Stage::SeenIdat => {
                self.stage = Stage::SeenIend;
                if length == 0 {
                    self.verify_checksum()
                } else {
                    None
                }
            }
            b"IHDR" | b"PLTE" | b"IEND" => None,
            // Any other chunk is skipped, and so is an IDAT chunk after the picture.
            _ => {
                self.chunk_bytes(if length <= 0x7fff_ffff {
                    length
                } else {
                    return None;
                })?;
                self.verify_checksum()
            }
        }
    }

    fn new(data: &'a [u8]) -> Option<Self> {
        let data = data.strip_prefix(SIGNATURE)?;
        let (stage, buffered) = (Stage::Start, &[][..]);
        Some(Self {
            data,
            stage,
            crc: 0,
            width: 0,
            height: 0,
            color: None,
            depth: 0,
            interlaced: false,
            idat_left: 0,
            buffered,
        })
    }
}

/// The `bufio.Reader` that `zlib.NewReader` puts around the decoder.
impl Source for Decoder<'_> {
    fn read_byte(&mut self) -> Option<u8> {
        if self.buffered.is_empty() {
            self.buffered = self.read_idat(BUFFER)?;
        }
        let (byte, rest) = self.buffered.split_first()?;
        self.buffered = rest;
        Some(*byte)
    }

    fn read_full(&mut self, out: &mut Vec<u8>, n: usize) -> Option<()> {
        let mut left = n;
        while left > 0 {
            if self.buffered.is_empty() {
                // A large read into an empty buffer goes past the buffer.
                self.buffered = self.read_idat(left.max(BUFFER))?;
            }
            let (given, rest) = self.buffered.split_at(left.min(self.buffered.len()));
            out.extend_from_slice(given);
            self.buffered = rest;
            left -= given.len();
        }
        Some(())
    }
}

/// `png.DecodeConfig`: the size of the picture, or nothing where Go answers
/// an error.
pub fn decode_config(data: &[u8]) -> Option<Config> {
    let mut d = Decoder::new(data)?;
    loop {
        d.parse_chunk(true)?;
        let enough = if d.color == Some(Format::Paletted) {
            Stage::SeenTrns
        } else {
            Stage::SeenIhdr
        };
        if d.stage >= enough {
            return Some(Config {
                width: d.width as i64,
                height: d.height as i64,
            });
        }
    }
}

/// Whether `png.Decode` answers a picture and no error.
pub fn decodes(data: &[u8]) -> bool {
    let all_chunks = |mut d: Decoder| {
        while d.stage != Stage::SeenIend {
            d.parse_chunk(false)?;
        }
        Some(())
    };
    Decoder::new(data).and_then(all_chunks).is_some()
}
