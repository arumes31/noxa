//go:build windows

package nativecapture

import (
	"errors"
	"fmt"
	"log"
	"time"
	"unsafe"
)

var iidIDXGIOutput1 = mustGUID("00cddea8-939b-4b83-a340-a685226666cc")

const (
	dxgiErrorWaitTimeout = 0x887A0027
	// fullscreenPoll is how often a monitor share asks Windows for an
	// exclusive-fullscreen application.
	fullscreenPoll = 500 * time.Millisecond
)

// outduplDesc is DXGI_OUTDUPL_DESC.
type outduplDesc struct {
	Width, Height, RefreshNum, RefreshDen uint32
	Format, ScanlineOrdering, Scaling     uint32
	Rotation                              uint32
	InSystemMemory                        int32
}

// outduplFrameInfo is DXGI_OUTDUPL_FRAME_INFO.
type outduplFrameInfo struct {
	LastPresentTime, LastMouseUpdateTime      int64
	AccumulatedFrames                         uint32
	RectsCoalesced, ProtectedContentMaskedOut int32
	PointerX, PointerY, PointerVisible        int32
	MetadataSize, PointerShapeSize            uint32
}

// painter draws a captured picture and the cursor into a BGRA texture the
// pipeline reads like any captured frame.
type painter struct {
	d   *device
	gfx *quadShader
	in  gpuTexture // the newest picture
	out gpuTexture
	rtv uintptr
	// white > 0: the picture is scRGB and is tone-mapped to SDR with this SDR
	// white level (hdr_windows.go).
	white float32
}

// load copies the w x h tex of format into the painter's own sampled texture.
func (p *painter) load(tex uintptr, w, h int, format uint32) error {
	if p.out.tex == 0 || p.out.w != w || p.out.h != h {
		p.close()
		var err error
		if p.out, p.rtv, err = p.d.renderTarget(w, h); err != nil {
			return err
		}
	}
	if err := p.d.ensurePicture(&p.in, w, h, format); err != nil {
		return err
	}
	p.d.copyRegion(p.in.tex, tex, d3dBox{Right: uint32(w), Bottom: uint32(h), Back: 1}) // #nosec G115
	return nil
}

// paint draws the loaded picture and, when it has one, cursor with its
// top-left corner at (x, y), and returns the result.
func (p *painter) paint(cursor gpuTexture, x, y int32) uintptr {
	w, h := float32(p.in.w), float32(p.in.h)
	full := [4]float32{0, 0, 1, 1}
	p.gfx.begin(p.rtv, p.in.w, p.in.h)
	if p.white > 0 {
		p.gfx.toneMap(p.in.srv, p.white)
	} else {
		p.gfx.quad(p.in.srv, quadConstants{dst: full, uv: full, flags: [4]float32{1, 0, 1, 0}})
	}
	if cursor.srv != 0 {
		dst := [4]float32{float32(x) / w, float32(y) / h, float32(cursor.w) / w, float32(cursor.h) / h}
		p.gfx.quad(cursor.srv, quadConstants{dst: dst, uv: full, flags: [4]float32{1, 0, 0, 0}})
	}
	p.gfx.unbind()
	return p.out.tex
}

func (p *painter) close() {
	p.in.close()
	p.out.close()
	release(p.rtv)
	p.rtv = 0
}

// duplicator captures one monitor with DXGI Desktop Duplication, which also
// sees an exclusive-fullscreen application. The desktop image carries no
// cursor: it is drawn on top, as Windows Graphics Capture does for its frames.
type duplicator struct {
	d      *device
	dup    uintptr
	w, h   int
	format uint32
	paint  painter
	cursor gpuTexture
	cx, cy int32
	shown  bool
}

// newDuplicator duplicates monitor. With toneMap, a monitor in HDR mode is
// duplicated in scRGB and tone-mapped; where that is refused it is duplicated
// as SDR like any other.
func newDuplicator(d *device, gfx *quadShader, monitor uintptr, toneMap bool) (*duplicator, error) {
	adapter, output := monitorOutput(monitor)
	if output == 0 {
		return nil, errors.New("monitor has no DXGI output")
	}
	release(adapter)
	defer release(output)
	u := &duplicator{d: d, paint: painter{d: d, gfx: gfx}}
	want := uint32(dxgiFormatB8G8R8A8)
	if toneMap {
		if white, hdr := outputHDR(output); hdr && gfx.enableHDR() == nil {
			if out5, err := queryInterface(output, &iidIDXGIOutput5); err == nil {
				format := uint32(dxgiFormatRGBA16F)
				// #nosec G103 -- IDXGIOutput5::DuplicateOutput1(device, flags, format count, formats, out)
				if vcall(out5, 26, d.dev, 0, 1, uintptr(unsafe.Pointer(&format)), uintptr(unsafe.Pointer(&u.dup))).succeeded() {
					u.paint.white, want = white, format
				}
				release(out5)
			}
		}
	}
	if u.dup == 0 {
		out1, err := queryInterface(output, &iidIDXGIOutput1)
		if err != nil {
			return nil, err
		}
		defer release(out1)
		// Fails unless d sits on the adapter driving the monitor (newDevice prefers it).
		if hr := vcall(out1, 22, d.dev, uintptr(unsafe.Pointer(&u.dup))); hr.failed() { // #nosec G103 -- IDXGIOutput1::DuplicateOutput
			return nil, hr.err("DuplicateOutput")
		}
	}
	var desc outduplDesc
	vcall(u.dup, 7, uintptr(unsafe.Pointer(&desc))) // #nosec G103 -- IDXGIOutputDuplication::GetDesc
	// shortcut: a rotated monitor's image arrives unrotated, so it stays with
	// WGC; rotate in the painter if exclusive-fullscreen portrait games matter.
	if desc.Rotation > 1 || desc.Format != want || desc.Width == 0 || desc.Height == 0 {
		u.close()
		return nil, fmt.Errorf("desktop duplication: unsupported output (rotation %d, format %d)", desc.Rotation, desc.Format)
	}
	u.w, u.h, u.format = int(desc.Width), int(desc.Height), desc.Format
	return u, nil
}

// latest hands the desktop with the cursor to use when either changed. Any
// error (DXGI_ERROR_ACCESS_LOST after a mode switch or alt-tab) means the
// duplication must be reopened.
func (u *duplicator) latest(use func(tex uintptr, w, h uint32)) (bool, error) {
	var info outduplFrameInfo
	var resource uintptr
	hr := vcall(u.dup, 8, 0, uintptr(unsafe.Pointer(&info)), uintptr(unsafe.Pointer(&resource))) // #nosec G103 -- AcquireNextFrame, no wait
	// #nosec G115 -- an HRESULT is the low 32 bits
	if uint32(hr) == dxgiErrorWaitTimeout {
		return false, nil // nothing changed
	}
	if hr.failed() {
		return false, hr.err("AcquireNextFrame")
	}
	defer vcall(u.dup, 14) // ReleaseFrame
	defer release(resource)
	changed := false
	if info.LastPresentTime != 0 || info.AccumulatedFrames != 0 {
		tex, err := queryInterface(resource, &iidID3D11Texture2D)
		if err != nil {
			return false, err
		}
		err = u.paint.load(tex, u.w, u.h, u.format)
		release(tex)
		if err != nil {
			return false, err
		}
		changed = true
	}
	if info.LastMouseUpdateTime != 0 {
		u.cx, u.cy, u.shown = info.PointerX, info.PointerY, info.PointerVisible != 0
		if info.PointerShapeSize != 0 {
			u.loadCursor(info.PointerShapeSize)
		}
		changed = true
	}
	if !changed || u.paint.in.tex == 0 {
		return false, nil
	}
	var cursor gpuTexture
	if u.shown {
		cursor = u.cursor
	}
	use(u.paint.paint(cursor, u.cx, u.cy), uint32(u.w), uint32(u.h)) // #nosec G115
	return true, nil
}

func (u *duplicator) loadCursor(size uint32) {
	buf := make([]byte, size)
	var need uint32
	var shape struct {
		Type, Width, Height, Pitch uint32
		HotX, HotY                 int32
	}
	// #nosec G103 -- GetFramePointerShape fills the buffer and the shape description synchronously.
	if hr := vcall(u.dup, 11, uintptr(size), uintptr(unsafe.Pointer(&buf[0])), uintptr(unsafe.Pointer(&need)), uintptr(unsafe.Pointer(&shape))); hr.failed() {
		return
	}
	u.cursor.close()
	if pix, h := cursorBGRA(shape.Type, int(shape.Width), int(shape.Height), int(shape.Pitch), buf); pix != nil {
		if t, err := u.d.uploadTexture(pix, int(shape.Width), h, int(shape.Width)*4, dxgiFormatB8G8R8A8); err == nil {
			u.cursor = t
		}
	}
}

func (u *duplicator) close() {
	u.cursor.close()
	u.paint.close()
	release(u.dup)
	u.dup = 0
}

// monitorCapture is a monitor share's frameSource: Windows Graphics Capture,
// and Desktop Duplication only while an exclusive-fullscreen application owns
// the monitor (WGC then delivers nothing or a stale frame). A share that never
// sees that state never opens a duplication.
type monitorCapture struct {
	d         *device
	monitor   uintptr
	toneMap   bool // Config.HDRToneMap
	wgc       *capturer
	gfx       *quadShader // for the duplicator, created with the first one
	dup       *duplicator
	retry     dupRetry
	polled    time.Time
	exclusive bool
}

// newMonitorCapture opens the capture of a monitor. With toneMap (the
// experimental setting) a monitor in HDR mode is captured in scRGB and
// tone-mapped to SDR; HDR mode is read here and whenever a duplication opens.
func newMonitorCapture(d *device, src Source, toneMap bool) (*monitorCapture, error) {
	m := &monitorCapture{d: d, monitor: sourceMonitor(src), toneMap: toneMap}
	var hdr *painter
	if toneMap {
		if white, on := monitorHDR(m.monitor); on {
			var err error
			if m.gfx, err = newQuadShader(d); err == nil {
				err = m.gfx.enableHDR()
			}
			if err != nil {
				log.Printf("native capture: HDR tone mapping unavailable: %v", err)
			} else {
				log.Printf("native capture: HDR monitor, tone mapping with SDR white %.2f", white)
				hdr = &painter{d: d, gfx: m.gfx, white: white}
			}
		}
	}
	var err error
	if m.wgc, err = newCapturer(d, src, hdr); err != nil {
		m.close()
		return nil, err
	}
	return m, nil
}

func (m *monitorCapture) latest(use func(tex uintptr, w, h uint32)) (bool, error) {
	now := time.Now()
	if now.Sub(m.polled) >= fullscreenPoll {
		m.polled = now
		exclusive := m.monitor != 0 && ExclusiveFullscreenMonitor() == m.monitor
		if exclusive != m.exclusive {
			log.Printf("native capture: exclusive fullscreen on the shared monitor: %v", exclusive)
		}
		m.exclusive = exclusive
	}
	// WGC keeps running and is drained. Under exclusive fullscreen its frames
	// may be stale: they are used only while no duplication is open.
	used := false
	if _, err := m.wgc.latest(func(tex uintptr, w, h uint32) {
		if !m.exclusive || m.dup == nil {
			use(tex, w, h)
			used = true
		}
	}); err != nil {
		return false, err
	}
	if used {
		if m.exclusive {
			m.open(now) // from the next tick on
		} else {
			m.closeDuplicator()
		}
		return true, nil
	}
	// After exclusive fullscreen ends, the open duplication still delivers
	// until the first WGC frame closes it above: no gap and no stale picture.
	// It is not reopened then.
	if m.exclusive || m.dup != nil {
		return m.duplicated(now, use), nil
	}
	return false, nil
}

// open (re)opens the duplication within the dupRetry bounds.
func (m *monitorCapture) open(now time.Time) {
	if m.dup != nil || !m.retry.due(now) {
		return
	}
	var err error
	if m.gfx == nil {
		m.gfx, err = newQuadShader(m.d)
	}
	if err == nil {
		m.dup, err = newDuplicator(m.d, m.gfx, m.monitor, m.toneMap)
	}
	if err != nil {
		m.lost(now, err)
	}
}

// duplicated delivers a Desktop Duplication frame. Its failures never end
// the share: WGC stays the primary source.
func (m *monitorCapture) duplicated(now time.Time, use func(tex uintptr, w, h uint32)) bool {
	if m.exclusive {
		m.open(now)
	}
	if m.dup == nil {
		return false
	}
	got, err := m.dup.latest(use)
	if err != nil {
		m.dup.close()
		m.dup = nil
		m.lost(now, err)
		return false
	}
	if got {
		m.retry = dupRetry{}
	}
	return got
}

func (m *monitorCapture) lost(now time.Time, err error) {
	m.retry.failed(now)
	if m.retry.failures == dupRetryBurst {
		log.Printf("native capture: desktop duplication unavailable: %v", err)
	}
}

func (m *monitorCapture) closeDuplicator() {
	if m.dup != nil {
		m.dup.close()
		m.dup = nil
	}
	m.retry = dupRetry{}
}

func (m *monitorCapture) close() {
	m.closeDuplicator()
	if m.wgc != nil {
		m.wgc.close()
	}
	if m.gfx != nil {
		m.gfx.close()
	}
}
