//! Removes what a picture or video says about where, when and with what it was
//! taken, before it leaves this computer. Nothing is encoded again.

/// Why a picture or video could not be cleaned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uncleanable;

/// Returns the file without Exif, XMP and IPTC data; only the orientation stays.
/// Files that are neither pictures nor videos come back unchanged. The content decides, not the name.
///
/// # Errors
/// The file is a picture or video that can hold such data, but is damaged or of a kind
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
    } else if is(0, b"GIF8") {
        gif(&bytes).ok_or(Uncleanable)
    } else if is(4, b"ftyp") && [b"M4A ", b"M4B "].iter().any(|b| is(8, *b)) {
        // shortcut: the title of a recording is sent, until sound files are cleaned too.
        Ok(bytes)
    } else if is(4, b"ftyp")
        || (matches!(bytes.first(), Some(0 | 1))
            && [b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot"]
                .iter()
                .any(|b| is(4, *b)))
    {
        // Old QuickTime files start without a kind. Pictures of another kind
        // than above have no film in them and are refused.
        video(bytes).ok_or(Uncleanable)
    } else if UNKNOWN.iter().any(|magic| bytes.starts_with(magic))
        || is(4, b"JXL ")
        || is(4, b"jP  ")
    {
        Err(Uncleanable)
    } else {
        Ok(bytes)
    }
}

/// TIFF, camera raw and Photoshop files.
const UNKNOWN: [&[u8]; 8] = [
    b"II*\0",
    b"MM\0*",
    b"II+\0",
    b"MM\0+",
    b"IIU\0",
    b"IIRO",
    b"FUJIFILM",
    b"8BPS",
];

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
            0xE0 if body.starts_with(b"JFIF\0") => out.extend(segment),
            0xEE if body.starts_with(b"Adobe") => out.extend(segment),
            0xE2 if body.starts_with(b"ICC_PROFILE\0") => out.extend(segment),
            0xE0..=0xEF | 0xFE => {}
            0xC0..=0xCF | 0xDA..=0xDD => out.extend(segment),
            _ => return None,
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
            b"IEND" => {
                out.extend(chunk);
                return Some(out);
            }
            b"IHDR" | b"PLTE" | b"IDAT" | b"tRNS" | b"cHRM" | b"gAMA" | b"iCCP" | b"sBIT"
            | b"sRGB" | b"cICP" | b"mDCV" | b"cLLI" | b"bKGD" | b"hIST" | b"pHYs" | b"sPLT"
            | b"acTL" | b"fcTL" | b"fdAT" => out.extend(chunk),
            // A small first letter: the picture can be shown without it.
            _ if kind[0].is_ascii_lowercase() => {}
            _ => return None,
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
    let mut out = bytes.get(..12)?.to_vec();
    let mut turned = None;
    let mut at = 12;
    while at < end {
        let len = usize::try_from(little(at + 4)?).ok()?;
        let body = bytes.get(at + 8..at.checked_add(8)?.checked_add(len)?)?;
        let next = (at + 8 + len + len % 2).min(end);
        match &bytes[at..at + 4] {
            b"EXIF" => turned = orientation(body),
            b"VP8 " | b"VP8L" | b"VP8X" | b"ALPH" | b"ANIM" | b"ANMF" | b"ICCP" => {
                out.extend(&bytes[at..next]);
            }
            _ => {}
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

fn gif(bytes: &[u8]) -> Option<Vec<u8>> {
    let table = |flags: u8| {
        if flags & 0x80 == 0 {
            0
        } else {
            6 << (flags & 7)
        }
    };
    // Blocks of up to 255 bytes, the last one is empty.
    let blocks_end = |mut at: usize| loop {
        let len = usize::from(*bytes.get(at)?);
        at += 1 + len;
        if len == 0 {
            return Some(at);
        }
    };
    let mut at = 13 + table(*bytes.get(10)?);
    let mut out = bytes.get(..at)?.to_vec();
    loop {
        let start = at;
        let keep = match *bytes.get(at)? {
            0x2C => {
                at = blocks_end(at + 11 + table(*bytes.get(at + 9)?))?;
                true
            }
            0x21 => {
                let (kind, body) = (*bytes.get(at + 1)?, bytes.get(at + 3..)?);
                at = blocks_end(at + 2)?;
                match kind {
                    // How long a picture stays, and how often all of it repeats.
                    0xF9 => at - start == 8,
                    0xFF => {
                        let known = body.starts_with(b"NETSCAPE") || body.starts_with(b"ANIMEXTS");
                        known && at - start == 19
                    }
                    _ => false,
                }
            }
            0x3B => {
                out.push(0x3B);
                return Some(out);
            }
            _ => return None,
        };
        if keep {
            out.extend(&bytes[start..at]);
        }
    }
}

/// A part of an MP4, QuickTime or HEIF file.
struct Part {
    kind: [u8; 4],
    start: usize,
    body: std::ops::Range<usize>,
}

impl Part {
    /// Other parts point into the file by position, so the length stays.
    fn clear(&self, bytes: &mut [u8]) {
        bytes[self.start + 4..self.start + 8].copy_from_slice(b"free");
        bytes[self.body.clone()].fill(0);
    }
}

fn parts(bytes: &[u8], range: std::ops::Range<usize>) -> Option<Vec<Part>> {
    let mut found = Vec::new();
    let (mut at, to) = (range.start, range.end);
    while at < to {
        let kind = bytes.get(at + 4..at + 8)?.try_into().ok()?;
        let (head, len) = match number(&bytes[at..at + 4]) {
            // Only the last part of a file may say that it ends with it.
            0 if to == bytes.len() => (8, to - at),
            1 => (16, number(bytes.get(at + 8..at + 16)?)),
            len => (8, len),
        };
        let end = at
            .checked_add(len)
            .filter(|end| len >= head && *end <= to)?;
        found.push(Part {
            kind,
            start: at,
            body: at + head..end,
        });
        at = end;
    }
    Some(found)
}

fn part<'a>(parts: &'a [Part], kind: &[u8; 4]) -> Option<&'a Part> {
    parts.iter().find(|part| part.kind == *kind)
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

/// The orientation is no Exif data here, so all of that can go.
fn heif(mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let mut meta = None;
    let top = parts(&bytes, 0..bytes.len())?;
    for part in &top {
        match &part.kind {
            b"meta" if meta.is_none() => meta = Some(part.body.clone()),
            b"ftyp" | b"mdat" => {}
            // A sequence of pictures, which describes itself like a video.
            b"moov" | b"meta" => return None,
            // XMP, or the video of a moving photo.
            _ => part.clear(&mut bytes),
        }
    }
    let meta = meta?;
    let meta = parts(&bytes, meta.start + 4..meta.end)?;
    for part in &meta {
        if !matches!(
            &part.kind,
            b"hdlr" | b"pitm" | b"iinf" | b"iloc" | b"iprp" | b"iref" | b"idat" | b"dinf" | b"grpl"
        ) {
            part.clear(&mut bytes);
        }
    }

    let info = &part(&meta, b"iinf")?.body;
    let skip = if *bytes.get(info.start)? == 0 { 6 } else { 8 };
    let (mut pictures, mut exif) = (Vec::new(), Vec::new());
    for Part { kind, body, .. } in parts(&bytes, info.start + skip..info.end)? {
        let entry = &bytes[body];
        let id_len = match entry.first()? {
            2 => 2,
            3 => 4,
            _ => return None,
        };
        let id = number(entry.get(4..4 + id_len)?);
        let item = entry.get(6 + id_len..10 + id_len)?;
        match item {
            _ if kind != *b"infe" => return None,
            b"hvc1" | b"av01" | b"avc1" | b"jpeg" | b"grid" | b"iden" | b"iovl" | b"tmap" => {
                pictures.push(id);
            }
            b"Exif" => exif.push(id),
            _ => {}
        }
    }

    let (mut keep, mut other, mut located) = (Vec::new(), Vec::new(), 0);
    let table = bytes[part(&meta, b"iloc")?.body.clone()].to_vec();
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
        let picture = pictures.contains(&id);
        located += usize::from(picture);
        match method {
            0 => {}
            1 => base = base.checked_add(part(&meta, b"idat")?.body.start)?,
            _ if picture => return None,
            _ => {}
        }
        if picture && elsewhere {
            return None;
        }
        for _ in 0..read.take(2)? {
            if version > 0 {
                read.take(size(0))?;
            }
            let start = base.checked_add(read.take(size(12))?)?;
            let len = read.take(size(8))?;
            // No length means everything up to the end of the file.
            let end = start.checked_add(len).filter(|_| len > 0 || !picture)?;
            if picture {
                keep.push(start..end);
            } else {
                other.push((start..end, exif.contains(&id)));
            }
        }
    }
    // Everything goes that belongs to no picture.
    keep.sort_by_key(|range| range.start);
    let data = top.iter().chain(&meta);
    let data: Vec<_> = data
        .filter(|part| matches!(&part.kind, b"mdat" | b"idat"))
        .collect();
    let sound = |range: &std::ops::Range<usize>| {
        data.iter()
            .any(|part| part.body.start <= range.start && range.end <= part.body.end)
            && !other
                .iter()
                .any(|(other, _)| other.start < range.end && range.start < other.end)
    };
    if located != pictures.len() || !keep.iter().all(sound) {
        return None;
    }
    for part in &data {
        let mut at = part.body.start;
        for range in &keep {
            if at < range.start {
                bytes[at..range.start.min(part.body.end)].fill(0);
            }
            at = at.max(range.end);
            if at >= part.body.end {
                break;
            }
        }
        if at < part.body.end {
            bytes[at..part.body.end].fill(0);
        }
    }
    for (range, _) in other.into_iter().filter(|(_, exif)| *exif) {
        // Four bytes of offset, then Exif data without entries.
        if let Some(part) = bytes.get_mut(range)?.get_mut(4..12) {
            part.copy_from_slice(b"MM\0*\0\0\0\x08");
        }
    }
    Some(bytes)
}

/// The box of 360 degree videos that tells players how to show them.
const SPHERE: &[u8] = b"\xff\xcc\x82\x63\xf8\x55\x4a\x93\x88\x14\x58\x7a\x02\x52\x1f\xdd";

/// Overwrites everything in MP4, QuickTime and 3GP files that is not needed to
/// play picture and sound: descriptions, dates and tracks with positions.
fn video(mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let top = parts(&bytes, 0..bytes.len())?;
    let mut tracks = 0;
    let mut hidden = Vec::new();
    for part in &top {
        match &part.kind {
            b"ftyp" | b"styp" | b"mdat" | b"wide" | b"sidx" | b"ssix" | b"pdin" | b"mfra" => {}
            b"moov" => {
                for part in parts(&bytes, part.body.clone())? {
                    match &part.kind {
                        b"mvhd" => clear_dates(&mut bytes, &part)?,
                        b"mvex" | b"iods" => {}
                        b"trak" => {
                            tracks += 1;
                            if let Some(samples) = clean_track(&mut bytes, &part)? {
                                hidden.extend(samples);
                                part.clear(&mut bytes);
                            }
                        }
                        _ => part.clear(&mut bytes),
                    }
                }
            }
            b"moof" => {
                for part in parts(&bytes, part.body.clone())? {
                    match &part.kind {
                        b"mfhd" => {}
                        b"traf" => {
                            for part in parts(&bytes, part.body)? {
                                if !matches!(
                                    &part.kind,
                                    b"tfhd" | b"tfdt" | b"trun" | b"sbgp" | b"sgpd" | b"subs"
                                ) {
                                    part.clear(&mut bytes);
                                }
                            }
                        }
                        _ => part.clear(&mut bytes),
                    }
                }
            }
            _ => part.clear(&mut bytes),
        }
    }
    // The samples of a track in fragments are not looked up.
    if tracks == 0 || (!hidden.is_empty() && part(&top, b"moof").is_some()) {
        return None;
    }
    for range in hidden {
        let mut media = top.iter().filter(|part| part.kind == *b"mdat");
        if !media.any(|m| m.body.start <= range.start && range.end <= m.body.end) {
            return None;
        }
        bytes[range].fill(0);
    }
    Some(bytes)
}

/// Overwrites when it was made and changed.
fn clear_dates(bytes: &mut [u8], part: &Part) -> Option<()> {
    let body = &mut bytes[part.body.clone()];
    let len = if *body.first()? == 0 { 8 } else { 16 };
    body.get_mut(4..4 + len)?.fill(0);
    Some(())
}

/// Cleans a track with picture or sound. Of any other track, which may hold
/// the way that was taken, it returns where its content is.
fn clean_track(bytes: &mut [u8], track: &Part) -> Option<Option<Vec<std::ops::Range<usize>>>> {
    let mut media = None;
    for part in parts(bytes, track.body.clone())? {
        match &part.kind {
            b"tkhd" => clear_dates(bytes, &part)?,
            b"mdia" => media = Some(part.body),
            b"edts" | b"tref" | b"tapt" | b"load" | b"clip" | b"matt" => {}
            b"uuid" if bytes[part.body.clone()].starts_with(SPHERE) => {}
            _ => part.clear(bytes),
        }
    }
    let media = parts(bytes, media?)?;
    for part in &media {
        match &part.kind {
            b"mdhd" => clear_dates(bytes, part)?,
            b"hdlr" | b"minf" | b"elng" => {}
            _ => part.clear(bytes),
        }
    }
    let handler = &mut bytes[part(&media, b"hdlr")?.body.clone()];
    // The name of the program or camera.
    if let Some(name) = handler.get_mut(24..) {
        name.fill(0);
    }
    match handler.get(8..12)? {
        b"vide" | b"soun" | b"auxv" | b"tmcd" => Some(None),
        // Subtitles belong to the film, but drones write positions there.
        b"text" | b"sbtl" | b"subt" | b"clcp" => None,
        _ => {
            let info = parts(bytes, part(&media, b"minf")?.body.clone())?;
            let tables = parts(bytes, part(&info, b"stbl")?.body.clone())?;
            samples(bytes, &tables).map(Some)
        }
    }
}

/// Where the content of a track is in the file.
fn samples(bytes: &[u8], tables: &[Part]) -> Option<Vec<std::ops::Range<usize>>> {
    // Four bytes of version and flags come first.
    let table = |kind| Some(Reader(bytes[part(tables, kind)?.body.clone()].get(4..)?));
    let mut sizes = table(b"stsz")?;
    let same_size = sizes.take(4)?;
    let mut left = sizes.take(4)?;
    let mut runs = table(b"stsc")?;
    let (mut offsets, wide) = match table(b"stco") {
        Some(offsets) => (offsets, 4),
        None => (table(b"co64")?, 8),
    };
    // From which chunk on there are how many samples in each.
    let runs = (0..runs.take(4)?)
        .map(|_| Some((runs.take(4)?, runs.take(4)?, runs.take(4)?)))
        .collect::<Option<Vec<_>>>()?;
    let mut found = Vec::new();
    for chunk in 1..=offsets.take(4)? {
        let (_, per_chunk, _) = *runs.iter().rfind(|(first, ..)| *first <= chunk)?;
        let start = offsets.take(wide)?;
        left = left.checked_sub(per_chunk)?;
        let mut len = 0_usize;
        if same_size > 0 {
            len = same_size.checked_mul(per_chunk)?;
        } else {
            for _ in 0..per_chunk {
                len = len.checked_add(sizes.take(4)?)?;
            }
        }
        found.push(start..start.checked_add(len)?);
    }
    (left == 0).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHOTO: &[u8] = include_bytes!("../tests/data/photo-with-place.jpg");
    /// The place in Exif as written by the camera, and in XMP.
    const EXIF_PLACE: &[u8] = b"PLACE-IN-EXIF";
    const XMP_PLACE: &[u8] = b"exif:GPSLatitude";
    /// Made with ffmpeg: a place, a camera and a date, and a third track with places.
    const MP4: &[u8] = include_bytes!("../tests/data/video-with-place.mp4");
    const MOV: &[u8] = include_bytes!("../tests/data/video-with-place.mov");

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

    fn webp_with_place() -> Vec<u8> {
        let picture = pixels(PHOTO);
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
        webp
    }

    fn png_with_place() -> Vec<u8> {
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
        png
    }

    #[test]
    fn png_and_webp_lose_it_too() {
        let picture = pixels(PHOTO);
        let png = png_with_place();
        let clean = remove_picture_details(png.clone()).unwrap();
        assert!(has(&png, EXIF_PLACE) && !has(&clean, EXIF_PLACE) && !has(&clean, XMP_PLACE));
        assert_eq!(pixels(&clean), picture);
        let at = clean.windows(4).position(|w| w == b"eXIf").unwrap();
        assert_eq!(orientation(&clean[at + 4..]), Some(6));

        let webp = webp_with_place();
        let clean = remove_picture_details(webp.clone()).unwrap();
        assert!(has(&webp, EXIF_PLACE) && !has(&clean, EXIF_PLACE) && !has(&clean, XMP_PLACE));
        assert_eq!(pixels(&clean), picture);
        let at = clean.windows(4).position(|w| w == b"EXIF").unwrap();
        assert_eq!(orientation(&clean[at + 8..]), Some(6));
    }

    fn heic_with_place() -> Vec<u8> {
        let wrap = |kind: &[u8; 4], body: &[u8]| {
            let len = u32::try_from(body.len() + 8).unwrap().to_be_bytes();
            [&len[..], kind, body].concat()
        };
        let wide = |kind: &[u8; 4], body: &[u8]| {
            let len = u64::try_from(body.len() + 16).unwrap().to_be_bytes();
            [&[0, 0, 0, 1], &kind[..], &len, body].concat()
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
            let xml = wrap(b"xml ", XMP_PLACE);
            let meta = [&[0; 4], &info[..], &wrap(b"iloc", &places), &xml].concat();
            let data = [b"PICTURE", &details[..]].concat();
            let start = [wrap(b"ftyp", b"heic\0\0\0\0"), wrap(b"meta", &meta)].concat();
            let at = start.len() + 8 + 7;
            (
                [start, wrap(b"mdat", &data), wide(b"mpvd", EXIF_PLACE)].concat(),
                at,
            )
        };
        file(file(7).1).0
    }

    #[test]
    fn heic_keeps_its_length_and_its_picture() {
        let photo = heic_with_place();
        let clean = remove_picture_details(photo.clone()).unwrap();
        assert!(has(&photo, EXIF_PLACE) && !has(&clean, EXIF_PLACE));
        assert!(has(&photo, XMP_PLACE) && !has(&clean, XMP_PLACE));
        assert!(has(&clean, b"PICTURE"));
        let kinds = parts(&clean, 0..clean.len()).unwrap();
        let kinds: Vec<_> = kinds.iter().map(|part| part.kind).collect();
        assert_eq!(kinds, [*b"ftyp", *b"meta", *b"mdat", *b"free"]);
        assert_eq!(clean.len(), photo.len());
    }

    #[test]
    fn damaged_pictures_are_reported_and_other_files_stay() {
        let tiny_webp = b"RIFF\x03\0\0\0WEBPVP8 ";
        for bad in [
            &PHOTO[..PHOTO.len() / 2],
            &PHOTO[..30],
            b"II*\0raw photo",
            tiny_webp,
        ] {
            assert_eq!(remove_picture_details(bad.to_vec()), Err(Uncleanable));
        }
        for other in [&b""[..], b"text", b"Get free text", b"OggS"] {
            assert_eq!(remove_picture_details(other.to_vec()), Ok(other.to_vec()));
        }
    }

    fn gif_with_place() -> Vec<u8> {
        let block = |head: &[u8], body: &[u8]| {
            let len = [u8::try_from(body.len()).unwrap()];
            [head, &len, body, &[0]].concat()
        };
        let picture = b"\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x4C\x01\0";
        [
            b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xFF\xFF\xFF",
            &b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\0\0\0"[..],
            &block(b"\x21\xFF\x0BXMP DataXMP", XMP_PLACE),
            &block(b"\x21\xFE", EXIF_PLACE),
            b"\x21\xF9\x04\0\x0A\0\0\0",
            picture,
            b"\x21\xF9\x04\0\x0A\0\0\0",
            picture,
            b"\x3B",
            EXIF_PLACE,
        ]
        .concat()
    }

    #[test]
    fn a_gif_keeps_moving() {
        let frames = |bytes: &[u8]| {
            use image::AnimationDecoder;
            let gif = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes.to_vec()));
            let frames = gif.unwrap().into_frames().collect_frames().unwrap();
            frames
                .iter()
                .map(|f| (f.delay(), f.buffer().clone()))
                .collect::<Vec<_>>()
        };
        let gif = gif_with_place();
        let clean = remove_picture_details(gif.clone()).unwrap();
        assert!(!has(&clean, EXIF_PLACE) && !has(&clean, XMP_PLACE));
        assert!(has(&clean, b"NETSCAPE2.0"));
        assert_eq!(frames(&clean).len(), 2);
        assert_eq!(frames(&clean), frames(&gif));
    }

    /// The third track turned from subtitles into data, as action cameras write it.
    fn with_data_track(video: &[u8]) -> Vec<u8> {
        let mut video = video.to_vec();
        let at = video
            .windows(12)
            .position(|w| {
                w.starts_with(&[0; 4]) && [b"sbtl", b"text"].iter().any(|k| w[8..] == **k)
            })
            .unwrap();
        video[at + 8..at + 12].copy_from_slice(b"meta");
        video
    }

    #[test]
    fn videos_keep_only_picture_and_sound() {
        for video in [MP4, MOV] {
            assert_eq!(remove_picture_details(video.to_vec()), Err(Uncleanable));
            let video = with_data_track(video);
            let clean = remove_picture_details(video.clone()).unwrap();
            assert_eq!(clean.len(), video.len());
            for gone in [&b"PLACE-CAM"[..], b"PLACE-PHONE", b"PLACE-IN-TRACK"] {
                assert!(has(&video, gone) && !has(&clean, gone));
            }
            assert!(!has(&clean, b"48.208") && !has(&clean, b"loci"));
            assert_eq!(remove_picture_details(clean.clone()), Ok(clean.clone()));

            // Picture and sound are the same bytes at the same position.
            let kept = |bytes: &[u8]| {
                let top = parts(bytes, 0..bytes.len()).unwrap();
                let film = parts(bytes, part(&top, b"moov").unwrap().body.clone()).unwrap();
                let date = &bytes[film[0].body.clone()][4..12];
                let mut all = Vec::new();
                for track in film.iter().filter(|part| part.kind == *b"trak").take(2) {
                    let mut within = track.body.clone();
                    for kind in [b"mdia", b"minf", b"stbl"] {
                        let inner = parts(bytes, within).unwrap();
                        within = part(&inner, kind).unwrap().body.clone();
                    }
                    let tables = parts(bytes, within.clone()).unwrap();
                    all.push(bytes[within].to_vec());
                    let places = samples(bytes, &tables).unwrap();
                    all.extend(places.into_iter().map(|place| bytes[place].to_vec()));
                }
                (all, date.to_vec())
            };
            assert_eq!(kept(&clean).0, kept(&video).0);
            assert_ne!(kept(&video).1, [0; 8]);
            assert_eq!(kept(&clean).1, [0; 8]);
        }
    }

    #[test]
    fn damaged_files_never_panic_or_keep_a_place_unnoticed() {
        let files = [
            PHOTO.to_vec(),
            png_with_place(),
            webp_with_place(),
            gif_with_place(),
            heic_with_place(),
            with_data_track(MP4),
            with_data_track(MOV),
        ];
        // Not the places in the third track of the videos: when the file points
        // to other bytes for them, nobody can tell where they are.
        let places = [EXIF_PLACE, XMP_PLACE, b"PLACE-CAM", b"PLACE-PHONE"];
        let check = |bytes: Vec<u8>, what: &str| {
            if let Ok(clean) = remove_picture_details(bytes) {
                for place in places {
                    assert!(!has(&clean, place), "{what}");
                }
            }
        };
        let mut random = 1_u64;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            usize::try_from(random % u64::try_from(below).unwrap()).unwrap()
        };
        for (number, file) in files.iter().enumerate() {
            for len in 0..file.len() {
                check(file[..len].to_vec(), &format!("file {number} cut at {len}"));
            }
            for round in 0..2000 {
                let mut bytes = file.clone();
                let mut changes = Vec::new();
                for _ in 0..=next(3) {
                    // Without its first bytes nobody takes it for a picture.
                    let at = 12 + next(file.len() - 12);
                    bytes[at] = [0, 1, 0xFF, u8::try_from(next(256)).unwrap()][next(4)];
                    changes.push((at, bytes[at]));
                }
                check(bytes, &format!("file {number} round {round}: {changes:?}"));
            }
        }
    }
}
