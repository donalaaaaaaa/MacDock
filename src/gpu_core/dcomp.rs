//! Shared DirectComposition + Flip-Model SwapChain creation helpers.
//!
//! Unifies `IDXGIFactory2::CreateSwapChainForComposition` + `IDCompositionDevice` +
//! `IDCompositionTarget` + `IDCompositionVisual` + `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`
//! (`IDXGISwapChain2::SetMaximumFrameLatency(1)`) across `gpu_ui`, `dock_gpu`, and `genie_gpu`.

use std::cell::RefCell;

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionEffectGroup, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Threading::WaitForSingleObjectEx;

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

/// RAII wrapper around `IDXGISwapChain2::GetFrameLatencyWaitableObject()`.
pub struct WaitableHandle(HANDLE);

impl WaitableHandle {
    /// Wait up to `timeout_ms` for DXGI to release the next back buffer slot (keeps input-to-photon
    /// latency bounded to 1 frame instead of queuing 3 stale frames in DWM).
    pub fn wait(&self, timeout_ms: u32) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = WaitForSingleObjectEx(self.0, timeout_ms, false);
            }
        }
    }
}

impl Drop for WaitableHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

/// Bound premultiplied flip-model swap chain + DirectComposition visual tree.
pub struct CompositionBinding {
    pub swap: IDXGISwapChain1,
    pub swap_flags: DXGI_SWAP_CHAIN_FLAG,
    pub waitable: Option<WaitableHandle>,
    pub dcomp: IDCompositionDevice,
    pub target: IDCompositionTarget,
    pub visual: IDCompositionVisual,
    pub effect: Option<IDCompositionEffectGroup>,
}

/// Create a premultiplied flip-model composition swap chain bound to `hwnd` via DirectComposition.
/// Prefers `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` + `SetMaximumFrameLatency(1)` for
/// minimum input-to-photon latency, falling back seamlessly to `Flags: 0` if unsupported.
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
    let base_desc = DXGI_SWAP_CHAIN_DESC1 {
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

    let waitable_flag = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    let waitable_desc = DXGI_SWAP_CHAIN_DESC1 { Flags: waitable_flag.0 as u32, ..base_desc };
    let (swap, swap_flags, waitable) = match factory.CreateSwapChainForComposition(dev, &waitable_desc, None) {
        Ok(sc) => {
            let handle = sc.cast::<IDXGISwapChain2>().ok().and_then(|sc2| {
                let _ = sc2.SetMaximumFrameLatency(1);
                let h = sc2.GetFrameLatencyWaitableObject();
                (!h.is_invalid()).then_some(WaitableHandle(h))
            });
            (sc, waitable_flag, handle)
        }
        Err(_) => (factory.CreateSwapChainForComposition(dev, &base_desc, None)?, DXGI_SWAP_CHAIN_FLAG(0), None),
    };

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
    Ok(CompositionBinding { swap, swap_flags, waitable, dcomp, target, visual, effect })
}
