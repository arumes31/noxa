//! Experimental HDR-to-SDR tone mapping for monitors captured in scRGB
//! (linear light, `1.0 = 80 nits`, values above 1 and below 0 allowed).
//! Ported from PR #428 (`tonemap.go` and `hdr_windows.go`).
//!
//! The curve, on a colour divided by the monitor's SDR white level (so SDR
//! white is 1.0):
//! 1. Negative components (colours outside sRGB) and NaN are clipped to 0;
//!    inputs above [`TONE_MAX_INPUT`] (largest finite half-float) are capped.
//! 2. `m` is the largest component. Up to [`TONE_KNEE`] (0.8) the colour is
//!    unchanged; above it `m` becomes `1 - d*d / (m - toneKnee + d)` with
//!    `d = 1 - toneKnee`, a Reinhard shoulder leaving the knee with slope 1
//!    and approaching 1.0. All three components are scaled alike to preserve
//!    hue.
//! 3. The IEC 61966-2-1 sRGB transfer function encodes the result.

/// Linear knee below which SDR values pass through unchanged.
pub const TONE_KNEE: f64 = 0.8;

/// Largest finite IEEE 754 binary16 value, bounding scRGB inputs.
pub const TONE_MAX_INPUT: f64 = 65_504.0;

/// Fallback SDR white level in scRGB units (200 nits) when Windows does not
/// report the monitor's SDR content brightness.
pub const DEFAULT_SDR_WHITE: f64 = 2.5;

/// `DXGI_FORMAT_R16G16B16A16_FLOAT` (same numeric value as WinRT
/// `DirectXPixelFormat::R16G16B16A16Float`).
pub const DXGI_FORMAT_RGBA16F: u32 = 10;

/// `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`.
pub const COLOR_SPACE_HDR10: u32 = 12;

/// HLSL pixel shader mirroring [`tone_map`] on Direct3D 11 (`hdr_windows.go`).
pub const TONE_MAP_HLSL: &str = r#"
float4 ps_hdr(V i) : SV_Target {
	float3 c = clamp(t.Load(int3(i.pos.xy, 0)).rgb / flags.w, 0, color.y);
	float m = max(c.r, max(c.g, c.b));
	float d = 1 - color.x;
	if (m > color.x) c *= (1 - d * d / (m - color.x + d)) / m;
	c = lerp(c * 12.92, 1.055 * pow(abs(c), 1 / 2.4) - 0.055, step(0.0031308, c));
	return float4(c, 1);
}"#;

/// Converts Windows `DISPLAYCONFIG_SDR_WHITE_LEVEL.SDRWhiteLevel`
/// (`1000 = 80 nits = 1.0`) to scRGB units, falling back to
/// [`DEFAULT_SDR_WHITE`] when 0.
pub fn sdr_white_from_milli_units(level: u32) -> f64 {
    if level == 0 {
        DEFAULT_SDR_WHITE
    } else {
        (level as f64) / 1000.0
    }
}

/// Maps one scRGB linear colour to sRGB-encoded SDR components in `0.0..=1.0`.
/// `white` is the SDR white level in scRGB units (`<= 0` or `NaN` falls back
/// to [`DEFAULT_SDR_WHITE`]).
pub fn tone_map(r: f64, g: f64, b: f64, white: f64) -> (f64, f64, f64) {
    let white = if white > 0.0 {
        white
    } else {
        DEFAULT_SDR_WHITE
    };
    let bound = |v: f64| -> f64 {
        let scaled = v / white;
        if scaled > 0.0 {
            scaled.min(TONE_MAX_INPUT)
        } else {
            0.0
        }
    };
    let (mut r, mut g, mut b) = (bound(r), bound(g), bound(b));
    let m = r.max(g).max(b);
    if m > TONE_KNEE {
        let d = 1.0 - TONE_KNEE;
        let scale = (1.0 - d * d / (m - TONE_KNEE + d)) / m;
        r *= scale;
        g *= scale;
        b *= scale;
    }
    (srgb_encode(r), srgb_encode(g), srgb_encode(b))
}

/// IEC 61966-2-1 sRGB transfer function for a linear value in `0.0..=1.0`.
pub fn srgb_encode(v: f64) -> f64 {
    if v < 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// Tone-maps one scRGB pixel and rounds each sRGB component to `u8`.
pub fn tone_map_rgb8(r: f64, g: f64, b: f64, white: f64) -> [u8; 3] {
    let (sr, sg, sb) = tone_map(r, g, b, white);
    [
        (sr * 255.0).round().clamp(0.0, 255.0) as u8,
        (sg * 255.0).round().clamp(0.0, 255.0) as u8,
        (sb * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Encodes `v` as an IEEE 754 binary16 half-float matching `halfFloat` in
/// PR #428's `hdr_windows_test.go` (mantissa truncated, subnormals flushed to
/// signed zero).
pub fn f32_to_half(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    if v.is_nan() {
        return sign | 0x7E00;
    }
    let exp = (((bits >> 23) & 0xFF) as i32) - 127 + 15;
    if exp <= 0 {
        return sign;
    }
    if exp >= 31 {
        return sign | 0x7C00;
    }
    sign | ((exp as u16) << 10) | (((bits >> 13) & 0x3FF) as u16)
}

/// Decodes an IEEE 754 binary16 half-float to `f32`.
pub fn half_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;
    let f32_bits = match exp {
        0 => {
            if frac == 0 {
                sign
            } else {
                // Subnormal binary16 -> normalized binary32.
                let mut m = frac;
                let mut e: i32 = -14;
                while (m & 0x0400) == 0 {
                    m <<= 1;
                    e -= 1;
                }
                m &= 0x03FF;
                sign | (((e + 127) as u32) << 23) | (m << 13)
            }
        }
        31 => {
            // Inf or NaN.
            sign | 0x7F80_0000 | (frac << 13)
        }
        _ => sign | ((exp + 112) << 23) | (frac << 13),
    };
    f32::from_bits(f32_bits)
}

/// CPU reference pass converting tightly-packed scRGB `RGBA16F` pixels
/// (8 bytes/pixel, little-endian IEEE 754 half-floats) to opaque `BGRA8`
/// (`4 bytes/pixel`). Returns `None` if `src.len()` is not a multiple of 8.
pub fn tone_map_scrgb_rgba16f_to_bgra8(src: &[u8], white: f64) -> Option<Vec<u8>> {
    if !src.len().is_multiple_of(8) {
        return None;
    }
    let pixels = src.len() / 8;
    let mut out = Vec::with_capacity(pixels * 4);
    for px in src.as_chunks::<8>().0 {
        let r = half_to_f32(u16::from_le_bytes([px[0], px[1]])) as f64;
        let g = half_to_f32(u16::from_le_bytes([px[2], px[3]])) as f64;
        let b = half_to_f32(u16::from_le_bytes([px[4], px[5]])) as f64;
        let [sr, sg, sb] = tone_map_rgb8(r, g, b, white);
        out.extend_from_slice(&[sb, sg, sr, 255]);
    }
    Some(out)
}
