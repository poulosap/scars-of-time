//! The optional Direct3D 11 renderer ("for 4K and large screens"): the same pictures as the
//! standard GDI one, scaled by the graphics card. Opt-in only (Tweaks > Renderer); if it
//! can't start on a PC, the game falls back to the standard renderer and says so.
//!
//! A flip-model swap chain per window, presented without waiting for the display (the game
//! keeps its own DS-accurate pace; Windows' compositor shows each picture at the next
//! refresh, so nothing tears). Each DS screen is a 256x192 texture drawn into its rectangle
//! with sharp (point) or smooth (linear) sampling; picture-in-picture uses the same opacity
//! as the standard renderer; the text overlay and stylus pointer are drawn on top. Shaders
//! are compiled ahead of time (`shaders/screen.hlsl`), so nothing is compiled at run time.

#![allow(unsafe_code)]

use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGISwapChain1,
};

const VS: &[u8] = include_bytes!("shaders/screen_vs.cso");
const PS: &[u8] = include_bytes!("shaders/screen_ps.cso");
const SW: u32 = crate::gpu::W as u32;
const SH: u32 = crate::gpu::H as u32;

/// One screen to draw: which (0 top, 1 touch), where (x, y, w, h), opacity.
pub type View = (usize, (i32, i32, i32, i32), u8);

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    dst: [f32; 4],
    src: [f32; 4],
    color: [f32; 4],
    mode: [f32; 4],
}

/// One window's Direct3D drawing.
pub struct Renderer {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    swap: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    blend: ID3D11BlendState,
    point: ID3D11SamplerState,
    linear: ID3D11SamplerState,
    /// The two DS screens (top, touch) and the text overlay.
    screens: [(ID3D11Texture2D, ID3D11ShaderResourceView); 2],
    text: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, u32, u32, String)>,
}

// SAFETY: a Renderer is used only by the thread that draws (the emulation thread).
unsafe impl Send for Renderer {}

fn texture(device: &ID3D11Device, w: u32, h: u32) -> windows::core::Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    let mut srv = None;
    // SAFETY: plain resource creation on our device with a filled description.
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut tex))?;
        let tex = tex.ok_or_else(windows::core::Error::empty)?;
        device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
        Ok((tex, srv.ok_or_else(windows::core::Error::empty)?))
    }
}

impl Renderer {
    /// Set up Direct3D for a window; `Err` (with the reason) if this PC can't.
    pub fn new(hwnd: isize) -> Result<Renderer, String> {
        Self::create(hwnd).map_err(|e| format!("Direct3D 11 couldn't start: {e}"))
    }

    fn create(hwnd: isize) -> windows::core::Result<Renderer> {
        let levels: [D3D_FEATURE_LEVEL; 3] = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let mut device = None;
        let mut ctx = None;
        // SAFETY: standard Direct3D 11 / DXGI set-up for our own window; every object is a
        // reference-counted COM object released when the Renderer drops.
        unsafe {
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, Some(&levels), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
            let device: ID3D11Device = device.ok_or_else(windows::core::Error::empty)?;
            let ctx: ID3D11DeviceContext = ctx.ok_or_else(windows::core::Error::empty)?;
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 0,
                Height: 0,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let hwnd = HWND(hwnd as *mut core::ffi::c_void);
            let swap = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
            // Alt+Enter is the game's own fullscreen shortcut, not DXGI's.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let mut vs = None;
            let mut ps = None;
            device.CreateVertexShader(VS, None, Some(&mut vs))?;
            device.CreatePixelShader(PS, None, Some(&mut ps))?;
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Rect>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ZERO,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&bd, Some(&mut blend))?;
            let sampler = |filter: D3D11_FILTER| -> windows::core::Result<ID3D11SamplerState> {
                let d = D3D11_SAMPLER_DESC {
                    Filter: filter,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MipLODBias: 0.0,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    BorderColor: [0.0; 4],
                    MinLOD: 0.0,
                    MaxLOD: f32::MAX,
                };
                let mut s = None;
                device.CreateSamplerState(&d, Some(&mut s))?;
                s.ok_or_else(windows::core::Error::empty)
            };
            let point = sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?;
            let linear = sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
            let screens = [texture(&device, SW, SH)?, texture(&device, SW, SH)?];
            Ok(Renderer {
                vs: vs.ok_or_else(windows::core::Error::empty)?,
                ps: ps.ok_or_else(windows::core::Error::empty)?,
                cb: cb.ok_or_else(windows::core::Error::empty)?,
                blend: blend.ok_or_else(windows::core::Error::empty)?,
                point,
                linear,
                screens,
                text: None,
                device,
                ctx,
                swap,
                rtv: None,
                size: (0, 0),
            })
        }
    }

    /// Draw one frame: `views` = (screen 0 top / 1 touch, (x, y, w, h), opacity); optional
    /// overlay text (text, pixel size); stylus marks (window coordinates).
    pub fn paint(&mut self, win: (i32, i32), screens: [&[u32]; 2], views: &[View], smooth: bool, text: Option<(&str, i32)>, marks: &[(i32, i32)]) -> windows::core::Result<()> {
        let (w, h) = (win.0.max(1) as u32, win.1.max(1) as u32);
        // SAFETY: drawing with our own device and swap chain; uploaded data lives through
        // each call; every buffer has the size its description says.
        unsafe {
            if self.size != (w, h) || self.rtv.is_none() {
                // DXGI refuses to resize while anything still holds the old back buffer. The
                // previous frame left it bound as the render target, so unbind it, drop our
                // view of it, and flush so the release reaches the driver before the resize;
                // otherwise ResizeBuffers fails and the window falls back to GDI for good.
                self.ctx.OMSetRenderTargets(None, None);
                self.rtv = None;
                self.ctx.Flush();
                self.swap.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
                let mut rtv = None;
                self.device.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
                self.rtv = rtv;
                self.size = (w, h);
            }
            for (i, px) in screens.iter().enumerate() {
                if px.len() >= (SW * SH) as usize {
                    self.ctx.UpdateSubresource(&self.screens[i].0, 0, None, px.as_ptr().cast(), SW * 4, 0);
                }
            }
            let rtv = self.rtv.clone();
            self.ctx.OMSetRenderTargets(Some(std::slice::from_ref(&rtv)), None);
            if let Some(r) = &rtv {
                self.ctx.ClearRenderTargetView(r, &[0.0, 0.0, 0.0, 1.0]);
            }
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&self.ps, None);
            self.ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
            let (fw, fh) = (w as f32, h as f32);
            let place = |(x, y, rw, rh): (i32, i32, i32, i32)| [x as f32 / fw * 2.0 - 1.0, 1.0 - y as f32 / fh * 2.0, rw as f32 / fw * 2.0, -(rh as f32) / fh * 2.0];
            let sampler = if smooth { &self.linear } else { &self.point };
            self.ctx.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
            for &(screen, rect, alpha) in views {
                if rect.2 <= 0 || rect.3 <= 0 {
                    continue;
                }
                self.ctx.PSSetShaderResources(0, Some(&[Some(self.screens[screen.min(1)].1.clone())]));
                self.draw(Rect { dst: place(rect), src: [0.0, 0.0, 1.0, 1.0], color: [0.0; 4], mode: [0.0, f32::from(alpha) / 255.0, 0.0, 0.0] })?;
            }
            // The stylus pointer: a white cross with a black outline, as the standard renderer.
            for &(x, y) in marks {
                let n = (h as i32 / 60).max(5);
                for (rect, c) in [
                    ((x - n - 1, y - 2, 2 * n + 3, 5), 0.0),
                    ((x - 2, y - n - 1, 5, 2 * n + 3), 0.0),
                    ((x - n, y - 1, 2 * n + 1, 3), 1.0),
                    ((x - 1, y - n, 3, 2 * n + 1), 1.0),
                ] {
                    self.draw(Rect { dst: place(rect), src: [0.0; 4], color: [c, c, c, 1.0], mode: [1.0, 1.0, 0.0, 0.0] })?;
                }
            }
            if let Some((t, size)) = text {
                self.text_texture(t, size)?;
                if let Some((_, srv, tw, th, _)) = &self.text {
                    self.ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                    self.ctx.PSSetSamplers(0, Some(&[Some(self.point.clone())]));
                    let rect = (size / 2, size / 2, *tw as i32, *th as i32);
                    // The standard renderer's overlay colour (0x0040E0FF as GDI BGR: orange-yellow).
                    self.draw(Rect { dst: place(rect), src: [0.0, 0.0, 1.0, 1.0], color: [1.0, 0.878, 0.251, 1.0], mode: [2.0, 1.0, 0.0, 0.0] })?;
                }
            }
            // Present without waiting for the display: the game keeps its own pace.
            self.swap.Present(0, DXGI_PRESENT(0)).ok()
        }
    }

    fn draw(&self, r: Rect) -> windows::core::Result<()> {
        // SAFETY: writing one Rect into our dynamic constant buffer of exactly that size.
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::write(m.pData.cast::<Rect>(), r);
            self.ctx.Unmap(&self.cb, 0);
            self.ctx.Draw(4, 0);
        }
        Ok(())
    }

    /// The overlay text as a texture (drawn with GDI into a bitmap, white on black), remade
    /// only when the text changes.
    fn text_texture(&mut self, t: &str, size: i32) -> windows::core::Result<()> {
        let key = format!("{size}|{t}");
        if self.text.as_ref().is_some_and(|x| x.4 == key) {
            return Ok(());
        }
        let (tw, th, px) = crate::window::text_bitmap(t, size);
        if tw == 0 {
            self.text = None;
            return Ok(());
        }
        let (tex, srv) = texture(&self.device, tw, th)?;
        // SAFETY: `px` holds tw*th 32-bit pixels, the texture's size.
        unsafe { self.ctx.UpdateSubresource(&tex, 0, None, px.as_ptr().cast(), tw * 4, 0) };
        self.text = Some((tex, srv, tw, th, key));
        Ok(())
    }
}
