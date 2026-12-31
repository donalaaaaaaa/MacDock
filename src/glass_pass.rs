//! Pass-0 Analytical Liquid Glass D3D11 hook bound directly to GPUI's own
//! `ID3D11Device` and DirectComposition swapchain backbuffer (`set_pre_scene_hook`).
//!
//! Renders `glass.hlsl` (`vs_plate` + `ps_plate`) frame-atomically on the exact same
//! `HWND` and swapchain before GPUI renders its scene primitives — zero second HWND,
//! zero second swapchain, zero 1-frame desync, and automatic recovery on GPU device-lost.

use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gpui_platform_windows::PreSceneRenderHook;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::config::GlassSettings;
use crate::wallpaper::WallpaperStrip;

static NEXT_BACKDROP_GEN: AtomicU64 = AtomicU64::new(1);

/// Constant buffer matching `cbuffer PlateCB : register(b0)` in `src/glass.hlsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PlateParams {
    pub win_size: [f32; 2],
    pub plate_pos: [f32; 2],
    pub plate_size: [f32; 2],
    pub plate_radius: f32,
    pub dpi: f32,
    pub tint_rgba: [f32; 4],
    pub lens_pos: [f32; 2],
    pub lens_power: f32,
    pub plate_alpha: f32,
    pub bd_xform: [f32; 4],
    pub has_backdrop: f32,
    pub dark_mode: f32,
    pub frost_strength: f32,
    pub bevel_scale: f32,
    pub shadow_scale: f32,
    pub shadow_alpha: f32,
    pub _plate_pad: [f32; 2],
}

impl PlateParams {
    /// Build a Variant-A liquid glass plate styled by the user's live `GlassSettings`.
    #[allow(clippy::too_many_arguments)]
    pub fn styled(
        plate_pos: [f32; 2],
        plate_size: [f32; 2],
        plate_radius: f32,
        dpi: f32,
        dark: bool,
        is_flyout: bool,
        settings: GlassSettings,
        lens_pos: [f32; 2],
        lens_power: f32,
    ) -> Self {
        let tint_rgba = if dark {
            if is_flyout {
                [0.09, 0.11, 0.16, 0.44]
            } else {
                [0.09, 0.11, 0.16, 0.28]
            }
        } else if is_flyout {
            [0.97, 0.98, 1.00, 0.50]
        } else {
            [0.97, 0.98, 1.00, 0.30]
        };
        let frost = if is_flyout {
            (settings.frost_strength + 0.42).clamp(0.0, 1.0)
        } else {
            settings.frost_strength.clamp(0.0, 1.0)
        };
        Self {
            win_size: [0.0, 0.0],
            plate_pos,
            plate_size,
            plate_radius,
            dpi: dpi.max(1.0),
            tint_rgba,
            lens_pos,
            lens_power: (lens_power * settings.lens_strength).clamp(0.0, 1.5),
            plate_alpha: settings.plate_alpha,
            bd_xform: [0.0; 4],
            has_backdrop: 0.0,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: frost,
            bevel_scale: settings.bevel_scale,
            shadow_scale: 1.0,
            shadow_alpha: settings.shadow_alpha,
            _plate_pad: [0.0, 0.0],
        }
    }
}

/// CPU-side immutable snapshot of a captured wallpaper or behind-window desktop region
/// ready for lazy GPU upload onto whichever `ID3D11Device` GPUI is currently using.
#[derive(Clone)]
pub struct BackdropImage {
    pub generation: u64,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub is_dark: bool,
    pub bgra: Arc<Vec<u8>>,
}

impl BackdropImage {
    pub fn from_strip(strip: &WallpaperStrip) -> Self {
        Self {
            generation: NEXT_BACKDROP_GEN.fetch_add(1, Ordering::Relaxed),
            origin_x: strip.origin_x,
            origin_y: strip.origin_y,
            width: strip.pixmap.width().max(1),
            height: strip.pixmap.height().max(1),
            is_dark: strip.is_dark(),
            bgra: Arc::new(strip.pixmap.data().to_vec()),
        }
    }

    pub fn xform_for_window(&self, win_x: i32, win_y: i32) -> [f32; 4] {
        [
            (win_x - self.origin_x) as f32,
            (win_y - self.origin_y) as f32,
            1.0 / self.width.max(1) as f32,
            1.0 / self.height.max(1) as f32,
        ]
    }
}

/// Per-window Pass-0 render parameters consumed atomically on every GPUI frame.
#[derive(Clone, Default)]
pub struct GlassFrameSpec {
    pub win_origin: (i32, i32),
    pub plates: Vec<PlateParams>,
    pub backdrop: Option<BackdropImage>,
}

struct GpuPlatePipeline {
    device_ptr: usize,
    vs_plate: ID3D11VertexShader,
    ps_plate: ID3D11PixelShader,
    plate_cb: ID3D11Buffer,
    sampler_linear: ID3D11SamplerState,
    sampler_point: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    bd_gen: u64,
    bd_tex: Option<ID3D11Texture2D>,
    bd_srv: Option<ID3D11ShaderResourceView>,
}

// SAFETY: D3D11 objects created on GPUI's multithread-safe device are exclusively accessed
// inside the per-window `Mutex` during GPUI's render callback on the graphics thread.
unsafe impl Send for GpuPlatePipeline {}

impl GpuPlatePipeline {
    fn create(dev: &ID3D11Device) -> windows::core::Result<Self> {
        let vp_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_plate.vs"));
        let pp_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_plate.ps"));
        unsafe {
            let mut vs_plate = None;
            let mut ps_plate = None;
            dev.CreateVertexShader(vp_b, None, Some(&mut vs_plate))?;
            dev.CreatePixelShader(pp_b, None, Some(&mut ps_plate))?;

            let cb_bytes = ((size_of::<PlateParams>() + 15) & !15) as u32;
            let mut plate_cb = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: cb_bytes,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut plate_cb),
            )?;

            let mut sampler_linear = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler_linear),
            )?;

            let mut sampler_point = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler_point),
            )?;

            let mut raster = None;
            dev.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: false.into(),
                    ..Default::default()
                },
                Some(&mut raster),
            )?;

            let mut bdesc = D3D11_BLEND_DESC::default();
            bdesc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            dev.CreateBlendState(&bdesc, Some(&mut blend))?;

            Ok(Self {
                device_ptr: dev.as_raw() as usize,
                vs_plate: vs_plate.unwrap(),
                ps_plate: ps_plate.unwrap(),
                plate_cb: plate_cb.unwrap(),
                sampler_linear: sampler_linear.unwrap(),
                sampler_point: sampler_point.unwrap(),
                raster: raster.unwrap(),
                blend: blend.unwrap(),
                bd_gen: 0,
                bd_tex: None,
                bd_srv: None,
            })
        }
    }

    fn sync_backdrop(&mut self, dev: &ID3D11Device, bd: Option<&BackdropImage>) {
        let Some(bd) = bd else {
            self.bd_gen = 0;
            self.bd_tex = None;
            self.bd_srv = None;
            return;
        };
        if self.bd_gen == bd.generation && self.bd_srv.is_some() {
            return;
        }
        let expected_len = (bd.width as usize).saturating_mul(bd.height as usize).saturating_mul(4);
        if bd.bgra.len() < expected_len || expected_len == 0 {
            return;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: bd.width,
            Height: bd.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bd.bgra.as_ptr().cast(),
            SysMemPitch: bd.width * 4,
            SysMemSlicePitch: 0,
        };
        unsafe {
            let mut tex = None;
            if dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).is_ok() {
                if let Some(tex) = tex {
                    let mut srv = None;
                    if dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_ok() {
                        self.bd_gen = bd.generation;
                        self.bd_tex = Some(tex);
                        self.bd_srv = srv;
                    }
                }
            }
        }
    }
}

/// Thread-safe handle attached to each GPUI window to push live optical glass plate geometry
/// and backdrop updates without touching GPUI's internals or holding locks across draw calls.
#[derive(Clone, Default)]
pub struct GlassPassHandle {
    spec: Arc<Mutex<GlassFrameSpec>>,
}

impl GlassPassHandle {
    pub fn new(initial: GlassFrameSpec) -> Self {
        Self {
            spec: Arc::new(Mutex::new(initial)),
        }
    }

    pub fn update(&self, spec: GlassFrameSpec) {
        if let Ok(mut g) = self.spec.lock() {
            *g = spec;
        }
    }

    /// Creates the `PreSceneRenderHook` closure to register via `gpui_platform_windows::set_pre_scene_hook`.
    pub fn make_hook(&self) -> PreSceneRenderHook {
        let spec_arc = self.spec.clone();
        let gpu_state: Mutex<Option<GpuPlatePipeline>> = Mutex::new(None);

        Arc::new(move |dev, ctx, rtv, width, height| {
            if width == 0 || height == 0 {
                return;
            }
            // Snapshot frame spec quickly and drop the spec lock before acquiring GPU state.
            let spec = match spec_arc.lock() {
                Ok(g) => g.clone(),
                Err(e) => e.into_inner().clone(),
            };
            if spec.plates.is_empty() {
                return;
            }

            let mut guard = match gpu_state.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let dev_ptr = dev.as_raw() as usize;
            let need_init = guard.as_ref().is_none_or(|p| p.device_ptr != dev_ptr);
            if need_init {
                match GpuPlatePipeline::create(dev) {
                    Ok(p) => *guard = Some(p),
                    Err(_) => return,
                }
            }
            let Some(pipe) = guard.as_mut() else {
                return;
            };
            pipe.sync_backdrop(dev, spec.backdrop.as_ref());

            let bd_xform = spec
                .backdrop
                .as_ref()
                .map(|b| b.xform_for_window(spec.win_origin.0, spec.win_origin.1))
                .unwrap_or([0.0; 4]);
            let has_bd = if pipe.bd_srv.is_some() { 1.0 } else { 0.0 };

            unsafe {
                let vp = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                ctx.RSSetViewports(Some(&[vp]));
                ctx.RSSetState(&pipe.raster);
                ctx.OMSetBlendState(&pipe.blend, None, 0xFFFF_FFFF);
                ctx.IASetInputLayout(None);
                ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.VSSetShader(&pipe.vs_plate, None);
                ctx.PSSetShader(&pipe.ps_plate, None);

                let smps = [Some(pipe.sampler_linear.clone()), Some(pipe.sampler_point.clone())];
                ctx.PSSetSamplers(0, Some(&smps));
                let srv = [pipe.bd_srv.clone()];
                ctx.PSSetShaderResources(0, Some(&srv));

                for mut plate in spec.plates {
                    plate.win_size = [width as f32, height as f32];
                    plate.bd_xform = bd_xform;
                    plate.has_backdrop = has_bd;
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    if ctx
                        .Map(&pipe.plate_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                        .is_ok()
                    {
                        *(mapped.pData as *mut PlateParams) = plate;
                        ctx.Unmap(&pipe.plate_cb, 0);
                    }
                    let cb = [Some(pipe.plate_cb.clone())];
                    ctx.VSSetConstantBuffers(0, Some(&cb));
                    ctx.PSSetConstantBuffers(0, Some(&cb));
                    ctx.Draw(3, 0);
                }

                let none_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
                ctx.PSSetShaderResources(0, Some(&none_srv));
            }
        })
    }
}
