//go:build windows

package nativecapture

import (
	"os"
	"runtime"
	"slices"
	"testing"
	"time"
)

func TestExclusiveFullscreenMonitorIsAKnownMonitorOrNone(t *testing.T) {
	m := ExclusiveFullscreenMonitor()
	if m != 0 && !slices.ContainsFunc(monitors(), func(info monitorInfo) bool { return info.handle == m }) {
		t.Fatalf("exclusive fullscreen on unknown monitor %#x", m)
	}
}

// TestMonitorCaptureFallsBackToDesktopDuplication forces the
// exclusive-fullscreen state and expects the primary monitor's picture from
// Desktop Duplication, then WGC again once the state ends.
// NOXA_NATIVE_CAPTURE=1 on an interactive Windows desktop enables it.
func TestMonitorCaptureFallsBackToDesktopDuplication(t *testing.T) {
	if os.Getenv("NOXA_NATIVE_CAPTURE") == "" {
		t.Skip("set NOXA_NATIVE_CAPTURE=1 on an interactive Windows desktop")
	}
	src := Source{}
	for i, m := range Monitors() {
		if m.Primary {
			src.Monitor = i
		}
	}
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	initThread()
	d, err := newDevice(sourceMonitor(src))
	if err != nil {
		t.Skipf("no D3D11 device: %v", err)
	}
	defer d.close()
	m, err := newMonitorCapture(d, src, false)
	if err != nil {
		t.Fatal(err)
	}
	defer m.close()
	want := Monitors()[src.Monitor]
	frame := func() (w, h int, lit bool) {
		t.Helper()
		for deadline := time.Now().Add(3 * time.Second); time.Now().Before(deadline); time.Sleep(10 * time.Millisecond) {
			got, err := m.latest(func(tex uintptr, fw, fh uint32) {
				w, h = int(fw), int(fh)
				lit = slices.ContainsFunc(readBack(t, d, tex, w, h), func(b byte) bool { return b != 0 })
			})
			if err != nil {
				t.Fatal(err)
			}
			if got && w != 0 {
				return w, h, lit
			}
		}
		t.Fatal("no frame")
		return 0, 0, false
	}
	win := startAnimatedWindow(t, false, 400, 300) // repaints: both sources keep delivering
	defer win.close()
	m.polled = time.Now().Add(time.Hour) // no re-poll during the test
	// Without exclusive fullscreen nothing of Desktop Duplication is created.
	if frame(); m.dup != nil || m.gfx != nil {
		t.Fatal("a monitor share opened Desktop Duplication without exclusive fullscreen")
	}
	m.exclusive = true
	// The first frame may be WGC's: the duplication opens with it.
	frame()
	if m.dup == nil {
		t.Fatal("exclusive fullscreen did not open Desktop Duplication")
	}
	w, h, lit := frame()
	if w != want.Width || h != want.Height || !lit {
		t.Fatalf("duplicated frame %dx%d lit=%v, want %dx%d", w, h, lit, want.Width, want.Height)
	}
	m.exclusive = false
	// The duplication may bridge until WGC's next frame, which closes it.
	for deadline := time.Now().Add(3 * time.Second); m.dup != nil && time.Now().Before(deadline); {
		frame()
	}
	if m.dup != nil {
		t.Fatal("a WGC frame after the fallback did not close Desktop Duplication")
	}
}
