//go:build windows

package main

import (
	"os"
	"testing"
	"time"
	"unsafe"
)

// This opt-in desktop test creates only the owned, click-through overlay.
func TestNativeGamingOverlay(t *testing.T) {
	if os.Getenv("NOXA_TEST_NATIVE_OVERLAY") != "1" {
		t.Skip("requires an interactive Windows desktop")
	}
	window, err := newNativeGamingOverlay(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer window.Close()
	snapshot := normalizeGamingOverlay(GamingOverlaySnapshot{Active: true, Animate: true, Title: "Overlay UI test", Status: "Muted", Speakers: []GamingOverlaySpeaker{{Name: "Alice", Speaking: true}}})
	window.Update(snapshot)
	var hwnd uintptr
	overlayWindows.Range(func(key, _ any) bool { hwnd = key.(uintptr); return false })
	if hwnd == 0 {
		t.Fatal("overlay window not registered")
	}
	visible := func() bool { value, _, _ := procIsWindowVisible.Call(hwnd); return value != 0 }
	deadline := time.Now().Add(2 * time.Second)
	for !visible() && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if !visible() {
		t.Fatal("active overlay did not become visible")
	}
	style, _, _ := user32.NewProc("GetWindowLongW").Call(hwnd, ^uintptr(19))
	if style&0x080800A8 != 0x080800A8 {
		t.Fatalf("overlay is not topmost/click-through/noactivate: %#x", style)
	}
	monitors := nativeGamingOverlayMonitors()
	if len(monitors) == 0 {
		t.Fatal("no Windows display found")
	}
	primary := selectOverlayMonitor(monitors, "")
	if !primary.Primary {
		t.Fatal("default overlay monitor is not the primary display")
	}
	placement := func(s GamingOverlaySnapshot, m GamingOverlayMonitor) (int32, int32, int32, int32) {
		t.Helper()
		_, _, w, h := gamingOverlayPlacement(s, m)
		r, err := newOverlayRenderer(s, int(w), int(h), nativeOverlayLabel)
		if err != nil {
			t.Fatal(err)
		}
		return gamingOverlayPlacementSized(s, m, int32(r.base.Bounds().Dx()), int32(r.base.Bounds().Dy()))
	}
	x, y, width, height := placement(snapshot, primary)
	var rect overlayRect
	_, _, _ = user32.NewProc("GetWindowRect").Call(hwnd, uintptr(unsafe.Pointer(&rect)))
	if rect.Left != x || rect.Top != y || rect.Right-rect.Left != width || rect.Bottom-rect.Top != height {
		t.Fatalf("default overlay is not positioned on the primary desktop: %+v", rect)
	}
	// Longer names extend the sole Default design on the live native surface.
	snapshot.Style = "default"
	snapshot.Speakers[0].Name = "TheLegendaryNightwalker"
	_, _, capacityWidth, capacityHeight := gamingOverlayPlacement(snapshot, primary)
	renderer, err := newOverlayRenderer(snapshot, int(capacityWidth), int(capacityHeight), nativeOverlayLabel)
	if err != nil {
		t.Fatal(err)
	}
	actualWidth, actualHeight := int32(renderer.base.Bounds().Dx()), int32(renderer.base.Bounds().Dy())
	x, y, width, height = gamingOverlayPlacementSized(snapshot, primary, actualWidth, actualHeight)
	window.Update(snapshot)
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		_, _, _ = user32.NewProc("GetWindowRect").Call(hwnd, uintptr(unsafe.Pointer(&rect)))
		if rect.Left == x && rect.Top == y && rect.Right-rect.Left == width && rect.Bottom-rect.Top == height {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if !visible() || rect.Left != x || rect.Top != y || rect.Right-rect.Left != width || rect.Bottom-rect.Top != height {
		t.Fatalf("mist design did not reach the live native surface: %+v", rect)
	}
	preview := normalizeGamingOverlay(GamingOverlaySnapshot{Active: true, Animate: true, Title: "Preview", Monitor: monitors[0].ID, Position: "custom", X: 100, Y: 100, Scale: 150, Opacity: 40, Speakers: []GamingOverlaySpeaker{{Name: "Alex", Speaking: true}}})
	window.Preview(preview)
	window.Update(GamingOverlaySnapshot{}) // routine idle poll must not hide a preview
	x, y, width, height = placement(preview, monitors[0])
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		_, _, _ = user32.NewProc("GetWindowRect").Call(hwnd, uintptr(unsafe.Pointer(&rect)))
		if rect.Left == x && rect.Top == y && rect.Right-rect.Left == width && rect.Bottom-rect.Top == height {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if !visible() || rect.Left != x || rect.Top != y || rect.Right-rect.Left != width || rect.Bottom-rect.Top != height {
		t.Fatalf("preview layout did not reach native window: %+v", rect)
	}
	// Expiry restores the regular inactive snapshot without a UI heartbeat.
	native := window.(*nativeOverlay)
	native.mu.Lock()
	native.previewUntil = time.Now().Add(-time.Second)
	native.mu.Unlock()
	window.Update(GamingOverlaySnapshot{})
	deadline = time.Now().Add(2 * time.Second)
	for visible() && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if visible() {
		t.Fatal("inactive overlay did not hide")
	}
}
