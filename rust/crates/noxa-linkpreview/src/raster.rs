//! Bounded raster image decoding, progressive JPEG scan limiting, bilinear
//! downscaling, and JPEG data-URL re-encoding.

use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};

use crate::{Error, MAX_THUMBNAIL_BYTES};

/// Bounds progressive JPEG decoding work. Each scan revisits the image's
/// blocks, so tiny repeated scans in a 2 MiB file would otherwise multiply
/// decode CPU far beyond the pixel and byte limits.
pub const MAX_JPEG_SCANS: usize = 64;

const MAX_DIMENSION: u32 = 4096;
const MAX_PIXELS: u64 = 4 * 1024 * 1024;
const MAX_THUMBNAIL_DIM: u32 = 640;
const JPEG_QUALITY: u8 = 75;

/// Walks JPEG marker segments and reports whether the stream is well formed up
/// to its scans and contains at most `limit` SOS (`0xFF 0xDA`) segments.
pub fn jpeg_scans_within(data: &[u8], limit: usize) -> bool {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return false;
    }
    let mut scans = 0usize;
    let mut i = 2usize;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return false;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            // fill byte
            i += 1;
            continue;
        }
        if marker == 0xD9 {
            // EOI
            return true;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        let length = ((data[i + 2] as usize) << 8) | (data[i + 3] as usize);
        if length < 2 || i + 2 + length > data.len() {
            return false;
        }
        i += 2 + length;
        if marker != 0xDA {
            continue;
        }
        scans += 1;
        if scans > limit {
            return false;
        }
        // Skip entropy-coded data: inside it 0xFF is only followed by a
        // stuffed 0x00 or a restart marker.
        while i + 1 < data.len()
            && (data[i] != 0xFF || data[i + 1] == 0x00 || (0xD0..=0xD7).contains(&data[i + 1]))
        {
            i += 1;
        }
    }
    true
}

/// Decodes a bounded JPEG, PNG, GIF, or WebP raster image, downscales it to at
/// most 640x640 with bilinear filtering, and re-encodes it as a freshly
/// compressed JPEG data URL (discarding all original metadata and trailing
/// payloads).
pub fn raster(data: &[u8]) -> Result<String, Error> {
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|_| Error::Unavailable)?;
    let format = match reader.format() {
        Some(
            fmt @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP),
        ) => fmt,
        _ => return Err(Error::Unavailable),
    };
    let (orig_w, orig_h) = reader.into_dimensions().map_err(|_| Error::Unavailable)?;
    if orig_w == 0
        || orig_h == 0
        || orig_w > MAX_DIMENSION
        || orig_h > MAX_DIMENSION
        || u64::from(orig_w) * u64::from(orig_h) > MAX_PIXELS
    {
        return Err(Error::Unavailable);
    }
    if format == ImageFormat::Jpeg && !jpeg_scans_within(data, MAX_JPEG_SCANS) {
        return Err(Error::Unavailable);
    }

    let mut decode_reader = ImageReader::with_format(Cursor::new(data), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(64 * 1024 * 1024);
    decode_reader.limits(limits);

    let decoded = decode_reader.decode().map_err(|_| Error::Unavailable)?;
    let (mut width, mut height) = (orig_w, orig_h);
    if width > MAX_THUMBNAIL_DIM || height > MAX_THUMBNAIL_DIM {
        if width >= height {
            height = (height * MAX_THUMBNAIL_DIM / width).max(1);
            width = MAX_THUMBNAIL_DIM;
        } else {
            width = (width * MAX_THUMBNAIL_DIM / height).max(1);
            height = MAX_THUMBNAIL_DIM;
        }
    }

    let rgba = decoded.to_rgba8();
    let scaled = if width != orig_w || height != orig_h {
        image::imageops::resize(&rgba, width, height, FilterType::Triangle)
    } else {
        rgba
    };
    let rgb = DynamicImage::ImageRgba8(scaled).to_rgb8();

    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, JPEG_QUALITY);
    encoder
        .encode_image(&rgb)
        .map_err(|e| Error::detail(e.to_string()))?;
    if buf.len() > MAX_THUMBNAIL_BYTES {
        return Err(Error::ThumbnailTooLarge);
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&buf);
    Ok(format!("data:image/jpeg;base64,{encoded}"))
}
