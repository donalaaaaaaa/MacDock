//! DXGI adapter identity and capacity, PDH adapter-wide dedicated and shared memory usage,
//! plus per-process GPU VRAM/utilization telemetry via dynamically loaded `gdi32.dll!D3DKMTQueryStatistics`.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, HSTRING, PCSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, ERROR_SUCCESS, HANDLE, LUID};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetRawCounterValue, PdhOpenQueryW,
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_RAW_COUNTER,
};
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
        self.next_retry_at.is_none_or(|next| now >= next)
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
    let Some(fp) = GetProcAddress(gdi32, PCSTR(c"D3DKMTQueryStatistics".as_ptr().cast::<u8>())) else {
        let _ = FreeLibrary(gdi32);
        return None;
    };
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
        let Some(end) = byte_offset.checked_add(4) else {
            return 0;
        };
        if end > bytes.len() {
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
        let Some(end) = byte_offset.checked_add(8) else {
            return 0;
        };
        if end > bytes.len() {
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

// Address the same physical node (0) as DXGI, independently of adapter enumeration order.
fn adapter_memory_path(luid: LUID, counter: &str) -> String {
    format!(
        r"\GPU Adapter Memory(luid_0x{:08X}_0x{:08X}_phys_0)\{counter}",
        luid.HighPart as u32, luid.LowPart
    )
}

fn adapter_memory_bytes(dedicated: PDH_RAW_COUNTER, shared: PDH_RAW_COUNTER) -> Option<(u64, u64)> {
    // PDH can succeed with a missing instance. Both gauges must contain valid byte counts.
    let bytes = |raw: PDH_RAW_COUNTER| match raw.CStatus {
        PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA => u64::try_from(raw.FirstValue).ok(),
        _ => None,
    };
    Some((bytes(dedicated)?, bytes(shared)?))
}

struct AdapterMemoryQuery {
    query: isize,
    dedicated: isize,
    shared: isize,
}

impl AdapterMemoryQuery {
    fn open(luid: LUID) -> Option<Self> {
        let mut query = 0;
        if unsafe { PdhOpenQueryW(None, 0, &mut query) } != ERROR_SUCCESS.0 || query == 0 {
            return None;
        }
        let mut counters = Self {
            query,
            dedicated: 0,
            shared: 0,
        };
        let dedicated = HSTRING::from(adapter_memory_path(luid, "Dedicated Usage"));
        let shared = HSTRING::from(adapter_memory_path(luid, "Shared Usage"));
        unsafe {
            if PdhAddEnglishCounterW(query, &dedicated, 0, &mut counters.dedicated) != ERROR_SUCCESS.0
                || PdhAddEnglishCounterW(query, &shared, 0, &mut counters.shared) != ERROR_SUCCESS.0
            {
                return None;
            }
        }
        Some(counters)
    }

    fn sample(&self) -> Option<(u64, u64)> {
        let mut dedicated = PDH_RAW_COUNTER::default();
        let mut shared = PDH_RAW_COUNTER::default();
        unsafe {
            if PdhCollectQueryData(self.query) != ERROR_SUCCESS.0
                || PdhGetRawCounterValue(self.dedicated, None, &mut dedicated) != ERROR_SUCCESS.0
                || PdhGetRawCounterValue(self.shared, None, &mut shared) != ERROR_SUCCESS.0
            {
                return None;
            }
        }
        adapter_memory_bytes(dedicated, shared)
    }
}

impl Drop for AdapterMemoryQuery {
    fn drop(&mut self) {
        // Closing the query also releases any counters added before a partial setup failure.
        if self.query != 0 {
            unsafe { PdhCloseQuery(self.query) };
            self.query = 0;
        }
    }
}

#[derive(Default)]
struct PdhMemoryState {
    query: Option<AdapterMemoryQuery>,
    backoff: D3dkmtRetryBackoff,
}

#[derive(Clone, Debug, Default)]
pub struct GpuTelemetry {
    pub adapter_name: String,
    /// Both adapter-wide usage counters are valid, including legitimate zero readings.
    pub memory_usage_available: bool,
    pub dedicated_used_bytes: u64,
    /// DXGI budget for the calling process only.
    pub dedicated_budget_bytes: u64,
    pub dedicated_total_bytes: u64,
    pub shared_used_bytes: u64,
    pub shared_total_bytes: u64,
    /// Valid when memory_usage_available is true and dedicated_total_bytes is nonzero.
    pub vram_pct: f32,
}

impl GpuTelemetry {
    fn set_memory_usage(&mut self, usage: Option<(u64, u64)>) {
        self.memory_usage_available = usage.is_some();
        (self.dedicated_used_bytes, self.shared_used_bytes) = usage.unwrap_or_default();
        self.vram_pct = if self.dedicated_total_bytes > 0 {
            (self.dedicated_used_bytes as f64 * 100.0 / self.dedicated_total_bytes as f64).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };
    }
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
    memory_query: Mutex<PdhMemoryState>,
    d3dkmt_meta: Option<D3dkmtAdapterMeta>,
    d3dkmt_backoff: D3dkmtRetryBackoff,
    prev_proc_running_100ns: HashMap<u32, u64>,
    last_proc_sample: Option<Instant>,
    consecutive_proc_failures: u32,
}

impl Default for GpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum consecutive total per-process D3DKMT failures before invalidating cached adapter metadata
/// (e.g. after a GPU TDR / driver reset).
const MAX_CONSECUTIVE_PROC_FAILURES: u32 = 3;

/// Compute per-process GPU utilization percentage from consecutive 100ns running-time counters.
///
/// Guards against zero/negative/non-finite elapsed intervals, counter resets (`curr <= prev`),
/// and impossible driver/adapter-reset spikes exceeding `MAX_D3DKMT_NODES * 2` engines at 100%.
pub(crate) fn compute_gpu_util_pct(prev_running_100ns: u64, curr_running_100ns: u64, elapsed_secs: f64) -> f32 {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 || curr_running_100ns <= prev_running_100ns {
        return 0.0;
    }
    let delta_100ns = curr_running_100ns - prev_running_100ns;
    let elapsed_100ns = elapsed_secs * 10_000_000.0;
    if !elapsed_100ns.is_finite() || elapsed_100ns <= 0.0 {
        return 0.0;
    }
    // Suppress impossible counter jumps (e.g. corrupt counter / adapter TDR reset artifact).
    let max_plausible_100ns = elapsed_100ns * (MAX_D3DKMT_NODES as f64 * 2.0);
    if !max_plausible_100ns.is_finite() || (delta_100ns as f64) > max_plausible_100ns {
        return 0.0;
    }
    let pct = (delta_100ns as f64 / elapsed_100ns) * 100.0;
    if pct.is_finite() {
        pct.clamp(0.0, 100.0) as f32
    } else {
        0.0
    }
}

/// Update `prev_running` baselines and prune exited/stale PIDs on every tick, even when all
/// per-process D3DKMT queries fail transiently. Returns `true` if `last_proc_sample` should advance.
pub(crate) fn update_proc_running_baselines(
    prev_running: &mut HashMap<u32, u64>,
    live_pids: &HashSet<u32>,
    sampled_running: HashMap<u32, u64>,
    attempted_any: bool,
) -> bool {
    let advanced = if !attempted_any || !sampled_running.is_empty() {
        *prev_running = sampled_running;
        true
    } else {
        // Even on transient query failure, drop PIDs that no longer exist in the live process list.
        prev_running.retain(|pid, _| live_pids.contains(pid));
        false
    };
    let cap_limit = prev_running.len().saturating_mul(4).max(64);
    if prev_running.capacity() > cap_limit {
        prev_running.shrink_to(prev_running.len().max(16));
    }
    advanced
}

impl GpuSampler {
    pub fn new() -> Self {
        let mut adapter_luid: Option<LUID> = None;
        let adapter = unsafe {
            CreateDXGIFactory1::<IDXGIFactory1>().ok().and_then(|fac| {
                let mut best: Option<(IDXGIAdapter3, String, u64, u64, LUID)> = None;
                let mut idx = 0u32;
                while idx < 64 {
                    let Ok(ad) = fac.EnumAdapters1(idx) else { break };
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
            memory_query: Mutex::new(PdhMemoryState::default()),
            d3dkmt_meta: None,
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: HashMap::new(),
            last_proc_sample: None,
            consecutive_proc_failures: 0,
        }
    }

    /// Lock `memory_query`, recovering cleanly if a prior panic poisoned the mutex by
    /// dropping any potentially inconsistent PDH query handle and clearing poison.
    fn lock_memory_query(&self) -> std::sync::MutexGuard<'_, PdhMemoryState> {
        match self.memory_query.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.query = None;
                guard.backoff.record_success();
                self.memory_query.clear_poison();
                guard
            }
        }
    }

    /// Release PDH query handles, cached WDDM metadata, and per-process GPU state while parked in standby.
    pub fn release_standby_resources(&mut self) {
        {
            let mut state = self.lock_memory_query();
            state.query = None;
            state.backoff.record_success();
        }
        self.d3dkmt_meta = None;
        self.d3dkmt_backoff.record_success();
        self.prev_proc_running_100ns.clear();
        self.prev_proc_running_100ns.shrink_to_fit();
        self.last_proc_sample = None;
        self.consecutive_proc_failures = 0;
    }

    fn sample_adapter_memory(&self) -> Option<(u64, u64)> {
        let luid = self.adapter_luid?;
        let now = Instant::now();
        // Reuse one query across ticks and keep the two reads in the same collection.
        let mut state = self.lock_memory_query();
        if state.query.is_none() {
            if !state.backoff.can_retry(now) {
                return None;
            }
            match AdapterMemoryQuery::open(luid) {
                Some(q) => {
                    state.backoff.record_success();
                    state.query = Some(q);
                }
                None => {
                    state.backoff.record_failure(now);
                    return None;
                }
            }
        }
        match state.query.as_ref()?.sample() {
            Some(reading) => {
                state.backoff.record_success();
                Some(reading)
            }
            None => {
                // Drop stale/invalidated PDH handle (e.g. after GPU TDR/driver reset) and back off before reopen.
                state.query = None;
                state.backoff.record_failure(now);
                None
            }
        }
    }

    pub fn sample(&self) -> GpuTelemetry {
        let Some((ref ad3, ref name, ded_total, shr_total)) = self.adapter else {
            return GpuTelemetry {
                adapter_name: "未检测到硬件 GPU".to_string(),
                ..Default::default()
            };
        };
        let mut info = GpuTelemetry {
            adapter_name: name.clone(),
            dedicated_total_bytes: ded_total,
            shared_total_bytes: shr_total,
            ..Default::default()
        };
        let mut local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe { ad3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut local) }.is_ok() {
            info.dedicated_budget_bytes = local.Budget;
        }
        info.set_memory_usage(self.sample_adapter_memory());
        info
    }

    /// Sample per-process GPU VRAM usage (dedicated/shared bytes) and utilization percentage
    /// via dynamically loaded `gdi32.dll!D3DKMTQueryStatistics`.
    ///
    /// Gracefully falls back to an empty map (no panic) on HAGS, software-only, or restricted hosts.
    pub fn sample_process_gpu(&mut self, pids: &[u32]) -> HashMap<u32, ProcessGpuStats> {
        let mut result = HashMap::new();
        if pids.is_empty() {
            self.prev_proc_running_100ns.clear();
            self.last_proc_sample = None;
            self.consecutive_proc_failures = 0;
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

        let mut seen_pids = HashSet::with_capacity(pids.len());
        let mut next_running = HashMap::with_capacity(pids.len());
        let mut attempted_any = false;

        for &pid in pids {
            if pid <= 4 || !seen_pids.insert(pid) {
                continue;
            }
            attempted_any = true;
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

        if update_proc_running_baselines(&mut self.prev_proc_running_100ns, &seen_pids, next_running, attempted_any) {
            self.last_proc_sample = Some(now);
            self.consecutive_proc_failures = 0;
        } else {
            self.consecutive_proc_failures = self.consecutive_proc_failures.saturating_add(1);
            if self.consecutive_proc_failures >= MAX_CONSECUTIVE_PROC_FAILURES {
                // Adapter likely underwent TDR/reset: drop cached WDDM metadata and baselines cleanly.
                self.d3dkmt_meta = None;
                self.d3dkmt_backoff.record_failure(now);
                self.prev_proc_running_100ns.clear();
                self.prev_proc_running_100ns.shrink_to_fit();
                self.last_proc_sample = None;
                self.consecutive_proc_failures = 0;
            }
        }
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
    fn adapter_memory_paths_select_the_full_dxgi_luid() {
        let mut luid = LUID {
            HighPart: 0,
            LowPart: 0x12c03,
        };
        assert_eq!(
            adapter_memory_path(luid, "Dedicated Usage"),
            r"\GPU Adapter Memory(luid_0x00000000_0x00012C03_phys_0)\Dedicated Usage"
        );
        luid.HighPart = -2;
        assert_eq!(
            adapter_memory_path(luid, "Shared Usage"),
            r"\GPU Adapter Memory(luid_0xFFFFFFFE_0x00012C03_phys_0)\Shared Usage"
        );
    }

    #[test]
    fn adapter_memory_requires_two_valid_nonnegative_gauges() {
        use windows::Win32::System::Performance::PDH_CSTATUS_NO_INSTANCE;

        let dedicated = PDH_RAW_COUNTER {
            CStatus: PDH_CSTATUS_NEW_DATA,
            FirstValue: 5 << 30,
            ..Default::default()
        };
        let mut shared = PDH_RAW_COUNTER {
            CStatus: PDH_CSTATUS_VALID_DATA,
            ..Default::default()
        };
        assert_eq!(adapter_memory_bytes(dedicated, shared), Some((5 << 30, 0)));
        shared.FirstValue = -1;
        assert_eq!(adapter_memory_bytes(dedicated, shared), None);
        shared.FirstValue = 42;
        shared.CStatus = PDH_CSTATUS_NO_INSTANCE;
        assert_eq!(adapter_memory_bytes(dedicated, shared), None);
        assert_eq!(adapter_memory_bytes(shared, dedicated), None);
    }

    #[test]
    fn adapter_memory_pct_uses_capacity_and_distinguishes_zero_from_unavailable() {
        let mut info = GpuTelemetry {
            dedicated_total_bytes: 8000,
            dedicated_budget_bytes: 4000,
            ..Default::default()
        };
        info.set_memory_usage(Some((1500, 80)));
        assert!(info.memory_usage_available);
        assert_eq!(info.vram_pct, 18.75);
        assert_eq!(info.shared_used_bytes, 80);
        info.set_memory_usage(None);
        assert!(!info.memory_usage_available);
        assert_eq!((info.dedicated_used_bytes, info.shared_used_bytes, info.vram_pct), (0, 0, 0.0));
        info.set_memory_usage(Some((0, 0)));
        assert!(info.memory_usage_available);
        info.set_memory_usage(Some((9000, 0)));
        assert_eq!(info.vram_pct, 100.0);
        info.dedicated_total_bytes = 0;
        info.set_memory_usage(Some((1500, 80)));
        assert_eq!(info.vram_pct, 0.0);
        assert_eq!(info.dedicated_used_bytes, 1500);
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
            memory_query: Mutex::new(PdhMemoryState::default()),
            d3dkmt_meta: None,
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: HashMap::new(),
            last_proc_sample: None,
            consecutive_proc_failures: 0,
        };
        assert!(!gs.sample().memory_usage_available);
        let stats = gs.sample_process_gpu(&[0, 4, std::process::id(), 999_999]);
        assert!(stats.is_empty());
        gs.release_standby_resources();
        assert!(gs.last_proc_sample.is_none());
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

    #[test]
    fn gpu_sampler_standby_release_clears_metadata_and_process_baselines() {
        let now = Instant::now();
        let mut gs = GpuSampler {
            adapter: None,
            adapter_luid: None,
            memory_query: Mutex::new(PdhMemoryState::default()),
            d3dkmt_meta: Some(D3dkmtAdapterMeta {
                segment_is_aperture: vec![false, true],
                node_count: 4,
            }),
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: HashMap::from([(1234, 5_000_000)]),
            last_proc_sample: Some(now),
            consecutive_proc_failures: 0,
        };
        gs.d3dkmt_backoff.record_failure(now);
        assert!(!gs.d3dkmt_backoff.can_retry(now));

        gs.release_standby_resources();
        assert!(gs.d3dkmt_meta.is_none());
        assert!(gs.d3dkmt_backoff.can_retry(now));
        assert!(gs.prev_proc_running_100ns.is_empty());
        assert!(gs.last_proc_sample.is_none());
    }

    #[test]
    fn gpu_util_pct_suppresses_adapter_reset_spikes_and_non_finite_inputs() {
        // Impossible counter jump (e.g. u64::MAX / driver reset artifact) -> suppressed to 0.0.
        assert_eq!(compute_gpu_util_pct(0, u64::MAX, 1.0), 0.0);
        assert_eq!(compute_gpu_util_pct(1_000, u64::MAX / 2, 1.0), 0.0);
        // Subnormal / negative / infinite elapsed -> 0.0 without NaN.
        assert_eq!(compute_gpu_util_pct(0, 5_000_000, -0.5), 0.0);
        assert_eq!(compute_gpu_util_pct(0, 5_000_000, f64::INFINITY), 0.0);
        assert_eq!(compute_gpu_util_pct(0, 5_000_000, f64::NEG_INFINITY), 0.0);
        assert_eq!(compute_gpu_util_pct(0, 5_000_000, 1e-310), 0.0);
        // Counter reset after TDR (curr < prev) -> 0.0.
        assert_eq!(compute_gpu_util_pct(900_000_000, 50_000, 1.0), 0.0);
    }

    #[test]
    fn stale_pids_are_pruned_across_normal_empty_and_failed_gpu_ticks() {
        let mut prev = HashMap::from([(100, 1_000), (200, 2_000), (300, 3_000)]);

        // Transient failure (attempted_any=true, sampled empty): still prunes exited PID 300!
        let live = HashSet::from([100, 200]);
        assert!(!update_proc_running_baselines(&mut prev, &live, HashMap::new(), true));
        assert_eq!(prev.len(), 2);
        assert!(!prev.contains_key(&300));
        assert!(prev.contains_key(&100));
        assert!(prev.contains_key(&200));

        // Normal tick with PID 200 exited and PID 400 added -> prunes 200, keeps 100 and 400.
        let live2 = HashSet::from([100, 400]);
        let sampled = HashMap::from([(100, 5_000), (400, 1_000)]);
        assert!(update_proc_running_baselines(&mut prev, &live2, sampled, true));
        assert_eq!(prev.len(), 2);
        assert!(!prev.contains_key(&200));
        assert_eq!(prev.get(&100), Some(&5_000));
        assert_eq!(prev.get(&400), Some(&1_000));

        // Empty pids list on GpuSampler clears baselines immediately.
        let mut gs = GpuSampler {
            adapter: None,
            adapter_luid: None,
            memory_query: Mutex::new(PdhMemoryState::default()),
            d3dkmt_meta: None,
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: prev,
            last_proc_sample: Some(Instant::now()),
            consecutive_proc_failures: 2,
        };
        assert!(gs.sample_process_gpu(&[]).is_empty());
        assert!(gs.prev_proc_running_100ns.is_empty());
        assert!(gs.last_proc_sample.is_none());
        assert_eq!(gs.consecutive_proc_failures, 0);
    }

    #[test]
    fn gpu_sampler_recovers_cleanly_from_poisoned_pdh_mutex() {
        let mut gs = GpuSampler {
            adapter: None,
            adapter_luid: None,
            memory_query: Mutex::new(PdhMemoryState::default()),
            d3dkmt_meta: None,
            d3dkmt_backoff: D3dkmtRetryBackoff::default(),
            prev_proc_running_100ns: HashMap::new(),
            last_proc_sample: None,
            consecutive_proc_failures: 0,
        };
        let now = Instant::now();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = gs.memory_query.lock().unwrap();
            guard.backoff.record_failure(now);
            panic!("simulated PDH panic");
        }));
        assert!(gs.memory_query.is_poisoned());

        // Recovery via lock_memory_query clears poison, drops stale handle, and resets backoff.
        {
            let recovered = gs.lock_memory_query();
            assert!(recovered.query.is_none());
            assert!(recovered.backoff.can_retry(now));
        }
        assert!(!gs.memory_query.is_poisoned());

        // Subsequent standby release also works cleanly without panic.
        gs.release_standby_resources();
        assert!(!gs.memory_query.is_poisoned());
    }
}
