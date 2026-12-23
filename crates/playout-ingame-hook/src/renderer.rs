//! The Direct3D 11 renderer: draws the overlay image on a swap chain's back buffer. Port of C++ `hook/renderer.cpp`
//! / `hook/renderer.h`.
//!
//! The overlay shaders stay HLSL text ([`OVERLAY_HLSL`], the copied `overlay.hlsl`); the C++ build compiled them with
//! `fxc` into headers, here they are compiled once with `D3DCompile` when the renderer prepares.

use std::ffi::c_void;

use windows::core::{s, Interface};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_FEATURE_LEVEL_10_0, D3D_PRIMITIVE_TOPOLOGY,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain;

use crate::state;

/// The overlay shaders, kept as HLSL text (copied from the C++ `hook/overlay.hlsl`).
pub const OVERLAY_HLSL: &str = include_str!("../assets/overlay.hlsl");

fn is_srgb(format: DXGI_FORMAT) -> bool {
    format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB || format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
}

/// Compiles one entry point of [`OVERLAY_HLSL`] to bytecode.
///
// PORT-NOTE: the C++ build precompiled overlay.hlsl with fxc into headers; here the HLSL text is compiled once with
// D3DCompile at renderer prepare time (same vs_4_0 / ps_4_0 targets and VSMain / PSMain entry points). See
// notes/not-ported/ingame_hook.md ("Build-time shader compilation").
unsafe fn compile(entry: windows::core::PCSTR, target: windows::core::PCSTR) -> Option<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    let result = D3DCompile(
        OVERLAY_HLSL.as_ptr() as *const c_void,
        OVERLAY_HLSL.len(),
        s!("overlay.hlsl"),
        None,
        None,
        entry,
        target,
        0,
        0,
        &mut code,
        None,
    );
    result.ok().and(code)
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns its buffer for its lifetime.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()) }
}

/// The game's pipeline state around one overlay draw. With `ID3D11DeviceContext1` the whole state is swapped for the
/// overlay's own (`SwapDeviceContextState`) and swapped back; otherwise exactly the bindings the draw changes are
/// saved and restored (in `Drop`, so it still restores on an early return). Port of C++ `SavedState`.
struct SavedState<'a> {
    context: &'a ID3D11DeviceContext,
    context1: Option<&'a ID3D11DeviceContext1>,
    swapped: bool,
    previous: Option<ID3DDeviceContextState>,
    layout: Option<ID3D11InputLayout>,
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vs: Option<ID3D11VertexShader>,
    gs: Option<ID3D11GeometryShader>,
    hs: Option<ID3D11HullShader>,
    ds: Option<ID3D11DomainShader>,
    ps: Option<ID3D11PixelShader>,
    srv: [Option<ID3D11ShaderResourceView>; 1],
    sampler: [Option<ID3D11SamplerState>; 1],
    raster: Option<ID3D11RasterizerState>,
    viewport_count: u32,
    viewports: [D3D11_VIEWPORT; D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE as usize],
    rtvs: [Option<ID3D11RenderTargetView>; D3D11_SIMULTANEOUS_RENDER_TARGET_COUNT as usize],
    dsv: Option<ID3D11DepthStencilView>,
    blend: Option<ID3D11BlendState>,
    blend_factor: [f32; 4],
    sample_mask: u32,
    depth: Option<ID3D11DepthStencilState>,
    stencil_ref: u32,
}

impl<'a> SavedState<'a> {
    unsafe fn new(
        context: &'a ID3D11DeviceContext,
        context1: Option<&'a ID3D11DeviceContext1>,
        state_obj: Option<&ID3DDeviceContextState>,
    ) -> Self {
        let mut s = SavedState {
            context,
            context1,
            swapped: false,
            previous: None,
            layout: None,
            topology: D3D_PRIMITIVE_TOPOLOGY(0),
            vs: None,
            gs: None,
            hs: None,
            ds: None,
            ps: None,
            srv: [None],
            sampler: [None],
            raster: None,
            viewport_count: D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE,
            viewports: [D3D11_VIEWPORT::default();
                D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE as usize],
            rtvs: Default::default(),
            dsv: None,
            blend: None,
            blend_factor: [0.0; 4],
            sample_mask: 0xFFFF_FFFF,
            depth: None,
            stencil_ref: 0,
        };
        if let (Some(c1), Some(state_obj)) = (context1, state_obj) {
            let mut previous = None;
            c1.SwapDeviceContextState(state_obj, Some(&mut previous));
            s.previous = previous;
            s.swapped = true;
            return s;
        }
        s.layout = context.IAGetInputLayout().ok();
        s.topology = context.IAGetPrimitiveTopology();
        context.VSGetShader(&mut s.vs, None, None);
        context.GSGetShader(&mut s.gs, None, None);
        context.HSGetShader(&mut s.hs, None, None);
        context.DSGetShader(&mut s.ds, None, None);
        context.PSGetShader(&mut s.ps, None, None);
        context.PSGetShaderResources(0, Some(&mut s.srv));
        context.PSGetSamplers(0, Some(&mut s.sampler));
        s.raster = context.RSGetState().ok();
        context.RSGetViewports(&mut s.viewport_count, Some(s.viewports.as_mut_ptr()));
        context.OMGetRenderTargets(Some(&mut s.rtvs), Some(&mut s.dsv));
        context.OMGetBlendState(Some(&mut s.blend), Some(&mut s.blend_factor), Some(&mut s.sample_mask));
        context.OMGetDepthStencilState(Some(&mut s.depth), Some(&mut s.stencil_ref));
        s
    }
}

impl Drop for SavedState<'_> {
    fn drop(&mut self) {
        // SAFETY: the context outlives this guard; every stored binding is restored exactly as it was read.
        unsafe {
            if self.swapped {
                if let Some(c1) = self.context1 {
                    c1.SwapDeviceContextState(self.previous.as_ref().unwrap(), None);
                }
                return;
            }
            self.context.IASetInputLayout(self.layout.as_ref());
            self.context.IASetPrimitiveTopology(self.topology);
            self.context.VSSetShader(self.vs.as_ref(), None);
            self.context.GSSetShader(self.gs.as_ref(), None);
            self.context.HSSetShader(self.hs.as_ref(), None);
            self.context.DSSetShader(self.ds.as_ref(), None);
            self.context.PSSetShader(self.ps.as_ref(), None);
            self.context.PSSetShaderResources(0, Some(&self.srv));
            self.context.PSSetSamplers(0, Some(&self.sampler));
            self.context.RSSetState(self.raster.as_ref());
            self.context.RSSetViewports(Some(&self.viewports[..self.viewport_count as usize]));
            self.context.OMSetRenderTargets(Some(&self.rtvs), self.dsv.as_ref());
            self.context
                .OMSetBlendState(self.blend.as_ref(), Some(&self.blend_factor), self.sample_mask);
            self.context.OMSetDepthStencilState(self.depth.as_ref(), self.stencil_ref);
        }
    }
}

/// Everything the overlay needs on the game's device: shaders, states, the overlay texture and the snapshot used by
/// the hold loop. It never keeps a reference to a back buffer between calls. Used on the game's render thread only.
/// Port of C++ `Renderer`.
#[derive(Default)]
pub struct Renderer {
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    context1: Option<ID3D11DeviceContext1>,
    state: Option<ID3DDeviceContextState>,
    vs: Option<ID3D11VertexShader>,
    ps: Option<ID3D11PixelShader>,
    sampler: Option<ID3D11SamplerState>,
    blend: Option<ID3D11BlendState>,
    raster: Option<ID3D11RasterizerState>,
    depth: Option<ID3D11DepthStencilState>,
    texture: Option<ID3D11Texture2D>,
    srv: Option<ID3D11ShaderResourceView>,
    snapshot: Option<ID3D11Texture2D>,
    texture_width: u32,
    texture_height: u32,
    texture_size_version: u64,
    srv_srgb: bool,
}

impl Renderer {
    /// Gets ready to draw with the swap chain's device; false when it is not a usable Direct3D 11 device.
    pub fn prepare(&mut self, swap_chain: &IDXGISwapChain) -> bool {
        // SAFETY: `swap_chain` is a live swap chain on the game's render thread.
        unsafe {
            let device: ID3D11Device = match swap_chain.GetDevice() {
                Ok(d) => d,
                Err(_) => return false, // not Direct3D 11 (Direct3D 12, 10)
            };
            if self.device.as_ref() == Some(&device) {
                return true;
            }
            self.release_all();
            if device.GetFeatureLevel().0 < D3D_FEATURE_LEVEL_10_0.0 {
                return false;
            }
            let context = device.GetImmediateContext().ok();
            self.device = Some(device);
            self.context = context;
            if self.context.is_none() || !self.create_resources() {
                state::log("error", "the overlay's Direct3D 11 resources could not be created");
                self.release_all();
                return false;
            }
            state::log(
                "info",
                if self.context1.is_some() {
                    "renderer ready (device context state swap)"
                } else {
                    "renderer ready (saved bindings)"
                },
            );
            true
        }
    }

    unsafe fn create_resources(&mut self) -> bool {
        let device = self.device.as_ref().unwrap();
        let vs_blob = match compile(s!("VSMain"), s!("vs_4_0")) {
            Some(b) => b,
            None => return false,
        };
        let ps_blob = match compile(s!("PSMain"), s!("ps_4_0")) {
            Some(b) => b,
            None => return false,
        };
        let mut vs = None;
        if device.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs)).is_err() {
            return false;
        }
        self.vs = vs;
        let mut ps = None;
        if device.CreatePixelShader(blob_bytes(&ps_blob), None, Some(&mut ps)).is_err() {
            return false;
        }
        self.ps = ps;

        let sampler = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        if device.CreateSamplerState(&sampler, Some(&mut self.sampler)).is_err() {
            return false;
        }

        // Premultiplied alpha: result = overlay + game * (1 - overlay alpha).
        let mut blend = D3D11_BLEND_DESC::default();
        let rt = &mut blend.RenderTarget[0];
        rt.BlendEnable = true.into();
        rt.SrcBlend = D3D11_BLEND_ONE;
        rt.DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
        rt.BlendOp = D3D11_BLEND_OP_ADD;
        rt.SrcBlendAlpha = D3D11_BLEND_ONE;
        rt.DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
        rt.BlendOpAlpha = D3D11_BLEND_OP_ADD;
        rt.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
        if device.CreateBlendState(&blend, Some(&mut self.blend)).is_err() {
            return false;
        }

        let raster = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        if device.CreateRasterizerState(&raster, Some(&mut self.raster)).is_err() {
            return false;
        }

        let depth = D3D11_DEPTH_STENCIL_DESC {
            DepthEnable: false.into(),
            DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
            DepthFunc: D3D11_COMPARISON_ALWAYS,
            StencilEnable: false.into(),
            ..Default::default()
        };
        if device.CreateDepthStencilState(&depth, Some(&mut self.depth)).is_err() {
            return false;
        }

        // The overlay's own context state, swapped in for each draw (Windows 8 and later).
        if let (Ok(device1), Ok(context1)) =
            (device.cast::<ID3D11Device1>(), self.context.as_ref().unwrap().cast::<ID3D11DeviceContext1>())
        {
            let level = device.GetFeatureLevel();
            let flags = if device.GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED.0 as u32 != 0 {
                D3D11_1_CREATE_DEVICE_CONTEXT_STATE_SINGLETHREADED.0 as u32
            } else {
                0
            };
            let mut state_obj = None;
            let created = device1.CreateDeviceContextState(
                flags,
                &[level],
                D3D11_SDK_VERSION,
                &ID3D11Device1::IID,
                None,
                Some(&mut state_obj),
            );
            if created.is_ok() {
                self.context1 = Some(context1);
                self.state = state_obj;
            }
        }
        true
    }

    unsafe fn upload_image(&mut self, srgb: bool) -> bool {
        let device = self.device.as_ref().unwrap();
        let context = self.context.as_ref().unwrap();
        let mut image = state::G_IMAGE.lock().unwrap();
        if image.width == 0 || image.height == 0 {
            return false;
        }
        if self.texture.is_none()
            || self.texture_width != image.width
            || self.texture_height != image.height
            || self.texture_size_version != image.size_version
        {
            self.texture = None;
            self.srv = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: image.width,
                Height: image.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_TYPELESS, // viewed as UNORM, or UNORM_SRGB on an sRGB back buffer
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: image.pixels.as_ptr() as *const c_void,
                SysMemPitch: image.width * 4,
                SysMemSlicePitch: 0,
            };
            let mut texture = None;
            if device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)).is_err() {
                return false;
            }
            self.texture = texture;
            self.texture_width = image.width;
            self.texture_height = image.height;
            self.texture_size_version = image.size_version;
        } else if image.dirty_right > image.dirty_left && image.dirty_bottom > image.dirty_top {
            let box_ = D3D11_BOX {
                left: image.dirty_left,
                top: image.dirty_top,
                front: 0,
                right: image.dirty_right,
                bottom: image.dirty_bottom,
                back: 1,
            };
            let offset = (image.dirty_top as usize * image.width as usize + image.dirty_left as usize) * 4;
            let src = image.pixels[offset..].as_ptr() as *const c_void;
            let width = image.width;
            context.UpdateSubresource(
                self.texture.as_ref().unwrap(),
                0,
                Some(&box_),
                src,
                width * 4,
                0,
            );
        }
        image.dirty_left = 0;
        image.dirty_top = 0;
        image.dirty_right = 0;
        image.dirty_bottom = 0;
        if self.srv.is_none() || self.srv_srgb != srgb {
            self.srv = None;
            let view = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: if srgb { DXGI_FORMAT_B8G8R8A8_UNORM_SRGB } else { DXGI_FORMAT_B8G8R8A8_UNORM },
                ViewDimension: windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                },
            };
            let mut srv = None;
            if device
                .CreateShaderResourceView(self.texture.as_ref().unwrap(), Some(&view), Some(&mut srv))
                .is_err()
            {
                return false;
            }
            self.srv = srv;
            self.srv_srgb = srgb;
        }
        true
    }

    unsafe fn set_pipeline(&self, target: &ID3D11RenderTargetView, width: u32, height: u32) {
        let context = self.context.as_ref().unwrap();
        context.IASetInputLayout(None::<&ID3D11InputLayout>);
        context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context.VSSetShader(self.vs.as_ref(), None);
        context.GSSetShader(None::<&ID3D11GeometryShader>, None);
        context.HSSetShader(None::<&ID3D11HullShader>, None);
        context.DSSetShader(None::<&ID3D11DomainShader>, None);
        context.PSSetShader(self.ps.as_ref(), None);
        context.PSSetShaderResources(0, Some(&[self.srv.clone()]));
        context.PSSetSamplers(0, Some(&[self.sampler.clone()]));
        context.RSSetState(self.raster.as_ref());
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        context.RSSetViewports(Some(&[viewport]));
        context.OMSetRenderTargets(Some(&[Some(target.clone())]), None::<&ID3D11DepthStencilView>);
        let factor = [0.0f32; 4];
        context.OMSetBlendState(self.blend.as_ref(), Some(&factor), 0xFFFF_FFFF);
        context.OMSetDepthStencilState(self.depth.as_ref(), 0);
    }

    /// Uploads pending FRAME changes and draws the overlay over back buffer 0; false on a failure.
    pub fn draw(&mut self, swap_chain: &IDXGISwapChain) -> bool {
        if self.device.is_none() {
            return false;
        }
        // SAFETY: a live swap chain and device on the render thread.
        unsafe {
            let back_buffer: ID3D11Texture2D = match swap_chain.GetBuffer(0) {
                Ok(b) => b,
                Err(_) => return false,
            };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            back_buffer.GetDesc(&mut desc);
            if !self.upload_image(is_srgb(desc.Format)) {
                return true; // nothing received yet: nothing to draw
            }
            let view = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: desc.Format,
                ViewDimension: if desc.SampleDesc.Count > 1 {
                    D3D11_RTV_DIMENSION_TEXTURE2DMS
                } else {
                    D3D11_RTV_DIMENSION_TEXTURE2D
                },
                ..Default::default()
            };
            let mut rtv = None;
            if self
                .device
                .as_ref()
                .unwrap()
                .CreateRenderTargetView(&back_buffer, Some(&view), Some(&mut rtv))
                .is_err()
            {
                return false;
            }
            let rtv = rtv.unwrap();
            {
                let context = self.context.clone().unwrap();
                let context1 = self.context1.clone();
                let _saved = SavedState::new(&context, context1.as_ref(), self.state.as_ref());
                self.set_pipeline(&rtv, desc.Width, desc.Height);
                context.Draw(3, 0);
                // Unbind before the game's state comes back, so the overlay's state object keeps no back buffer.
                context.PSSetShaderResources(0, Some(&[None::<ID3D11ShaderResourceView>]));
                context.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            }
            true
        }
    }

    /// Copies back buffer 0 to the snapshot (the frame the hold loop shows).
    pub fn take_snapshot(&mut self, swap_chain: &IDXGISwapChain) -> bool {
        if self.device.is_none() {
            return false;
        }
        // SAFETY: live device and swap chain.
        unsafe {
            let back_buffer: ID3D11Texture2D = match swap_chain.GetBuffer(0) {
                Ok(b) => b,
                Err(_) => return false,
            };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            back_buffer.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;
            self.snapshot = None;
            let mut snapshot = None;
            if self
                .device
                .as_ref()
                .unwrap()
                .CreateTexture2D(&desc, None, Some(&mut snapshot))
                .is_err()
            {
                return false;
            }
            self.snapshot = snapshot;
            self.context
                .as_ref()
                .unwrap()
                .CopyResource(self.snapshot.as_ref().unwrap(), &back_buffer);
            true
        }
    }

    /// Copies the snapshot back to back buffer 0; false when the back buffer no longer matches it.
    pub fn restore_snapshot(&self, swap_chain: &IDXGISwapChain) -> bool {
        if self.device.is_none() || self.snapshot.is_none() {
            return false;
        }
        // SAFETY: live device and swap chain.
        unsafe {
            let back_buffer: ID3D11Texture2D = match swap_chain.GetBuffer(0) {
                Ok(b) => b,
                Err(_) => return false,
            };
            let mut have = D3D11_TEXTURE2D_DESC::default();
            let mut want = D3D11_TEXTURE2D_DESC::default();
            back_buffer.GetDesc(&mut have);
            self.snapshot.as_ref().unwrap().GetDesc(&mut want);
            if have.Width != want.Width
                || have.Height != want.Height
                || have.Format != want.Format
                || have.SampleDesc.Count != want.SampleDesc.Count
            {
                return false;
            }
            self.context
                .as_ref()
                .unwrap()
                .CopyResource(&back_buffer, self.snapshot.as_ref().unwrap());
            true
        }
    }

    pub fn release_snapshot(&mut self) {
        self.snapshot = None;
    }

    /// Drops every resource (going dormant, or another device).
    pub fn release_all(&mut self) {
        self.snapshot = None;
        self.srv = None;
        self.texture = None;
        self.depth = None;
        self.raster = None;
        self.blend = None;
        self.sampler = None;
        self.ps = None;
        self.vs = None;
        self.state = None;
        self.context1 = None;
        self.context = None;
        self.device = None;
        self.texture_width = 0;
        self.texture_height = 0;
        self.texture_size_version = 0;
    }

    pub fn has_resources(&self) -> bool {
        self.device.is_some()
    }
}
