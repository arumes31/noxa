//! Pixel conversion and scaling on the CPU.

use noxa_client::desktop::PixelRect;

use crate::types::{Nv12Frame, YuvMatrix};

/// 16.16 factors: Y from RGB, U from RGB, V from RGB.
struct Forward {
    y: [i32; 3],
    u: [i32; 3],
    v: [i32; 3],
}

const fn forward(matrix: YuvMatrix) -> Forward {
    match matrix {
        YuvMatrix::Bt601 => Forward {
            y: [16829, 33039, 6416],
            u: [-9714, -19070, 28784],
            v: [28784, -24103, -4681],
        },
        YuvMatrix::Bt709 => Forward {
            y: [11966, 40254, 4064],
            u: [-6596, -22189, 28785],
            v: [28784, -26145, -2639],
        },
    }
}

/// 16.16 factors: R from V, G from U, G from V, B from U.
const fn inverse(matrix: YuvMatrix) -> [i32; 4] {
    match matrix {
        YuvMatrix::Bt601 => [104_597, -25_675, -53_279, 132_201],
        YuvMatrix::Bt709 => [117_489, -13_975, -34_925, 138_438],
    }
}

const HALF: i32 = 1 << 15;

/// Scales the `crop` part of 4-byte pixels to `out_w` x `out_h`: averaging when
/// it shrinks to half or less, bilinear otherwise. `None` for a crop outside
/// the picture or a short buffer.
pub fn scale_pixels(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    crop: PixelRect,
    out_w: usize,
    out_h: usize,
) -> Option<Vec<u8>> {
    let (x0, y0) = (usize::try_from(crop.x).ok()?, usize::try_from(crop.y).ok()?);
    let (w, h) = (usize::try_from(crop.w).ok()?, usize::try_from(crop.h).ok()?);
    if w == 0
        || h == 0
        || out_w == 0
        || out_h == 0
        || x0 + w > src_w
        || y0 + h > src_h
        || src.len() < src_w.checked_mul(src_h)?.checked_mul(4)?
    {
        return None;
    }
    let row = |y: usize| {
        let at = ((y0 + y) * src_w + x0) * 4;
        &src[at..at + w * 4]
    };
    let mut out = Vec::with_capacity(out_w * out_h * 4);
    if (w, h) == (out_w, out_h) {
        for y in 0..h {
            out.extend_from_slice(row(y));
        }
        return Some(out);
    }
    if w >= out_w * 2 && h >= out_h * 2 {
        let mut sums = vec![0u32; out_w * 4];
        for oy in 0..out_h {
            let (from, to) = (oy * h / out_h, (oy + 1) * h / out_h);
            sums.fill(0);
            for y in from..to {
                let line = row(y).as_chunks::<4>().0;
                for (ox, sum) in sums.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    for px in &line[ox * w / out_w..(ox + 1) * w / out_w] {
                        for (s, &c) in sum.iter_mut().zip(px) {
                            *s += u32::from(c);
                        }
                    }
                }
            }
            for (ox, sum) in sums.as_chunks::<4>().0.iter().enumerate() {
                let n = ((to - from) * ((ox + 1) * w / out_w - ox * w / out_w)) as u32;
                out.extend(sum.iter().map(|s| ((s + n / 2) / n) as u8));
            }
        }
        return Some(out);
    }
    // Sample centres in 24.8 fixed point.
    let place = |o: usize, size: usize, out: usize| {
        let at = (((2 * o + 1) * size * 128) / out).saturating_sub(128);
        let i = (at >> 8).min(size - 1);
        (i, (i + 1).min(size - 1), (at & 255) as u32)
    };
    let columns: Vec<_> = (0..out_w).map(|ox| place(ox, w, out_w)).collect();
    for oy in 0..out_h {
        let (top, bottom, fy) = place(oy, h, out_h);
        let (a, b) = (row(top).as_chunks::<4>().0, row(bottom).as_chunks::<4>().0);
        for &(l, r, fx) in &columns {
            for c in 0..4 {
                let up = u32::from(a[l][c]) * (256 - fx) + u32::from(a[r][c]) * fx;
                let down = u32::from(b[l][c]) * (256 - fx) + u32::from(b[r][c]) * fx;
                out.push(((up * (256 - fy) + down * fy + (1 << 15)) >> 16) as u8);
            }
        }
    }
    Some(out)
}

/// Converts tightly packed BGRA with even dimensions; chroma averages 2x2 pixels.
pub fn bgra_to_nv12(bgra: &[u8], w: usize, h: usize, matrix: YuvMatrix) -> Option<Nv12Frame> {
    if w < 2
        || h < 2
        || !w.is_multiple_of(2)
        || !h.is_multiple_of(2)
        || bgra.len() < w.checked_mul(h)?.checked_mul(4)?
    {
        return None;
    }
    let f = forward(matrix);
    let mut data = vec![0u8; w * h * 3 / 2];
    let (luma, chroma) = data.split_at_mut(w * h);
    for (y, row) in luma.chunks_exact_mut(w).enumerate() {
        let src = bgra[y * w * 4..(y + 1) * w * 4].as_chunks::<4>().0;
        for (out, px) in row.iter_mut().zip(src) {
            let (b, g, r) = (i32::from(px[0]), i32::from(px[1]), i32::from(px[2]));
            *out = (((f.y[0] * r + f.y[1] * g + f.y[2] * b + HALF) >> 16) + 16) as u8;
        }
    }
    for (y, row) in chroma.chunks_exact_mut(w).enumerate() {
        let (a, b) = bgra[y * 2 * w * 4..(y * 2 + 2) * w * 4].split_at(w * 4);
        let pairs = a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0);
        for (out, (a, b)) in row.as_chunks_mut::<2>().0.iter_mut().zip(pairs) {
            let sum = |c: usize| {
                i32::from(a[c]) + i32::from(a[c + 4]) + i32::from(b[c]) + i32::from(b[c + 4])
            };
            let (b, g, r) = (sum(0), sum(1), sum(2));
            let mix = |k: &[i32; 3]| {
                (((k[0] * r + k[1] * g + k[2] * b + 2 * (1 << 16)) >> 18) + 128).clamp(0, 255) as u8
            };
            *out = [mix(&f.u), mix(&f.v)];
        }
    }
    Nv12Frame::new(w as u32, h as u32, matrix, data)
}

/// Converts to tightly packed RGBA at full size.
pub fn nv12_to_rgba(frame: &Nv12Frame) -> Vec<u8> {
    let w = frame.width as usize;
    let (luma, chroma) = frame.planes();
    let [rv, gu, gv, bu] = inverse(frame.matrix);
    let mut out = vec![0u8; luma.len() * 4];
    for (y, (row, dst)) in luma
        .chunks_exact(w)
        .zip(out.chunks_exact_mut(w * 4))
        .enumerate()
    {
        let uv = chroma[y / 2 * w..(y / 2 + 1) * w].as_chunks::<2>().0;
        let pixels = row
            .as_chunks::<2>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<8>().0);
        for ((luma, px), uv) in pixels.zip(uv) {
            let (u, v) = (i32::from(uv[0]) - 128, i32::from(uv[1]) - 128);
            let (r, g, b) = (rv * v + HALF, gu * u + gv * v + HALF, bu * u + HALF);
            for (i, &l) in luma.iter().enumerate() {
                let l = 76_309 * (i32::from(l) - 16);
                px[i * 4] = ((l + r) >> 16).clamp(0, 255) as u8;
                px[i * 4 + 1] = ((l + g) >> 16).clamp(0, 255) as u8;
                px[i * 4 + 2] = ((l + b) >> 16).clamp(0, 255) as u8;
                px[i * 4 + 3] = 255;
            }
        }
    }
    out
}

/// Converts to RGBA that fits `max_w` x `max_h` (0: no limit), never upscaled.
pub fn nv12_to_rgba_fit(frame: &Nv12Frame, max_w: u32, max_h: u32) -> (u32, u32, Vec<u8>) {
    let rgba = nv12_to_rgba(frame);
    let (w, h) = fit(frame.width, frame.height, max_w, max_h);
    if (w, h) == (frame.width, frame.height) {
        return (w, h, rgba);
    }
    let all = PixelRect {
        x: 0,
        y: 0,
        w: frame.width as i32,
        h: frame.height as i32,
    };
    let (src_w, src_h) = (frame.width as usize, frame.height as usize);
    match scale_pixels(&rgba, src_w, src_h, all, w as usize, h as usize) {
        Some(small) => (w, h, small),
        None => (frame.width, frame.height, rgba),
    }
}

fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let limit = |max: u32, size: u32| if max == 0 { size } else { max.min(size) };
    let (max_w, max_h) = (u64::from(limit(max_w, w)), u64::from(limit(max_h, h)));
    let (w64, h64) = (u64::from(w), u64::from(h));
    if max_w * h64 <= max_h * w64 {
        (max_w as u32, (h64 * max_w / w64).max(1) as u32)
    } else {
        ((w64 * max_h / h64).max(1) as u32, max_h as u32)
    }
}

/// Mirrors tightly packed 4-byte pixels left to right, for the camera preview.
pub fn mirror(pixels: &mut [u8], w: usize) {
    for row in pixels.chunks_exact_mut(w * 4) {
        row.as_chunks_mut::<4>().0.reverse();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(px: [u8; 4], n: usize) -> Vec<u8> {
        px.repeat(n)
    }

    #[test]
    fn known_colours_have_their_limited_range_values() {
        for (bgra, matrix, want) in [
            ([255, 255, 255, 255], YuvMatrix::Bt709, [235, 128, 128]),
            ([0, 0, 0, 255], YuvMatrix::Bt601, [16, 128, 128]),
            ([0, 0, 255, 255], YuvMatrix::Bt709, [63, 102, 240]),
            ([0, 0, 255, 255], YuvMatrix::Bt601, [81, 90, 240]),
            ([255, 0, 0, 255], YuvMatrix::Bt709, [32, 240, 118]),
        ] {
            let f = bgra_to_nv12(&solid(bgra, 4), 2, 2, matrix).unwrap();
            let got = [f.data[0], f.data[4], f.data[5]];
            for (g, w) in got.iter().zip(want) {
                assert!(g.abs_diff(w) <= 1, "{bgra:?} {matrix:?}: {got:?}");
            }
        }
    }

    #[test]
    fn colours_survive_the_round_trip() {
        for matrix in [YuvMatrix::Bt601, YuvMatrix::Bt709] {
            for bgra in [[10, 200, 90, 255], [250, 3, 128, 255], [77, 77, 77, 255]] {
                let f = bgra_to_nv12(&solid(bgra, 16), 4, 4, matrix).unwrap();
                let rgba = nv12_to_rgba(&f);
                for px in rgba.as_chunks::<4>().0 {
                    assert!(px[0].abs_diff(bgra[2]) <= 3 && px[1].abs_diff(bgra[1]) <= 3);
                    assert!(px[2].abs_diff(bgra[0]) <= 3 && px[3] == 255);
                }
            }
        }
    }

    #[test]
    fn scaling_crops_averages_and_interpolates() {
        // 4x2: left half black, right half white.
        let mut src = Vec::new();
        for _ in 0..2 {
            src.extend(solid([0, 0, 0, 255], 2));
            src.extend(solid([255, 255, 255, 255], 2));
        }
        let rect = |x, y, w, h| PixelRect { x, y, w, h };
        let half = scale_pixels(&src, 4, 2, rect(0, 0, 4, 2), 2, 1).unwrap();
        assert_eq!(half, [0, 0, 0, 255, 255, 255, 255, 255]);
        let one = scale_pixels(&src, 4, 2, rect(0, 0, 4, 2), 1, 1).unwrap();
        assert_eq!(one, [128, 128, 128, 255]);
        let crop = scale_pixels(&src, 4, 2, rect(2, 0, 2, 2), 4, 4).unwrap();
        assert_eq!(crop, solid([255; 4], 16));
        let up = scale_pixels(&src, 4, 2, rect(0, 0, 4, 2), 8, 2).unwrap();
        assert!(up[3 * 4] < up[4 * 4], "the edge is interpolated: {up:?}");
        assert!(scale_pixels(&src, 4, 2, rect(3, 0, 2, 2), 2, 2).is_none());
        assert!(scale_pixels(&src[..8], 4, 2, rect(0, 0, 4, 2), 2, 2).is_none());
    }

    #[test]
    fn fitting_keeps_the_aspect_and_never_upscales() {
        assert_eq!(fit(1920, 1080, 320, 320), (320, 180));
        assert_eq!(fit(1080, 1920, 320, 320), (180, 320));
        assert_eq!(fit(100, 50, 320, 320), (100, 50));
        assert_eq!(fit(1920, 1080, 0, 0), (1920, 1080));
        let f = bgra_to_nv12(&solid([9, 9, 9, 255], 64), 8, 8, YuvMatrix::Bt601).unwrap();
        let (w, h, px) = nv12_to_rgba_fit(&f, 4, 0);
        assert_eq!((w, h, px.len()), (4, 4, 64));
    }

    #[test]
    fn mirroring_swaps_pixels_not_channels() {
        let mut px = vec![1, 2, 3, 4, 5, 6, 7, 8];
        mirror(&mut px, 2);
        assert_eq!(px, [5, 6, 7, 8, 1, 2, 3, 4]);
    }
}
