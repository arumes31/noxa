//go:build windows

package nativecapture

import (
	"unsafe"

	"golang.org/x/sys/windows"
)

// Experimental HDR to SDR tone mapping (Config.HDRToneMap): a monitor in HDR
// mode is captured in scRGB half floats and drawn into the BGRA picture the
// pipeline expects. Nothing here runs with the setting off.

var (
	iidIDXGIOutput5 = mustGUID("80a07424-ab52-42eb-833c-0c42fd282d98")
	iidIDXGIOutput6 = mustGUID("068346e8-aaec-4b84-add7-137f513f77a1")

	procGetDisplayConfigBufferSizes = user32.NewProc("GetDisplayConfigBufferSizes")
	procQueryDisplayConfig          = user32.NewProc("QueryDisplayConfig")
	procDisplayConfigGetDeviceInfo  = user32.NewProc("DisplayConfigGetDeviceInfo")
)

const (
	// dxgiFormatRGBA16F is DXGI_FORMAT_R16G16B16A16_FLOAT; the WinRT
	// DirectXPixelFormat for a frame pool has the same value.
	dxgiFormatRGBA16F = 10
	colorSpaceHDR10   = 12 // DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
)

// toneMapHLSL follows compositorHLSL and is toneMap (tonemap.go) on the GPU:
// flags.w is the SDR white level, color.x the knee, color.y the input bound.
// The target has the picture's size, so each pixel loads its own texel: a
// filtered sample would spread one infinite or NaN texel to its neighbours.
const toneMapHLSL = `
float4 ps_hdr(V i) : SV_Target {
	float3 c = clamp(t.Load(int3(i.pos.xy, 0)).rgb / flags.w, 0, color.y);
	float m = max(c.r, max(c.g, c.b));
	float d = 1 - color.x;
	if (m > color.x) c *= (1 - d * d / (m - color.x + d)) / m;
	c = lerp(c * 12.92, 1.055 * pow(abs(c), 1 / 2.4) - 0.055, step(0.0031308, c));
	return float4(c, 1);
}`

// enableHDR compiles the tone-mapping pixel shader (once).
func (c *quadShader) enableHDR() error {
	if c.hdr != 0 {
		return nil
	}
	blob, err := compileShader(compositorHLSL+toneMapHLSL, "ps_hdr", "ps_4_0")
	if err != nil {
		return err
	}
	defer release(blob)
	ptr, n := blobBytes(blob)
	return vcall(c.d.dev, 15, ptr, n, 0, uintptr(unsafe.Pointer(&c.hdr))).err("CreatePixelShader") // #nosec G103
}

// toneMap draws the scRGB texture behind srv over the whole target as SDR.
func (c *quadShader) toneMap(srv uintptr, white float32) {
	full := [4]float32{0, 0, 1, 1}
	vcall(c.d.ctx, 9, c.hdr, 0, 0) // PSSetShader
	c.quad(srv, quadConstants{dst: full, uv: full, color: [4]float32{toneKnee, toneMaxInput}, flags: [4]float32{1, 0, 1, white}})
	vcall(c.d.ctx, 9, c.ps, 0, 0)
}

// dxgiOutputDesc1 is DXGI_OUTPUT_DESC1.
type dxgiOutputDesc1 struct {
	DeviceName               [32]uint16
	Desktop                  rect
	Attached                 int32
	Rotation                 uint32
	Monitor                  uintptr
	BitsPerColor, ColorSpace uint32
	Primaries                [8]float32
	MinLuminance             float32
	MaxLuminance             float32
	MaxFullFrameLuminance    float32
}

// outputHDR reports whether a DXGI output is in HDR mode and, if it is, its
// SDR white level in scRGB units (1.0 = 80 nits).
func outputHDR(output uintptr) (white float32, hdr bool) {
	out6, err := queryInterface(output, &iidIDXGIOutput6) // Windows 10 1803
	if err != nil {
		return 0, false
	}
	defer release(out6)
	var desc dxgiOutputDesc1
	if hr := vcall(out6, 27, uintptr(unsafe.Pointer(&desc))); hr.failed() || desc.ColorSpace != colorSpaceHDR10 { // #nosec G103 -- IDXGIOutput6::GetDesc1
		return 0, false
	}
	return sdrWhite(desc.DeviceName), true
}

// monitorHDR is outputHDR for a monitor handle.
func monitorHDR(monitor uintptr) (white float32, hdr bool) {
	adapter, output := monitorOutput(monitor)
	defer release(adapter)
	defer release(output)
	return outputHDR(output)
}

// displayConfigPath is DISPLAYCONFIG_PATH_INFO.
type displayConfigPath struct {
	SourceAdapter                     windows.LUID
	SourceID, SourceMode, SourceFlags uint32
	TargetAdapter                     windows.LUID
	TargetID, TargetMode              uint32
	Technology, Rotation, Scaling     uint32
	RefreshNum, RefreshDen, ScanLine  uint32
	TargetAvailable                   int32
	TargetFlags                       uint32
	Flags                             uint32
}

// displayConfigHeader is DISPLAYCONFIG_DEVICE_INFO_HEADER.
type displayConfigHeader struct {
	Type, Size uint32
	Adapter    windows.LUID
	ID         uint32
}

// sdrWhite is the SDR white level (the Windows "SDR content brightness") of
// the display with the GDI device name, in scRGB units; defaultSDRWhite when
// Windows does not report it.
func sdrWhite(device [32]uint16) float32 {
	const activePaths = 2 // QDC_ONLY_ACTIVE_PATHS
	var paths, modes uint32
	// #nosec G103 -- out counts.
	if r, _, _ := procGetDisplayConfigBufferSizes.Call(activePaths, uintptr(unsafe.Pointer(&paths)), uintptr(unsafe.Pointer(&modes))); r != 0 || paths == 0 || modes == 0 {
		return defaultSDRWhite
	}
	path := make([]displayConfigPath, paths)
	mode := make([][64]byte, modes) // DISPLAYCONFIG_MODE_INFO, not read
	// #nosec G103 -- QueryDisplayConfig fills both arrays within the counts.
	if r, _, _ := procQueryDisplayConfig.Call(activePaths, uintptr(unsafe.Pointer(&paths)), uintptr(unsafe.Pointer(&path[0])),
		uintptr(unsafe.Pointer(&modes)), uintptr(unsafe.Pointer(&mode[0])), 0); r != 0 {
		return defaultSDRWhite
	}
	for _, p := range path[:min(int(paths), len(path))] {
		source := struct {
			displayConfigHeader
			Name [32]uint16
		}{displayConfigHeader: displayConfigHeader{Type: 1, Adapter: p.SourceAdapter, ID: p.SourceID}} // DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME
		source.Size = uint32(unsafe.Sizeof(source))
		if r, _, _ := procDisplayConfigGetDeviceInfo.Call(uintptr(unsafe.Pointer(&source))); r != 0 || source.Name != device { // #nosec G103
			continue
		}
		level := struct {
			displayConfigHeader
			SDRWhiteLevel uint32 // 1000 = 80 nits
		}{displayConfigHeader: displayConfigHeader{Type: 11, Adapter: p.TargetAdapter, ID: p.TargetID}} // DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL
		level.Size = uint32(unsafe.Sizeof(level))
		if r, _, _ := procDisplayConfigGetDeviceInfo.Call(uintptr(unsafe.Pointer(&level))); r == 0 && level.SDRWhiteLevel > 0 { // #nosec G103
			return float32(level.SDRWhiteLevel) / 1000
		}
	}
	return defaultSDRWhite
}
