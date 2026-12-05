//go:build windows

package nativecapture

import (
	"unsafe"

	"golang.org/x/sys/windows"
)

var procSHQueryUserNotificationState = windows.NewLazySystemDLL("shell32.dll").NewProc("SHQueryUserNotificationState")

// ExclusiveFullscreenMonitor returns the monitor (HMONITOR) an
// exclusive-fullscreen Direct3D application covers, or 0. Windows reports only
// that one is running; it owns the foreground, so the foreground window's
// monitor is its screen. Borderless and windowed-fullscreen games are not
// exclusive and report 0.
func ExclusiveFullscreenMonitor() uintptr {
	var state uint32
	if r, _, _ := procSHQueryUserNotificationState.Call(uintptr(unsafe.Pointer(&state))); hresult(r).failed() || state != 3 { // #nosec G103 -- QUNS_RUNNING_D3D_FULL_SCREEN
		return 0
	}
	foreground, _, _ := procGetForegroundWindow.Call()
	if foreground == 0 {
		return 0
	}
	monitor, _, _ := procMonitorFromWindow.Call(foreground, 0) // MONITOR_DEFAULTTONULL
	return monitor
}
