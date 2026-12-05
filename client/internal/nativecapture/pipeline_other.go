//go:build !windows

package nativecapture

import (
	"image"
	"time"
)

// Session is unavailable off Windows.
type Session struct{}

// Start always fails off Windows.
func Start(Config, func(Frame)) (*Session, error) { return nil, ErrUnsupported }

func (*Session) RequestKeyframe()    {}
func (*Session) SetPaused(bool)      {}
func (*Session) SetFPS(int)          {}
func (*Session) SetBitrate(int)      {}
func (*Session) SetMaxSize(int, int) {}
func (*Session) Fatal() <-chan error { return nil }
func (*Session) Info() EncoderInfo   { return EncoderInfo{} }
func (*Session) Stats() Stats        { return Stats{} }
func (*Session) Close()              {}

// SetScene does nothing off Windows.
func (*Session) SetScene(Scene, []*image.NRGBA) {}

// Supported is false off Windows.
func Supported() bool { return false }

// Cameras is empty off Windows.
func Cameras() []Camera { return nil }

// Monitors is empty off Windows.
func Monitors() []Monitor { return nil }

// Windows is empty off Windows.
func Windows() []Window { return nil }

// ForegroundWindow is 0 off Windows.
func ForegroundWindow() uint64 { return 0 }

// ExclusiveFullscreenMonitor is 0 off Windows.
func ExclusiveFullscreenMonitor() uintptr { return 0 }

// WindowState reports no window off Windows.
func WindowState(uint64) (bool, bool) { return false, false }

// Thumbnails renders nothing off Windows.
func Thumbnails([]Source, int, int, time.Duration) map[Source][]byte { return nil }
