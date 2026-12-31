//! Removes what a picture says about where, when and with what it was taken,
//! before it leaves this computer. The picture itself is not encoded again.

/// Why a picture could not be cleaned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uncleanable;

/// Returns the file without Exif, XMP and IPTC data; only the orientation stays.
/// Files that are no pictures come back unchanged. The content decides, not the name.
///
/// # Errors
/// The file is a picture that can hold such data, but is damaged or of a kind
/// this function cannot change.
pub fn remove_picture_details(bytes: Vec<u8>) -> Result<Vec<u8>, Uncleanable> {
    let is = |at: usize, magic: &[u8]| bytes.get(at..at + magic.len()) == Some(magic);
    if is(0, &[0xFF, 0xD8, 0xFF]) {
        jpeg(&bytes).ok_or(Uncleanable)
    } else if is(0, PNG) {
        png(&bytes).ok_or(Uncleanable)
    } else if is(0, b"RIFF") && is(8, b"WEBP") {
        webp(&bytes).ok_or(Uncleanable)
    } else if is(4, b"ftyp")
        && [b"heic", b"heix", b"heif", b"mif1", b"avif"]
            .iter()
            .any(|b| is(8, *b))
    {
        heif(bytes).ok_or(Uncleanable)
    } else if is(0, b"II*\0") // TIFF and most camera raw formats
        || is(0, b"MM\0*")
        || is(0, b"8BPS")
        || is(4, b"JXL ")
        || (is(4, b"ftyp") && [b"msf1", b"hevc", b"avis", b"crx "].iter().any(|b| is(8, *b)))
    {
        Err(Uncleanable)
    } else {
        Ok(bytes)
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn number(bytes: &[u8]) -> usize {
    bytes.iter().fold(0, |n, b| n << 8 | usize::from(*b))
}

/// The orientation in Exif data, if it is another one than upright.
fn orientation(exif: &[u8]) -> Option<u8> {
    let tiff = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
    let little = match tiff.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let read = |at: usize, len: usize| {
        let mut raw = tiff.get(at..at.checked_add(len)?)?.to_vec();
        if little {
            raw.reverse();
        }
        Some(number(&raw))
    };
    let ifd = read(4, 4)?;
    (0..read(ifd, 2)?)
        .map(|i| ifd + 2 + i * 12)
        .find(|&entry| read(entry, 2) == Some(0x0112))
        .and_then(|entry| u8::try_from(read(entry + 8, 2)?).ok())
        .filter(|o| (2..=8).contains(o))
}

/// Exif data with nothing but the orientation.
fn only_orientation(orientation: u8) -> Vec<u8> {
    let mut tiff = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0".to_vec();
    tiff.push(orientation);
    tiff.extend([0; 6]);
    tiff
}

fn jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = vec![0xFF, 0xD8];
    let mut turned = None;
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        // Any number of 0xFF may stand before a marker.
        while *bytes.get(at + 1)? == 0xFF {
            at += 1;
        }
        let marker = bytes[at + 1];
        if marker == 0xD9 {
            // More pictures or a video may follow, each with its own details.
            out.extend([0xFF, 0xD9]);
            break;
        }
        let len = number(bytes.get(at + 2..at + 4)?);
        let segment = bytes.get(at..at + 2 + len)?;
        let body = segment.get(4..)?;
        at += segment.len();
        match marker {
            0xE1 if body.starts_with(b"Exif\0") => turned = turned.or(orientation(body)),
            // JFIF, colour profile and Adobe's colour transform are needed to show it.
            0xE0 | 0xEE => out.extend(segment),
            0xE2 if body.starts_with(b"ICC_PROFILE\0") => out.extend(segment),
            0xE1..=0xEF | 0xFE => {}
            _ => out.extend(segment),
        }
        if marker == 0xDA {
            let start = at;
            while !matches!((bytes.get(at)?, bytes.get(at + 1)?), (0xFF, m) if !matches!(m, 0 | 0xD0..=0xD7 | 0xFF))
            {
                at += 1;
            }
            out.extend(&bytes[start..at]);
        }
    }
    if let Some(turned) = turned {
        let mut exif = b"Exif\0\0".to_vec();
        exif.extend(only_orientation(turned));
        let len = u16::try_from(exif.len() + 2).ok()?.to_be_bytes();
        // JFIF has to stay the first segment.
        let jfif = out.get(2..4) == Some(&[0xFF, 0xE0]);
        let first = if jfif { 4 + number(&out[4..6]) } else { 2 };
        let segment = [&[0xFF, 0xE1], &len[..], &exif].concat();
        out.splice(first..first, segment);
    }
    Some(out)
}

fn png(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = PNG.to_vec();
    let mut at = PNG.len();
    loop {
        let len = number(bytes.get(at..at + 4)?);
        let chunk = bytes.get(at..at.checked_add(len)?.checked_add(12)?)?;
        let (kind, body) = (&chunk[4..8], &chunk[8..8 + len]);
        at += chunk.len();
        match kind {
            b"eXIf" => {
                if let Some(turned) = orientation(body) {
                    let mut chunk = b"eXIf".to_vec();
                    chunk.extend(only_orientation(turned));
                    out.extend(u32::try_from(chunk.len() - 4).ok()?.to_be_bytes());
                    out.extend(&chunk);
                    out.extend(crc32(&chunk).to_be_bytes());
                }
            }
            b"tEXt" | b"zTXt" | b"iTXt" | b"tIME" => {}
            b"IEND" => {
                out.extend(chunk);
                return Some(out);
            }
            _ => out.extend(chunk),
        }
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 * (crc & 1))
        })
    })
}

fn webp(bytes: &[u8]) -> Option<Vec<u8>> {
    let little = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let end = usize::try_from(little(4)?).ok()?.checked_add(8)?;
    let bytes = bytes.get(..end)?;
    let mut out = bytes[..12].to_vec();
    let mut turned = None;
    let mut at = 12;
    while at < end {
        let len = usize::try_from(little(at + 4)?).ok()?;
        let body = bytes.get(at + 8..at.checked_add(8)?.checked_add(len)?)?;
        let next = (at + 8 + len + len % 2).min(end);
        match &bytes[at..at + 4] {
            b"EXIF" => turned = orientation(body),
            b"XMP " => {}
            _ => out.extend(&bytes[at..next]),
        }
        at = next;
    }
    // Only this header says that there are details.
    if out.get(12..16) == Some(b"VP8X") {
        *out.get_mut(20)? &= !0b1100;
        if let Some(turned) = turned {
            out[20] |= 0b1000;
            let exif = only_orientation(turned);
            out.extend(b"EXIF");
            out.extend(u32::try_from(exif.len()).ok()?.to_le_bytes());
            out.extend(exif);
        }
    }
    let size = u32::try_from(out.len() - 8).ok()?;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Some(out)
}

/// Kind and range of the content of each box in `from..to`.
fn boxes(bytes: &[u8], from: usize, to: usize) -> Option<Vec<([u8; 4], std::ops::Range<usize>)>> {
    let mut found = Vec::new();
    let mut at = from;
    while at < to {
        let kind = bytes.get(at + 4..at + 8)?.try_into().ok()?;
        let (head, len) = match number(&bytes[at..at + 4]) {
            0 => (8, to - at),
            1 => (16, number(bytes.get(at + 8..at + 16)?)),
            len => (8, len),
        };
        let end = at
            .checked_add(len)
            .filter(|end| len >= head && *end <= to)?;
        found.push((kind, at + head..end));
        at = end;
    }
    Some(found)
}

/// Reads numbers of different length one after another.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Option<usize> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(number(head))
    }
}

/// HEIC and AVIF point to their parts by position in the file, so the details
/// are overwritten and the length stays. The orientation is no Exif data here.
fn heif(mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let mut meta = None;
    for (kind, body) in boxes(&bytes, 0, bytes.len())? {
        match &kind {
            b"meta" => meta = Some(body),
            b"ftyp" | b"mdat" | b"free" | b"skip" => {}
            // A sequence of pictures, which describes itself like a video.
            b"moov" => return None,
            // XMP, or the video of a moving photo.
            _ => {
                bytes[body.start - 4..body.start].copy_from_slice(b"free");
                bytes[body].fill(0);
            }
        }
    }
    let meta = meta?;
    let parts = boxes(&bytes, meta.start + 4, meta.end)?;
    let part = |kind: &[u8; 4]| {
        parts
            .iter()
            .find(|(k, _)| k == kind)
            .map(|(_, r)| r.clone())
    };

    let info = part(b"iinf")?;
    let skip = if *bytes.get(info.start)? == 0 { 6 } else { 8 };
    let mut details = Vec::new();
    for (kind, body) in boxes(&bytes, info.start + skip, info.end)? {
        let entry = &bytes[body];
        let id_len = match entry.first()? {
            2 => 2,
            3 => 4,
            _ => return None,
        };
        let id = number(entry.get(4..4 + id_len)?);
        let item = entry.get(6 + id_len..10 + id_len)?;
        if &kind == b"infe" && (item == b"Exif" || item == b"mime" || item == b"uri ") {
            details.push((id, item == b"Exif"));
        }
    }
    if details.is_empty() {
        return Some(bytes);
    }

    let mut ranges = Vec::new();
    let mut located = 0;
    let at = part(b"iloc")?;
    let table = bytes[at].to_vec();
    let version = *table.first()?;
    let mut read = Reader(table.get(4..)?);
    let sizes = read.take(2)?;
    let size = |shift: usize| sizes >> shift & 15;
    let wide = if version == 2 { 4 } else { 2 };
    for _ in 0..read.take(wide)? {
        let id = read.take(wide)?;
        let method = if version > 0 { read.take(2)? & 15 } else { 0 };
        let elsewhere = read.take(2)? != 0;
        let mut base = read.take(size(4))?;
        let detail = details.iter().find(|(detail, _)| *detail == id);
        if detail.is_some() {
            located += 1;
            match method {
                0 => {}
                1 => base += part(b"idat")?.start,
                _ => return None,
            }
            if elsewhere {
                return None;
            }
        }
        for _ in 0..read.take(2)? {
            if version > 0 {
                read.take(size(0))?;
            }
            let start = base.checked_add(read.take(size(12))?)?;
            let len = read.take(size(8))?;
            if let Some((_, exif)) = detail {
                // No length means everything up to the end of the file.
                let end = start.checked_add(len).filter(|_| len > 0)?;
                ranges.push((start..end, *exif));
            }
        }
    }
    if located != details.len() {
        return None;
    }
    for (range, exif) in ranges {
        let part = bytes.get_mut(range)?;
        part.fill(if exif { 0 } else { b' ' });
        // Four bytes of offset, then Exif data without entries.
        if let Some(empty) = part.get_mut(4..12).filter(|_| exif) {
            empty.copy_from_slice(b"MM\0*\0\0\0\x08");
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHOTO: &[u8] = include_bytes!("../tests/data/photo-with-place.jpg");
    /// The place in Exif as written by the camera, and in XMP.
    const EXIF_PLACE: &[u8] = b"PLACE-IN-EXIF";
    const XMP_PLACE: &[u8] = b"exif:GPSLatitude";

    fn has(bytes: &[u8], what: &[u8]) -> bool {
        bytes.windows(what.len()).any(|w| w == what)
    }

    fn pixels(bytes: &[u8]) -> image::DynamicImage {
        image::load_from_memory(bytes).unwrap()
    }

    /// Exif data from a real file, turned by 90 degrees and with a place.
    fn exif() -> &'static [u8] {
        let at = PHOTO.windows(6).position(|w| w == b"Exif\0\0").unwrap();
        let len = number(&PHOTO[at - 2..at]) - 2;
        &PHOTO[at + 6..at + len]
    }

    #[test]
    fn a_photo_loses_its_place_but_not_a_pixel_and_stays_upright() {
        assert!(has(PHOTO, EXIF_PLACE) && has(PHOTO, XMP_PLACE) && has(PHOTO, b"8BIM"));
        assert_eq!(orientation(exif()), Some(6));
        // A second picture after the end, as phones write it.
        let double = [PHOTO, PHOTO].concat();
        let clean = remove_picture_details(double).unwrap();
        for gone in [EXIF_PLACE, XMP_PLACE, b"8BIM"] {
            assert!(!has(&clean, gone));
        }
        assert!(has(&clean, b"ICC_PROFILE"), "colours stay right");
        assert!(clean.len() < PHOTO.len());
        assert_eq!(pixels(&clean), pixels(PHOTO));
        let at = clean.windows(6).position(|w| w == b"Exif\0\0").unwrap();
        assert_eq!(orientation(&clean[at..]), Some(6));
        assert_eq!(remove_picture_details(clean.clone()), Ok(clean));
    }

    #[test]
    fn png_and_webp_lose_it_too() {
        let mut plain = std::io::Cursor::new(Vec::new());
        let picture = pixels(PHOTO);
        picture
            .write_to(&mut plain, image::ImageFormat::Png)
            .unwrap();
        let mut png = plain.into_inner();
        let end = png.len() - 12;
        for (kind, body) in [(b"eXIf", exif()), (b"iTXt", XMP_PLACE)] {
            let chunk = [&kind[..], body].concat();
            let len = u32::try_from(body.len()).unwrap().to_be_bytes();
            let chunk = [&len[..], &chunk, &crc32(&chunk).to_be_bytes()].concat();
            png.splice(end..end, chunk);
        }
        let clean = remove_picture_details(png.clone()).unwrap();
        assert!(has(&png, EXIF_PLACE) && !has(&clean, EXIF_PLACE) && !has(&clean, XMP_PLACE));
        assert_eq!(pixels(&clean), picture);
        let at = clean.windows(4).position(|w| w == b"eXIf").unwrap();
        assert_eq!(orientation(&clean[at + 4..]), Some(6));

        let mut plain = std::io::Cursor::new(Vec::new());
        picture
            .write_to(&mut plain, image::ImageFormat::WebP)
            .unwrap();
        let plain = plain.into_inner();
        let (w, h) = (picture.width() - 1, picture.height() - 1);
        let mut head = vec![0b1100, 0, 0, 0];
        head.extend(&w.to_le_bytes()[..3]);
        head.extend(&h.to_le_bytes()[..3]);
        let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
        for (kind, body) in [
            (b"VP8X", &head[..]),
            (b"EXIF", exif()),
            (b"XMP ", XMP_PLACE),
        ] {
            webp.extend(kind);
            webp.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
            webp.extend(body);
            webp.resize(webp.len().next_multiple_of(2), 0);
        }
        webp.extend(&plain[12..]);
        let size = u32::try_from(webp.len() - 8).unwrap();
        webp[4..8].copy_from_slice(&size.to_le_bytes());
        let clean = remove_picture_details(webp.clone()).unwrap();
        assert!(has(&webp, EXIF_PLACE) && !has(&clean, EXIF_PLACE) && !has(&clean, XMP_PLACE));
        assert_eq!(pixels(&clean), picture);
        let at = clean.windows(4).position(|w| w == b"EXIF").unwrap();
        assert_eq!(orientation(&clean[at + 8..]), Some(6));
    }

    #[test]
    fn heic_keeps_its_length_and_its_picture() {
        let wrap = |kind: &[u8; 4], body: &[u8]| {
            let len = u32::try_from(body.len() + 8).unwrap().to_be_bytes();
            [&len[..], kind, body].concat()
        };
        let item = |id: u8, kind: &[u8; 4]| {
            wrap(
                b"infe",
                &[&[2, 0, 0, 0, 0, id, 0, 0], &kind[..], b"\0"].concat(),
            )
        };
        let file = |exif_at: usize| {
            let details = [&[0; 4], exif()].concat();
            let items = [item(1, b"hvc1"), item(2, b"Exif")].concat();
            let info = wrap(b"iinf", &[&[0, 0, 0, 0, 0, 2], &items[..]].concat());
            let mut places = vec![0, 0, 0, 0, 0x44, 0, 0, 2];
            for (id, at, len) in [(1, exif_at - 7, 7), (2, exif_at, details.len())] {
                places.extend([0, id, 0, 0, 0, 1]);
                places.extend(u32::try_from(at).unwrap().to_be_bytes());
                places.extend(u32::try_from(len).unwrap().to_be_bytes());
            }
            let meta = [&[0; 4], &info[..], &wrap(b"iloc", &places)].concat();
            let data = [b"PICTURE", &details[..]].concat();
            let start = [wrap(b"ftyp", b"heic\0\0\0\0"), wrap(b"meta", &meta)].concat();
            let at = start.len() + 8 + 7;
            (
                [start, wrap(b"mdat", &data), wrap(b"mpvd", EXIF_PLACE)].concat(),
                at,
            )
        };
        let (photo, _) = file(file(7).1);
        let clean = remove_picture_details(photo.clone()).unwrap();
        assert!(has(&photo, EXIF_PLACE) && !has(&clean, EXIF_PLACE));
        assert!(has(&clean, b"PICTURE"));
        assert_eq!(clean.len(), photo.len());
    }

    #[test]
    fn damaged_pictures_are_reported_and_other_files_stay() {
        for bad in [&PHOTO[..PHOTO.len() / 2], &PHOTO[..30], b"II*\0raw photo"] {
            assert_eq!(remove_picture_details(bad.to_vec()), Err(Uncleanable));
        }
        for other in [&b""[..], b"text", b"GIF89a..", b"OggS"] {
            assert_eq!(remove_picture_details(other.to_vec()), Ok(other.to_vec()));
        }
    }
}
