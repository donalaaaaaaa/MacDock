//! GPU path for the genie: the snapshot is uploaded once as a texture and every frame only the 48-row strip
//! mesh (98 vertices) is drawn with D3D11 into a composition swap chain shown by DirectComposition. Nothing
//! is copied through the CPU per frame, so a full-screen window costs the same as a small one. Edges are
//! anti-aliased by 4x MSAA, whose resolve gives premultiplied coverage directly (the mesh is opaque).
//! The window has no redirection bitmap: DWM composes our swap chain straight from the GPU.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use tiny_skia::{IntSize, Pixmap};
use windows::core::{s, w, Interface};
#[cfg(not(genie_embedded))]
use windows::core::PCSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
#[cfg(not(genie_embedded))]
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const SAMPLES: u32 = 4;

// Each mesh is the window plus a margin around it (uv runs past 0..1 there). In window pixels the pixel
// shader cuts the rounded corners (antialiased) and draws a soft drop shadow in the margin, so the genie
// starts and ends looking like the real window instead of a square cut-out without a shadow.
#[cfg(not(genie_embedded))]
const SHADER: &str = include_str!("genie.hlsl");

unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(h, msg, w, l),
    }
}

/// How a window is dressed: its size in screen pixels, the margin drawn around it, corner radius, and the
/// shadow (blur sigma, opacity, how far it drops down), all in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub w: f32,
    pub h: f32,
    pub margin: f32,
    pub radius: f32,
    pub sigma: f32,
    pub shadow: f32,
    pub drop: f32,
}

pub struct Gpu {
    pub hwnd: HWND,
    dev: ID3D11Device,
    swap: IDXGISwapChain1,
    _dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    vbuf: ID3D11Buffer,
    cbuf: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    size: (u32, u32),
    msaa: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
    tex: Vec<(usize, ID3D11ShaderResourceView)>, // keyed by the snapshot's address, newest last
}

#[cfg(not(genie_embedded))]
fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut code = None;
        let mut err = None;
        D3DCompile(SHADER.as_ptr() as _, SHADER.len(), None, None, None, entry, target, 0, 0, &mut code, Some(&mut err))?;
        let b = code.unwrap();
        Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
    }
}

impl Gpu {
    pub fn new() -> windows::core::Result<Gpu> {
        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst.into(), lpszClassName: w!("MacDockGenieGpu"), ..Default::default() };
            RegisterClassW(&wc);
            // layered + transparent = click-through; with no redirection bitmap the layered part costs nothing
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("MacDockGenieGpu"), w!("MacDock Genie"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
            )?;
            let _ = SetLayeredWindowAttributes(hwnd, windows::Win32::Foundation::COLORREF(0), 255, LWA_ALPHA);
            match Self::build(hwnd) {
                Ok(g) => Ok(g),
                Err(e) => {
                    let _ = DestroyWindow(hwnd);
                    Err(e)
                }
            }
        }
    }

    unsafe fn build(hwnd: HWND) -> windows::core::Result<Gpu> {
        // the process-wide device the glass backdrop uses too: a second one cost ~50 MB and ~50 driver threads
        crate::gfx::with_d3d(|dev, _ctx| unsafe {
            let dxgi: IDXGIDevice = dev.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 8, Height: 8, Format: FMT, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2, Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED, ..Default::default()
            };
            let swap = factory.CreateSwapChainForComposition(dev, &desc, None)?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;

            #[cfg(genie_embedded)]
            let (vsb,psb) = (include_bytes!(concat!(env!("OUT_DIR"),"/genie.vs")).as_slice(),
                             include_bytes!(concat!(env!("OUT_DIR"),"/genie.ps")).as_slice());
            #[cfg(not(genie_embedded))]
            let (vsb,psb) = (compile(s!("vs"), s!("vs_4_0"))?,compile(s!("ps"), s!("ps_4_0"))?);
            let mut vs = None;
            dev.CreateVertexShader(&vsb, None, Some(&mut vs))?;
            let mut ps = None;
            dev.CreatePixelShader(&psb, None, Some(&mut ps))?;
            let elems = [
                D3D11_INPUT_ELEMENT_DESC { SemanticName: s!("POSITION"), Format: DXGI_FORMAT_R32G32_FLOAT, AlignedByteOffset: 0, InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, ..Default::default() },
                D3D11_INPUT_ELEMENT_DESC { SemanticName: s!("TEXCOORD"), Format: DXGI_FORMAT_R32G32_FLOAT, AlignedByteOffset: 8, InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, ..Default::default() },
            ];
            let mut layout = None;
            dev.CreateInputLayout(&elems, &vsb, Some(&mut layout))?;
            let mut vbuf = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: (crate::genie::ROWS as u32 + 1) * 2 * 16, Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32, CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32, ..Default::default()
                },
                None, Some(&mut vbuf),
            )?;
            let mut cbuf = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 48, Usage: D3D11_USAGE_DYNAMIC, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32, ..Default::default()
                },
                None, Some(&mut cbuf),
            )?;
            let mut sampler = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR, AddressU: D3D11_TEXTURE_ADDRESS_CLAMP, AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP, MaxLOD: f32::MAX, ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let mut raster = None;
            dev.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, MultisampleEnable: true.into(), DepthClipEnable: true.into(), ..Default::default() },
                Some(&mut raster),
            )?;
            // premultiplied "over": windows in front cover those behind, corners and shadows blend
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(), SrcBlend: D3D11_BLEND_ONE, DestBlend: D3D11_BLEND_INV_SRC_ALPHA, BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE, DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA, BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            dev.CreateBlendState(&bd, Some(&mut blend))?;
            Ok(Gpu {
                hwnd, dev: dev.clone(), swap, _dcomp: dcomp, _target: target, _visual: visual, vs: vs.unwrap(), ps: ps.unwrap(),
                layout: layout.unwrap(), vbuf: vbuf.unwrap(), cbuf: cbuf.unwrap(), sampler: sampler.unwrap(), raster: raster.unwrap(),
                blend: blend.unwrap(),
                size: (8, 8), msaa: None, tex: Vec::new(),
            })
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?
    }

    pub fn is_healthy(&self) -> bool {
        unsafe {
            self.dev.GetDeviceRemovedReason().is_ok()
                && crate::gfx::d3d().is_some_and(|(d, _)| d.as_raw() == self.dev.as_raw())
        }
    }

    /// Place the window over `area` (screen pixels) and size the buffers to it.
    pub fn set_area(&mut self, x: i32, y: i32, w: u32, h: u32) -> windows::core::Result<()> {
        unsafe {
            SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w as i32, h as i32, SWP_NOACTIVATE)?;
        }
        if self.size != (w, h) || self.msaa.is_none() {
            crate::gfx::with_d3d(|dev, ctx| unsafe {
                if dev.as_raw() != self.dev.as_raw() {
                    return Err(windows::core::Error::from(DXGI_ERROR_DEVICE_RESET));
                }
                ctx.OMSetRenderTargets(None, None);
                self.msaa = None;
                self.swap.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                let mut t = None;
                dev.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: FMT,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: SAMPLES, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default()
                    },
                    None, Some(&mut t),
                )?;
                let t = t.unwrap();
                let mut rtv = None;
                dev.CreateRenderTargetView(&t, None, Some(&mut rtv))?;
                self.msaa = Some((t, rtv.unwrap()));
                self.size = (w, h);
                Ok(())
            })
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))??;
        }
        Ok(())
    }

    /// Upload the snapshot unless it is the one already on the GPU. Mipmapped, so the shrink into the icon
    /// stays smooth instead of shimmering. Caller must hold `gfx::with_d3d`.
    unsafe fn texture_locked(&mut self, dev: &ID3D11Device, ctx: &ID3D11DeviceContext, img: &Arc<Pixmap>) -> windows::core::Result<ID3D11ShaderResourceView> {
        let key = Arc::as_ptr(img) as usize;
        if let Some((_, srv)) = self.tex.iter().find(|(k, _)| *k == key) {
            return Ok(srv.clone());
        }
        let (w, h) = (img.width(), img.height());
        let mut t = None;
        dev.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 0, ArraySize: 1, Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32, ..Default::default()
            },
            None, Some(&mut t),
        )?;
        let t = t.unwrap();
        ctx.UpdateSubresource(&t, 0, None, img.data().as_ptr() as _, w * 4, 0);
        let mut srv = None;
        dev.CreateShaderResourceView(&t, None, Some(&mut srv))?;
        let srv = srv.unwrap();
        ctx.GenerateMips(&srv);
        self.tex.push((key, srv.clone()));
        if self.tex.len() > 8 {
            self.tex.remove(0);
        }
        Ok(srv)
    }

    /// Draw several meshes in one frame, the first at the back; each is (snapshot, rows, look) with rows as
    /// (left, right, y) in screen pixels around the window grown by `look.margin`; `origin` is the overlay's
    /// top-left. `alpha` fades them all.
    pub fn draw_many(&mut self, meshes: &[(&Arc<Pixmap>, &[(f64, f64, f64)], Look)], origin: (f64, f64), alpha: f32, vertical: bool) -> windows::core::Result<()> {
        let t0 = Instant::now();
        let Some((msaa, rtv)) = self.msaa.clone() else { return Ok(()) };
        let mut lost = false;
        let res = crate::gfx::with_d3d(|dev, ctx| unsafe {
            if dev.as_raw() != self.dev.as_raw() {
                return Err(windows::core::Error::from(DXGI_ERROR_DEVICE_RESET));
            }
            // upload first: a new snapshot's mip generation runs on the same context
            let mut single = None;
            let mut multiple = Vec::new();
            if let [(img,_,_)] = meshes {
                single = Some(self.texture_locked(dev, ctx, img)?);
            } else {
                multiple.reserve(meshes.len());
                for (img,_,_) in meshes { multiple.push(self.texture_locked(dev, ctx, img)?); }
            }
            let srvs = single.into_iter().chain(multiple);

            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.size.0 as f32, Height: self.size.1 as f32, MaxDepth: 1.0, ..Default::default()
            }]));
            ctx.RSSetState(&self.raster);
            ctx.IASetInputLayout(&self.layout);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            let (stride, offset) = (16u32, 0u32);
            ctx.IASetVertexBuffers(0, 1, Some(&Some(self.vbuf.clone())), Some(&stride), Some(&offset));
            ctx.VSSetShader(&self.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            for (&(_, rows, k), srv) in meshes.iter().zip(srvs) {
                let n = rows.len() - 1;
                ctx.Map(&self.cbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
                *(m.pData as *mut [f32; 12]) = [
                    self.size.0 as f32, self.size.1 as f32, alpha.clamp(0.0, 1.0), k.radius,
                    k.w, k.h, k.sigma.max(0.01), k.shadow, k.drop, 0.0, 0.0, 0.0,
                ];
                ctx.Unmap(&self.cbuf, 0);
                // uv past 0..1 over the margin
                let (mu, mv) = (k.margin / k.w.max(1.0), k.margin / k.h.max(1.0));
                ctx.Map(&self.vbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
                let v = std::slice::from_raw_parts_mut(m.pData as *mut [f32; 4], rows.len() * 2);
                for (i, &(a, b, c)) in rows.iter().enumerate() {
                    if vertical {
                        let tu = -mu + (1.0 + 2.0 * mu) * i as f32 / n as f32;
                        let x = (c - origin.0) as f32;
                        v[i * 2] = [x, (a - origin.1) as f32, tu, -mv];
                        v[i * 2 + 1] = [x, (b - origin.1) as f32, tu, 1.0 + mv];
                    } else {
                        let (yy, tv) = ((c - origin.1) as f32, -mv + (1.0 + 2.0 * mv) * i as f32 / n as f32);
                        v[i * 2] = [(a - origin.0) as f32, yy, -mu, tv];
                        v[i * 2 + 1] = [(b - origin.0) as f32, yy, 1.0 + mu, tv];
                    }
                }
                ctx.Unmap(&self.vbuf, 0);
                ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                ctx.Draw((rows.len() * 2) as u32, 0);
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            ctx.ResolveSubresource(&back, 0, &msaa, 0, FMT);
            match self.swap.Present(0, DXGI_PRESENT(0)).ok() {
                Ok(()) => Ok(()),
                Err(e) if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET => {
                    lost = true;
                    Err(e)
                }
                Err(e) => Err(e),
            }
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

        if lost {
            crate::gfx::reset_d3d();
        }
        res?;
        let cpu_us = t0.elapsed().as_micros() as u64;
        crate::gpu_ui::record_telemetry("Genie", cpu_us, self.size, self.tex.len());
        Ok(())
    }

    /// Drop the snapshot texture (it can be large) once an animation is over.
    pub fn release_texture(&mut self) {
        self.tex.clear();
    }

    /// Shrink the swap chain and drop the MSAA target once an animation is over. Both are sized to the
    /// animated window (a maximized one costs ~100 MB on an iGPU, where video memory is system RAM), and
    /// rebuilding them on the next animation takes a few milliseconds.
    pub fn release_buffers(&mut self) {
        let _ = crate::gfx::with_d3d(|dev, ctx| unsafe {
            if dev.as_raw() != self.dev.as_raw() {
                self.msaa = None;
                return;
            }
            ctx.OMSetRenderTargets(None, None);
            self.msaa = None;
            ctx.ClearState();
            ctx.Flush();
            if self.swap.ResizeBuffers(0, 1, 1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)).is_ok() {
                self.size = (1, 1);
            }
        });
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Render a representative Genie 48-row MSAA funnel frame via `genie.hlsl` offscreen readback.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<crate::gpu_ui::SurfaceTelemetry, String> {
    let (w, h) = (480u32, 360u32);
    let (pm, _, _) = render_offscreen_genie(w, h, 1, 0)?;
    if !crate::gpu_ui::GpuSurface::write_png(&pm, &out_dir.join("Genie.png")) {
        return Err("Genie write_png failed".into());
    }
    crate::gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Genie")
        .ok_or_else(|| "Genie telemetry missing".into())
}

/// Render `frames` offscreen Genie animation frames via `genie.hlsl` for `--bench` (with 2 warmup frames).
pub fn bench_offscreen_frames(frames: usize) -> Result<(Vec<f64>, f64), String> {
    let (w, h) = (480u32, 360u32);
    let (_, times, rb_ms) = render_offscreen_genie(w, h, frames, 2)?;
    Ok((times, rb_ms))
}

fn render_offscreen_genie(w: u32, h: u32, frames: usize, warmup: usize) -> Result<(Pixmap, Vec<f64>, f64), String> {
    let mut gpu = Gpu::new().map_err(|e| format!("Genie Gpu init: {e}"))?;
    gpu.set_area(0, 0, w, h).map_err(|e| format!("Genie set_area: {e}"))?;

    let mut snap = Pixmap::new(320, 220).ok_or("Genie snap pixmap")?;
    for y in 0..220usize {
        for x in 0..320usize {
            let o = (y * 320 + x) * 4;
            let d = snap.data_mut();
            d[o] = (230 - y as u8 / 2).max(40);
            d[o + 1] = (90 + (x * 110 / 320)) as u8;
            d[o + 2] = if y < 28 { 48 } else { 36 };
            d[o + 3] = 255;
        }
    }
    let img = Arc::new(snap);
    let win = crate::genie::R { x: 80.0, y: 28.0, w: 320.0, h: 220.0 };
    let icon = crate::genie::R { x: 210.0, y: 292.0, w: 60.0, h: 56.0 };
    let margin = 20.0f32;
    let look = Look { w: 320.0, h: 220.0, margin, radius: 12.0, sigma: 8.0, shadow: 0.34, drop: 5.0 };

    let (srv, resolve_tex, staging) = crate::gfx::with_d3d(|dev, ctx| unsafe {
        let srv = gpu
            .texture_locked(dev, ctx, &img)
            .map_err(|e| format!("Genie texture: {e}"))?;
        let mut res = None;
        dev.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut res),
        )
        .map_err(|e| format!("Genie resolve tex: {e}"))?;
        let mut st = None;
        dev.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut st),
        )
        .map_err(|e| format!("Genie staging tex: {e}"))?;
        Ok::<_, String>((srv, res.unwrap(), st.unwrap()))
    })
    .ok_or_else(|| "Genie with_d3d unavailable".to_string())??;

    let Some((msaa, rtv)) = gpu.msaa.clone() else {
        return Err("Genie MSAA missing".into());
    };
    let mut times = Vec::with_capacity(frames);
    let total_iters = warmup + frames.max(1);

    for iter in 0..total_iters {
        let f = iter.saturating_sub(warmup);
        let t0 = Instant::now();
        let p = if frames == 1 {
            0.42
        } else {
            (f as f64 / frames.max(1) as f64).clamp(0.05, 0.92)
        };
        let rows = crate::genie::shape_toward(
            crate::genie::R {
                x: win.x - margin as f64,
                y: win.y - margin as f64,
                w: win.w + margin as f64 * 2.0,
                h: win.h + margin as f64 * 2.0,
            },
            icon,
            p,
            crate::genie::Pour::Down,
        );
        let n = rows.len() - 1;
        crate::gfx::with_d3d(|_dev, ctx| unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.OMSetBlendState(&gpu.blend, None, 0xffff_ffff);
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: w as f32,
                Height: h as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            ctx.RSSetState(&gpu.raster);
            ctx.IASetInputLayout(&gpu.layout);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            let (stride, offset) = (16u32, 0u32);
            ctx.IASetVertexBuffers(0, 1, Some(&Some(gpu.vbuf.clone())), Some(&stride), Some(&offset));
            ctx.VSSetShader(&gpu.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(gpu.cbuf.clone())]));
            ctx.PSSetShader(&gpu.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(gpu.cbuf.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(gpu.sampler.clone())]));

            ctx.Map(&gpu.cbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                .map_err(|e| format!("Genie cbuf map: {e}"))?;
            *(m.pData as *mut [f32; 12]) = [
                w as f32,
                h as f32,
                1.0,
                look.radius,
                look.w,
                look.h,
                look.sigma.max(0.01),
                look.shadow,
                look.drop,
                0.0,
                0.0,
                0.0,
            ];
            ctx.Unmap(&gpu.cbuf, 0);

            let (mu, mv) = (look.margin / look.w.max(1.0), look.margin / look.h.max(1.0));
            ctx.Map(&gpu.vbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                .map_err(|e| format!("Genie vbuf map: {e}"))?;
            let v = std::slice::from_raw_parts_mut(m.pData as *mut [f32; 4], rows.len() * 2);
            for (i, &(a, b, c)) in rows.iter().enumerate() {
                let (yy, tv) = (c as f32, -mv + (1.0 + 2.0 * mv) * i as f32 / n as f32);
                v[i * 2] = [a as f32, yy, -mu, tv];
                v[i * 2 + 1] = [b as f32, yy, 1.0 + mu, tv];
            }
            ctx.Unmap(&gpu.vbuf, 0);
            ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.Draw((rows.len() * 2) as u32, 0);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
            ctx.ResolveSubresource(&resolve_tex, 0, &msaa, 0, FMT);
            if iter + 1 == warmup {
                ctx.CopyResource(&staging, &resolve_tex);
                let mut rm = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut rm)).is_ok() {
                    ctx.Unmap(&staging, 0);
                }
            }
            Ok::<(), String>(())
        })
        .ok_or_else(|| "Genie with_d3d unavailable".to_string())??;
        let elapsed_us = t0.elapsed().as_micros() as u64;
        if iter >= warmup {
            crate::gpu_ui::record_telemetry("Genie", elapsed_us, (w, h), 1);
            times.push(elapsed_us as f64 / 1000.0);
        }
    }
    let (pm, readback_ms) = crate::gfx::with_d3d(|_dev, ctx| unsafe {
        let t_rb = Instant::now();
        ctx.CopyResource(&staging, &resolve_tex);
        let mut rm = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut rm))
            .map_err(|e| format!("Genie staging map: {e}"))?;
        let row_bytes = w as usize * 4;
        let mut out = vec![0u8; row_bytes * h as usize];
        let src_base = rm.pData as *const u8;
        let pitch = rm.RowPitch as usize;
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(src_base.add(y * pitch), out.as_mut_ptr().add(y * row_bytes), row_bytes);
        }
        ctx.Unmap(&staging, 0);
        let rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;
        let pm = IntSize::from_wh(w, h)
            .and_then(|sz| Pixmap::from_vec(out, sz))
            .ok_or_else(|| "Genie readback pixmap failed".to_string())?;
        Ok::<(Pixmap, f64), String>((pm, rb_ms))
    })
    .ok_or_else(|| "Genie with_d3d unavailable".to_string())??;
    Ok((pm, times, readback_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genie_offscreen_gpu_render_succeeds() {
        let dir = std::env::temp_dir().join(format!("macdock_genie_gpu_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("genie render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Genie.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
