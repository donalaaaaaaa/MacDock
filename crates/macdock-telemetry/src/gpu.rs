//! Low-overhead DXGI GPU hardware telemetry (adapter name, Dedicated & Shared VRAM usage/budget).

use windows::core::Interface;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
};

#[derive(Clone, Debug, Default)]
pub struct GpuTelemetry {
    pub adapter_name: String,
    pub dedicated_used_bytes: u64,
    pub dedicated_budget_bytes: u64,
    pub dedicated_total_bytes: u64,
    pub shared_used_bytes: u64,
    pub shared_total_bytes: u64,
    pub vram_pct: f32,
}

pub struct GpuSampler {
    adapter: Option<(IDXGIAdapter3, String, u64, u64)>,
}

impl Default for GpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuSampler {
    pub fn new() -> Self {
        let adapter = unsafe {
            CreateDXGIFactory1::<IDXGIFactory1>().ok().and_then(|fac| {
                let mut best: Option<(IDXGIAdapter3, String, u64, u64)> = None;
                let mut idx = 0u32;
                while let Ok(ad) = fac.EnumAdapters1(idx) {
                    idx += 1;
                    let Ok(desc) = ad.GetDesc1() else { continue };
                    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        continue;
                    }
                    let Ok(ad3) = ad.cast::<IDXGIAdapter3>() else { continue };
                    let raw = &desc.Description;
                    let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
                    let name = String::from_utf16_lossy(&raw[..len]).trim().to_string();
                    let ded = desc.DedicatedVideoMemory as u64;
                    let shr = desc.SharedSystemMemory as u64;
                    let better = best.as_ref().map(|b| ded > b.2).unwrap_or(true);
                    if better {
                        best = Some((ad3, name, ded, shr));
                    }
                }
                best
            })
        };
        Self { adapter }
    }

    pub fn sample(&self) -> GpuTelemetry {
        let Some((ref ad3, ref name, ded_total, shr_total)) = self.adapter else {
            return GpuTelemetry {
                adapter_name: "未检测到硬件 GPU".to_string(),
                ..Default::default()
            };
        };
        let mut local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut non_local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        unsafe {
            let _ = ad3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut local);
            let _ = ad3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut non_local);
        }
        let denom = if ded_total > 0 { ded_total } else { local.Budget.max(1) };
        let vram_pct = ((local.CurrentUsage as f64 / denom as f64) * 100.0).clamp(0.0, 100.0) as f32;
        GpuTelemetry {
            adapter_name: name.clone(),
            dedicated_used_bytes: local.CurrentUsage,
            dedicated_budget_bytes: local.Budget,
            dedicated_total_bytes: ded_total,
            shared_used_bytes: non_local.CurrentUsage,
            shared_total_bytes: shr_total,
            vram_pct,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_gpu_sampler_queries_cleanly() {
        let gs = GpuSampler::new();
        let info = gs.sample();
        assert!(!info.adapter_name.is_empty());
    }
}
