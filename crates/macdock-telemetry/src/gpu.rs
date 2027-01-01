//! Low-overhead DXGI GPU hardware telemetry (adapter name, Dedicated & Shared VRAM usage/budget)
//! plus per-process GPU VRAM/utilization telemetry via dynamically loaded `gdi32.dll!D3DKMTQueryStatistics`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, PCSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

const D3DKMT_QUERYSTATISTICS_ADAPTER: u32 = 0;
const D3DKMT_QUERYSTATISTICS_SEGMENT: u32 = 3;
const D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT: u32 = 4;
const D3DKMT_QUERYSTATISTICS_PROCESS_NODE: u32 = 6;

/// Upper safety bounds for adapter segment/node enumeration to prevent runaway loops on anomalous drivers.
const MAX_D3DKMT_SEGMENTS: u32 = 64;
const MAX_D3DKMT_NODES: u32 = 64;

/// Byte size of `D3DKMT_QUERYSTATISTICS_RESULT` union on Windows WDDM ABI (0x308 = 776 bytes = 97 * u64).
const D3DKMT_QUERY_RESULT_U64S: usize = 97;

/// Byte offset of `D3DKMT_QUERYSTATISTICS_SEGMENT_INFORMATION::Aperture` (ULONG) on x64 WDDM ABI.
/// Layout: CommitLimit(8 @ 0), BytesCommitted(8 @ 8), BytesResident(8 @ 16),
/// Memory { TotalBytesEvicted(8 @ 24), AllocsCommitted(4 @ 32), AllocsResident(4 @ 36) },
/// Aperture(4 @ 40).
const D3DKMT_SEGMENT_APERTURE_OFFSET: usize = 40;

/// Bounded exponential retry backoff for transient D3DKMT metadata query failures.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct D3dkmtRetryBackoff {
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
}

impl D3dkmtRetryBackoff {
    const BASE_SECS: u64 = 2;
    const MAX_SECS: u64 = 60;

    pub(crate) fn backoff_duration(consecutive_failures: u32) -> Duration {
        if consecutive_failures == 0 {
            return Duration::ZERO;
        }
        let shift = consecutive_failures.saturating_sub(1).min(5);
        let secs = Self::BASE_SECS
            .checked_shl(shift)
            .unwrap_or(Self::MAX_SECS)
            .min(Self::MAX_SECS);
        Duration::from_secs(secs)
    }

    pub(crate) fn can_retry(&self, now: Instant) -> bool {
        self.next_retry_at.map_or(true, |next| now >= next)
    }

    pub(crate) fn record_failure(&mut self, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.next_retry_at = Some(now + Self::backoff_duration(self.consecutive_failures));
    }

    pub(crate) fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_at = None;
    }
}

/// Parse `D3DKMT_QUERYSTATISTICS_SEGMENT_INFORMATION::Aperture` (ULONG) at byte offset 40.
pub(crate) fn parse_d3dkmt_segment_is_aperture(result_bytes: &[u8]) -> bool {
    let Some(end) = D3DKMT_SEGMENT_APERTURE_OFFSET.checked_add(4) else {
        return false;
    };
    if end > result_bytes.len() {
        return false;
    }
    let val = u32::from_ne_bytes([
        result_bytes[D3DKMT_SEGMENT_APERTURE_OFFSET],
        result_bytes[D3DKMT_SEGMENT_APERTURE_OFFSET + 1],
        result_bytes[D3DKMT_SEGMENT_APERTURE_OFFSET + 2],
        result_bytes[D3DKMT_SEGMENT_APERTURE_OFFSET + 3],
    ]);
    val != 0
}

type D3dkmtQueryStatisticsFn = unsafe extern "system" fn(*mut D3dkmtQueryStatistics) -> i32;

/// Dynamically resolved `gdi32.dll!D3DKMTQueryStatistics` loaded strictly from `System32`.
static D3DKMT_QUERY_STATISTICS: LazyLock<Option<D3dkmtQueryStatisticsFn>> = LazyLock::new(|| unsafe {
    // Use LOAD_LIBRARY_SEARCH_SYSTEM32 to prevent DLL search-order hijacking (never unqualified LoadLibraryW).
    let gdi32 = LoadLibraryExW(w!("gdi32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
    let fp = GetProcAddress(gdi32, PCSTR(c"D3DKMTQueryStatistics".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, D3dkmtQueryStatisticsFn>(fp))
});

/// WDDM `D3DKMT_QUERYSTATISTICS` ABI-compatible structure (x64 Windows 10/11).
#[repr(C)]
struct D3dkmtQueryStatistics {
    query_type: u32,
    adapter_luid: LUID,
    h_process: HANDLE,
    query_result: [u64; D3DKMT_QUERY_RESULT_U64S],
    query_input: u32,
}

impl D3dkmtQueryStatistics {
    fn new(query_type: u32, adapter_luid: LUID, h_process: HANDLE, query_input: u32) -> Self {
        Self {
            query_type,
            adapter_luid,
            h_process,
            query_result: [0u64; D3DKMT_QUERY_RESULT_U64S],
            query_input,
        }
    }

    fn result_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self.query_result.as_ptr().cast::<u8>(),
                D3DKMT_QUERY_RESULT_U64S * std::mem::size_of::<u64>(),
            )
        }
    }

    fn read_u32(&self, byte_offset: usize) -> u32 {
        let bytes = self.result_bytes();
        if byte_offset + 4 > bytes.len() {
            return 0;
        }
        u32::from_ne_bytes([
            bytes[byte_offset],
            bytes[byte_offset + 1],
            bytes[byte_offset + 2],
            bytes[byte_offset + 3],
        ])
    }

    fn read_u64(&self, byte_offset: usize) -> u64 {
        let bytes = self.result_bytes();
        if byte_offset + 8 > bytes.len() {
            return 0;
        }
        u64::from_ne_bytes([
            bytes[byte_offset],
            bytes[byte_offset + 1],
            bytes[byte_offset + 2],
            bytes[byte_offset + 3],
            bytes[byte_offset + 4],
            bytes[byte_offset + 5],
            bytes[byte_offset + 6],
            bytes[byte_offset + 7],
        ])
    }

    fn read_i64(&self, byte_offset: usize) -> i64 {
        self.read_u64(byte_offset) as i64
    }
}

#[derive(Clone, Debug)]
struct D3dkmtAdapterMeta {
    /// For each segment ID `0..nb_segments`, `true` if the segment is an Aperture (shared system memory),
    /// `false` if it is local dedicated VRAM.
    segment_is_aperture: Vec<bool>,
    node_count: u32,
}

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

/// Per-process GPU memory commitment and engine utilization snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcessGpuStats {
    pub dedicated_bytes: u64,
    pub shared_bytes: u64,
    pub gpu_util_pct: f32,
}

pub struct GpuSampler {
    adapter: Option<(IDXGIAdapter3, String, u64, u64)>,
    adapter_luid: Option<LUID>,
    d3dkmt_meta: Option<D3dkmtAdapterMeta>,
    d3dkmt_backoff: D3dkmtRetryBackoff,
    prev_proc_running_100ns: HashMap<u32, u64>,
    last_proc_sample: Option<Instant>,
}

impl Default for GpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute per-process GPU utilization percentage from consecutive 100ns running-time counters.
pub(crate) fn compute_gpu_util_pct(prev_running_100ns: u64, curr_running_100ns: u64, elapsed_secs: f64) -> f32 {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 || curr_running_100ns <= prev_running_100ns {
        return 0.0;
    }
    let delta_100ns = curr_running_100ns - prev_running_100ns;
    let elapsed_100ns = elapsed_secs * 10_000_000.0;
    if !elapsed_100ns.is_finite() || elapsed_100ns <= 0.0 {
        return 0.0;
    }
    ((delta_100ns as f64 / elapsed_100ns) * 100.0).clamp(0.0, 100.0) as f32
}

impl GpuSampler {
    pub fn new() -> Self {
        let mut adapter_luid: Option<LUID> = None;
        let adapter = unsafe {
            CreateDXGIFactory1::<IDXGIFactory1>().ok().and_then(|fac| {
                let mut best: Option<(IDXGIAdapter3, String, u64, u64, LUID)> = None;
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
                        best = Some((ad3, name, ded, shr, desc.AdapterLuid));
                    }
                }
                best.map(|(ad3, name, ded, shr, luid)| {
                    adapter_luid = Some(luid);
                    (ad3, name, ded, shr)
                })
            })
        };
        Self {
            adapter,
            adapter_luid,
            d3dkmt_meta: None,
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: HashMap::new(),
            last_proc_sample: None,
        }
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

    /// Sample per-process GPU VRAM usage (dedicated/shared bytes) and utilization percentage
    /// via dynamically loaded `gdi32.dll!D3DKMTQueryStatistics`.
    ///
    /// Gracefully falls back to an empty map (no panic) on HAGS, software-only, or restricted hosts.
    pub fn sample_process_gpu(&mut self, pids: &[u32]) -> HashMap<u32, ProcessGpuStats> {
        let mut result = HashMap::new();
        if pids.is_empty() {
            return result;
        }
        let Some(luid) = self.adapter_luid else {
            return result;
        };
        let Some(query_fn) = *D3DKMT_QUERY_STATISTICS else {
            return result;
        };

        let now = Instant::now();
        if self.d3dkmt_meta.is_none() {
            if !self.d3dkmt_backoff.can_retry(now) {
                return result;
            }
            match query_d3dkmt_adapter_meta(query_fn, luid) {
                Some(meta) => {
                    self.d3dkmt_backoff.record_success();
                    self.d3dkmt_meta = Some(meta);
                }
                None => {
                    self.d3dkmt_backoff.record_failure(now);
                    return result;
                }
            }
        }
        let Some(ref meta) = self.d3dkmt_meta else {
            return result;
        };

        let elapsed_secs = self
            .last_proc_sample
            .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
            .unwrap_or(0.0);
        self.last_proc_sample = Some(now);

        let mut seen_pids = HashSet::with_capacity(pids.len());
        let mut next_running = HashMap::with_capacity(pids.len());

        for &pid in pids {
            if pid <= 4 || !seen_pids.insert(pid) {
                continue;
            }
            let Ok(h_proc) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
                continue;
            };

            let mut dedicated_bytes: u64 = 0;
            let mut shared_bytes: u64 = 0;
            let mut any_ok = false;

            for (seg_idx, &is_aperture) in meta.segment_is_aperture.iter().enumerate() {
                let mut qs =
                    D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT, luid, h_proc, seg_idx as u32);
                let status = unsafe { query_fn(&mut qs) };
                if status >= 0 {
                    any_ok = true;
                    // `D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT_INFORMATION::BytesCommitted` at offset 0.
                    let committed = qs.read_u64(0);
                    if is_aperture {
                        shared_bytes = shared_bytes.saturating_add(committed);
                    } else {
                        dedicated_bytes = dedicated_bytes.saturating_add(committed);
                    }
                }
            }

            let mut total_running_100ns: u64 = 0;
            for node_id in 0..meta.node_count {
                let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS_NODE, luid, h_proc, node_id);
                let status = unsafe { query_fn(&mut qs) };
                if status >= 0 {
                    any_ok = true;
                    // `D3DKMT_QUERYSTATISTICS_PROCESS_NODE_INFORMATION::RunningTime` (LARGE_INTEGER) at offset 0.
                    let running = qs.read_i64(0);
                    if running > 0 {
                        total_running_100ns = total_running_100ns.saturating_add(running as u64);
                    }
                }
            }

            unsafe {
                let _ = CloseHandle(h_proc);
            }

            if !any_ok {
                continue;
            }

            let gpu_util_pct = self
                .prev_proc_running_100ns
                .get(&pid)
                .map(|&prev| compute_gpu_util_pct(prev, total_running_100ns, elapsed_secs))
                .unwrap_or(0.0);

            next_running.insert(pid, total_running_100ns);
            result.insert(
                pid,
                ProcessGpuStats {
                    dedicated_bytes,
                    shared_bytes,
                    gpu_util_pct,
                },
            );
        }

        self.prev_proc_running_100ns = next_running;
        result
    }
}

fn query_d3dkmt_adapter_meta(query_fn: D3dkmtQueryStatisticsFn, luid: LUID) -> Option<D3dkmtAdapterMeta> {
    let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_ADAPTER, luid, HANDLE::default(), 0);
    let status = unsafe { query_fn(&mut qs) };
    if status < 0 {
        return None;
    }
    // `D3DKMT_QUERYSTATISTICS_ADAPTER_INFORMATION`: NbSegments at offset 0, NodeCount at offset 4.
    let nb_segments = qs.read_u32(0).min(MAX_D3DKMT_SEGMENTS);
    let node_count = qs.read_u32(4).min(MAX_D3DKMT_NODES);
    if nb_segments == 0 && node_count == 0 {
        return None;
    }

    let mut segment_is_aperture = Vec::with_capacity(nb_segments as usize);
    for seg_id in 0..nb_segments {
        let mut seg_qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_SEGMENT, luid, HANDLE::default(), seg_id);
        let seg_status = unsafe { query_fn(&mut seg_qs) };
        if seg_status >= 0 {
            // `D3DKMT_QUERYSTATISTICS_SEGMENT_INFORMATION::Aperture` (ULONG) at byte offset 40.
            let is_aperture = parse_d3dkmt_segment_is_aperture(seg_qs.result_bytes());
            segment_is_aperture.push(is_aperture);
        } else {
            segment_is_aperture.push(false);
        }
    }

    Some(D3dkmtAdapterMeta {
        segment_is_aperture,
        node_count,
    })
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

    #[test]
    fn d3dkmt_struct_layout_matches_wddm_x64_abi() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, query_type), 0);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, adapter_luid), 4);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, h_process), 16);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, query_result), 24);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, query_input), 800);
            assert_eq!(std::mem::size_of::<D3dkmtQueryStatistics>(), 808);
        }
    }

    #[test]
    fn process_gpu_graceful_fallback_without_adapter() {
        let mut gs = GpuSampler {
            adapter: None,
            adapter_luid: None,
            d3dkmt_meta: None,
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: HashMap::new(),
            last_proc_sample: None,
        };
        let stats = gs.sample_process_gpu(&[0, 4, std::process::id(), 999_999]);
        assert!(stats.is_empty());
    }

    #[test]
    fn process_gpu_handles_empty_and_protected_pids_cleanly() {
        let mut gs = GpuSampler::new();
        assert!(gs.sample_process_gpu(&[]).is_empty());
        assert!(gs.sample_process_gpu(&[0, 4]).is_empty());
    }

    #[test]
    fn gpu_util_pct_math_handles_normal_and_edge_cases() {
        // 500ms of GPU running time over 1.0s elapsed = 50%
        let pct = compute_gpu_util_pct(1_000_000, 6_000_000, 1.0);
        assert!((pct - 50.0).abs() < 0.01);
        // Clamp to 100% if multi-engine sum exceeds 100%
        assert_eq!(compute_gpu_util_pct(0, 25_000_000, 1.0), 100.0);
        // Zero/invalid elapsed or decreasing counter -> 0.0
        assert_eq!(compute_gpu_util_pct(5_000, 5_000, 1.0), 0.0);
        assert_eq!(compute_gpu_util_pct(5_000, 1_000, 1.0), 0.0);
        assert_eq!(compute_gpu_util_pct(0, 5_000_000, 0.0), 0.0);
        assert_eq!(compute_gpu_util_pct(0, 5_000_000, f64::NAN), 0.0);
    }

    #[test]
    fn d3dkmt_segment_aperture_reads_offset_40_not_48() {
        let mut buf = [0u8; 64];
        // Non-zero eviction counter at offset 48 must NOT classify dedicated VRAM as aperture.
        buf[48..52].copy_from_slice(&1u32.to_ne_bytes());
        assert!(!parse_d3dkmt_segment_is_aperture(&buf));

        // Setting Aperture flag at offset 40 classifies segment as shared aperture memory.
        buf[40..44].copy_from_slice(&1u32.to_ne_bytes());
        assert!(parse_d3dkmt_segment_is_aperture(&buf));

        // Short buffer returns false safely without panicking.
        assert!(!parse_d3dkmt_segment_is_aperture(&buf[..43]));
    }

    #[test]
    fn d3dkmt_retry_backoff_is_bounded_and_resets_on_success() {
        let t0 = Instant::now();
        let mut backoff = D3dkmtRetryBackoff::default();
        assert!(backoff.can_retry(t0));

        // First failure schedules retry after 2s.
        backoff.record_failure(t0);
        assert!(!backoff.can_retry(t0 + Duration::from_secs(1)));
        assert!(backoff.can_retry(t0 + Duration::from_secs(2)));

        // Exponential growth is bounded at 60s.
        assert_eq!(D3dkmtRetryBackoff::backoff_duration(1), Duration::from_secs(2));
        assert_eq!(D3dkmtRetryBackoff::backoff_duration(2), Duration::from_secs(4));
        assert_eq!(D3dkmtRetryBackoff::backoff_duration(5), Duration::from_secs(32));
        assert_eq!(D3dkmtRetryBackoff::backoff_duration(6), Duration::from_secs(60));
        assert_eq!(D3dkmtRetryBackoff::backoff_duration(100), Duration::from_secs(60));

        // Success clears backoff so immediate queries resume.
        backoff.record_success();
        assert!(backoff.can_retry(t0));
    }
}
