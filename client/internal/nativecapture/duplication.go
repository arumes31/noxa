package nativecapture

import "time"

// wgcStall is how long Windows Graphics Capture may deliver nothing before a
// monitor share also reads Desktop Duplication. It is shorter than the 3 s
// Start waits for a first frame, so a share started over a game that WGC
// cannot see still opens.
const wgcStall = 2 * time.Second

// useDuplication decides, per capture tick, whether a monitor share reads
// Desktop Duplication instead of Windows Graphics Capture: while an
// exclusive-fullscreen application owns the monitor (WGC then delivers nothing
// or a stale frame), or once WGC has been silent for wgcStall. A silent WGC
// is also a still desktop; Desktop Duplication then reports "no change" and
// the first new WGC frame ends the fallback.
func useDuplication(exclusive bool, sinceWGC time.Duration) bool {
	return exclusive || sinceWGC >= wgcStall
}

const (
	dupRetryBurst = 20
	dupRetryDelay = 250 * time.Millisecond
	dupRetrySlow  = 5 * time.Second
)

// dupRetry bounds how often a lost or refused Desktop Duplication is reopened
// (mode switch, alt-tab, secure desktop): dupRetryBurst attempts dupRetryDelay
// apart cover a mode switch, later ones come every dupRetrySlow.
type dupRetry struct {
	failures int
	next     time.Time
}

func (r *dupRetry) due(now time.Time) bool { return !now.Before(r.next) }

func (r *dupRetry) failed(now time.Time) {
	r.failures++
	delay := dupRetryDelay
	if r.failures >= dupRetryBurst {
		delay = dupRetrySlow
	}
	r.next = now.Add(delay)
}

// Desktop Duplication pointer shape types (DXGI_OUTDUPL_POINTER_SHAPE_TYPE).
const (
	pointerMonochrome  = 1
	pointerColor       = 2
	pointerMaskedColor = 4
)

// cursorBGRA converts a Desktop Duplication pointer shape (w x h, rows of
// pitch bytes) to straight-alpha BGRA of w x outH pixels; nil for a shape it
// cannot read.
// shortcut: pixels that invert the screen (text cursor) are drawn opaque
// instead; upgrade to a blend with the desktop if inverted cursors matter.
func cursorBGRA(kind uint32, w, h, pitch int, data []byte) (pix []byte, outH int) {
	if w <= 0 || h <= 0 || w > 1024 || h > 2048 || pitch <= 0 || len(data) < pitch*h {
		return nil, 0
	}
	switch kind {
	case pointerMonochrome:
		// A 1 bpp AND mask above a 1 bpp XOR mask.
		outH = h / 2
		if outH == 0 || pitch < (w+7)/8 {
			return nil, 0
		}
		pix = make([]byte, w*outH*4)
		for y := range outH {
			for x := range w {
				bit := byte(0x80) >> (x % 8)
				and := data[y*pitch+x/8]&bit != 0
				xor := data[(y+outH)*pitch+x/8]&bit != 0
				o := pix[(y*w+x)*4:]
				switch {
				case !and && xor:
					o[0], o[1], o[2], o[3] = 255, 255, 255, 255
				case !and || xor: // black, or inverted drawn black
					o[3] = 255
				}
			}
		}
		return pix, outH
	case pointerColor, pointerMaskedColor:
		if pitch < w*4 {
			return nil, 0
		}
		pix = make([]byte, w*h*4)
		for y := range h {
			copy(pix[y*w*4:(y+1)*w*4], data[y*pitch:])
		}
		if kind == pointerMaskedColor {
			// Alpha is a mask: 0 replaces the screen, 0xFF XORs it (black: unchanged).
			for i := 0; i < len(pix); i += 4 {
				if pix[i+3] != 0 && pix[i]|pix[i+1]|pix[i+2] == 0 {
					pix[i+3] = 0
				} else {
					pix[i+3] = 255
				}
			}
		}
		return pix, h
	}
	return nil, 0
}
