//! The header of a zstd frame (RFC 8878, 3.1.1.1), as far as a patch needs
//! it: which dictionary the frame asks for, and how large it says it is.

pub(crate) const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Magic, descriptor, window, dictionary id and content size at their longest.
pub(crate) const MAX_HEADER: usize = 4 + 1 + 1 + 4 + 8;

const SINGLE_SEGMENT: u8 = 1 << 5;
const DICTIONARY_ID_FLAG: u8 = 0b11;

pub(crate) struct Header {
    pub(crate) single_segment: bool,
    /// Zero for a frame of one segment, which has no window of its own.
    pub(crate) window: u64,
    /// Zero when the frame names none.
    pub(crate) dictionary_id: u32,
    pub(crate) content_size: Option<u64>,
    /// Where the dictionary id is, and how many bytes it has.
    id_at: usize,
    id_len: usize,
}

fn number(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rev()
        .fold(0, |sum, &byte| sum << 8 | u64::from(byte))
}

impl Header {
    /// Reads the header at the start of `bytes`; `None` when they are no
    /// zstd frame or end inside the header.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        if !bytes.starts_with(&MAGIC) {
            return None;
        }
        let descriptor = *bytes.get(4)?;
        let single_segment = descriptor & SINGLE_SEGMENT != 0;
        let mut at = 5;
        let mut window = 0;
        if !single_segment {
            let byte = u64::from(*bytes.get(at)?);
            let base = 1u64 << (10 + (byte >> 3));
            window = base + base / 8 * (byte & 7);
            at += 1;
        }
        let id_at = at;
        let id_len = [0, 1, 2, 4][usize::from(descriptor & DICTIONARY_ID_FLAG)];
        let dictionary_id = number(bytes.get(at..at + id_len)?) as u32;
        at += id_len;
        let size_len = match descriptor >> 6 {
            0 => usize::from(single_segment),
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let mut content_size = None;
        if size_len > 0 {
            let size = number(bytes.get(at..at + size_len)?);
            // Two bytes hold the sizes from 256 on.
            content_size = Some(if size_len == 2 { size + 256 } else { size });
        }
        Some(Self {
            single_segment,
            window,
            dictionary_id,
            content_size,
            id_at,
            id_len,
        })
    }

    /// The same bytes with a header that names no dictionary.
    pub(crate) fn without_dictionary_id(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = bytes.to_vec();
        out[4] &= !DICTIONARY_ID_FLAG;
        out.drain(self.id_at..self.id_at + self.id_len);
        out
    }
}

/// The frame with dictionary id 1 in its header, which the content
/// checksum does not cover. `None` when `frame` is no frame.
pub(crate) fn with_dictionary_id(frame: &[u8]) -> Option<Vec<u8>> {
    let header = Header::parse(frame)?;
    let mut out = header.without_dictionary_id(frame);
    out[4] |= 1;
    out.insert(header.id_at, 1);
    Some(out)
}
