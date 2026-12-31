//! Camera backgrounds: blur, a plain scene or an own picture behind the person
//! (`captureCamera` in `client/frontend/src/camera-capture.js`).

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage, imageops};
use noxa_client::desktop::PixelRect;
use noxa_client::validate_camera_background;

use crate::convert::scale_pixels;
use crate::segment::{SIDE, Segmenter};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlainScene {
    Slate,
    Warm,
    Studio,
}

/// Replaces what the segmentation model does not see as a person.
pub struct BackgroundEffect {
    segmenter: Segmenter,
    background: Background,
}

enum Background {
    Blur(f32),
    Plain(PlainScene),
    /// BGRA.
    Picture {
        w: usize,
        h: usize,
        pixels: Vec<u8>,
    },
}

impl BackgroundEffect {
    /// `strength` is the blur's standard deviation in pixels, 2 to 30.
    pub fn blur(strength: f32) -> Result<Self, String> {
        Self::new(Background::Blur(strength.clamp(2.0, 30.0)))
    }

    pub fn plain(scene: PlainScene) -> Result<Self, String> {
        Self::new(Background::Plain(scene))
    }

    /// `data_url` is the `camera_background_image` setting.
    pub fn picture(data_url: &str) -> Result<Self, String> {
        validate_camera_background(data_url)?;
        let (_, encoded) = data_url
            .split_once(',')
            .ok_or("Choose a local PNG or JPEG background image.")?;
        let bytes = BASE64.decode(encoded).map_err(|e| e.to_string())?;
        let picture = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
        let mut picture = picture.to_rgba8();
        for px in picture.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Self::new(Background::Picture {
            w: picture.width() as usize,
            h: picture.height() as usize,
            pixels: picture.into_raw(),
        })
    }

    fn new(background: Background) -> Result<Self, String> {
        Ok(Self {
            segmenter: Segmenter::new()?,
            background,
        })
    }

    /// Returns the picture with its background replaced. On an error the
    /// caller must not show or send the picture it passed in.
    pub fn apply(&self, bgra: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
        let bad = || "camera picture has a wrong size".to_owned();
        let small = scale_pixels(bgra, w, h, whole(w, h), SIDE, SIDE).ok_or_else(bad)?;
        let rgb = small
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[2], px[1], px[0]].map(|c| f32::from(c) / 255.0))
            .collect();
        // One alpha per model pixel, spread over 4 bytes to scale like a picture.
        let alpha: Vec<u8> = self
            .segmenter
            .run(rgb)
            .into_iter()
            .flat_map(|c| [foreground_alpha(c); 4])
            .collect();
        let alpha = scale_pixels(&alpha, SIDE, SIDE, whole(SIDE, SIDE), w, h).ok_or_else(bad)?;
        let mut out = self.background.draw(bgra, w, h).ok_or_else(bad)?;
        let layers = bgra.as_chunks::<4>().0.iter().zip(alpha.as_chunks::<4>().0);
        for (out, (px, alpha)) in out.as_chunks_mut::<4>().0.iter_mut().zip(layers) {
            let a = u32::from(alpha[0]);
            for (o, &p) in out.iter_mut().zip(px) {
                *o = ((u32::from(p) * a + u32::from(*o) * (255 - a) + 127) / 255) as u8;
            }
            out[3] = 255;
        }
        Ok(out)
    }
}

fn whole(w: usize, h: usize) -> PixelRect {
    PixelRect {
        x: 0,
        y: 0,
        w: w as i32,
        h: h as i32,
    }
}

/// Sharpens the model's confidence into an edge between 0.25 and 0.75.
fn foreground_alpha(confidence: f32) -> u8 {
    if !confidence.is_finite() {
        return 0;
    }
    let v = ((confidence - 0.25) / 0.5).clamp(0.0, 1.0);
    (v * v * (3.0 - 2.0 * v) * 255.0).round() as u8
}

impl Background {
    fn draw(&self, bgra: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
        match self {
            Self::Blur(sigma) => {
                // At half size: four times faster, and a blur hides the difference.
                let (half_w, half_h) = ((w / 2).max(1), (h / 2).max(1));
                let half = scale_pixels(bgra, w, h, whole(w, h), half_w, half_h)?;
                let half = RgbaImage::from_raw(half_w as u32, half_h as u32, half)?;
                let half = imageops::fast_blur(&half, *sigma / 2.0).into_raw();
                scale_pixels(&half, half_w, half_h, whole(half_w, half_h), w, h)
            }
            Self::Plain(scene) => {
                // Wall and floor, as BGRA.
                let (wall, floor) = match scene {
                    PlainScene::Slate => ([0x41, 0x35, 0x28, 255], [0x58, 0x48, 0x35, 255]),
                    PlainScene::Warm => ([0x7c, 0x98, 0xb7, 255], [0x5f, 0x74, 0x90, 255]),
                    PlainScene::Studio => ([0xd0, 0xcb, 0xc3, 255], [0xa8, 0x9c, 0x89, 255]),
                };
                let split = h * 72 / 100;
                let mut out = wall.repeat(w * split);
                out.extend(floor.repeat(w * (h - split)));
                Some(out)
            }
            Self::Picture {
                w: pw,
                h: ph,
                pixels,
            } => {
                let crop = cover(*pw as i32, *ph as i32, w as i32, h as i32);
                scale_pixels(pixels, *pw, *ph, crop, w, h)
            }
        }
    }
}

/// The centred part of a `w` x `h` picture with the shape of `out_w` x `out_h`.
pub(crate) fn cover(w: i32, h: i32, out_w: i32, out_h: i32) -> PixelRect {
    let (w64, h64) = (i64::from(w), i64::from(h));
    let (ow, oh) = (i64::from(out_w), i64::from(out_h));
    let (cw, ch) = if w64 * oh > h64 * ow {
        ((h64 * ow / oh).max(1) as i32, h)
    } else {
        (w, (w64 * oh / ow).max(1) as i32)
    };
    PixelRect {
        x: (w - cw) / 2,
        y: (h - ch) / 2,
        w: cw,
        h: ch,
    }
}

/// Turns a chosen PNG, JPEG or WebP file into the `camera_background_image`
/// setting: at most 1280x720, JPEG (`prepareCameraBackground`).
pub fn prepare_camera_background(file: &[u8]) -> Result<String, String> {
    let kind = || "Choose a PNG, JPEG or WebP image up to 8 MiB.".to_owned();
    let too_large = || "Background image dimensions are too large.".to_owned();
    if file.is_empty() || file.len() > 8 * 1024 * 1024 {
        return Err(kind());
    }
    let format = image::guess_format(file).map_err(|_| kind())?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ) {
        return Err(kind());
    }
    let reader = || ImageReader::with_format(Cursor::new(file), format);
    let (w, h) = reader().into_dimensions().map_err(|_| kind())?;
    if w > 16384 || h > 16384 || u64::from(w) * u64::from(h) > 32_000_000 {
        return Err(too_large());
    }
    let picture = reader().decode().map_err(|_| kind())?;
    let picture = if w > 1280 || h > 720 {
        picture.resize(1280, 720, imageops::FilterType::Triangle)
    } else {
        picture
    };
    // Transparent parts turn black, as in the canvas export.
    let mut flat = picture.to_rgba8();
    for px in flat.as_chunks_mut::<4>().0 {
        let a = u16::from(px[3]);
        for c in &mut px[..3] {
            *c = (u16::from(*c) * a / 255) as u8;
        }
    }
    let mut jpeg = Vec::new();
    DynamicImage::ImageRgba8(flat)
        .to_rgb8()
        .write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, 85))
        .map_err(|e| e.to_string())?;
    let url = format!("data:image/jpeg;base64,{}", BASE64.encode(jpeg));
    validate_camera_background(&url)?;
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_has_a_soft_edge() {
        assert_eq!(foreground_alpha(0.2), 0);
        assert_eq!(foreground_alpha(0.5), 128);
        assert_eq!(foreground_alpha(0.8), 255);
        assert_eq!(foreground_alpha(f32::NAN), 0);
    }

    #[test]
    fn cover_crops_the_longer_side() {
        let r = cover(1280, 720, 100, 100);
        assert_eq!((r.x, r.y, r.w, r.h), (280, 0, 720, 720));
        let r = cover(640, 480, 640, 360);
        assert_eq!((r.x, r.y, r.w, r.h), (0, 60, 640, 360));
    }

    #[test]
    fn the_person_stays_and_the_background_goes() {
        let photo = image::load_from_memory(include_bytes!("../tests/data/person.png"))
            .unwrap()
            .to_rgba8();
        let mask = image::load_from_memory(include_bytes!("../tests/data/person-mask.png"))
            .unwrap()
            .to_luma8();
        let (w, h) = (photo.width() as usize, photo.height() as usize);
        let mut bgra = photo.into_raw();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let green = {
            let mut png = Vec::new();
            let picture = image::RgbImage::from_pixel(64, 64, image::Rgb([0, 255, 0]));
            picture
                .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
                .unwrap();
            prepare_camera_background(&png).unwrap()
        };
        let out = BackgroundEffect::picture(&green)
            .unwrap()
            .apply(&bgra, w, h)
            .unwrap();
        let pixels = out.as_chunks::<4>().0.iter().zip(bgra.as_chunks::<4>().0);
        for ((out, src), m) in pixels.zip(mask.iter()) {
            if *m > 250 {
                assert!(out.iter().zip(src).all(|(a, b)| a.abs_diff(*b) < 12));
            } else if *m < 5 {
                assert!(out[1] > 200 && out[0] < 60 && out[2] < 60, "{out:?}");
            }
        }
        // A plain scene and a blur also hide the original background.
        for effect in [
            BackgroundEffect::plain(PlainScene::Warm).unwrap(),
            BackgroundEffect::blur(14.0).unwrap(),
        ] {
            let out = effect.apply(&bgra, w, h).unwrap();
            assert_eq!(out.len(), bgra.len());
            assert_ne!(out[..4 * w], bgra[..4 * w]);
        }
        assert!(
            BackgroundEffect::blur(5.0)
                .unwrap()
                .apply(&bgra[4..], w, h)
                .is_err()
        );
    }

    #[test]
    fn background_files_are_checked_and_shrunk() {
        let mut webp = Vec::new();
        image::RgbaImage::from_pixel(2000, 500, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
            .unwrap();
        let url = prepare_camera_background(&webp).unwrap();
        let bytes = BASE64.decode(url.split_once(',').unwrap().1).unwrap();
        let size = image::load_from_memory(&bytes).unwrap();
        assert_eq!((size.width(), size.height()), (1280, 320));
        assert!(prepare_camera_background(b"GIF89a").is_err());
        assert!(prepare_camera_background(&[]).is_err());
    }
}
