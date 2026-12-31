//! One D3D11 device per source: scaling, NV12 conversion and Studio layers are
//! pixel shaders, so they also run on Windows' software renderer.

use noxa_client::desktop::{CaptureError, PixelRect, RectF};
use noxa_client_video::{Nv12Frame, YuvMatrix};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::core::{Interface, PCSTR, s};

use super::failed;

/// `quad` draws a picture or a colour (straight alpha, as PNG overlays have it);
/// `luma` and `chroma` fill the two NV12 planes.
const HLSL: &str = "
cbuffer Quad : register(b0) {
	float4 dst; float4 uv; float4 color; float4 flags; float4 kr; float4 kb; float4 taps;
};
struct V { float4 pos : SV_Position; float2 tex : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
	float2 c = float2(id & 1, id >> 1);
	float2 p = dst.xy + c * dst.zw;
	V o;
	o.pos = float4(p.x * 2 - 1, 1 - p.y * 2, 0, 1);
	o.tex = uv.xy + c * uv.zw;
	return o;
}
Texture2D t : register(t0);
SamplerState s : register(s0);
float4 quad(V i) : SV_Target {
	float4 c = flags.y > 0.5 ? color : t.Sample(s, i.tex);
	if (flags.z > 0.5) c.a = 1;
	c.a *= flags.x;
	return c;
}
float4 box(float2 at, float2 d) {
	float4 c = t.Sample(s, at - d) + t.Sample(s, at + d)
		+ t.Sample(s, at + float2(d.x, -d.y)) + t.Sample(s, at + float2(-d.x, d.y));
	return float4(c.rgb / 4, 1);
}
float4 luma(V i) : SV_Target { return dot(box(i.tex, taps.xy), color); }
float4 chroma(V i) : SV_Target {
	float4 c = box(i.tex, taps.zw);
	return float4(dot(c, kb), dot(c, kr), 0, 1);
}";

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Quad {
    dst: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
    /// Alpha, solid, opaque.
    flags: [f32; 4],
    kr: [f32; 4],
    kb: [f32; 4],
    taps: [f32; 4],
}

const FULL: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// A texture that shaders can read.
#[derive(Clone)]
pub(super) struct Picture {
    pub texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    pub w: i32,
    pub h: i32,
}

/// A texture that can also be drawn into.
pub(super) struct Target {
    pub picture: Picture,
    view: ID3D11RenderTargetView,
}

/// An NV12 plane: drawn on the GPU, then copied to `staging` and read.
struct Plane {
    target: Target,
    staging: ID3D11Texture2D,
    bytes_per_pixel: usize,
}

pub(super) struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub winrt: IDirect3DDevice,
    vs: ID3D11VertexShader,
    quad: ID3D11PixelShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    constants: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    planes: Option<[Plane; 2]>,
}

#[allow(unsafe_code)]
fn create(
    adapter: Option<&IDXGIAdapter>,
    kind: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let (mut device, mut context) = (None, None);
    // SAFETY: the out pointers are valid; a null module goes with these driver types.
    unsafe {
        D3D11CreateDevice(
            adapter,
            kind,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    device
        .zip(context)
        .ok_or_else(|| windows::Win32::Foundation::E_FAIL.into())
}

/// The adapter that shows `monitor`: frames captured there need no copy
/// between GPUs.
#[allow(unsafe_code)]
fn monitor_adapter(monitor: HMONITOR) -> Option<IDXGIAdapter> {
    if monitor.is_invalid() {
        return None;
    }
    // SAFETY: plain enumeration; it ends with DXGI_ERROR_NOT_FOUND.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        (0..)
            .map_while(|i| factory.EnumAdapters(i).ok())
            .find(|adapter| {
                (0..)
                    .map_while(|i| adapter.EnumOutputs(i).ok())
                    .any(|output| output.GetDesc().is_ok_and(|d| d.Monitor == monitor))
            })
    }
}

/// A device on real hardware that decodes video, for Media Foundation.
pub(super) fn video_device() -> Option<ID3D11Device> {
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let (device, _) = create(None, D3D_DRIVER_TYPE_HARDWARE, flags).ok()?;
    protect(&device);
    Some(device)
}

/// Capture and codecs use the device on their own threads too.
#[allow(unsafe_code)]
fn protect(device: &ID3D11Device) {
    if let Ok(threads) = device.cast::<ID3D11Multithread>() {
        // SAFETY: no preconditions.
        let _ = unsafe { threads.SetMultithreadProtected(true) };
    }
}

#[allow(unsafe_code)]
fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, CaptureError> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source is passed with its length, the names are constant
    // NUL-terminated strings, and the blob is copied while it is alive.
    unsafe {
        D3DCompile(
            HLSL.as_ptr().cast(),
            HLSL.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )
        .map_err(failed("D3DCompile"))?;
        let code = code.ok_or_else(|| CaptureError::Backend("D3DCompile: no code".to_owned()))?;
        let start = code.GetBufferPointer().cast::<u8>();
        Ok(std::slice::from_raw_parts(start, code.GetBufferSize()).to_vec())
    }
}

impl Gpu {
    /// On the adapter of `monitor`, else the default one, else in software.
    #[allow(unsafe_code)]
    pub fn new(monitor: HMONITOR) -> Result<Self, CaptureError> {
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let (device, context) = monitor_adapter(monitor)
            .and_then(|adapter| create(Some(&adapter), D3D_DRIVER_TYPE_UNKNOWN, flags).ok())
            .or_else(|| create(None, D3D_DRIVER_TYPE_HARDWARE, flags).ok())
            .map_or_else(|| create(None, D3D_DRIVER_TYPE_WARP, flags), Ok)
            .map_err(failed("D3D11CreateDevice"))?;
        protect(&device);
        let e = failed("D3D11 setup");
        let mut blend = D3D11_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let sampler = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let constants = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Quad>() as u32,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let vs_code = compile(s!("vs"), s!("vs_4_0"))?;
        let ps = |entry| -> Result<Option<ID3D11PixelShader>, CaptureError> {
            let code = compile(entry, s!("ps_4_0"))?;
            let mut out = None;
            // SAFETY: compiled code and a valid out place.
            unsafe { device.CreatePixelShader(&code, None, Some(&mut out)) }
                .map_err(failed("CreatePixelShader"))?;
            Ok(out)
        };
        let shaders = (ps(s!("quad"))?, ps(s!("luma"))?, ps(s!("chroma"))?);
        let (mut vs, mut cb, mut sampler_state, mut blend_state) = (None, None, None, None);
        // SAFETY: the descriptions are complete and the out places valid; the
        // WinRT device keeps its own reference.
        let winrt = unsafe {
            device
                .CreateVertexShader(&vs_code, None, Some(&mut vs))
                .map_err(&e)?;
            device
                .CreateBuffer(&constants, None, Some(&mut cb))
                .map_err(&e)?;
            device
                .CreateSamplerState(&sampler, Some(&mut sampler_state))
                .map_err(&e)?;
            device
                .CreateBlendState(&blend, Some(&mut blend_state))
                .map_err(&e)?;
            device
                .cast::<IDXGIDevice>()
                .and_then(|d| CreateDirect3D11DeviceFromDXGIDevice(&d))
                .and_then(|d| d.cast())
                .map_err(&e)?
        };
        let missing = || CaptureError::Backend("D3D11 setup: no object".to_owned());
        Ok(Self {
            context,
            winrt,
            vs: vs.ok_or_else(missing)?,
            quad: shaders.0.ok_or_else(missing)?,
            luma: shaders.1.ok_or_else(missing)?,
            chroma: shaders.2.ok_or_else(missing)?,
            constants: cb.ok_or_else(missing)?,
            sampler: sampler_state.ok_or_else(missing)?,
            blend: blend_state.ok_or_else(missing)?,
            planes: None,
            device,
        })
    }

    /// Fails once the graphics device is lost (driver update, GPU reset).
    #[allow(unsafe_code)]
    pub fn check(&self) -> Result<(), CaptureError> {
        // SAFETY: a plain query.
        unsafe { self.device.GetDeviceRemovedReason() }.map_err(failed("graphics device"))
    }

    #[allow(unsafe_code)]
    fn texture(
        &self,
        (w, h): (i32, i32),
        format: DXGI_FORMAT,
        bind: D3D11_BIND_FLAG,
        staging: bool,
        data: Option<&[u8]>,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        let bad = || CaptureError::Backend("invalid picture".to_owned());
        if w <= 0 || h <= 0 || data.is_some_and(|d| d.len() < w as usize * h as usize * 4) {
            return Err(bad());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w as u32,
            Height: h as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: if staging {
                D3D11_USAGE_STAGING
            } else {
                D3D11_USAGE_DEFAULT
            },
            BindFlags: bind.0 as u32,
            CPUAccessFlags: if staging {
                D3D11_CPU_ACCESS_READ.0 as u32
            } else {
                0
            },
            MiscFlags: 0,
        };
        let data = data.map(|d| D3D11_SUBRESOURCE_DATA {
            pSysMem: d.as_ptr().cast(),
            SysMemPitch: w as u32 * 4,
            SysMemSlicePitch: 0,
        });
        let mut out = None;
        // SAFETY: `data`, when given, holds `h` rows of `w` 4-byte pixels
        // (checked above) and is only read during the call.
        unsafe {
            self.device.CreateTexture2D(
                &desc,
                data.as_ref().map(std::ptr::from_ref),
                Some(&mut out),
            )
        }
        .map_err(failed("CreateTexture2D"))?;
        out.ok_or_else(bad)
    }

    #[allow(unsafe_code)]
    fn readable(
        &self,
        texture: ID3D11Texture2D,
        (w, h): (i32, i32),
    ) -> Result<Picture, CaptureError> {
        let mut view = None;
        // SAFETY: a live texture with the shader-resource flag.
        unsafe {
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
        }
        .map_err(failed("CreateShaderResourceView"))?;
        let view = view.ok_or_else(|| CaptureError::Backend("no texture view".to_owned()))?;
        Ok(Picture {
            texture,
            view,
            w,
            h,
        })
    }

    /// Makes `slot` a BGRA picture of `size`; true when it is a new one.
    pub fn ensure(
        &self,
        slot: &mut Option<Picture>,
        size: (i32, i32),
    ) -> Result<bool, CaptureError> {
        if slot.as_ref().is_some_and(|p| (p.w, p.h) == size) {
            return Ok(false);
        }
        *slot = None;
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let texture = self.texture(size, format, D3D11_BIND_SHADER_RESOURCE, false, None)?;
        *slot = Some(self.readable(texture, size)?);
        Ok(true)
    }

    /// A picture of tightly packed 4-byte pixels.
    pub fn upload(
        &self,
        pixels: &[u8],
        size: (i32, i32),
        format: DXGI_FORMAT,
    ) -> Result<Picture, CaptureError> {
        let bind = D3D11_BIND_SHADER_RESOURCE;
        self.readable(self.texture(size, format, bind, false, Some(pixels))?, size)
    }

    pub fn target(&self, size: (i32, i32)) -> Result<Target, CaptureError> {
        self.target_of(size, DXGI_FORMAT_B8G8R8A8_UNORM)
    }

    #[allow(unsafe_code)]
    fn target_of(&self, size: (i32, i32), format: DXGI_FORMAT) -> Result<Target, CaptureError> {
        let bind = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        let texture = self.texture(size, format, bind, false, None)?;
        let mut view = None;
        // SAFETY: a live texture with the render-target flag.
        unsafe {
            self.device
                .CreateRenderTargetView(&texture, None, Some(&mut view))
        }
        .map_err(failed("CreateRenderTargetView"))?;
        Ok(Target {
            picture: self.readable(texture, size)?,
            view: view.ok_or_else(|| CaptureError::Backend("no render target".to_owned()))?,
        })
    }

    /// Copies the top left `to.w` x `to.h` pixels of `from`, which must be that large.
    #[allow(unsafe_code)]
    pub fn copy(&self, to: &Picture, from: &ID3D11Texture2D) {
        let region = D3D11_BOX {
            right: to.w as u32,
            bottom: to.h as u32,
            back: 1,
            ..Default::default()
        };
        // SAFETY: both textures belong to this device; the box has the size of `to`.
        unsafe {
            self.context
                .CopySubresourceRegion(&to.texture, 0, 0, 0, 0, from, 0, Some(&region));
        }
    }

    #[allow(unsafe_code)]
    fn bind(&self, target: &Target, shader: &ID3D11PixelShader, blend: bool) {
        self.unbind();
        let viewport = D3D11_VIEWPORT {
            Width: target.picture.w as f32,
            Height: target.picture.h as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        let constants = Some(std::slice::from_ref(&self.constants)).map(|c| [Some(c[0].clone())]);
        let c = &self.context;
        // SAFETY: every object belongs to this device and is alive; the context
        // keeps its own references.
        unsafe {
            c.OMSetRenderTargets(Some(&[Some(target.view.clone())]), None);
            c.RSSetViewports(Some(&[viewport]));
            c.IASetInputLayout(None);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            c.VSSetShader(&self.vs, None);
            c.PSSetShader(shader, None);
            c.VSSetConstantBuffers(0, constants.as_ref().map(|c| &c[..]));
            c.PSSetConstantBuffers(0, constants.as_ref().map(|c| &c[..]));
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let state = blend.then_some(&self.blend);
            c.OMSetBlendState(state, None, u32::MAX);
        }
    }

    /// Detaches input and output, so that a target can become an input.
    #[allow(unsafe_code)]
    fn unbind(&self) {
        // SAFETY: clears bindings.
        unsafe {
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetRenderTargets(None, None);
        }
    }

    #[allow(unsafe_code)]
    fn draw_quad(&self, picture: Option<&Picture>, quad: &Quad) {
        // SAFETY: the buffer has the size of `Quad`; four vertices come from the
        // vertex shader alone.
        unsafe {
            self.context.UpdateSubresource(
                &self.constants,
                0,
                None,
                std::ptr::from_ref(quad).cast(),
                0,
                0,
            );
            let view = picture.map(|p| p.view.clone());
            self.context.PSSetShaderResources(0, Some(&[view]));
            self.context.Draw(4, 0);
        }
    }

    /// Clears `target` to black and draws into it until the next call.
    #[allow(unsafe_code)]
    pub fn begin(&self, target: &Target) {
        self.bind(target, &self.quad, true);
        // SAFETY: a live render target of this device.
        unsafe {
            self.context
                .ClearRenderTargetView(&target.view, &[0.0, 0.0, 0.0, 1.0]);
        }
    }

    /// Draws the part `uv` of `picture`; both rectangles are fractions.
    pub fn draw(&self, picture: &Picture, dst: RectF, uv: RectF, alpha: f32, opaque: bool) {
        let quad = Quad {
            dst: fractions(dst),
            uv: fractions(uv),
            flags: [alpha, 0.0, f32::from(u8::from(opaque)), 0.0],
            ..Quad::default()
        };
        self.draw_quad(Some(picture), &quad);
    }

    pub fn fill(&self, dst: RectF, color: [f32; 4]) {
        let quad = Quad {
            dst: fractions(dst),
            color,
            flags: [1.0, 1.0, 1.0, 0.0],
            ..Quad::default()
        };
        self.draw_quad(None, &quad);
    }

    /// Scales the part `crop` of `picture` to `out` (even) and reads it as NV12.
    pub fn nv12(
        &mut self,
        picture: &Picture,
        crop: PixelRect,
        out: (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError> {
        let planes = match self.planes.take() {
            Some(p) if (p[0].target.picture.w, p[0].target.picture.h) == out => p,
            _ => [
                self.plane(out, DXGI_FORMAT_R8_UNORM, 1)?,
                self.plane((out.0 / 2, out.1 / 2), DXGI_FORMAT_R8G8_UNORM, 2)?,
            ],
        };
        let (kr, kb) = match matrix {
            YuvMatrix::Bt709 => (0.2126, 0.0722),
            YuvMatrix::Bt601 => (0.299, 0.114),
        };
        let kg = 1.0 - kr - kb;
        let (y, c) = (219.0 / 255.0, 224.0 / 255.0 / 2.0);
        let (pw, ph) = (picture.w as f32, picture.h as f32);
        // Four samples cover up to 4x4 source pixels; at 2:1 and below one does.
        let tap = |src: i32, out: i32, size: f32| {
            let scale = src as f32 / out as f32;
            if scale > 2.0 { scale / 4.0 / size } else { 0.0 }
        };
        let quad = Quad {
            dst: FULL,
            uv: [
                crop.x as f32 / pw,
                crop.y as f32 / ph,
                crop.w as f32 / pw,
                crop.h as f32 / ph,
            ],
            color: [kr * y, kg * y, kb * y, 16.0 / 255.0],
            kr: [c, -kg / (1.0 - kr) * c, -kb / (1.0 - kr) * c, 128.0 / 255.0],
            kb: [-kr / (1.0 - kb) * c, -kg / (1.0 - kb) * c, c, 128.0 / 255.0],
            taps: [
                tap(crop.w, out.0, pw),
                tap(crop.h, out.1, ph),
                tap(crop.w, out.0 / 2, pw),
                tap(crop.h, out.1 / 2, ph),
            ],
            flags: [0.0; 4],
        };
        for (plane, shader) in planes.iter().zip([&self.luma, &self.chroma]) {
            self.bind(&plane.target, shader, false);
            self.draw_quad(Some(picture), &quad);
        }
        self.unbind();
        let mut data = Vec::with_capacity(out.0 as usize * out.1 as usize * 3 / 2);
        for plane in &planes {
            self.read(plane, &mut data)?;
        }
        self.planes = Some(planes);
        Nv12Frame::new(out.0 as u32, out.1 as u32, matrix, data)
            .ok_or_else(|| CaptureError::Backend("invalid output size".to_owned()))
    }

    fn plane(
        &self,
        size: (i32, i32),
        format: DXGI_FORMAT,
        bytes_per_pixel: usize,
    ) -> Result<Plane, CaptureError> {
        Ok(Plane {
            target: self.target_of(size, format)?,
            staging: self.texture(size, format, D3D11_BIND_FLAG(0), true, None)?,
            bytes_per_pixel,
        })
    }

    #[allow(unsafe_code)]
    fn read(&self, plane: &Plane, out: &mut Vec<u8>) -> Result<(), CaptureError> {
        let picture = &plane.target.picture;
        let row = picture.w as usize * plane.bytes_per_pixel;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a mapped staging texture has `h` rows of at least `row` bytes,
        // `RowPitch` apart, until it is unmapped.
        unsafe {
            self.context.CopyResource(&plane.staging, &picture.texture);
            self.context
                .Map(&plane.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .map_err(failed("read picture"))?;
            for y in 0..picture.h as usize {
                let start = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                out.extend_from_slice(std::slice::from_raw_parts(start, row));
            }
            self.context.Unmap(&plane.staging, 0);
        }
        Ok(())
    }
}

fn fractions(r: RectF) -> [f32; 4] {
    [r.x as f32, r.y as f32, r.w as f32, r.h as f32]
}
