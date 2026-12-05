package nativecapture

import "math"

// HDR to SDR tone mapping for a monitor captured in scRGB (linear light,
// 1.0 = 80 nits, values above 1 and below 0 allowed). The GPU does the work
// (toneMapHLSL); toneMap is its mirror in Go, which the tests check on every
// platform.
//
// The curve, on a colour divided by the monitor's SDR white level (so SDR
// white is 1.0):
//  1. negative components (colours outside sRGB) are clipped to 0;
//  2. m is the largest component. Up to toneKnee the colour is unchanged;
//     above it m becomes 1 - d*d/(m - toneKnee + d) with d = 1 - toneKnee,
//     a Reinhard shoulder that leaves the knee with slope 1 and approaches
//     1.0. All three components are scaled alike, which keeps the hue;
//  3. the sRGB transfer function encodes the result.
//
// SDR white itself lands at 0.9 linear (about 95 % in sRGB): the top fifth of
// the SDR range is what makes room for the highlights.
const (
	toneKnee = 0.8
	// toneMaxInput bounds the input: the largest finite half float.
	toneMaxInput = 65504
	// defaultSDRWhite (scRGB units, 200 nits) is used when Windows does not
	// report the monitor's SDR white level. Too high only darkens the
	// picture; too low would push the whole desktop into the shoulder.
	defaultSDRWhite = 2.5
)

// toneMap maps one scRGB colour to sRGB-encoded SDR components in 0..1.
// white is the SDR white level in scRGB units.
func toneMap(r, g, b, white float64) (float64, float64, float64) {
	if !(white > 0) {
		white = defaultSDRWhite
	}
	bound := func(v float64) float64 {
		v /= white
		if !(v > 0) { // also NaN
			return 0
		}
		return min(v, toneMaxInput)
	}
	r, g, b = bound(r), bound(g), bound(b)
	if m := max(r, g, b); m > toneKnee {
		d := 1 - toneKnee
		scale := (1 - d*d/(m-toneKnee+d)) / m
		r, g, b = r*scale, g*scale, b*scale
	}
	return srgbEncode(r), srgbEncode(g), srgbEncode(b)
}

// srgbEncode is the sRGB transfer function for a linear value in 0..1.
func srgbEncode(v float64) float64 {
	if v < 0.0031308 {
		return v * 12.92
	}
	return 1.055*math.Pow(v, 1/2.4) - 0.055
}
