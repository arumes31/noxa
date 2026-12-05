package nativecapture

import (
	"math"
	"testing"
)

func TestToneMapLeavesSDRRangeUnchanged(t *testing.T) {
	for _, white := range []float64{1, 2.5, 3, 6.25} {
		for v := 0.0; v <= toneKnee; v += 0.01 {
			want := srgbEncode(v)
			r, g, b := toneMap(v*white, v*white, v*white, white)
			if math.Abs(r-want) > 1e-9 || g != r || b != r {
				t.Fatalf("white %v: grey %v became %v/%v/%v, want %v", white, v, r, g, b, want)
			}
			// A saturated colour below the knee passes through per component.
			r, g, b = toneMap(v*white, v*white/2, 0, white)
			if math.Abs(r-want) > 1e-9 || math.Abs(g-srgbEncode(v/2)) > 1e-9 || b != 0 {
				t.Fatalf("white %v: colour %v became %v/%v/%v", white, v, r, g, b)
			}
		}
	}
	// SDR white gives way to the highlights, but only slightly.
	if r, _, _ := toneMap(3, 3, 3, 3); r < 0.95 || r >= 1 {
		t.Fatalf("SDR white became %v, want about 0.955", r)
	}
	if got := srgbEncode(1); math.Abs(got-1) > 1e-12 {
		t.Fatalf("srgbEncode(1) = %v", got)
	}
}

func TestToneMapIsMonotonicAndCompressesHighlights(t *testing.T) {
	prev := -1.0
	for v := 0.0; v < 200; v += 0.001 {
		r, _, _ := toneMap(v, v, v, 1)
		if r < prev {
			t.Fatalf("not monotonic at %v: %v after %v", v, r, prev)
		}
		if v > toneKnee && r <= prev {
			t.Fatalf("highlight detail lost at %v", v)
		}
		prev = r
	}
	knee := srgbEncode(toneKnee)
	for _, v := range []float64{1.5, 4, 12.5, 125, 10000, toneMaxInput} {
		r, g, b := toneMap(v, v/2, v/4, 1)
		if !(r > knee && r < 1) {
			t.Errorf("highlight %v became %v, want between the knee (%v) and 1", v, r, knee)
		}
		if !(g < r && b < g && b > 0) {
			t.Errorf("highlight %v lost its colour: %v/%v/%v", v, r, g, b)
		}
	}
}

func TestToneMapHasNoNaN(t *testing.T) {
	inf, nan := math.Inf(1), math.NaN()
	for _, c := range [][4]float64{
		{0, 0, 0, 1}, {0, 0, 0, 0}, {-1, -0.5, 2, 1}, {1e30, 1e30, 1e30, 1}, {inf, 0, 0, 1}, {inf, inf, inf, 3},
		{nan, 1, 1, 1}, {nan, nan, nan, nan}, {1, 1, 1, nan}, {1, 1, 1, -2}, {1, 1, 1, inf}, {math.Inf(-1), 0, 0, 1},
	} {
		r, g, b := toneMap(c[0], c[1], c[2], c[3])
		for _, v := range []float64{r, g, b} {
			if math.IsNaN(v) || v < 0 || v > 1 {
				t.Errorf("toneMap(%v) = %v/%v/%v", c, r, g, b)
			}
		}
	}
	if r, g, b := toneMap(0, 0, 0, 1); r != 0 || g != 0 || b != 0 {
		t.Errorf("black became %v/%v/%v", r, g, b)
	}
	if r, _, _ := toneMap(inf, inf, inf, 1); !(r < 1) {
		t.Errorf("the brightest input became %v, want below 1", r)
	}
	// An unknown white level falls back to the default, never to a division by zero.
	a, _, _ := toneMap(1, 1, 1, 0)
	if b, _, _ := toneMap(1, 1, 1, defaultSDRWhite); a != b {
		t.Errorf("white 0 gave %v, default white gives %v", a, b)
	}
}
