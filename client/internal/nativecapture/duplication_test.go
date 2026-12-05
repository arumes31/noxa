package nativecapture

import (
	"bytes"
	"testing"
	"time"
)

func TestUseDuplication(t *testing.T) {
	for _, c := range []struct {
		name      string
		exclusive bool
		sinceWGC  time.Duration
		want      bool
	}{
		{"WGC delivering", false, 16 * time.Millisecond, false},
		{"WGC briefly quiet", false, wgcStall - time.Millisecond, false},
		{"WGC stalled", false, wgcStall, true},
		{"exclusive fullscreen with fresh WGC frames", true, 0, true},
		{"exclusive fullscreen and stalled", true, time.Minute, true},
	} {
		if got := useDuplication(c.exclusive, c.sinceWGC); got != c.want {
			t.Errorf("%s: useDuplication = %v, want %v", c.name, got, c.want)
		}
	}
	if wgcStall >= 3*time.Second {
		t.Error("the stall fallback must start before Start gives up on a first frame")
	}
}

func TestDupRetryIsBounded(t *testing.T) {
	now := time.Unix(1000, 0)
	var r dupRetry
	if !r.due(now) {
		t.Fatal("the first attempt is immediate")
	}
	attempts := 0
	for end := now.Add(dupRetryBurst * dupRetryDelay); now.Before(end); now = now.Add(time.Millisecond) {
		if r.due(now) {
			attempts++
			r.failed(now)
		}
	}
	if attempts != dupRetryBurst {
		t.Fatalf("burst made %d attempts, want %d", attempts, dupRetryBurst)
	}
	if r.due(now.Add(dupRetrySlow - time.Second)) {
		t.Fatal("after the burst a retry waits dupRetrySlow")
	}
	if !r.due(now.Add(dupRetrySlow)) {
		t.Fatal("slow retries never stop")
	}
}

func TestCursorBGRA(t *testing.T) {
	// Monochrome 8x2 (AND rows, then XOR rows): pixels 0..3 of row 0 are
	// black, white, transparent, inverted.
	mono := []byte{0b0011_1111, 0xFF, 0b0101_0000, 0x00}
	pix, h := cursorBGRA(pointerMonochrome, 8, 4, 1, mono)
	if h != 2 || len(pix) != 8*2*4 {
		t.Fatalf("monochrome size: h=%d len=%d", h, len(pix))
	}
	for i, want := range [][]byte{{0, 0, 0, 255}, {255, 255, 255, 255}, {0, 0, 0, 0}, {0, 0, 0, 255}} {
		if got := pix[i*4 : i*4+4]; !bytes.Equal(got, want) {
			t.Errorf("monochrome pixel %d = %v, want %v", i, got, want)
		}
	}
	if !bytes.Equal(pix[8*4:], make([]byte, 8*4)) {
		t.Error("monochrome row 1 (AND 1, XOR 0) must be transparent")
	}

	// Colour: rows are copied without the pitch padding.
	color := []byte{1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9}
	if pix, h := cursorBGRA(pointerColor, 1, 2, 6, color); h != 2 || !bytes.Equal(pix, []byte{1, 2, 3, 4, 5, 6, 7, 8}) {
		t.Errorf("colour = %v (h %d)", pix, h)
	}

	// Masked colour: mask 0 is opaque, mask 0xFF over black leaves the screen.
	masked := []byte{10, 20, 30, 0, 0, 0, 0, 0xFF, 1, 1, 1, 0xFF}
	if pix, _ := cursorBGRA(pointerMaskedColor, 3, 1, 12, masked); !bytes.Equal(pix, []byte{10, 20, 30, 255, 0, 0, 0, 0, 1, 1, 1, 255}) {
		t.Errorf("masked colour = %v", pix)
	}

	for name, bad := range map[string]func() []byte{
		"short buffer":  func() []byte { p, _ := cursorBGRA(pointerColor, 2, 2, 8, make([]byte, 15)); return p },
		"narrow pitch":  func() []byte { p, _ := cursorBGRA(pointerColor, 2, 1, 4, make([]byte, 8)); return p },
		"unknown type":  func() []byte { p, _ := cursorBGRA(3, 1, 1, 4, make([]byte, 4)); return p },
		"zero size":     func() []byte { p, _ := cursorBGRA(pointerColor, 0, 1, 4, make([]byte, 4)); return p },
		"one-row mono":  func() []byte { p, _ := cursorBGRA(pointerMonochrome, 8, 1, 1, make([]byte, 1)); return p },
		"oversized":     func() []byte { p, _ := cursorBGRA(pointerColor, 5000, 1, 20000, make([]byte, 20000)); return p },
		"negative size": func() []byte { p, _ := cursorBGRA(pointerColor, -1, 1, 4, make([]byte, 4)); return p },
	} {
		if bad() != nil {
			t.Errorf("%s: want nil", name)
		}
	}
}
