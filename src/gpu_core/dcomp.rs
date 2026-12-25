//! Shared DirectComposition + Flip-Model SwapChain creation helpers.
//!
//! Eliminates duplicated `IDXGIFactory2::CreateSwapChainForComposition` + `IDCompositionDevice` +
//! `IDCompositionTarget` + `IDCompositionVisual` boilerplate across `gpu_ui`, `dock_gpu`, and `genie_gpu`.

use std::cell::RefCell;

use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionEffectGroup, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

thread_local! {
    static THREAD_DCOMP: RefCell<Option<(usize, IDCompositionDevice)>> = const { RefCell::new(None) };
}

/// Acquire or reuse the current thread's `IDCompositionDevice` bound to `dev`.
pub unsafe fn thread_dcomp(dev: &ID3D11Device) -> windows::core::Result<IDCompositionDevice> {
    let dev_ptr = dev.as_raw() as usize;
    if let Some(dc) = THREAD_DCOMP.with(|slot| {
        let b = slot.borrow();
        b.as_ref().and_then(|(p, dc)| (*p == dev_ptr).then(|| dc.clone()))
    }) {
        return Ok(dc);
    }
    let dxgi: IDXGIDevice = dev.cast()?;
    let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
    THREAD_DCOMP.with(|slot| {
        *slot.borrow_mut() = Some((dev_ptr, dcomp.clone()));
    });
    Ok(dcomp)
}

/// Drop the cached thread-local `IDCompositionDevice` (e.g. after D3D11 device reset).
pub fn clear_thread_dcomp() {
    THREAD_DCOMP.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

/// Bound premultiplied flip-model swap chain + DirectComposition visual tree.
pub struct CompositionBinding {
    pub swap: IDXGISwapChain1,
    pub dcomp: IDCompositionDevice,
    pub target: IDCompositionTarget,
    pub visual: IDCompositionVisual,
    pub effect: Option<IDCompositionEffectGroup>,
}

/// Create a premultiplied flip-model composition swap chain bound to `hwnd` via DirectComposition.
/// When `share_thread_dcomp` is true, reuses the calling thread's `IDCompositionDevice` (recommended for
/// multi-surface UI threads); when `initial_opacity < 0.999`, attaches an `IDCompositionEffectGroup`.
pub unsafe fn create_composition_binding(
    dev: &ID3D11Device,
    hwnd: HWND,
    w: u32,
    h: u32,
    fmt: DXGI_FORMAT,
    share_thread_dcomp: bool,
    initial_opacity: f32,
) -> windows::core::Result<CompositionBinding> {
    let (w, h) = (w.max(1), h.max(1));
    let dxgi: IDXGIDevice = dev.cast()?;
    let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: w,
        Height: h,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..Default::default()
    };
    let swap = factory.CreateSwapChainForComposition(dev, &desc, None)?;
    let dcomp: IDCompositionDevice = if share_thread_dcomp {
        thread_dcomp(dev)?
    } else {
        DCompositionCreateDevice(&dxgi)?
    };
    let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
    let visual = dcomp.CreateVisual()?;
    visual.SetContent(&swap)?;
    let effect = if initial_opacity < 0.999 {
        let eg = dcomp.CreateEffectGroup()?;
        eg.SetOpacity2(initial_opacity.clamp(0.0, 1.0))?;
        visual.SetEffect(&eg)?;
        Some(eg)
    } else {
        None
    };
    target.SetRoot(&visual)?;
    dcomp.Commit()?;
    Ok(CompositionBinding { swap, dcomp, target, visual, effect })
}
