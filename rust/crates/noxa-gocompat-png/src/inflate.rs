//! `compress/flate`'s decompressor as far as its answer depends on it: which
//! streams it accepts, what they hold, and how many bytes it takes from its
//! source, which Go reads one at a time and only when a symbol needs them.

/// Where the compressed bytes come from. `None` is any error of the source.
pub(crate) trait Source {
    fn read_byte(&mut self) -> Option<u8>;
    /// `io.ReadFull` of `n` bytes, appended to `out`.
    fn read_full(&mut self, out: &mut Vec<u8>, n: usize) -> Option<()>;
}

const MAX_NUM_LIT: usize = 286;
const MAX_NUM_DIST: usize = 30;
const END_BLOCK: usize = 256;
const WINDOW: usize = 1 << 15;
const CODE_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// A canonical Huffman code. `min` is the fewest bits Go reads before it
/// looks a symbol up.
#[derive(Default)]
struct Huffman {
    min: u32,
    count: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    /// `huffmanDecoder.init`: `None` for a code that is over-subscribed or
    /// incomplete, except the code with a single symbol of one bit. A code
    /// without symbols is accepted and fails when it is used.
    fn new(lengths: &[u8]) -> Option<Self> {
        let mut h = Self::default();
        for &n in lengths.iter().filter(|n| **n != 0) {
            h.count[usize::from(n)] += 1;
        }
        let Some(max) = (1..16).rev().find(|n| h.count[*n] != 0) else {
            return Some(h);
        };
        let code = h.count[1..=max]
            .iter()
            .fold(0u32, |code, n| (code << 1) + u32::from(*n));
        if code != 1 << max && !(code == 1 && max == 1) {
            return None;
        }
        h.min = (1..16).find(|n| h.count[*n as usize] != 0).unwrap_or(0);
        let mut symbols: Vec<u16> = (0..lengths.len() as u16)
            .filter(|s| lengths[usize::from(*s)] != 0)
            .collect();
        symbols.sort_by_key(|s| lengths[usize::from(*s)]);
        h.symbols = symbols;
        Some(h)
    }

    /// The symbol whose code starts the bits of `b`, lowest bit first, and
    /// the length of that code.
    fn lookup(&self, b: u32) -> Option<(usize, u32)> {
        let (mut code, mut first, mut index) = (0u32, 0u32, 0u32);
        for len in 1..16 {
            code |= (b >> (len - 1)) & 1;
            let count = u32::from(self.count[len as usize]);
            if code < first + count {
                return Some((
                    usize::from(self.symbols[(index + code - first) as usize]),
                    len,
                ));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

struct Inflater<'a> {
    source: &'a mut dyn Source,
    b: u32,
    nb: u32,
    out: Vec<u8>,
    limit: usize,
}

impl Inflater<'_> {
    fn more_bits(&mut self) -> Option<()> {
        let c = self.source.read_byte()?;
        self.b |= u32::from(c) << (self.nb & 31);
        self.nb += 8;
        Some(())
    }

    fn bits(&mut self, n: u32) -> Option<usize> {
        while self.nb < n {
            self.more_bits()?;
        }
        let value = self.b & ((1 << n) - 1);
        self.b >>= n;
        self.nb -= n;
        Some(value as usize)
    }

    /// `huffSym`.
    fn symbol(&mut self, h: &Huffman) -> Option<usize> {
        let mut need = h.min;
        loop {
            while self.nb < need {
                self.more_bits()?;
            }
            let (symbol, len) = h.lookup(self.b)?;
            if len <= self.nb {
                self.b >>= len;
                self.nb -= len;
                return Some(symbol);
            }
            need = len;
        }
    }

    fn write(&mut self, byte: u8) -> Option<()> {
        self.out.push(byte);
        (self.out.len() <= self.limit).then_some(())
    }

    /// `readHuffman`: the two codes of a dynamic block.
    fn dynamic_codes(&mut self) -> Option<(Huffman, Huffman)> {
        while self.nb < 5 + 5 + 4 {
            self.more_bits()?;
        }
        let nlit = (self.b & 0x1f) as usize + 257;
        let ndist = ((self.b >> 5) & 0x1f) as usize + 1;
        if nlit > MAX_NUM_LIT || ndist > MAX_NUM_DIST {
            return None;
        }
        self.b >>= 10;
        self.nb -= 10;
        let nclen = self.bits(4)? + 4;
        let mut code_bits = [0u8; 19];
        for position in &CODE_ORDER[..nclen] {
            code_bits[*position] = self.bits(3)? as u8;
        }
        let lengths_code = Huffman::new(&code_bits)?;
        let mut lengths = vec![0u8; nlit + ndist];
        let mut i = 0;
        while i < lengths.len() {
            let x = self.symbol(&lengths_code)?;
            if x < 16 {
                lengths[i] = x as u8;
                i += 1;
                continue;
            }
            let (repeat, extra, value) = match x {
                16 => (3, 2, *lengths.get(i.checked_sub(1)?)?),
                17 => (3, 3, 0),
                _ => (11, 7, 0),
            };
            let repeat = repeat + self.bits(extra)?;
            lengths.get_mut(i..i + repeat)?.fill(value);
            i += repeat;
        }
        let mut literals = Huffman::new(&lengths[..nlit])?;
        let distances = Huffman::new(&lengths[nlit..])?;
        literals.min = literals.min.max(u32::from(lengths[END_BLOCK]));
        Some((literals, distances))
    }

    /// `huffmanBlock`. Without `distances` it is a block of the fixed code.
    fn huffman_block(&mut self, literals: &Huffman, distances: Option<&Huffman>) -> Option<()> {
        loop {
            let v = self.symbol(literals)?;
            let (length, extra) = match v {
                0..256 => {
                    self.write(v as u8)?;
                    continue;
                }
                256 => return Some(()),
                257..265 => (v - 254, 0),
                265..269 => (v * 2 - 519, 1),
                269..273 => (v * 4 - 1057, 2),
                273..277 => (v * 8 - 2149, 3),
                277..281 => (v * 16 - 4365, 4),
                281..285 => (v * 32 - 8861, 5),
                285 => (258, 0),
                _ => return None,
            };
            let length = length + self.bits(extra)?;
            let dist = match distances {
                Some(distances) => self.symbol(distances)?,
                None => (self.bits(5)? as u8).reverse_bits() as usize >> 3,
            };
            let dist = match dist {
                0..4 => dist + 1,
                4..MAX_NUM_DIST => {
                    let nb = (dist as u32 - 2) >> 1;
                    (1 << (nb + 1)) + 1 + (((dist & 1) << nb) | self.bits(nb)?)
                }
                _ => return None,
            };
            if dist > self.out.len().min(WINDOW) {
                return None;
            }
            for _ in 0..length {
                self.write(self.out[self.out.len() - dist])?;
            }
        }
    }

    /// `dataBlock` and `copyData`: a stored block.
    fn stored_block(&mut self) -> Option<()> {
        (self.b, self.nb) = (0, 0);
        let mut header = Vec::new();
        self.source.read_full(&mut header, 4)?;
        let n = u16::from_le_bytes([header[0], header[1]]);
        if u16::from_le_bytes([header[2], header[3]]) != !n {
            return None;
        }
        let mut left = usize::from(n);
        while left > 0 {
            // Go reads into what is free of its window of 32 KiB.
            let piece = left.min(WINDOW - self.out.len() % WINDOW);
            self.source.read_full(&mut self.out, piece)?;
            left -= piece;
            if self.out.len() > self.limit {
                return None;
            }
        }
        Some(())
    }
}

/// What a DEFLATE stream holds, read from `source` the way Go reads it.
/// `None` for a stream Go rejects and for one that holds more than `limit`
/// bytes.
pub(crate) fn inflate(source: &mut dyn Source, limit: usize) -> Option<Vec<u8>> {
    let mut fixed = [8u8; 288];
    fixed[144..256].fill(9);
    fixed[256..280].fill(7);
    let fixed = Huffman::new(&fixed)?;
    let mut f = Inflater {
        source,
        b: 0,
        nb: 0,
        out: Vec::new(),
        limit,
    };
    loop {
        let last = f.bits(1)? == 1;
        match f.bits(2)? {
            0 => f.stored_block()?,
            1 => f.huffman_block(&fixed, None)?,
            2 => {
                let (literals, distances) = f.dynamic_codes()?;
                f.huffman_block(&literals, Some(&distances))?;
            }
            _ => return None,
        }
        if last {
            return Some(f.out);
        }
    }
}
