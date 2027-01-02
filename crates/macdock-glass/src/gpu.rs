//! Direct3D 11 + DirectComposition Liquid Glass Renderer for Variant A.
//! Supports linear-mipmapped app icons, 1:1 point-sampled crisp system icons,
//! and native DirectWrite ClearType RGB dual-source subpixel text.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{Arc, LazyLock, Mutex};

use tiny_skia::Pixmap;
use windows::core::{s, w, Interface};
use windows::Win32::Foundation::{COLORREF, E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32B32A32_FLOAT,
    DXGI_FORMAT_R32G32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISwapChain1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, HMENU, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, SWP_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const DEFAULT_TEX_CACHE: usize = 96;
const INTERACTIVE_TEX_CACHE: usize = 512;
const MAX_FRAME_VERTS: usize = 65_536 * 6;
const MAX_TEX_DIM: u32 = 16_384;

#[inline]
fn require_com<T>(opt: Option<T>) -> windows::core::Result<T> {
    opt.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

#[inline]
fn is_device_lost_hr(hr: windows::core::HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET
}

#[inline]
fn is_device_lost_err(err: &windows::core::Error) -> bool {
    is_device_lost_hr(err.code())
}

/// Resolve the target surface dimensions to preserve across D3D11 TDR recovery.
/// Prefers an explicit positive `desired` size (e.g. from `place`/`resize`), otherwise
/// preserves the existing positive `current` size so transient recovery failures never
/// reset the surface to `(0, 0)`.
#[inline]
fn resolve_tdr_target_size(current: (u32, u32), desired: Option<(u32, u32)>) -> (u32, u32) {
    if let Some((w, h)) = desired {
        if w > 0 && h > 0 {
            return (w.min(MAX_TEX_DIM), h.min(MAX_TEX_DIM));
        }
    }
    if current.0 > 0 && current.1 > 0 {
        (current.0.min(MAX_TEX_DIM), current.1.min(MAX_TEX_DIM))
    } else {
        (0, 0)
    }
}

/// Pure state helper modeling `GlassSurface` size and recovery-pending transitions across
/// transient D3D11 device-lost / TDR recovery attempts and ephemeral `hide()` resets.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SurfaceRecoveryState {
    size: (u32, u32),
    has_swapchain: bool,
    needs_recovery: bool,
}

#[cfg(test)]
impl SurfaceRecoveryState {
    fn begin_tdr_recovery(&mut self, desired: Option<(u32, u32)>) -> (u32, u32) {
        let target = resolve_tdr_target_size(self.size, desired);
        self.has_swapchain = false;
        self.size = target;
        self.needs_recovery = true;
        target
    }

    fn finish_tdr_recovery(&mut self, swapchain_ready: bool) {
        self.has_swapchain = swapchain_ready;
        self.needs_recovery = false;
    }

    fn release_for_hide(&mut self) {
        self.has_swapchain = false;
        self.size = (0, 0);
        self.needs_recovery = false;
    }
}

fn validate_bgra_upload(w: u32, h: u32, data_len: usize) -> Option<u32> {
    if w == 0 || h == 0 || w > MAX_TEX_DIM || h > MAX_TEX_DIM {
        return None;
    }
    let pitch = w.checked_mul(4)?;
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if data_len < expected {
        return None;
    }
    Some(pitch)
}

/// Select the oldest texture cache key strictly older than `current_frame`, preserving
/// the same-frame no-evict invariant so queued draw batches never lose their SRV before present.
fn select_eviction_victim<I>(entries: I, current_frame: u64) -> Option<u64>
where
    I: IntoIterator<Item = (u64, u64)>,
{
    entries
        .into_iter()
        .filter(|&(_, last_frame)| last_frame < current_frame)
        .min_by_key(|&(_, last_frame)| last_frame)
        .map(|(k, _)| k)
}

/// Evict oldest stale textures (strictly older than `current_frame`) until `map.len() < max_cap`,
/// cleanly enforcing the VRAM cap after high-watermark frames without ever evicting same-frame entries.
fn evict_stale_for_insert<T>(
    map: &mut HashMap<u64, T>,
    max_cap: usize,
    current_frame: u64,
    last_frame_of: impl Fn(&T) -> u64,
) {
    while map.len() >= max_cap {
        let Some(oldest) =
            select_eviction_victim(map.iter().map(|(&k, v)| (k, last_frame_of(v))), current_frame)
        else {
            break;
        };
        map.remove(&oldest);
    }
}

#[derive(Clone)]
struct GpuCore {
    // Child resources declared before ctx/dev/factory/dcomp so Rust's top-down field
    // drop order releases child COM objects before the owning D3D11 device & DirectComposition device.
    vs_plate: ID3D11VertexShader,
    ps_plate: ID3D11PixelShader,
    vs_sprite: ID3D11VertexShader,
    ps_sprite: ID3D11PixelShader,
    ps_text_ct: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    plate_cb: ID3D11Buffer,
    sprite_cb: ID3D11Buffer,
    vbuf: Arc<Mutex<(ID3D11Buffer, usize)>>,
    sampler_linear: ID3D11SamplerState,
    sampler_point: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    blend_ct: ID3D11BlendState,
    dcomp: IDCompositionDevice,
    factory: IDXGIFactory2,
    ctx: ID3D11DeviceContext,
    dev: ID3D11Device,
}

// D3D11 immediate context has SetMultithreadProtected(true) and IDCompositionDevice is free-threaded.
unsafe impl Send for GpuCore {}

static SHARED_GPU: LazyLock<Mutex<Option<GpuCore>>> = LazyLock::new(|| Mutex::new(None));

fn shared_core() -> windows::core::Result<GpuCore> {
    let mut slot = SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(core) = slot.as_ref() {
        if unsafe { core.dev.GetDeviceRemovedReason() }.is_ok() {
            return Ok(core.clone());
        }
        *slot = None;
    }
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let create = |driver| unsafe {
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(
            None,
            driver,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        Ok::<_, windows::core::Error>((require_com(dev)?, require_com(ctx)?))
    };
    let (dev, ctx) = create(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create(D3D_DRIVER_TYPE_WARP))?;
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    let core = build_gpu_core(dev, ctx)?;
    *slot = Some(core.clone());
    Ok(core)
}

fn shared_d3d() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let core = shared_core()?;
    Ok((core.dev, core.ctx))
}

/// Release the process-wide cached D3D11/DXGI/DirectComposition core.
/// Call during process shutdown AFTER all `GlassSurface` instances have been dropped and
/// BEFORE `CoUninitialize()` so COM teardown never races live D3D/DComp interfaces.
pub fn release_shared_gpu() {
    let core = {
        let mut slot = SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    };
    if let Some(core) = core {
        unsafe {
            core.ctx.ClearState();
            core.ctx.Flush();
        }
        drop(core);
    }
}

/// Hint the DXGI / D3D11 driver to reclaim idle temporary allocations and staging memory.
pub fn trim_gpu() {
    let core = {
        let slot = SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner());
        slot.clone()
    };
    if let Some(core) = core {
        unsafe {
            core.ctx.ClearState();
            core.ctx.Flush();
            if let Ok(dxgi3) = core.dev.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }
}

/// Hint Windows to trim idle pages from the current process working set (used during warm standby).
pub fn trim_process_working_set() {
    type SetWsExFn = unsafe extern "system" fn(windows::Win32::Foundation::HANDLE, usize, usize, u32) -> i32;
    unsafe {
        if let Ok(k32) = GetModuleHandleW(w!("kernel32.dll")) {
            if let Some(fp) = GetProcAddress(k32, s!("SetProcessWorkingSetSizeEx")) {
                let f: SetWsExFn = std::mem::transmute(fp);
                // Pseudo-handle -1 always refers to the current process on Windows.
                let cur_proc = windows::Win32::Foundation::HANDLE(-1isize as *mut _);
                let _ = f(cur_proc, usize::MAX, usize::MAX, 0);
            }
        }
    }
}

fn build_gpu_core(dev: ID3D11Device, ctx: ID3D11DeviceContext) -> windows::core::Result<GpuCore> {
    unsafe {
        let dxgi: IDXGIDevice = dev.cast()?;
        let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
        let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;

        let vp_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_plate.vs"));
        let pp_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_plate.ps"));
        let vs_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_sprite.vs"));
        let ps_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_sprite.ps"));
        let ct_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_text_ct.ps"));

        let (mut vs_plate, mut ps_plate, mut vs_sprite, mut ps_sprite, mut ps_text_ct) =
            (None, None, None, None, None);
        dev.CreateVertexShader(vp_b, None, Some(&mut vs_plate))?;
        dev.CreatePixelShader(pp_b, None, Some(&mut ps_plate))?;
        dev.CreateVertexShader(vs_b, None, Some(&mut vs_sprite))?;
        dev.CreatePixelShader(ps_b, None, Some(&mut ps_sprite))?;
        dev.CreatePixelShader(ct_b, None, Some(&mut ps_text_ct))?;

        let elems = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("POSITION"),
                Format: DXGI_FORMAT_R32G32_FLOAT,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 1,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 32,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 2,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 48,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
        ];
        let mut layout = None;
        dev.CreateInputLayout(&elems, vs_b, Some(&mut layout))?;

        let mut plate_cb = None;
        dev.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: ((size_of::<PlateParams>() + 15) & !15) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut plate_cb),
        )?;

        let mut sprite_cb = None;
        dev.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: ((size_of::<SpriteCB>() + 15) & !15) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut sprite_cb),
        )?;

        let vbuf_cap = 512 * 6;
        let mut vbuf = None;
        dev.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: (vbuf_cap * size_of::<SpriteVertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut vbuf),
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
                MaxLOD: 0.0,
                ..Default::default()
            },
            Some(&mut sampler_point),
        )?;

        let mut raster = None;
        dev.CreateRasterizerState(
            &D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                ..Default::default()
            },
            Some(&mut raster),
        )?;

        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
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
        dev.CreateBlendState(&blend_desc, Some(&mut blend))?;

        let mut blend_ct_desc = D3D11_BLEND_DESC::default();
        blend_ct_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC1_COLOR,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC1_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_ct = None;
        dev.CreateBlendState(&blend_ct_desc, Some(&mut blend_ct))?;

        Ok(GpuCore {
            dev,
            ctx,
            factory,
            dcomp,
            vs_plate: require_com(vs_plate)?,
            ps_plate: require_com(ps_plate)?,
            vs_sprite: require_com(vs_sprite)?,
            ps_sprite: require_com(ps_sprite)?,
            ps_text_ct: require_com(ps_text_ct)?,
            layout: require_com(layout)?,
            plate_cb: require_com(plate_cb)?,
            sprite_cb: require_com(sprite_cb)?,
            vbuf: Arc::new(Mutex::new((require_com(vbuf)?, vbuf_cap))),
            sampler_linear: require_com(sampler_linear)?,
            sampler_point: require_com(sampler_point)?,
            raster: require_com(raster)?,
            blend: require_com(blend)?,
            blend_ct: require_com(blend_ct)?,
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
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

#[inline]
fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

/// Sanitize `PlateParams` before GPU upload so degenerate/NaN/Inf values never reach `glass.hlsl`.
fn sanitize_plate_params(mut p: PlateParams) -> PlateParams {
    p.win_size = [finite_or(p.win_size[0], 0.0).max(0.0), finite_or(p.win_size[1], 0.0).max(0.0)];
    p.plate_pos = [finite_or(p.plate_pos[0], 0.0), finite_or(p.plate_pos[1], 0.0)];
    p.plate_size = [finite_or(p.plate_size[0], 0.0).max(0.0), finite_or(p.plate_size[1], 0.0).max(0.0)];
    let max_r = (p.plate_size[0].min(p.plate_size[1]) * 0.5).max(0.0);
    p.plate_radius = finite_or(p.plate_radius, 0.0).clamp(0.0, max_r);
    p.dpi = finite_or(p.dpi, 1.0).clamp(1.0, 8.0);
    for c in &mut p.tint_rgba {
        *c = finite_or(*c, 0.0).clamp(0.0, 1.0);
    }
    p.lens_pos = [finite_or(p.lens_pos[0], 0.0), finite_or(p.lens_pos[1], 0.0)];
    p.lens_power = finite_or(p.lens_power, 0.0).clamp(0.0, 1.0);
    p.plate_alpha = finite_or(p.plate_alpha, 0.0).clamp(0.0, 1.0);
    p.bd_xform = [
        finite_or(p.bd_xform[0], 0.0),
        finite_or(p.bd_xform[1], 0.0),
        finite_or(p.bd_xform[2], 0.0).max(0.0),
        finite_or(p.bd_xform[3], 0.0).max(0.0),
    ];
    p.has_backdrop = finite_or(p.has_backdrop, 0.0).clamp(0.0, 1.0);
    p.dark_mode = finite_or(p.dark_mode, 0.0).clamp(0.0, 1.0);
    p.frost_strength = finite_or(p.frost_strength, 0.0).clamp(0.0, 1.0);
    p.bevel_scale = finite_or(p.bevel_scale, 1.0).clamp(0.35, 3.0);
    p.shadow_scale = finite_or(p.shadow_scale, 1.0).clamp(0.0, 4.0);
    p.shadow_alpha = finite_or(p.shadow_alpha, 1.0).clamp(0.0, 4.0);
    p._plate_pad = [0.0, 0.0];
    p
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SpriteCB {
    win_size: [f32; 2],
    pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SpriteVertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
    params: [f32; 4],
    extra: [f32; 4],
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScissorRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl ScissorRect {
    fn to_win32(self) -> RECT {
        RECT {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }

    fn intersect(self, other: Self) -> Self {
        let l = self.left.max(other.left);
        let t = self.top.max(other.top);
        let r = self.right.min(other.right).max(l);
        let b = self.bottom.min(other.bottom).max(t);
        Self {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }
}

enum Batch {
    Solid { start: u32, count: u32, scissor: Option<ScissorRect> },
    Textured { key: u64, start: u32, count: u32, scissor: Option<ScissorRect> },
    ClearType { key: u64, start: u32, count: u32, scissor: Option<ScissorRect> },
}

struct CachedTex {
    srv: ID3D11ShaderResourceView,
    _tex: ID3D11Texture2D,
    last_frame: u64,
}

pub struct SharedBackdrop {
    dev: ID3D11Device,
    pub srv: ID3D11ShaderResourceView,
    pub _tex: ID3D11Texture2D,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub is_dark: bool,
}

impl SharedBackdrop {
    pub fn upload(strip: &crate::wallpaper::WallpaperStrip) -> windows::core::Result<Self> {
        let (dev, _ctx) = shared_d3d()?;
        let w = strip.pixmap.width();
        let h = strip.pixmap.height();
        let pitch = validate_bgra_upload(w, h, strip.pixmap.data().len())
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: strip.pixmap.data().as_ptr().cast(),
            SysMemPitch: pitch,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex))? };
        let tex = require_com(tex)?;
        let mut srv = None;
        unsafe { dev.CreateShaderResourceView(&tex, None, Some(&mut srv))? };
        Ok(Self {
            dev,
            srv: require_com(srv)?,
            _tex: tex,
            origin_x: strip.origin_x,
            origin_y: strip.origin_y,
            width: w,
            height: h,
            screen_w: strip.screen_w.max(1),
            screen_h: strip.screen_h.max(1),
            is_dark: strip.is_dark(),
        })
    }

    fn matches_device(&self, dev: &ID3D11Device) -> bool {
        self.dev == *dev
    }

    pub fn xform_for_window(&self, win_x: i32, win_y: i32) -> [f32; 4] {
        backdrop_xform(win_x, win_y, self.origin_x, self.origin_y, self.screen_w, self.screen_h)
    }
}

#[inline]
fn backdrop_xform(win_x: i32, win_y: i32, origin_x: i32, origin_y: i32, screen_w: u32, screen_h: u32) -> [f32; 4] {
    [
        (win_x as i64 - origin_x as i64) as f32,
        (win_y as i64 - origin_y as i64) as f32,
        1.0 / screen_w.max(1) as f32,
        1.0 / screen_h.max(1) as f32,
    ]
}

unsafe extern "system" fn vis_wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(h, msg, w, l),
    }))
    .unwrap_or_else(|_| DefWindowProcW(h, msg, w, l))
}

fn create_visual_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let cls = w!("WinBarAGlassVisual");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(vis_wndproc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE,
            cls,
            w!("WinBarA Visual"),
            WS_POPUP,
            0,
            0,
            16,
            16,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )?;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        Ok(hwnd)
    }
}

pub struct GlassSurface {
    pub vis_hwnd: HWND,
    owns_hwnd: bool,
    ephemeral: bool,
    core: GpuCore,
    swap: Option<IDXGISwapChain1>,
    target: Option<IDCompositionTarget>,
    visual: Option<IDCompositionVisual>,
    rtv: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    win_origin: (i32, i32),
    visible: bool,
    needs_recovery: bool,

    textures: HashMap<u64, CachedTex>,
    max_tex_cache: usize,
    frame_id: u64,
    verts: Vec<SpriteVertex>,
    batches: Vec<Batch>,
    scissor_stack: Vec<ScissorRect>,
}

impl Drop for GlassSurface {
    fn drop(&mut self) {
        self.release_swapchain(false, false);
        if self.owns_hwnd && !self.vis_hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.vis_hwnd);
            }
            self.vis_hwnd = HWND::default();
        }
    }
}

impl GlassSurface {
    /// Persistent overlay surface (Dock / Tray capsule): keeps its visual HWND ready, shares GpuCore.
    pub fn new() -> windows::core::Result<Self> {
        Self::new_with_mode(false)
    }

    /// Ephemeral overlay surface (Flyouts / Tooltip / WinList): zero SwapChain/VRAM/handles while hidden.
    pub fn new_ephemeral() -> windows::core::Result<Self> {
        Self::new_with_mode(true)
    }

    /// Attach a DirectComposition Liquid Glass surface to a caller-owned interactive, focusable,
    /// resizable Win32 window (used by MacTaskMgr and MacExplorer).
    pub fn attach_hwnd(hwnd: HWND) -> windows::core::Result<Self> {
        let core = shared_core()?;
        Ok(Self {
            vis_hwnd: hwnd,
            owns_hwnd: false,
            ephemeral: false,
            core,
            swap: None,
            target: None,
            visual: None,
            rtv: None,
            size: (0, 0),
            win_origin: (0, 0),
            visible: true,
            needs_recovery: false,
            textures: HashMap::new(),
            max_tex_cache: INTERACTIVE_TEX_CACHE,
            frame_id: 0,
            verts: Vec::with_capacity(512),
            batches: Vec::with_capacity(64),
            scissor_stack: Vec::with_capacity(8),
        })
    }

    /// Resize an attached interactive window's swapchain cleanly without moving its HWND.
    pub fn resize(&mut self, w: u32, h: u32) -> windows::core::Result<()> {
        let w = w.clamp(1, MAX_TEX_DIM);
        let h = h.clamp(1, MAX_TEX_DIM);
        self.ensure_swapchain(w, h)
    }

    /// Update cached screen-space window origin for backdrop UV alignment on interactive windows.
    pub fn set_origin(&mut self, x: i32, y: i32) {
        self.win_origin = (x, y);
    }

    fn new_with_mode(ephemeral: bool) -> windows::core::Result<Self> {
        let core = shared_core()?;
        let vis_hwnd = if ephemeral {
            HWND::default()
        } else {
            create_visual_window()?
        };
        Ok(Self {
            vis_hwnd,
            owns_hwnd: true,
            ephemeral,
            core,
            swap: None,
            target: None,
            visual: None,
            rtv: None,
            size: (0, 0),
            win_origin: (0, 0),
            visible: false,
            needs_recovery: false,
            textures: HashMap::new(),
            max_tex_cache: DEFAULT_TEX_CACHE,
            frame_id: 0,
            verts: if ephemeral { Vec::new() } else { Vec::with_capacity(256) },
            batches: if ephemeral { Vec::new() } else { Vec::with_capacity(32) },
            scissor_stack: Vec::new(),
        })
    }

    fn recover_device_lost(&mut self, desired_size: Option<(u32, u32)>) -> windows::core::Result<()> {
        let target_size = resolve_tdr_target_size(self.size, desired_size);
        self.needs_recovery = true;
        // Release all old D3D11/DirectComposition resources while preserving target_size so a
        // transient TDR error during driver reset never clobbers the surface to (0, 0).
        self.release_swapchain(false, true);
        self.size = target_size;
        {
            let mut slot = SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(shared) = slot.as_ref() {
                if shared.dev == self.core.dev || unsafe { shared.dev.GetDeviceRemovedReason() }.is_err() {
                    *slot = None;
                }
            }
        }
        self.core = shared_core()?;
        self.needs_recovery = false;
        if target_size.0 > 0 && target_size.1 > 0 && !self.vis_hwnd.0.is_null() {
            self.ensure_swapchain_inner(target_size.0, target_size.1)?;
        }
        Ok(())
    }

    fn ensure_swapchain(&mut self, w: u32, h: u32) -> windows::core::Result<()> {
        if self.needs_recovery || unsafe { self.core.dev.GetDeviceRemovedReason() }.is_err() {
            self.recover_device_lost(Some((w, h)))?;
        }
        match self.ensure_swapchain_inner(w, h) {
            Ok(()) => Ok(()),
            Err(e) if is_device_lost_err(&e) => {
                self.recover_device_lost(Some((w, h)))?;
                self.ensure_swapchain_inner(w, h)
            }
            Err(e) => Err(e),
        }
    }

    fn ensure_swapchain_inner(&mut self, w: u32, h: u32) -> windows::core::Result<()> {
        let w = w.clamp(1, MAX_TEX_DIM);
        let h = h.clamp(1, MAX_TEX_DIM);
        if self.vis_hwnd.0.is_null() {
            if self.owns_hwnd {
                self.vis_hwnd = create_visual_window()?;
            } else {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG));
            }
        }
        unsafe {
            if self.swap.is_none() {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    ..Default::default()
                };
                let swap = self.core.factory.CreateSwapChainForComposition(&self.core.dev, &desc, None)?;
                let back: ID3D11Texture2D = swap.GetBuffer(0)?;
                let mut rtv = None;
                self.core.dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
                let rtv = require_com(rtv)?;
                let target = self.core.dcomp.CreateTargetForHwnd(self.vis_hwnd, true)?;
                let visual = self.core.dcomp.CreateVisual()?;
                visual.SetContent(&swap)?;
                target.SetRoot(&visual)?;
                self.core.dcomp.Commit()?;
                self.swap = Some(swap);
                self.target = Some(target);
                self.visual = Some(visual);
                self.rtv = Some(rtv);
                self.size = (w, h);
            } else if self.size != (w, h) {
                self.rtv = None;
                self.core.ctx.OMSetRenderTargets(None, None);
                self.core.ctx.Flush();
                if let Some(ref swap) = self.swap {
                    swap.ResizeBuffers(2, w, h, FMT, DXGI_SWAP_CHAIN_FLAG(0))?;
                }
                self.size = (w, h);
                self.recreate_rtv()?;
            } else if self.rtv.is_none() {
                self.recreate_rtv()?;
            }
        }
        Ok(())
    }

    fn release_swapchain(&mut self, trim: bool, preserve_size: bool) {
        let had_gpu = self.swap.is_some()
            || self.rtv.is_some()
            || self.target.is_some()
            || self.visual.is_some()
            || !self.textures.is_empty();
        if !had_gpu {
            if !preserve_size {
                self.size = (0, 0);
            }
            return;
        }
        self.rtv = None;
        unsafe {
            self.core.ctx.OMSetRenderTargets(None, None);
        }
        if let Some(ref t) = self.target {
            unsafe {
                let _ = t.SetRoot(None);
            }
        }
        if let Some(ref v) = self.visual {
            unsafe {
                let _ = v.SetContent(None);
            }
        }
        self.visual = None;
        self.target = None;
        self.swap = None;
        if !preserve_size {
            self.size = (0, 0);
        }
        self.textures.clear();
        self.textures.shrink_to_fit();
        self.verts.clear();
        self.verts.shrink_to_fit();
        self.batches.clear();
        self.batches.shrink_to_fit();
        unsafe {
            let _ = self.core.dcomp.Commit();
        }
        if trim {
            trim_gpu();
        }
    }

    pub fn clear_texture_cache(&mut self) {
        if !self.textures.is_empty() {
            self.textures.clear();
            self.textures.shrink_to_fit();
        }
    }

    fn recreate_rtv(&mut self) -> windows::core::Result<()> {
        let Some(ref swap) = self.swap else {
            self.rtv = None;
            return Ok(());
        };
        unsafe {
            let back: ID3D11Texture2D = swap.GetBuffer(0)?;
            let mut rtv = None;
            self.core.dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            self.rtv = Some(require_com(rtv)?);
        }
        Ok(())
    }

    pub fn place(&mut self, x: i32, y: i32, w: u32, h: u32, show: bool) -> windows::core::Result<()> {
        let w = w.clamp(1, MAX_TEX_DIM);
        let h = h.clamp(1, MAX_TEX_DIM);
        self.win_origin = (x, y);
        if !show && self.ephemeral {
            self.hide();
            return Ok(());
        }
        self.ensure_swapchain(w, h)?;
        unsafe {
            let _ = SetWindowPos(self.vis_hwnd, HWND_TOPMOST, x, y, w as i32, h as i32, SWP_NOACTIVATE);
            if show != self.visible {
                let _ = ShowWindow(self.vis_hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
                self.visible = show;
            }
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.visible && !self.vis_hwnd.0.is_null() {
            unsafe {
                let _ = ShowWindow(self.vis_hwnd, SW_HIDE);
            }
            self.visible = false;
        }
        if self.ephemeral {
            self.release_swapchain(true, false);
        }
    }

    pub fn origin(&self) -> (i32, i32) {
        self.win_origin
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn begin_frame(&mut self) {
        self.frame_id = self.frame_id.wrapping_add(1);
        self.verts.clear();
        self.batches.clear();
        self.scissor_stack.clear();
    }

    /// Push a hardware D3D11 scissor clip rectangle (intersected with any active parent clip).
    pub fn push_scissor(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let sx = if x.is_finite() { x } else { 0.0 };
        let sy = if y.is_finite() { y } else { 0.0 };
        let sw = if w.is_finite() { w.max(0.0) } else { 0.0 };
        let sh = if h.is_finite() { h.max(0.0) } else { 0.0 };
        let l = sx.floor().clamp(0.0, i32::MAX as f32) as i32;
        let t = sy.floor().clamp(0.0, i32::MAX as f32) as i32;
        let r = (sx + sw).ceil().clamp(l as f32, i32::MAX as f32) as i32;
        let b = (sy + sh).ceil().clamp(t as f32, i32::MAX as f32) as i32;
        let rect = ScissorRect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        let next = self
            .scissor_stack
            .last()
            .copied()
            .map(|parent| parent.intersect(rect))
            .unwrap_or(rect);
        self.scissor_stack.push(next);
    }

    /// Pop the most recently pushed hardware scissor clip rectangle.
    pub fn pop_scissor(&mut self) {
        self.scissor_stack.pop();
    }

    /// Draw an analytically anti-aliased rounded-cap line segment at any angle (zero extra shaders).
    fn push_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, color: [f32; 4]) {
        if !x0.is_finite()
            || !y0.is_finite()
            || !x1.is_finite()
            || !y1.is_finite()
            || !thickness.is_finite()
            || self.verts.len().saturating_add(6) > MAX_FRAME_VERTS
        {
            return;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = (dx * dx + dy * dy).sqrt();
        if len < 0.01 || thickness <= 0.0 {
            return;
        }
        let ux = dx / len;
        let uy = dy / len;
        let nx = -uy;
        let ny = ux;
        let half_t = (thickness * 0.5).max(0.5);
        // Extend slightly along tangent for rounded end-caps + AA margin
        let pad_t = half_t + 0.75;
        let ext = half_t + 0.75;
        let total_w = len + ext * 2.0;
        let total_h = pad_t * 2.0;

        let ax = x0 - ux * ext;
        let ay = y0 - uy * ext;
        let bx = x1 + ux * ext;
        let by = y1 + uy * ext;

        let p0 = [ax + nx * pad_t, ay + ny * pad_t];
        let p1 = [bx + nx * pad_t, by + ny * pad_t];
        let p2 = [bx - nx * pad_t, by - ny * pad_t];
        let p3 = [ax - nx * pad_t, ay - ny * pad_t];

        let params = [total_w, total_h, half_t, 0.0];
        let extra = [0.0, 0.0, 0.0, 0.0];
        let start = self.verts.len() as u32;
        let v = |pos, uv| SpriteVertex {
            pos,
            uv,
            color,
            params,
            extra,
        };
        self.verts.extend_from_slice(&[
            v(p0, [0.0, 0.0]),
            v(p1, [1.0, 0.0]),
            v(p2, [1.0, 1.0]),
            v(p0, [0.0, 0.0]),
            v(p2, [1.0, 1.0]),
            v(p3, [0.0, 1.0]),
        ]);
        let cur_scissor = self.scissor_stack.last().copied();
        match self.batches.last_mut() {
            Some(Batch::Solid { count, scissor, .. }) if *scissor == cur_scissor => *count += 6,
            _ => self.batches.push(Batch::Solid {
                start,
                count: 6,
                scissor: cur_scissor,
            }),
        }
    }

    /// Render a hardware-clipped sparkline / area chart from normalized or bounded samples.
    #[allow(clippy::too_many_arguments)]
    pub fn push_sparkline(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        samples: &[f32],
        max_val: f32,
        thickness: f32,
        stroke: [f32; 4],
        fill: Option<[f32; 4]>,
    ) {
        if samples.len() < 2
            || !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || !thickness.is_finite()
            || w <= 2.0
            || h <= 2.0
        {
            return;
        }
        let denom = if max_val.is_finite() { max_val.max(1e-5) } else { 1.0 };
        let norm = |s: f32| if s.is_finite() { (s / denom).clamp(0.0, 1.0) } else { 0.0 };
        let step_x = w / (samples.len() - 1) as f32;
        self.push_scissor(x, y, w, h);
        if let Some(fill_col) = fill {
            for i in 0..(samples.len() - 1) {
                let f0 = norm(samples[i]);
                let f1 = norm(samples[i + 1]);
                let avg = (f0 + f1) * 0.5;
                let bar_h = avg * h;
                if bar_h > 0.5 {
                    self.push_rrect(
                        x + i as f32 * step_x,
                        y + h - bar_h,
                        step_x + 0.5,
                        bar_h,
                        0.0,
                        fill_col,
                        0.0,
                        0.0,
                    );
                }
            }
        }
        for i in 0..(samples.len() - 1) {
            let x0 = x + i as f32 * step_x;
            let y0 = y + h * (1.0 - norm(samples[i]));
            let x1 = x + (i + 1) as f32 * step_x;
            let y1 = y + h * (1.0 - norm(samples[i + 1]));
            self.push_line(x0, y0, x1, y1, thickness, stroke);
        }
        self.pop_scissor();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: [f32; 4], border_w: f32, border_a: f32) {
        self.push_quad(x, y, w, h, color, [w, h, r, border_w], [0.0, border_a, 0.0, 0.0], None, false);
    }

    pub fn push_glow(&mut self, x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) {
        self.push_quad(x, y, w, h, color, [w, h, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0], None, false);
    }

    /// Smooth app icon texture (single-mip linear for pre-sized icons <= 128px to prevent box-mipmap softness).
    #[allow(clippy::too_many_arguments)]
    pub fn push_pixmap(&mut self, key: u64, pm: &Pixmap, x: f32, y: f32, w: f32, h: f32, alpha: f32, dim: f32) {
        let use_mips = pm.width() > 128 || pm.height() > 128;
        self.ensure_raw_texture(key, pm.width(), pm.height(), pm.data(), use_mips);
        self.push_quad(x, y, w, h, [1.0, 1.0, 1.0, alpha], [w, h, 0.0, 0.0], [2.0, 0.0, dim, 0.0], Some(key), false);
    }

    /// Crisp 1:1 physical-pixel point-sampled system icon (no mipmaps, integer pixel snap, zero blur).
    pub fn push_crisp_pixmap(&mut self, key: u64, pm: &Pixmap, x: f32, y: f32, alpha: f32) {
        let w = pm.width() as f32;
        let h = pm.height() as f32;
        self.ensure_raw_texture(key, pm.width(), pm.height(), pm.data(), false);
        self.push_quad(
            x.round(),
            y.round(),
            w,
            h,
            [1.0, 1.0, 1.0, alpha],
            [w, h, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0],
            Some(key),
            false,
        );
    }

    /// Crisp native DirectWrite ClearType RGB dual-source subpixel text (1:1 pixel-snapped, zero blur).
    pub fn push_text_ct(&mut self, mask: &crate::text::GlyphMask, x: f32, y: f32, rgb: [u8; 3], alpha: f32) {
        let w = mask.w as f32;
        let h = mask.h as f32;
        self.ensure_raw_texture(mask.key, mask.w, mask.h, &mask.bgra, false);
        let col = [rgb[0] as f32 / 255.0, rgb[1] as f32 / 255.0, rgb[2] as f32 / 255.0, alpha];
        self.push_quad(
            x.round(),
            y.round(),
            w,
            h,
            col,
            [w, h, 0.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],
            Some(mask.key),
            true,
        );
    }

    fn ensure_raw_texture(&mut self, key: u64, w: u32, h: u32, data: &[u8], mipmap: bool) {
        if let Some(entry) = self.textures.get_mut(&key) {
            entry.last_frame = self.frame_id;
            return;
        }
        let Some(pitch) = validate_bgra_upload(w, h, data.len()) else {
            return;
        };
        evict_stale_for_insert(&mut self.textures, self.max_tex_cache, self.frame_id, |v| {
            v.last_frame
        });
        unsafe {
            let (tex, srv) = if mipmap {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 0,
                    ArraySize: 1,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                    ..Default::default()
                };
                let mut tex = None;
                if self.core.dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return;
                }
                let Some(tex) = tex else { return };
                self.core.ctx.UpdateSubresource(&tex, 0, None, data.as_ptr().cast(), pitch, 0);
                let mut srv = None;
                if self.core.dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                    return;
                }
                let Some(srv) = srv else { return };
                self.core.ctx.GenerateMips(&srv);
                (tex, srv)
            } else {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_IMMUTABLE,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: data.as_ptr().cast(),
                    SysMemPitch: pitch,
                    SysMemSlicePitch: 0,
                };
                let mut tex = None;
                if self.core.dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).is_err() {
                    return;
                }
                let Some(tex) = tex else { return };
                let mut srv = None;
                if self.core.dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                    return;
                }
                let Some(srv) = srv else { return };
                (tex, srv)
            };
            self.textures.insert(
                key,
                CachedTex {
                    srv,
                    _tex: tex,
                    last_frame: self.frame_id,
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_quad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: [f32; 4],
        params: [f32; 4],
        extra: [f32; 4],
        tex_key: Option<u64>,
        cleartype: bool,
    ) {
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
            || self.verts.len().saturating_add(6) > MAX_FRAME_VERTS
        {
            return;
        }
        let start = self.verts.len() as u32;
        let x2 = x + w;
        let y2 = y + h;
        let v = |px, py, u, vv| SpriteVertex {
            pos: [px, py],
            uv: [u, vv],
            color,
            params,
            extra,
        };
        self.verts.extend_from_slice(&[
            v(x, y, 0.0, 0.0),
            v(x2, y, 1.0, 0.0),
            v(x2, y2, 1.0, 1.0),
            v(x, y, 0.0, 0.0),
            v(x2, y2, 1.0, 1.0),
            v(x, y2, 0.0, 1.0),
        ]);
        let cur_scissor = self.scissor_stack.last().copied();
        match (self.batches.last_mut(), tex_key, cleartype) {
            (Some(Batch::Solid { count, scissor, .. }), None, _) if *scissor == cur_scissor => *count += 6,
            (Some(Batch::Textured { key, count, scissor, .. }), Some(k), false)
                if *key == k && *scissor == cur_scissor =>
            {
                *count += 6
            }
            (Some(Batch::ClearType { key, count, scissor, .. }), Some(k), true)
                if *key == k && *scissor == cur_scissor =>
            {
                *count += 6
            }
            (_, None, _) => self.batches.push(Batch::Solid {
                start,
                count: 6,
                scissor: cur_scissor,
            }),
            (_, Some(k), false) => self.batches.push(Batch::Textured {
                key: k,
                start,
                count: 6,
                scissor: cur_scissor,
            }),
            (_, Some(k), true) => self.batches.push(Batch::ClearType {
                key: k,
                start,
                count: 6,
                scissor: cur_scissor,
            }),
        }
    }

    pub fn present(&mut self, plates: &[PlateParams], backdrop: Option<&SharedBackdrop>) -> windows::core::Result<()> {
        if let Err(e) = unsafe { self.core.dev.GetDeviceRemovedReason() } {
            let _ = self.recover_device_lost(None);
            return Err(e);
        }
        if self.needs_recovery {
            self.recover_device_lost(None)?;
            return Err(windows::core::Error::from(DXGI_ERROR_DEVICE_RESET));
        }
        if (self.rtv.is_none() || self.swap.is_none()) && self.size.0 > 0 && self.size.1 > 0 {
            self.ensure_swapchain(self.size.0, self.size.1)?;
        }
        let (Some(rtv), Some(swap)) = (self.rtv.clone(), self.swap.clone()) else {
            return Ok(());
        };
        let (w, h) = self.size;
        if w == 0 || h == 0 {
            return Ok(());
        }
        let ctx = &self.core.ctx;
        unsafe {
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let full_scissor = ScissorRect {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&self.core.raster);
            ctx.RSSetScissorRects(Some(&[full_scissor.to_win32()]));
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.OMSetBlendState(&self.core.blend, None, 0xFFFF_FFFF);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

            let smps = [Some(self.core.sampler_linear.clone()), Some(self.core.sampler_point.clone())];
            ctx.PSSetSamplers(0, Some(&smps));

            // Pass 1: Analytical Liquid Glass plates
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.core.vs_plate, None);
            ctx.PSSetShader(&self.core.ps_plate, None);
            // Guard against binding a stale SharedBackdrop SRV created on an old removed ID3D11Device.
            let valid_backdrop = backdrop.filter(|b| b.matches_device(&self.core.dev));
            let bd_srv = [valid_backdrop.map(|b| b.srv.clone())];
            ctx.PSSetShaderResources(0, Some(&bd_srv));

            for plate in plates {
                let mut plate_copy = sanitize_plate_params(*plate);
                if valid_backdrop.is_none() {
                    plate_copy.has_backdrop = 0.0;
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                match ctx.Map(&self.core.plate_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)) {
                    Ok(()) => {
                        if !mapped.pData.is_null() {
                            *(mapped.pData as *mut PlateParams) = plate_copy;
                        }
                        ctx.Unmap(&self.core.plate_cb, 0);
                    }
                    Err(e) if is_device_lost_err(&e) => {
                        let _ = self.recover_device_lost(None);
                        return Err(e);
                    }
                    Err(_) => {}
                }
                let cb = [Some(self.core.plate_cb.clone())];
                ctx.VSSetConstantBuffers(0, Some(&cb));
                ctx.PSSetConstantBuffers(0, Some(&cb));
                ctx.Draw(3, 0);
            }

            // Pass 2: Batched SDF Primitives, Icons, and ClearType Subpixel Text
            if !self.verts.is_empty() {
                let mut vb_guard = self.core.vbuf.lock().unwrap_or_else(|e| e.into_inner());
                if self.verts.len() > vb_guard.1 {
                    let next_cap = self.verts.len().checked_next_power_of_two().unwrap_or(MAX_FRAME_VERTS);
                    let byte_width = next_cap
                        .checked_mul(size_of::<SpriteVertex>())
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
                    let mut nb = None;
                    if let Err(e) = self.core.dev.CreateBuffer(
                        &D3D11_BUFFER_DESC {
                            ByteWidth: byte_width,
                            Usage: D3D11_USAGE_DYNAMIC,
                            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                            ..Default::default()
                        },
                        None,
                        Some(&mut nb),
                    ) {
                        drop(vb_guard);
                        if is_device_lost_err(&e) {
                            let _ = self.recover_device_lost(None);
                        }
                        return Err(e);
                    }
                    let Some(nb) = nb else {
                        drop(vb_guard);
                        return Err(windows::core::Error::from(E_POINTER));
                    };
                    vb_guard.0 = nb;
                    vb_guard.1 = next_cap;
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                let mut vb_uploaded = false;
                match ctx.Map(&vb_guard.0, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)) {
                    Ok(()) => {
                        if !mapped.pData.is_null() && self.verts.len() <= vb_guard.1 {
                            std::ptr::copy_nonoverlapping(
                                self.verts.as_ptr(),
                                mapped.pData as *mut SpriteVertex,
                                self.verts.len(),
                            );
                            vb_uploaded = true;
                        }
                        ctx.Unmap(&vb_guard.0, 0);
                    }
                    Err(e) if is_device_lost_err(&e) => {
                        drop(vb_guard);
                        let _ = self.recover_device_lost(None);
                        return Err(e);
                    }
                    Err(_) => {}
                }
                let mut mapped_cb = D3D11_MAPPED_SUBRESOURCE::default();
                if vb_uploaded {
                    match ctx.Map(&self.core.sprite_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_cb)) {
                        Ok(()) => {
                            if !mapped_cb.pData.is_null() {
                                *(mapped_cb.pData as *mut SpriteCB) = SpriteCB {
                                    win_size: [w as f32, h as f32],
                                    pad: [0.0, 0.0],
                                };
                            }
                            ctx.Unmap(&self.core.sprite_cb, 0);
                        }
                        Err(e) if is_device_lost_err(&e) => {
                            drop(vb_guard);
                            let _ = self.recover_device_lost(None);
                            return Err(e);
                        }
                        Err(_) => {}
                    }
                }

                let stride = size_of::<SpriteVertex>() as u32;
                let offset = 0u32;
                if vb_uploaded {
                    ctx.IASetInputLayout(&self.core.layout);
                    ctx.IASetVertexBuffers(0, 1, Some(&Some(vb_guard.0.clone())), Some(&stride), Some(&offset));
                    ctx.VSSetShader(&self.core.vs_sprite, None);
                    let scb = [Some(self.core.sprite_cb.clone())];
                    ctx.VSSetConstantBuffers(1, Some(&scb));
                    ctx.PSSetConstantBuffers(1, Some(&scb));

                    let mut ct_active = false;
                    let mut active_scissor = full_scissor;
                    ctx.PSSetShader(&self.core.ps_sprite, None);
                    ctx.OMSetBlendState(&self.core.blend, None, 0xFFFF_FFFF);

                    for b in &self.batches {
                        let want_scissor = match *b {
                            Batch::Solid { scissor, .. }
                            | Batch::Textured { scissor, .. }
                            | Batch::ClearType { scissor, .. } => scissor.unwrap_or(full_scissor),
                        };
                        if want_scissor != active_scissor {
                            ctx.RSSetScissorRects(Some(&[want_scissor.to_win32()]));
                            active_scissor = want_scissor;
                        }
                        match *b {
                            Batch::Solid { start, count, .. } => {
                                if ct_active {
                                    ctx.PSSetShader(&self.core.ps_sprite, None);
                                    ctx.OMSetBlendState(&self.core.blend, None, 0xFFFF_FFFF);
                                    ct_active = false;
                                }
                                ctx.Draw(count, start);
                            }
                            Batch::Textured { key, start, count, .. } => {
                                if ct_active {
                                    ctx.PSSetShader(&self.core.ps_sprite, None);
                                    ctx.OMSetBlendState(&self.core.blend, None, 0xFFFF_FFFF);
                                    ct_active = false;
                                }
                                if let Some(t) = self.textures.get(&key) {
                                    let srv = [Some(t.srv.clone())];
                                    ctx.PSSetShaderResources(0, Some(&srv));
                                    ctx.Draw(count, start);
                                }
                            }
                            Batch::ClearType { key, start, count, .. } => {
                                if !ct_active {
                                    ctx.PSSetShader(&self.core.ps_text_ct, None);
                                    ctx.OMSetBlendState(&self.core.blend_ct, None, 0xFFFF_FFFF);
                                    ct_active = true;
                                }
                                if let Some(t) = self.textures.get(&key) {
                                    let srv = [Some(t.srv.clone())];
                                    ctx.PSSetShaderResources(0, Some(&srv));
                                    ctx.Draw(count, start);
                                }
                            }
                        }
                    }
                }
            }

            let none_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
            ctx.PSSetShaderResources(0, Some(&none_srv));
            let present_hr = swap.Present(1, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0));
            if is_device_lost_hr(present_hr) {
                let _ = self.recover_device_lost(None);
                return Err(windows::core::Error::from(present_hr));
            }
            present_hr.ok()?;
            if let Err(e) = self.core.dcomp.Commit() {
                if is_device_lost_err(&e) {
                    let _ = self.recover_device_lost(None);
                }
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_eviction_never_evicts_same_frame_entries() {
        let all_current = [(1u64, 10u64), (2, 10), (3, 10)];
        assert_eq!(select_eviction_victim(all_current, 10), None);

        let mixed = [(1u64, 10u64), (2, 7), (3, 9), (4, 10)];
        assert_eq!(select_eviction_victim(mixed, 10), Some(2));

        // After a high-watermark frame exceeds max_cap, the next frame drains stale entries
        // cleanly back below max_cap while never evicting current-frame textures.
        let mut cache: HashMap<u64, u64> = HashMap::new();
        for k in 1..=6u64 {
            cache.insert(k, 10);
        }
        // Same frame (10) with cap=3: zero evictions so queued batches keep their SRVs.
        evict_stale_for_insert(&mut cache, 3, 10, |&f| f);
        assert_eq!(cache.len(), 6);

        // Next frame (11) with cap=3: drains stale frame-10 entries down to 2 (leaving room for insert).
        cache.insert(7, 11);
        evict_stale_for_insert(&mut cache, 3, 11, |&f| f);
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&7));
    }

    #[test]
    fn validate_bgra_upload_rejects_zero_truncated_and_overflow() {
        assert_eq!(validate_bgra_upload(0, 16, 64), None);
        assert_eq!(validate_bgra_upload(16, 0, 64), None);
        assert_eq!(validate_bgra_upload(16, 16, 16 * 16 * 4 - 1), None);
        assert_eq!(validate_bgra_upload(MAX_TEX_DIM + 1, 1, usize::MAX), None);
        assert_eq!(validate_bgra_upload(16, 16, 16 * 16 * 4), Some(64));
        assert_eq!(resolve_tdr_target_size((0, 0), Some((MAX_TEX_DIM + 100, 1))), (MAX_TEX_DIM, 1));
        assert_eq!(resolve_tdr_target_size((MAX_TEX_DIM + 50, 200), None), (MAX_TEX_DIM, 200));
        assert_eq!(resolve_tdr_target_size((0, 0), Some((0, 0))), (0, 0));
    }

    #[test]
    fn sanitize_plate_params_clamps_degenerate_and_non_finite_values() {
        let dirty = PlateParams {
            win_size: [f32::NAN, -10.0],
            plate_pos: [f32::INFINITY, f32::NEG_INFINITY],
            plate_size: [-5.0, f32::NAN],
            plate_radius: 999.0,
            dpi: f32::NAN,
            tint_rgba: [f32::NAN, -1.0, 5.0, f32::INFINITY],
            lens_pos: [f32::NAN, 10.0],
            lens_power: 42.0,
            plate_alpha: f32::NAN,
            bd_xform: [f32::NAN, 1.0, -2.0, f32::INFINITY],
            has_backdrop: 2.0,
            dark_mode: -1.0,
            frost_strength: -3.0,
            bevel_scale: 99.0,
            shadow_scale: f32::INFINITY,
            shadow_alpha: -5.0,
            _plate_pad: [f32::NAN, f32::INFINITY],
        };
        let clean = sanitize_plate_params(dirty);
        assert_eq!(clean.plate_size, [0.0, 0.0]);
        assert_eq!(clean.plate_radius, 0.0);
        assert_eq!(clean.dpi, 1.0);
        assert_eq!(clean.plate_alpha, 0.0);
        assert_eq!(clean.lens_power, 1.0);
        assert_eq!(clean.frost_strength, 0.0);
        assert_eq!(clean.bevel_scale, 3.0);
        assert_eq!(clean.shadow_scale, 1.0);
        assert_eq!(clean.shadow_alpha, 0.0);
        assert!(clean.tint_rgba.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
    }

    #[test]
    fn scissor_rect_intersection_clamps_disjoint_regions() {
        let a = ScissorRect { left: 10, top: 20, right: 100, bottom: 80 };
        let b = ScissorRect { left: 50, top: 10, right: 150, bottom: 60 };
        let ab = a.intersect(b);
        assert_eq!((ab.left, ab.top, ab.right, ab.bottom), (50, 20, 100, 60));

        // Disjoint rects collapse to an empty valid scissor (right == left, bottom == top)
        let c = ScissorRect { left: 200, top: 200, right: 300, bottom: 300 };
        let ac = a.intersect(c);
        assert_eq!(ac.left, ac.right);
        assert_eq!(ac.top, ac.bottom);
    }

    #[test]
    fn device_lost_hr_detector_matches_removed_and_reset() {
        assert!(is_device_lost_hr(DXGI_ERROR_DEVICE_REMOVED));
        assert!(is_device_lost_hr(DXGI_ERROR_DEVICE_RESET));
        assert!(!is_device_lost_hr(windows::Win32::Foundation::S_OK));
    }

    #[test]
    fn backdrop_xform_handles_negative_multimonitor_and_zero_screen_dims() {
        let xf = backdrop_xform(-1200, -400, -1920, -1080, 1920, 1080);
        assert_eq!(xf[0], 720.0);
        assert_eq!(xf[1], 680.0);
        assert!((xf[2] - 1.0 / 1920.0).abs() < 1e-7);
        assert!((xf[3] - 1.0 / 1080.0).abs() < 1e-7);

        // Zero screen dimensions clamp safely to 1 without producing NaN/Inf
        let zero = backdrop_xform(10, 20, 0, 0, 0, 0);
        assert!(zero.iter().all(|v| v.is_finite()));
        assert_eq!(zero[2], 1.0);
        assert_eq!(zero[3], 1.0);
    }

    #[test]
    fn require_com_returns_e_pointer_on_none_without_panicking() {
        assert_eq!(require_com(Some(42u32)).ok(), Some(42));
        let err = require_com::<u32>(None).expect_err("None must produce E_POINTER");
        assert_eq!(err.code(), E_POINTER);
    }

    #[test]
    fn tdr_recovery_preserves_surface_size_across_transient_failures() {
        assert_eq!(resolve_tdr_target_size((1920, 64), None), (1920, 64));
        assert_eq!(resolve_tdr_target_size((1920, 64), Some((2560, 72))), (2560, 72));
        assert_eq!(resolve_tdr_target_size((1920, 64), Some((0, 72))), (1920, 64));
        assert_eq!(resolve_tdr_target_size((0, 0), None), (0, 0));

        // Simulate two consecutive transient TDR recovery failures followed by success:
        // size must remain (1920, 64) throughout instead of resetting to (0, 0).
        let mut st = SurfaceRecoveryState {
            size: (1920, 64),
            has_swapchain: true,
            needs_recovery: false,
        };
        assert_eq!(st.begin_tdr_recovery(None), (1920, 64));
        assert!(!st.has_swapchain);
        assert!(st.needs_recovery);
        assert_eq!(st.size, (1920, 64));

        // Second transient failure while driver is still resetting: size is still preserved.
        assert_eq!(st.begin_tdr_recovery(None), (1920, 64));
        assert_eq!(st.size, (1920, 64));

        // Driver recovers: swapchain is recreated at the preserved (1920, 64) size.
        st.finish_tdr_recovery(true);
        assert!(st.has_swapchain);
        assert!(!st.needs_recovery);
        assert_eq!(st.size, (1920, 64));

        // Ephemeral hide still clears size to (0, 0).
        st.release_for_hide();
        assert_eq!(st.size, (0, 0));
        assert!(!st.has_swapchain);
    }
}
