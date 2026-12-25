//! Process-wide shared D3D11 device + immediate context with WARP fallback & hardware upgrade.

use windows::core::Interface;

type SharedD3dEntry = (
    windows::Win32::Graphics::Direct3D11::ID3D11Device,
    windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    bool, // is_warp
    u64,  // epoch
);

static D3D_DEV: std::sync::LazyLock<std::sync::Mutex<Option<SharedD3dEntry>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

static D3D_CTX_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

static D3D_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LAST_WARP_PROBE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn d3d_now_ms() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
}

/// Monotonically increasing generation counter of the shared process-wide D3D11 device.
pub fn d3d_epoch() -> u64 {
    D3D_EPOCH.load(std::sync::atomic::Ordering::Acquire)
}


/// Process-wide shared D3D11 device + immediate context for all UI and live-capture surfaces
/// (`DockGpu`, `Genie`, `GpuSurface`, `Picker`, `Switcher`, `backdrop`).
/// Automatically recovers after device loss and periodically probes hardware upgrade if temporarily on WARP.
pub fn d3d() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)> {
    let mut slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((dev, _, is_warp, _)) = slot.as_ref() {
        if unsafe { dev.GetDeviceRemovedReason() }.is_err() {
            *slot = None;
            D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        } else if *is_warp {
            let now = d3d_now_ms();
            let prev = LAST_WARP_PROBE_MS.load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(prev) >= 5_000 {
                LAST_WARP_PROBE_MS.store(now, std::sync::atomic::Ordering::Relaxed);
                if let Some((hw_dev, hw_ctx)) = try_new_hardware_d3d() {
                    let epoch = D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                    *slot = Some((hw_dev, hw_ctx, false, epoch));
                }
            }
        }
    }
    if slot.is_none() {
        let (dev, ctx, is_warp) = new_d3d_with_kind()?;
        if is_warp {
            LAST_WARP_PROBE_MS.store(d3d_now_ms(), std::sync::atomic::Ordering::Relaxed);
        }
        let epoch = D3D_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        *slot = Some((dev, ctx, is_warp, epoch));
    }
    slot.as_ref().map(|(dev, ctx, _, _)| (dev.clone(), ctx.clone()))
}

/// Immediately attempt to upgrade from a temporary WARP software device to hardware D3D11
/// (e.g. after `WM_DISPLAYCHANGE` or driver hot-reload). Returns true if upgraded.
pub fn try_upgrade_warp() -> bool {
    let _ctx_guard = D3D_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
    let on_warp = slot.as_ref().is_some_and(|(_, _, is_warp, _)| *is_warp);
    if !on_warp {
        return false;
    }
    LAST_WARP_PROBE_MS.store(d3d_now_ms(), std::sync::atomic::Ordering::Relaxed);
    if let Some((hw_dev, hw_ctx)) = try_new_hardware_d3d() {
        let epoch = D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        *slot = Some((hw_dev, hw_ctx, false, epoch));
        return true;
    }
    false
}

/// Convenience accessor for the process-wide shared `ID3D11Device`.
#[allow(dead_code)]
pub fn d3d_device() -> Option<windows::Win32::Graphics::Direct3D11::ID3D11Device> {
    d3d().map(|(dev, _)| dev)
}

/// Clear the cached process-wide D3D11 device after `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET`
/// so the next `d3d()` or `with_d3d()` call recreates it cleanly.
pub fn reset_d3d() {
    let mut slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
    D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Execute a closure with serialized access to the process-wide D3D11 device and immediate context.
/// Prevents multi-thread immediate-context pipeline interleaving between main UI, `Picker`, `Switcher`, and `backdrop`.
pub fn with_d3d<R>(
    f: impl FnOnce(
        &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    ) -> R,
) -> Option<R> {
    let _ctx_guard = D3D_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (dev, ctx) = d3d()?;
    Some(f(&dev, &ctx))
}

/// Execute a closure with serialized access to the shared immediate context ONLY if `expected` is still
/// the active shared `ID3D11Device`. Returns `None` cleanly if `reset_d3d()` replaced the device.
pub fn with_d3d_if_same<R>(
    expected: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    f: impl FnOnce(&windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext) -> R,
) -> Option<R> {
    let _ctx_guard = D3D_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ctx = {
        let slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
        let (dev, ctx, _, _) = slot.as_ref()?;
        if dev.as_raw() != expected.as_raw() {
            return None;
        }
        ctx.clone()
    };
    Some(f(&ctx))
}



fn try_new_hardware_d3d() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    let (mut dev, mut ctx) = (None, None);
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let ok = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev?, ctx?);
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Some((dev, ctx))
}

fn new_d3d_with_kind() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext, bool)> {
    if let Some((dev, ctx)) = try_new_hardware_d3d() {
        return Some((dev, ctx, false));
    }
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    let (mut dev, mut ctx) = (None, None);
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let ok = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev?, ctx?);
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Some((dev, ctx, true))
}

#[cfg(test)]
mod d3d_shared_tests {
    use super::*;
    use windows::core::Interface;

    #[test]
    fn shared_d3d_returns_single_device_across_threads() {
        let (dev_main, _) = d3d().expect("D3D11 device");
        let main_ptr = dev_main.as_raw() as usize;
        let worker_ptr = std::thread::spawn(|| {
            with_d3d(|dev, _ctx| dev.as_raw() as usize).expect("with_d3d on worker thread")
        })
        .join()
        .unwrap();
        assert_eq!(main_ptr, worker_ptr);
        assert!(with_d3d_if_same(&dev_main, |_| true).unwrap_or(false));
    }
}
