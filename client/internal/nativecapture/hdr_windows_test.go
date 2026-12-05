//go:build windows

package nativecapture

import (
	"encoding/binary"
	"math"
	"os"
	"runtime"
	"testing"
	"unsafe"
)

// The hand-written Win32 structures must have the SDK's sizes: a wrong one
// corrupts memory instead of failing.
func TestCaptureStructLayouts(t *testing.T) {
	for name, c := range map[string][2]uintptr{
		"DXGI_OUTDUPL_DESC":                {unsafe.Sizeof(outduplDesc{}), 36},
		"DXGI_OUTDUPL_FRAME_INFO":          {unsafe.Sizeof(outduplFrameInfo{}), 48},
		"DXGI_OUTPUT_DESC1":                {unsafe.Sizeof(dxgiOutputDesc1{}), 152},
		"DXGI_OUTPUT_DESC1.ColorSpace":     {unsafe.Offsetof(dxgiOutputDesc1{}.ColorSpace), 100},
		"DISPLAYCONFIG_PATH_INFO":          {unsafe.Sizeof(displayConfigPath{}), 72},
		"DISPLAYCONFIG_PATH_INFO.target":   {unsafe.Offsetof(displayConfigPath{}.TargetAdapter), 20},
		"DISPLAYCONFIG_DEVICE_INFO_HEADER": {unsafe.Sizeof(displayConfigHeader{}), 20},
	} {
		if c[0] != c[1] {
			t.Errorf("%s: %d bytes, the Windows SDK has %d", name, c[0], c[1])
		}
	}
}

func TestSDRWhiteLevelOfEveryMonitor(t *testing.T) {
	for _, m := range monitors() {
		adapter, output := monitorOutput(m.handle)
		if output == 0 {
			continue // a session without DXGI outputs
		}
		release(adapter)
		var desc dxgiOutputDesc
		vcall(output, 7, uintptr(unsafe.Pointer(&desc))) // IDXGIOutput::GetDesc
		release(output)
		white, hdr := monitorHDR(m.handle)
		level := sdrWhite(desc.DeviceName)
		t.Logf("monitor %#x: hdr=%v white=%v, SDR white level %v", m.handle, hdr, white, level)
		if !(level > 0) || level > 100 || hdr && white != level {
			t.Errorf("monitor %#x: SDR white level %v (hdr %v: %v)", m.handle, level, hdr, white)
		}
	}
}

// checkToneMapShader draws scRGB half-float pixels through the tone-mapping
// shader and compares them with toneMap, the Go mirror of the curve.
func checkToneMapShader(t *testing.T, d *device) {
	t.Helper()
	gfx, err := newQuadShader(d)
	if err != nil {
		t.Fatal(err)
	}
	defer gfx.close()
	if err := gfx.enableHDR(); err != nil {
		t.Fatal(err)
	}
	const white = 3
	inf := float32(math.Inf(1))
	colors := [][3]float32{
		{0, 0, 0}, {0.006, 0.006, 0.006}, {0.75, 0.75, 0.75}, {1.5, 1.5, 1.5}, {2.4, 2.4, 2.4}, {3, 3, 3}, // the SDR range of this white level
		{6, 6, 6}, {30, 30, 30}, {1000, 1000, 1000}, {65504, 65504, 65504}, {inf, inf, inf}, // highlights
		{12, 3, 0.75}, {3, 0, 0}, {0, 0.75, 24}, {-1, 1.5, -0.25}, // colours, also outside sRGB
	}
	pix := make([]byte, len(colors)*8)
	for i, c := range colors {
		for j, v := range c {
			binary.LittleEndian.PutUint16(pix[i*8+j*2:], halfFloat(v))
		}
		binary.LittleEndian.PutUint16(pix[i*8+6:], halfFloat(1))
	}
	src, err := d.uploadTexture(pix, len(colors), 1, len(colors)*8, dxgiFormatRGBA16F)
	if err != nil {
		t.Fatal(err)
	}
	defer src.close()
	p := &painter{d: d, gfx: gfx, white: white}
	defer p.close()
	if err := p.load(src.tex, len(colors), 1, dxgiFormatRGBA16F); err != nil {
		t.Fatal(err)
	}
	out := readBack(t, d, p.paint(gpuTexture{}, 0, 0), len(colors), 1)
	for i, c := range colors {
		r, g, b := toneMap(float64(c[0]), float64(c[1]), float64(c[2]), white)
		want := [3]int{int(math.Round(r * 255)), int(math.Round(g * 255)), int(math.Round(b * 255))}
		if got := pixel(out, len(colors), i, 0); !near(got, want, 2) {
			t.Errorf("scRGB %v: shader %v, toneMap %v", c, got, want)
		}
	}
}

// halfFloat encodes v as an IEEE 754 half float: the mantissa is truncated,
// and values too small for a normal half become zero.
func halfFloat(v float32) uint16 {
	bits := math.Float32bits(v)
	sign := uint16(bits >> 16 & 0x8000)
	exp := int(bits>>23&0xFF) - 127 + 15
	switch {
	case exp <= 0:
		return sign
	case exp >= 31:
		return sign | 0x7C00
	}
	return sign | uint16(exp)<<10 | uint16(bits>>13&0x3FF)
}

// TestToneMapShaderMatchesGo needs a GPU: NOXA_NATIVE_CAPTURE=1 enables it.
func TestToneMapShaderMatchesGo(t *testing.T) {
	if os.Getenv("NOXA_NATIVE_CAPTURE") == "" {
		t.Skip("set NOXA_NATIVE_CAPTURE=1 on an interactive Windows desktop")
	}
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	initThread()
	d, err := newDevice(0)
	if err != nil {
		t.Skipf("no D3D11 device: %v", err)
	}
	defer d.close()
	checkToneMapShader(t, d)
}
