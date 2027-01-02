#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! MacTaskMgr — Standalone on-demand Crystal Liquid Glass Windows 11 Task Manager.
//! Zero resident overhead when closed; shares `macdock-glass`, `macdock-ipc`, and `macdock-telemetry`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use macdock_glass::display::Display;
use macdock_glass::draw::hash_key;
use macdock_glass::gpu::{GlassSurface, PlateParams, SharedBackdrop};
use macdock_glass::text::DirectWriteCache;
use macdock_glass::virtual_list::VirtualViewport;
use macdock_glass::wallpaper;
use macdock_ipc::pipe::{pipe_path, try_send, IpcCommand, PipeServer};
use macdock_telemetry::control::{
    copy_text_to_clipboard, extract_exe_icon_bgra, is_elevated, is_protected_pid, kill_process_tree_verified,
    launch_stock_taskmgr, open_process_location, query_process_path, query_process_priority, relaunch_elevated,
    resume_process_verified, set_efficiency_mode_verified, set_process_priority_verified, suspend_process_verified,
    terminate_process_verified, trim_group_memory_verified, trim_process_memory_verified, trim_system_memory,
    ActionResult, ProcessPriority,
};
use macdock_telemetry::gpu::{GpuSampler, GpuTelemetry};
use macdock_telemetry::network::{NetworkSampler, NetworkTelemetry};
use macdock_telemetry::process::{
    group_processes, visible_window_pids, ProcessCategory, ProcessEntry, ProcessGroup, SystemSampler, SystemSummary,
};
use macdock_telemetry::rammap::{
    oneshot_exit_code, query_memory_lists, run_rammap_action, run_rammap_elevated_oneshot, write_oneshot_report_safe,
    MemoryListSnapshot, RamMapAction, RamMapOutcome, RamMapReport,
};
use macdock_telemetry::services::{
    is_critical_service, list_services, start_service, stop_service, ServiceEntry, ServiceState,
};
use macdock_telemetry::startup::{
    list_startup_items, set_startup_enabled_detailed, StartupItem, StartupScope, StartupToggleError,
};
use macdock_telemetry::HistoryRing;
use tiny_skia::{IntSize, Pixmap};

use windows::core::{w, Owned, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, FILETIME, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, STILL_ACTIVE, S_FALSE, S_OK, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, SetDefaultDllDirectories, SetDllDirectoryW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW, GetWindowRect,
    IsIconic, IsZoomed, KillTimer, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW,
    SetForegroundWindow, SetTimer, ShowWindow, TranslateMessage, CS_DBLCLKS, HMENU, HTBOTTOM, HTBOTTOMLEFT,
    HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, ICON_BIG, ICON_SMALL,
    IDC_ARROW, MSG, NCCALCSIZE_PARAMS, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, SIZE_MAXIMIZED, SIZE_RESTORED,
    SM_CXFRAME, SM_CXPADDEDBORDER, SM_CYFRAME, SW_HIDE, SW_RESTORE, SW_SHOW, WM_APP, WM_CANCELMODE,
    WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_KEYDOWN,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_NCCALCSIZE,
    WM_NCHITTEST, WM_RBUTTONUP, WM_SETICON, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOMMAND, WM_TIMER, WNDCLASSW,
    WS_CLIPCHILDREN, WS_EX_NOREDIRECTIONBITMAP, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

const TIMER_TELEMETRY: usize = 1;
const WM_IPC_ACTIVATE: u32 = WM_APP + 1;
const WM_IPC_THEME_SYNC: u32 = WM_APP + 2;
const WM_BACKDROP_READY: u32 = WM_APP + 3;
const WM_IPC_SHUTDOWN_IF_HIDDEN: u32 = WM_APP + 4;
const WM_RAMMAP_DONE: u32 = WM_APP + 5;
const WM_SERVICE_DONE: u32 = WM_APP + 6;
const WM_MOUSELEAVE: u32 = 0x02A3;
const DETAIL_META_TTL: Duration = Duration::from_secs(3);
const MAX_DETAIL_META_ENTRIES: usize = 1024;

/// Safe priority levels offered in the context menu (Realtime intentionally excluded to prevent freezes).
const SAFE_MENU_PRIORITIES: [ProcessPriority; 5] = [
    ProcessPriority::High,
    ProcessPriority::AboveNormal,
    ProcessPriority::Normal,
    ProcessPriority::BelowNormal,
    ProcessPriority::Idle,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Processes,
    Performance,
    Startup,
    Services,
    Details,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortCol {
    Name,
    Pid,
    Priority,
    Cpu,
    Memory,
    Io,
    Threads,
    Path,
}

#[derive(Clone, Copy, Default)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF {
    fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitId {
    Tab(Tab),
    WinMin,
    WinMax,
    WinClose,
    Sort(SortCol),
    Kpi(usize),
    SearchBox,
    ClearSearch,
    ActCleanRam,
    ActRamMapMenu,
    ActElevate,
    ActStockTaskMgr,
    CtxAction(CtxCmd),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtxCmd {
    ToggleExpand,
    TrimSel,
    EcoMode,
    SetPriority(ProcessPriority),
    SuspendProcess,
    ResumeProcess,
    CopyProcessPath,
    OpenLocation,
    KillTask,
    KillTree,
    ToggleStartup,
    StartService,
    StopService,
    RamMap(RamMapAction),
}

#[derive(Clone, Debug)]
struct CtxMenuItem {
    cmd: CtxCmd,
    icon: &'static str,
    label: String,
    danger: bool,
    separator_before: bool,
}

#[derive(Clone, Debug)]
struct ProcessDetailMeta {
    name: String,
    create_time: i64,
    priority: Option<ProcessPriority>,
    exe_path: Option<String>,
    refreshed_at: Instant,
}

#[derive(Clone, Copy)]
enum HistKind {
    Cpu,
    Ram,
    Gpu,
    Io,
    None,
}

type CachedIcon = (u64, Arc<Pixmap>);
type IconCache = HashMap<(String, u32), Option<CachedIcon>>;
type PendingRamMapSlot = Arc<Mutex<Option<(u64, Result<RamMapReport, String>)>>>;

struct ServiceActionOutcome {
    service_name: String,
    action_label: &'static str,
    ok: bool,
    refreshed_services: Option<Vec<ServiceEntry>>,
}

type PendingServiceSlot = Arc<Mutex<Option<(u64, ServiceActionOutcome)>>>;

/// Determine whether a `CoInitializeEx` result incremented the thread's COM init count and
/// therefore requires a matching `CoUninitialize()` call (`S_OK` or `S_FALSE` only; never
/// `RPC_E_CHANGED_MODE` or other failure HRESULTs).
fn com_init_requires_uninit(hr: HRESULT) -> bool {
    hr == S_OK || hr == S_FALSE
}

/// RAII COM STA apartment guard that only calls `CoUninitialize()` when `CoInitializeEx`
/// succeeded with `S_OK` or `S_FALSE`.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            should_uninit: com_init_requires_uninit(hr),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Lock down process-wide DLL search order to `%SystemRoot%\System32` and remove CWD from the
/// legacy DLL search path so attacker-planted DLLs in CWD or Temp cannot hijack `MacTaskMgr.exe`
/// (especially when running elevated or in `--rammap-oneshot` mode).
fn harden_dll_search_order() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = SetDllDirectoryW(w!(""));
    }
}

/// RAII guard declared *after* `ComGuard` in `main()` and `run_smoke_test()` to guarantee `APP`
/// (holding D3D11 / DirectWrite / DXGI / Shell COM objects) and the process-wide `SHARED_GPU`
/// core are always dropped strictly BEFORE `CoUninitialize()` runs on normal exit, early return,
/// or panic unwind.
struct AppSlotGuard;

impl Drop for AppSlotGuard {
    fn drop(&mut self) {
        APP.with(|c| {
            if let Ok(mut slot) = c.try_borrow_mut() {
                *slot = None;
            }
        });
        macdock_glass::gpu::release_shared_gpu();
    }
}

/// RAII guard that resets an in-flight `AtomicBool` to `false` on normal exit, early return,
/// thread spawn failure, or panic unwind.
struct ResetFlagGuard(Arc<AtomicBool>);

impl Drop for ResetFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// RAII guard ensuring a short-lived worker handle is joined even on early `?` error returns.
struct JoinOnDrop<T>(Option<std::thread::JoinHandle<T>>);

impl<T> Drop for JoinOnDrop<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

/// Lock a `Mutex`, recovering cleanly if a prior worker panic poisoned it.
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            mutex.clear_poison();
            poisoned.into_inner()
        }
    }
}

struct ContextMenuState {
    x: f32,
    y: f32,
    items: Vec<CtxMenuItem>,
    // Only the global RAMMap menu has no row target.
    target: Option<Rc<Selection>>,
}

impl ContextMenuState {
    fn matches_selection(&self, selected: Option<&Rc<Selection>>) -> bool {
        match &self.target {
            Some(target) => selected.is_some_and(|s| Rc::ptr_eq(s, target)),
            None => true,
        }
    }
}

#[derive(Clone, Debug)]
enum ProcRow {
    Section { category: ProcessCategory, group_count: usize },
    Group { group_idx: usize },
    Child { proc_idx: usize },
}

enum ProcessPin {
    /// Verified `PROCESS_QUERY_LIMITED_INFORMATION` handle pinned to the snapshot creation time.
    Pinned(Owned<HANDLE>),
    /// `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` failed with access denied (e.g. PPL/restricted target).
    UnpinnedAccessDenied,
    /// Process does not exist or its creation time mismatched the snapshot (PID reused).
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemberGate {
    Live,
    UnpinnedAccessDenied,
    ExitedOrReused,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ActionableTargets {
    targets: Vec<(u32, Option<u64>)>,
    unpinned_denied: usize,
    stale: usize,
}

struct SelectedProcess {
    pid: u32,
    name: String,
    create_time: i64,
    parent_pid: u32,
    session_id: u32,
    pin: ProcessPin,
}

fn filetime_ticks(time: FILETIME) -> u64 {
    ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64
}

/// Classify an `OpenProcess` failure `HRESULT` captured by `windows::core::Error` so
/// intervening cleanup can never clobber `GetLastError()`.
fn classify_pin_open_error(hr: HRESULT) -> ProcessPin {
    if hr == ERROR_INVALID_PARAMETER.to_hresult() {
        ProcessPin::Invalid
    } else {
        ProcessPin::UnpinnedAccessDenied
    }
}

/// Pin a selected process using `PROCESS_QUERY_LIMITED_INFORMATION` only (avoiding `PROCESS_SYNCHRONIZE`,
/// which fails on elevated targets) and verify against the exact snapshot creation time rather than a
/// pre-sample wall-clock timestamp.
fn pin_process(pid: u32, expected_create_time: Option<u64>) -> ProcessPin {
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => Owned::new(h),
            Err(err) => return classify_pin_open_error(err.code()),
        };
        if let Some(expected) = expected_create_time {
            let mut created = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            if GetProcessTimes(*handle, &mut created, &mut exit, &mut kernel, &mut user).is_err()
                || filetime_ticks(created) != expected
            {
                return ProcessPin::Invalid;
            }
        }
        ProcessPin::Pinned(handle)
    }
}

impl SelectedProcess {
    fn new(p: &ProcessEntry, pin: ProcessPin) -> Self {
        Self {
            pid: p.pid,
            name: p.name.clone(),
            create_time: p.create_time,
            parent_pid: p.parent_pid,
            session_id: p.session_id,
            pin,
        }
    }

    fn matches(&self, p: &ProcessEntry) -> bool {
        self.pid == p.pid
            && self.name == p.name
            && self.create_time == p.create_time
            && self.parent_pid == p.parent_pid
            && self.session_id == p.session_id
    }

    fn expected_create_time(&self) -> Option<u64> {
        (self.create_time > 0).then_some(self.create_time as u64)
    }

    fn gate(&self) -> MemberGate {
        match &self.pin {
            ProcessPin::Pinned(h) => {
                let mut exit_code = 0u32;
                let still_active = unsafe { GetExitCodeProcess(**h, &mut exit_code).is_ok() }
                    && exit_code == STILL_ACTIVE.0 as u32;
                if still_active {
                    MemberGate::Live
                } else {
                    MemberGate::ExitedOrReused
                }
            }
            ProcessPin::UnpinnedAccessDenied => MemberGate::UnpinnedAccessDenied,
            ProcessPin::Invalid => MemberGate::ExitedOrReused,
        }
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.gate() == MemberGate::Live
    }
}

enum Selection {
    Group { key: String, primary_pid: u32, members: Vec<SelectedProcess> },
    Pid(SelectedProcess),
    Startup(StartupItem),
    Service(ServiceEntry),
}

impl Selection {
    fn group(group: &ProcessGroup, process_at: impl Fn(usize) -> Option<SelectedProcess>) -> Option<Self> {
        let mut members = group.member_indices.iter().copied().map(process_at).collect::<Option<Vec<_>>>()?;
        if !members.iter().any(|p| p.pid == group.primary_pid) {
            return None;
        }
        members.sort_unstable_by_key(|p| p.pid);
        Some(Self::Group { key: group.key.clone(), primary_pid: group.primary_pid, members })
    }

    fn matches_group(&self, group: &ProcessGroup, processes: &[ProcessEntry]) -> bool {
        let Self::Group { key, primary_pid, members } = self else { return false };
        group.key == *key
            && group.primary_pid == *primary_pid
            && group.member_indices.len() == members.len()
            && group.member_indices.iter().all(|&i| {
                let Some(p) = processes.get(i) else { return false };
                members.binary_search_by_key(&p.pid, |m| m.pid).is_ok_and(|j| members[j].matches(p))
            })
    }

    fn members(&self) -> &[SelectedProcess] {
        match self {
            Self::Group { members, .. } => members,
            Self::Pid(p) => std::slice::from_ref(p),
            _ => &[],
        }
    }

    fn primary_pid(&self) -> Option<u32> {
        match self {
            Self::Group { primary_pid, .. } => Some(*primary_pid),
            Self::Pid(p) => Some(p.pid),
            _ => None,
        }
    }

    #[cfg(test)]
    fn checked_pids(&self, is_running: impl Fn(&SelectedProcess) -> bool) -> Option<Vec<u32>> {
        let members = self.members();
        if members.is_empty() || !members.iter().all(is_running) {
            return None;
        }
        Some(members.iter().map(|p| p.pid).collect())
    }

    /// Partition selected members into live actionable targets vs unpinned access-denied vs stale/exited,
    /// so healthy siblings in a mixed-privilege group are never blocked when one member cannot be pinned.
    fn actionable_targets(&self, gate_fn: impl Fn(&SelectedProcess) -> MemberGate) -> ActionableTargets {
        let mut out = ActionableTargets::default();
        for p in self.members() {
            match gate_fn(p) {
                MemberGate::Live => out.targets.push((p.pid, p.expected_create_time())),
                MemberGate::UnpinnedAccessDenied => out.unpinned_denied += 1,
                MemberGate::ExitedOrReused => out.stale += 1,
            }
        }
        out
    }

    fn primary_gate(&self, gate_fn: impl Fn(&SelectedProcess) -> MemberGate) -> MemberGate {
        let Some(primary) = self.primary_pid() else {
            return MemberGate::ExitedOrReused;
        };
        self.members()
            .iter()
            .find(|p| p.pid == primary)
            .map(gate_fn)
            .unwrap_or(MemberGate::ExitedOrReused)
    }

    fn primary_expected_create_time(&self) -> Option<u64> {
        let primary = self.primary_pid()?;
        self.members()
            .iter()
            .find(|p| p.pid == primary)
            .and_then(SelectedProcess::expected_create_time)
    }

    fn process_row(
        &self,
        tab: Tab,
        rows: &[ProcRow],
        details: &[usize],
        groups: &[ProcessGroup],
        processes: &[ProcessEntry],
    ) -> Option<usize> {
        match (tab, self) {
            (Tab::Details, Self::Pid(p)) => {
                details.iter().position(|&i| processes.get(i).is_some_and(|q| p.matches(q)))
            }
            (Tab::Processes, Self::Pid(p)) => rows.iter().position(|r| {
                matches!(r, ProcRow::Child { proc_idx } if processes.get(*proc_idx).is_some_and(|q| p.matches(q)))
            }),
            (Tab::Processes, Self::Group { .. }) => rows.iter().position(|r| {
                let ProcRow::Group { group_idx } = r else { return false };
                groups.get(*group_idx).is_some_and(|g| self.matches_group(g, processes))
            }),
            _ => None,
        }
    }
}

fn same_startup_item(a: &StartupItem, b: &StartupItem) -> bool {
    a.scope == b.scope && a.name == b.name && a.enabled == b.enabled && a.command == b.command
}

fn toggle_startup_item<R>(
    target: &StartupItem,
    current: &[StartupItem],
    set_enabled: impl FnOnce(&StartupItem, bool) -> R,
) -> Option<R> {
    let item = current.iter().find(|s| same_startup_item(s, target))?;
    Some(set_enabled(item, !target.enabled))
}

fn row_in_view(viewport: &VirtualViewport, row: usize) -> bool {
    let visible = VirtualViewport { overscan_rows: 0, ..*viewport }.visible_rows();
    (visible.first..visible.end).contains(&row)
}

/// Decode a Win32 `WM_CHAR` UTF-16 code unit, pairing high+low surrogates cleanly (e.g. emoji /
/// supplementary CJK) and ignoring unpaired surrogates without panicking.
fn decode_wm_char(pending_high_surrogate: &mut Option<u16>, code_unit: u16) -> Option<char> {
    if (0xD800..=0xDBFF).contains(&code_unit) {
        *pending_high_surrogate = Some(code_unit);
        return None;
    }
    if (0xDC00..=0xDFFF).contains(&code_unit) {
        let high = pending_high_surrogate.take()?;
        let combined = 0x1_0000 + (((high as u32 - 0xD800) << 10) | (code_unit as u32 - 0xDC00));
        return char::from_u32(combined);
    }
    *pending_high_surrogate = None;
    char::from_u32(code_unit as u32)
}

fn edit_search(search: &mut String, focused: &mut bool, ch: char) -> bool {
    match ch {
        '\u{1b}' => search.clear(),
        '\u{8}' => {
            search.pop();
        }
        _ if !ch.is_control() => {
            if search.chars().count() < 48 {
                search.push(ch);
            }
        }
        _ => return false,
    }
    *focused = ch != '\u{1b}';
    true
}

/// Prune vanished group keys from `expanded_groups` on refresh so long-running sessions never leak memory.
fn prune_expanded_groups(expanded_groups: &mut HashSet<String>, groups: &[ProcessGroup]) {
    if expanded_groups.is_empty() || groups.is_empty() {
        return;
    }
    let live_keys: HashSet<&str> = groups.iter().map(|g| g.key.as_str()).collect();
    expanded_groups.retain(|k| live_keys.contains(k.as_str()));
    let cap_limit = expanded_groups.len().saturating_mul(4).max(32);
    if expanded_groups.capacity() > cap_limit {
        expanded_groups.shrink_to_fit();
    }
}

/// Normalize a chart sample `value` against `max_v` into `[0.0, 1.0]`, sanitizing `NaN`, `±Inf`,
/// negative, and zero/subnormal inputs cleanly.
fn normalize_chart_value(value: f32, max_v: f32) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    if !max_v.is_finite() || max_v <= 1e-5 {
        return 0.0;
    }
    let ratio = value / max_v;
    if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Compute a finite Y coordinate inside `[gy + 1, gy + max(gh - 1, 1)]` for a chart value.
fn chart_point_y(gy: f32, gh: f32, value: f32, max_v: f32) -> f32 {
    let safe_gy = if gy.is_finite() { gy } else { 0.0 };
    let safe_gh = if gh.is_finite() { gh.max(0.0) } else { 0.0 };
    let top = safe_gy + 1.0;
    let span = (safe_gh - 2.0).max(0.0);
    top + span * (1.0 - normalize_chart_value(value, max_v))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PerfQuadLayout {
    pad: f32,
    gap: f32,
    cw: f32,
    ch: f32,
    axis_w: f32,
    chart_w: f32,
    chart_h: f32,
}

/// Compute clamped 2x2 Performance-tab quadrant & chart dimensions so tiny window resizes never
/// produce negative sizes or charts overflowing their quadrant bounds.
fn compute_perf_quad_layout(body: RectF, dpi: f32) -> Option<PerfQuadLayout> {
    let safe_dpi = if dpi.is_finite() && dpi > 0.0 { dpi } else { 1.0 };
    let body_w = if body.w.is_finite() { body.w.max(0.0) } else { 0.0 };
    let body_h = if body.h.is_finite() { body.h.max(0.0) } else { 0.0 };
    let pad = (10.0 * safe_dpi).round();
    let gap = (20.0 * safe_dpi).round();
    let cw = ((body_w - gap) * 0.5).floor().max(0.0);
    let ch = ((body_h - pad * 2.0 - gap) * 0.5).floor().max(0.0);
    if cw < 1.0 || ch < 1.0 {
        return None;
    }
    let axis_w = (32.0 * safe_dpi).round();
    let chart_w = (cw - axis_w - (4.0 * safe_dpi).round()).max(0.0);
    let chart_h = (ch - (54.0 * safe_dpi).round()).max(0.0);
    Some(PerfQuadLayout {
        pad,
        gap,
        cw,
        ch,
        axis_w,
        chart_w,
        chart_h,
    })
}

struct TaskMgrApp {
    hwnd: HWND,
    surface: GlassSurface,
    backdrop: Option<SharedBackdrop>,
    backdrop_monitor: isize,
    backdrop_gen: u64,
    dark_mode: bool,
    dpi: f32,
    width: u32,
    height: u32,
    smoke_only: bool,
    standby: bool,
    fast_first_tick_pending: bool,
    pending_backdrop: Arc<Mutex<Option<(u64, isize, wallpaper::WallpaperStrip)>>>,
    rammap_gen: u64,
    rammap_in_flight: Arc<AtomicBool>,
    pending_rammap: PendingRamMapSlot,
    service_gen: u64,
    service_in_flight: Arc<AtomicBool>,
    pending_service: PendingServiceSlot,

    text: DirectWriteCache,
    icon_cache: IconCache,
    elevated: bool,
    tab: Tab,
    sort_col: SortCol,
    sort_desc: bool,
    search: String,
    search_focused: bool,
    pending_high_surrogate: Option<u16>,

    sampler: SystemSampler,
    gpu_sampler: GpuSampler,
    net_sampler: NetworkSampler,
    summary: SystemSummary,
    gpu_info: GpuTelemetry,
    net_info: NetworkTelemetry,
    mem_lists: Option<MemoryListSnapshot>,
    processes: Vec<ProcessEntry>,
    groups: Vec<ProcessGroup>,
    rows: Vec<ProcRow>,
    expanded_groups: HashSet<String>,
    filtered_details: Vec<usize>,
    detail_meta_cache: HashMap<u32, ProcessDetailMeta>,

    startup_items: Vec<StartupItem>,
    filtered_startup: Vec<usize>,
    services: Vec<ServiceEntry>,
    filtered_services: Vec<usize>,

    cpu_hist: HistoryRing,
    ram_hist: HistoryRing,
    gpu_hist: HistoryRing,
    io_hist: HistoryRing,

    viewport: VirtualViewport,
    selection: Option<Rc<Selection>>,
    selected_path_cache: Option<(u32, Option<String>)>,
    hover_row: Option<usize>,
    hover_hit: Option<HitId>,
    tracking_mouse: bool,

    scrollbar_track: RectF,
    scrollbar_thumb: RectF,
    scrollbar_dragging: bool,
    scrollbar_drag_offset: f32,

    table_rect: RectF,
    chevron_rects: Vec<(String, RectF)>,
    hit_spots: Vec<(HitId, RectF)>,
    ctx_menu: Option<ContextMenuState>,
    status_msg: Option<(String, bool, Instant)>,
    ipc_alive: Arc<AtomicBool>,
    _ipc_server: Option<PipeServer>,
}

impl Drop for TaskMgrApp {
    fn drop(&mut self) {
        self.ipc_alive.store(false, Ordering::SeqCst);
        self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
        self.rammap_gen = self.rammap_gen.wrapping_add(1);
        self.service_gen = self.service_gen.wrapping_add(1);
        *lock_unpoisoned(&self.pending_backdrop) = None;
        *lock_unpoisoned(&self.pending_rammap) = None;
        *lock_unpoisoned(&self.pending_service) = None;
    }
}

thread_local! {
    static APP: RefCell<Option<TaskMgrApp>> = const { RefCell::new(None) };
}

fn str_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn cached_exe_icon(
    cache: &mut IconCache,
    exe_path: Option<&str>,
    size: u32,
    extract: impl FnOnce(&str) -> Option<(u32, u32, Vec<u8>)>,
) -> Option<CachedIcon> {
    let path = exe_path.filter(|s| !s.is_empty())?;
    let key = (path.to_owned(), size);
    if let Some(icon) = cache.get(&key) {
        return icon.clone();
    }
    if cache.len() >= 220 {
        cache.clear();
    }
    let icon = extract(path).and_then(|(w, h, bgra)| {
        let pm = Pixmap::from_vec(bgra, IntSize::from_wh(w, h)?)?;
        let texture = hash_key("tm_ico", &[str_hash(path), size as u64, w as u64, h as u64]);
        Some((texture, Arc::new(pm)))
    });
    cache.insert(key, icon.clone());
    icon
}

fn format_bytes_mb(b: u64) -> String {
    let mb = b as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else if mb >= 100.0 {
        format!("{:.0} MB", mb)
    } else if mb >= 10.0 {
        format!("{:.1} MB", mb)
    } else {
        format!("{:.2} MB", mb)
    }
}

fn format_bytes_gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn gpu_percent(info: &GpuTelemetry) -> Option<f32> {
    (info.memory_usage_available && info.dedicated_total_bytes > 0).then_some(info.vram_pct)
}

fn gpu_memory_label(info: &GpuTelemetry) -> String {
    if !info.memory_usage_available {
        return "—".to_string();
    }
    if info.dedicated_total_bytes == 0 {
        return format!("共享已用 {}", format_bytes_mb(info.shared_used_bytes));
    }
    format!("{} / {}", format_bytes_gb(info.dedicated_used_bytes), format_bytes_gb(info.dedicated_total_bytes))
}

fn format_rate(bps: u64) -> String {
    if bps == 0 {
        "0 KB/s".to_string()
    } else if bps >= 1024 * 1024 {
        format!("{:.1} MB/s", bps as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB/s", (bps as f64 / 1024.0).max(1.0))
    }
}

fn format_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{d}天 {h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Clamp a floating context menu's top-left `(x, y)` inside `(win_w, win_h)` cleanly even on
/// small windows or non-finite input coordinates.
fn clamp_context_menu_pos(
    x: f32,
    y: f32,
    menu_w: f32,
    menu_h: f32,
    win_w: f32,
    win_h: f32,
    margin: f32,
) -> (f32, f32) {
    let sx = if x.is_finite() { x } else { 0.0 };
    let sy = if y.is_finite() { y } else { 0.0 };
    let m = if margin.is_finite() { margin.max(0.0) } else { 0.0 };
    let avail_x = (win_w - menu_w).max(0.0);
    let avail_y = (win_h - menu_h).max(0.0);
    let mx_min = m.min(avail_x * 0.5);
    let my_min = m.min(avail_y * 0.5);
    let mx_max = (avail_x - mx_min).max(mx_min);
    let my_max = (avail_y - my_min).max(my_min);
    (sx.clamp(mx_min, mx_max), sy.clamp(my_min, my_max))
}

/// Compute the next selectable (non-Section) row index when navigating with keyboard arrows / PageUp / PageDown.
fn compute_next_selectable_row(rows: &[ProcRow], cur: usize, delta: isize) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let last = rows.len() - 1;
    let clamped_cur = cur.min(last);
    let mut next = (clamped_cur as isize).saturating_add(delta).clamp(0, last as isize) as usize;
    if !matches!(rows[next], ProcRow::Section { .. }) {
        return Some(next);
    }
    let step: isize = if delta >= 0 { 1 } else { -1 };
    // Try scanning in the requested direction first
    let mut probe = next as isize + step;
    while probe >= 0 && (probe as usize) <= last {
        if !matches!(rows[probe as usize], ProcRow::Section { .. }) {
            return Some(probe as usize);
        }
        probe += step;
    }
    // Otherwise fall back to scanning in the opposite direction (e.g. hit Section at index 0 going up)
    probe = next as isize - step;
    while probe >= 0 && (probe as usize) <= last {
        if !matches!(rows[probe as usize], ProcRow::Section { .. }) {
            return Some(probe as usize);
        }
        probe -= step;
    }
    next = clamped_cur;
    (!matches!(rows[next], ProcRow::Section { .. })).then_some(next)
}

/// First selectable (non-Section) row index in the Processes virtual list (for `Home`).
fn compute_first_selectable_row(rows: &[ProcRow]) -> Option<usize> {
    rows.iter().position(|r| !matches!(r, ProcRow::Section { .. }))
}

/// Last selectable (non-Section) row index in the Processes virtual list (for `End`).
fn compute_last_selectable_row(rows: &[ProcRow]) -> Option<usize> {
    rows.iter().rposition(|r| !matches!(r, ProcRow::Section { .. }))
}

/// Inset a maximized borderless window's `WM_NCCALCSIZE` client rectangle by the DPI-scaled
/// window frame thickness (`SM_CXFRAME + SM_CXPADDEDBORDER`, `SM_CYFRAME + SM_CXPADDEDBORDER`)
/// so edges never clip off-screen or overhang MacDock/taskbar.
fn inset_maximized_client_rect(rect: &mut RECT, frame_x: i32, frame_y: i32) {
    let ix = frame_x.max(0);
    let iy = frame_y.max(0);
    if rect.right.saturating_sub(rect.left) > ix.saturating_mul(2) {
        rect.left = rect.left.saturating_add(ix);
        rect.right = rect.right.saturating_sub(ix);
    }
    if rect.bottom.saturating_sub(rect.top) > iy.saturating_mul(2) {
        rect.top = rect.top.saturating_add(iy);
        rect.bottom = rect.bottom.saturating_sub(iy);
    }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// Zero-allocation case-insensitive string ordering (ASCII fast path + Unicode fallback).
fn cmp_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
            let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len());
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

fn priority_rank(prio: Option<ProcessPriority>) -> u8 {
    match prio {
        None => 0,
        Some(ProcessPriority::Idle) => 1,
        Some(ProcessPriority::BelowNormal) => 2,
        Some(ProcessPriority::Normal) => 3,
        Some(ProcessPriority::AboveNormal) => 4,
        Some(ProcessPriority::High) => 5,
        Some(ProcessPriority::Realtime) => 6,
    }
}

fn format_priority_menu_label(target: ProcessPriority, current: Option<ProcessPriority>) -> String {
    if current == Some(target) {
        format!("优先级: {} ✓", target.label())
    } else {
        format!("优先级: {}", target.label())
    }
}

fn build_priority_menu_items(current: Option<ProcessPriority>, separator_before_first: bool) -> Vec<CtxMenuItem> {
    SAFE_MENU_PRIORITIES
        .iter()
        .enumerate()
        .map(|(idx, &prio)| CtxMenuItem {
            cmd: CtxCmd::SetPriority(prio),
            icon: "\u{E9D9}",
            label: format_priority_menu_label(prio, current),
            danger: false,
            separator_before: separator_before_first && idx == 0,
        })
        .collect()
}

fn cached_detail_meta_for<'a>(
    meta: &'a HashMap<u32, ProcessDetailMeta>,
    proc_entry: &ProcessEntry,
) -> Option<&'a ProcessDetailMeta> {
    meta.get(&proc_entry.pid)
        .filter(|m| m.create_time == proc_entry.create_time && m.name == proc_entry.name)
}

fn evict_detail_meta_if_full(cache: &mut HashMap<u32, ProcessDetailMeta>, max_entries: usize) {
    if max_entries == 0 || cache.len() < max_entries {
        return;
    }
    if let Some((&oldest_pid, _)) = cache.iter().min_by_key(|(_, m)| m.refreshed_at) {
        cache.remove(&oldest_pid);
    }
}

fn should_apply_backdrop(
    standby: bool,
    current_gen: u64,
    current_monitor: isize,
    ready_gen: u64,
    ready_monitor: isize,
) -> bool {
    !standby && ready_gen == current_gen && ready_monitor == current_monitor
}

fn should_apply_rammap(standby: bool, current_gen: u64, ready_gen: u64) -> bool {
    !standby && ready_gen == current_gen
}

fn should_apply_service_action(standby: bool, current_gen: u64, ready_gen: u64) -> bool {
    !standby && ready_gen == current_gen
}

fn format_service_or_startup_err(elevated: bool, action: &str, subject: &str) -> String {
    if elevated {
        format!("{action}{subject}失败（目标受系统保护、状态不兼容或已变更）")
    } else {
        format!("{action}{subject}失败（可能需要管理员权限）")
    }
}

fn build_details_rows(
    processes: &[ProcessEntry],
    meta: &HashMap<u32, ProcessDetailMeta>,
    search_query: &str,
    sort_col: SortCol,
    sort_desc: bool,
) -> Vec<usize> {
    let q = search_query.trim().to_lowercase();
    let mut indices: Vec<usize> = (0..processes.len())
        .filter(|&pi| {
            if q.is_empty() {
                return true;
            }
            let p = &processes[pi];
            if contains_ci(&p.name, &q) || p.pid.to_string().contains(&q) {
                return true;
            }
            cached_detail_meta_for(meta, p)
                .and_then(|m| m.exe_path.as_deref())
                .is_some_and(|path| contains_ci(path, &q))
        })
        .collect();

    indices.sort_by(|&a, &b| {
        let pa = &processes[a];
        let pb = &processes[b];
        let ord = match sort_col {
            SortCol::Name => cmp_ignore_case(&pa.name, &pb.name),
            SortCol::Pid => pa.pid.cmp(&pb.pid),
            SortCol::Priority => {
                let ra = priority_rank(cached_detail_meta_for(meta, pa).and_then(|m| m.priority));
                let rb = priority_rank(cached_detail_meta_for(meta, pb).and_then(|m| m.priority));
                ra.cmp(&rb)
                    .then_with(|| pa.working_set_bytes.cmp(&pb.working_set_bytes))
            }
            SortCol::Cpu => pa
                .cpu_pct
                .partial_cmp(&pb.cpu_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| pa.working_set_bytes.cmp(&pb.working_set_bytes)),
            SortCol::Memory | SortCol::Io => pa.working_set_bytes.cmp(&pb.working_set_bytes),
            SortCol::Threads => pa.threads.cmp(&pb.threads),
            SortCol::Path => {
                let sa = cached_detail_meta_for(meta, pa)
                    .and_then(|m| m.exe_path.as_deref())
                    .unwrap_or("");
                let sb = cached_detail_meta_for(meta, pb)
                    .and_then(|m| m.exe_path.as_deref())
                    .unwrap_or("");
                cmp_ignore_case(sa, sb)
            }
        };
        let directed = if sort_desc { ord.reverse() } else { ord };
        directed.then_with(|| pa.pid.cmp(&pb.pid))
    });

    indices
}

fn compute_next_detail_row(len: usize, cur: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    let clamped_cur = cur.min(last);
    Some((clamped_cur as isize).saturating_add(delta).clamp(0, last as isize) as usize)
}

fn format_control_err(elevated: bool, action_name: &str, err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    let access_denied = lower.contains("access")
        || lower.contains("0x80070005")
        || lower.contains("0xc0000022")
        || err.contains("拒绝访问")
        || !elevated;
    if access_denied {
        "权限不足：请点击「管理员提权」后重试".to_string()
    } else {
        format!("{action_name}失败：目标进程受系统保护或已退出")
    }
}

/// Read Windows `AppsUseLightTheme` (`0` = Dark, `1` = Light). Returns `None` if unavailable.
fn read_windows_dark_mode() -> Option<bool> {
    const THEME_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, THEME_KEY, 0, KEY_READ, &mut hk).is_err() {
            return None;
        }
        let mut val = 1u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hk,
            w!("AppsUseLightTheme"),
            None,
            None,
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hk);
        if ok { Some(val == 0) } else { None }
    }
}

/// Cohesive monochrome-graphite + single refined Apple Cobalt accent palette for both Dark and Light glass.
#[derive(Clone, Copy)]
struct Palette {
    ink: [u8; 3],
    secondary: [u8; 3],
    muted: [u8; 3],

    accent_rgb: [u8; 3],
    accent_rgba: [f32; 4],
    selected_row_bg: [f32; 4],
    selected_child_bg: [f32; 4],
    selected_ink: [u8; 3],

    chart_stroke: [f32; 4],
    chart_fill: [f32; 4],
    chart_fill_lg: [f32; 4],
    chart_dot: [f32; 4],
    bar_neutral: [f32; 4],

    warn_rgb: [u8; 3],
    warn_rgba: [f32; 4],
    warn_fill: [f32; 4],
    crit_rgb: [u8; 3],
    crit_rgba: [f32; 4],
    crit_fill: [f32; 4],
    ok_rgb: [u8; 3],
    ok_rgba: [f32; 4],

    menu_bg: [f32; 4],
    menu_shadow: [f32; 4],
    menu_border_a: f32,
    menu_hover_bg: [f32; 4],
    menu_danger_bg: [f32; 4],
    menu_danger_rgb: [u8; 3],
    close_hover_bg: [f32; 4],
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                ink: [242, 245, 250],
                secondary: [198, 206, 220],
                muted: [142, 150, 166],

                accent_rgb: [96, 168, 255],
                accent_rgba: [0.376, 0.659, 1.0, 1.0],
                selected_row_bg: [0.376, 0.659, 1.0, 0.20],
                selected_child_bg: [0.376, 0.659, 1.0, 0.15],
                selected_ink: [250, 252, 255],

                chart_stroke: [0.76, 0.80, 0.88, 0.85],
                chart_fill: [0.76, 0.80, 0.88, 0.10],
                chart_fill_lg: [0.76, 0.80, 0.88, 0.12],
                chart_dot: [0.92, 0.95, 1.0, 0.95],
                bar_neutral: [0.74, 0.78, 0.86, 0.56],

                warn_rgb: [235, 184, 96],
                warn_rgba: [0.92, 0.72, 0.38, 0.84],
                warn_fill: [0.92, 0.72, 0.38, 0.14],
                crit_rgb: [238, 122, 122],
                crit_rgba: [0.93, 0.48, 0.48, 0.88],
                crit_fill: [0.93, 0.48, 0.48, 0.16],
                ok_rgb: [112, 206, 158],
                ok_rgba: [0.44, 0.81, 0.62, 0.88],

                menu_bg: [0.088, 0.095, 0.110, 0.95],
                menu_shadow: [0.0, 0.0, 0.0, 0.48],
                menu_border_a: 0.18,
                menu_hover_bg: [0.28, 0.56, 0.92, 0.86],
                menu_danger_bg: [0.78, 0.24, 0.28, 0.88],
                menu_danger_rgb: [236, 124, 126],
                close_hover_bg: [0.80, 0.24, 0.28, 0.88],
            }
        } else {
            Self {
                ink: [20, 24, 32],
                secondary: [58, 66, 80],
                muted: [106, 115, 130],

                accent_rgb: [18, 108, 224],
                accent_rgba: [0.071, 0.424, 0.878, 1.0],
                selected_row_bg: [0.071, 0.424, 0.878, 0.13],
                selected_child_bg: [0.071, 0.424, 0.878, 0.10],
                selected_ink: [14, 20, 30],

                chart_stroke: [0.24, 0.29, 0.38, 0.80],
                chart_fill: [0.24, 0.29, 0.38, 0.09],
                chart_fill_lg: [0.24, 0.29, 0.38, 0.11],
                chart_dot: [0.18, 0.22, 0.30, 0.95],
                bar_neutral: [0.26, 0.31, 0.40, 0.46],

                warn_rgb: [178, 116, 20],
                warn_rgba: [0.78, 0.52, 0.12, 0.82],
                warn_fill: [0.78, 0.52, 0.12, 0.13],
                crit_rgb: [196, 56, 62],
                crit_rgba: [0.80, 0.24, 0.26, 0.86],
                crit_fill: [0.80, 0.24, 0.26, 0.14],
                ok_rgb: [28, 138, 86],
                ok_rgba: [0.16, 0.60, 0.38, 0.86],

                menu_bg: [0.965, 0.970, 0.980, 0.96],
                menu_shadow: [0.0, 0.0, 0.0, 0.18],
                menu_border_a: 0.14,
                menu_hover_bg: [0.071, 0.424, 0.878, 0.90],
                menu_danger_bg: [0.80, 0.22, 0.26, 0.90],
                menu_danger_rgb: [188, 52, 58],
                close_hover_bg: [0.82, 0.22, 0.26, 0.90],
            }
        }
    }

    /// Unified neutral silver/slate metric tone; shifts to muted amber (`>= 80%`) or soft coral (`>= 92%`)
    /// only under genuinely high load.
    fn metric_chart(&self, pct: f32, large: bool) -> ([u8; 3], [f32; 4], [f32; 4]) {
        if pct >= 92.0 {
            (self.crit_rgb, self.crit_rgba, self.crit_fill)
        } else if pct >= 80.0 {
            (self.warn_rgb, self.warn_rgba, self.warn_fill)
        } else {
            (self.ink, self.chart_stroke, if large { self.chart_fill_lg } else { self.chart_fill })
        }
    }

    fn metric_bar(&self, pct: f32) -> ([u8; 3], [f32; 4]) {
        if pct >= 92.0 {
            (self.crit_rgb, self.crit_rgba)
        } else if pct >= 80.0 {
            (self.warn_rgb, self.warn_rgba)
        } else {
            (self.ink, self.bar_neutral)
        }
    }
}

impl TaskMgrApp {
    fn new(hwnd: HWND, smoke_only: bool, start_in_standby: bool) -> windows::core::Result<Self> {
        // Collect kernel-only process/memory snapshot in parallel with D3D11 + DComp startup.
        // Skip initial sampling when launching directly into `--standby` so zero CPU/IO is wasted.
        // Never call USER32 EnumWindows/GetWindowTextLengthW on a worker thread while the main thread
        // joins it (cross-thread WM_GETTEXTLENGTH would deadlock); visible_window_pids runs on the main thread.
        let mut init_worker = JoinOnDrop(if start_in_standby {
            None
        } else {
            std::thread::Builder::new()
                .name("mactaskmgr-init".to_string())
                .spawn(|| {
                    let mut sampler = SystemSampler::new();
                    let (summary, processes) = sampler.sample();
                    let mem_lists = query_memory_lists();
                    (sampler, summary, processes, mem_lists)
                })
                .ok()
        });

        let disp = Display::from_hwnd(hwnd);
        let dpi = disp.scale;
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1) as u32;
        let h = (rc.bottom - rc.top).max(1) as u32;

        let mut surface = GlassSurface::attach_hwnd(hwnd)?;
        surface.resize(w, h)?;

        let ipc_alive = Arc::new(AtomicBool::new(true));
        let ipc_server = if smoke_only {
            None
        } else {
            let raw_hwnd = hwnd.0 as isize;
            let alive_flag = ipc_alive.clone();
            Some(PipeServer::start(pipe_path("MacTaskMgr"), move |cmd| {
                if !alive_flag.load(Ordering::SeqCst) {
                    return;
                }
                match cmd {
                    IpcCommand::Activate => unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_IPC_ACTIVATE, WPARAM(0), LPARAM(0));
                    },
                    IpcCommand::Ping => {}
                    IpcCommand::Shutdown => unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
                    },
                    IpcCommand::ShutdownIfHidden => unsafe {
                        let _ = PostMessageW(
                            HWND(raw_hwnd as *mut _),
                            WM_IPC_SHUTDOWN_IF_HIDDEN,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    },
                    IpcCommand::ThemeSync { dark_mode } => unsafe {
                        let _ = PostMessageW(
                            HWND(raw_hwnd as *mut _),
                            WM_IPC_THEME_SYNC,
                            WPARAM(usize::from(dark_mode)),
                            LPARAM(0),
                        );
                    },
                    _ => {}
                }
            }))
        };

        let (sampler, summary, processes, mem_lists, groups) = if start_in_standby {
            let mut s = SystemSampler::new();
            s.shrink_for_standby();
            (s, SystemSummary::default(), Vec::new(), None, Vec::new())
        } else {
            let (sampler, summary, processes, mem_lists) = init_worker
                .0
                .take()
                .and_then(|worker| worker.join().ok())
                .unwrap_or_else(|| {
                    let mut s = SystemSampler::new();
                    let (sum, procs) = s.sample();
                    let ml = query_memory_lists();
                    (s, sum, procs, ml)
                });
            let vis_pids = visible_window_pids();
            let groups = group_processes(&processes, &vis_pids);
            (sampler, summary, processes, mem_lists, groups)
        };

        let mut app = Self {
            hwnd,
            surface,
            backdrop: None,
            backdrop_monitor: 0,
            backdrop_gen: 0,
            dark_mode: read_windows_dark_mode().unwrap_or(true),
            dpi,
            width: w,
            height: h,
            smoke_only,
            standby: start_in_standby,
            fast_first_tick_pending: !smoke_only && !start_in_standby,
            pending_backdrop: Arc::new(Mutex::new(None)),
            rammap_gen: 0,
            rammap_in_flight: Arc::new(AtomicBool::new(false)),
            pending_rammap: Arc::new(Mutex::new(None)),
            service_gen: 0,
            service_in_flight: Arc::new(AtomicBool::new(false)),
            pending_service: Arc::new(Mutex::new(None)),
            text: DirectWriteCache::with_capacity(512),
            icon_cache: HashMap::with_capacity(if start_in_standby { 0 } else { 128 }),
            elevated: is_elevated(),
            tab: Tab::Processes,
            sort_col: SortCol::Memory,
            sort_desc: true,
            search: String::new(),
            search_focused: false,
            pending_high_surrogate: None,
            sampler,
            gpu_sampler: GpuSampler::new(),
            net_sampler: NetworkSampler::new(),
            summary,
            gpu_info: GpuTelemetry::default(),
            net_info: NetworkTelemetry::default(),
            mem_lists,
            processes,
            groups,
            rows: Vec::new(),
            expanded_groups: HashSet::new(),
            filtered_details: Vec::new(),
            detail_meta_cache: HashMap::new(),
            startup_items: Vec::new(),
            filtered_startup: Vec::new(),
            services: Vec::new(),
            filtered_services: Vec::new(),
            cpu_hist: HistoryRing::new(60),
            ram_hist: HistoryRing::new(60),
            gpu_hist: HistoryRing::new(60),
            io_hist: HistoryRing::new(60),
            viewport: VirtualViewport::new(0, 32.0 * dpi, 400.0),
            selection: None,
            selected_path_cache: None,
            hover_row: None,
            hover_hit: None,
            tracking_mouse: false,
            scrollbar_track: RectF::default(),
            scrollbar_thumb: RectF::default(),
            scrollbar_dragging: false,
            scrollbar_drag_offset: 0.0,
            table_rect: RectF::default(),
            chevron_rects: Vec::new(),
            hit_spots: Vec::new(),
            ctx_menu: None,
            status_msg: None,
            ipc_alive,
            _ipc_server: ipc_server,
        };
        if start_in_standby {
            app.enter_standby();
        } else {
            app.refresh_wallpaper_backdrop(true);
            app.cpu_hist.push(app.summary.cpu_pct);
            app.ram_hist.fill(app.summary.ram_pct);
            let io_mb = (app.summary.total_io_bytes_per_sec as f64 / (1024.0 * 1024.0)) as f32;
            app.io_hist.push(io_mb);
            app.rebuild_rows();
        }
        Ok(app)
    }

    fn refresh_wallpaper_backdrop(&mut self, force: bool) {
        if self.standby {
            return;
        }
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_ok() {
            self.surface.set_origin(wr.left, wr.top);
        }
        let disp = Display::from_hwnd(self.hwnd);
        self.dpi = disp.scale;
        let mon_id = disp.id.0 as isize;
        if !force && self.backdrop.is_some() && self.backdrop_monitor == mon_id {
            return;
        }
        self.backdrop_monitor = mon_id;
        self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
        let req_gen = self.backdrop_gen;
        let blur_r = (26.0 * self.dpi).round().max(18.0) as usize;
        if let Some(strip) = wallpaper::try_load_cached_frosted_monitor(disp.rect, blur_r, 0.68) {
            self.dark_mode = read_windows_dark_mode().unwrap_or_else(|| strip.is_dark());
            self.backdrop = SharedBackdrop::upload(&strip).ok();
            return;
        }
        if self.smoke_only {
            let strip = wallpaper::capture_frosted_monitor(disp.rect, blur_r, 0.68);
            self.dark_mode = read_windows_dark_mode().unwrap_or_else(|| strip.is_dark());
            self.backdrop = SharedBackdrop::upload(&strip).ok();
            return;
        }
        let rect = disp.rect;
        let slot = self.pending_backdrop.clone();
        let alive = self.ipc_alive.clone();
        let raw_hwnd = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new()
            .name("mactaskmgr-backdrop".to_string())
            .spawn(move || {
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                let strip = {
                    let _com = ComGuard::init_sta();
                    wallpaper::capture_frosted_monitor(rect, blur_r, 0.68)
                };
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                *lock_unpoisoned(&slot) = Some((req_gen, mon_id, strip));
                if alive.load(Ordering::SeqCst) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_BACKDROP_READY, WPARAM(0), LPARAM(0));
                    }
                }
            });
    }

    fn apply_ready_backdrop(&mut self) -> bool {
        let ready = lock_unpoisoned(&self.pending_backdrop).take();
        let Some((ready_gen, mon_id, strip)) = ready else { return false };
        if should_apply_backdrop(self.standby, self.backdrop_gen, self.backdrop_monitor, ready_gen, mon_id) {
            self.dark_mode = read_windows_dark_mode().unwrap_or_else(|| strip.is_dark());
            self.backdrop = SharedBackdrop::upload(&strip).ok();
            return true;
        }
        false
    }

    fn enter_standby(&mut self) {
        self.standby = true;
        self.fast_first_tick_pending = false;
        self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
        self.rammap_gen = self.rammap_gen.wrapping_add(1);
        self.service_gen = self.service_gen.wrapping_add(1);
        *lock_unpoisoned(&self.pending_backdrop) = None;
        *lock_unpoisoned(&self.pending_rammap) = None;
        *lock_unpoisoned(&self.pending_service) = None;
        if self.scrollbar_dragging {
            self.scrollbar_dragging = false;
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        self.ctx_menu = None;
        self.pending_high_surrogate = None;
        self.hover_row = None;
        self.hover_hit = None;
        self.tracking_mouse = false;
        self.status_msg = None;
        self.clear_selection();
        self.processes.clear();
        self.processes.shrink_to_fit();
        self.groups.clear();
        self.groups.shrink_to_fit();
        self.rows.clear();
        self.rows.shrink_to_fit();
        self.expanded_groups.clear();
        self.expanded_groups.shrink_to_fit();
        self.filtered_details.clear();
        self.filtered_details.shrink_to_fit();
        self.detail_meta_cache.clear();
        self.detail_meta_cache.shrink_to_fit();
        self.startup_items.clear();
        self.startup_items.shrink_to_fit();
        self.filtered_startup.clear();
        self.filtered_startup.shrink_to_fit();
        self.services.clear();
        self.services.shrink_to_fit();
        self.filtered_services.clear();
        self.filtered_services.shrink_to_fit();
        self.icon_cache.clear();
        self.icon_cache.shrink_to_fit();
        self.hit_spots.clear();
        self.hit_spots.shrink_to_fit();
        self.chevron_rects.clear();
        self.chevron_rects.shrink_to_fit();
        self.summary = SystemSummary::default();
        self.gpu_info = GpuTelemetry::default();
        self.net_info = NetworkTelemetry::default();
        self.mem_lists = None;
        self.cpu_hist.reset();
        self.ram_hist.reset();
        self.gpu_hist.reset();
        self.io_hist.reset();
        self.backdrop = None;
        self.backdrop_monitor = 0;
        self.sampler.shrink_for_standby();
        self.gpu_sampler.release_standby_resources();
        self.net_sampler.reset_for_standby();
        self.text.trim_to(0);
        self.surface.clear_texture_cache();
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TELEMETRY);
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        macdock_glass::gpu::trim_gpu();
        macdock_glass::gpu::trim_process_working_set();
    }

    fn sample_telemetry_fast(&mut self) {
        let (sum, procs) = self.sampler.sample();
        let vis_pids = visible_window_pids();
        self.groups = group_processes(&procs, &vis_pids);
        self.summary = sum;
        self.processes = procs;
        if self.tab == Tab::Performance {
            self.net_info = self.net_sampler.sample_throughput();
        }
        self.mem_lists = query_memory_lists();
        self.cpu_hist.push(self.summary.cpu_pct);
        self.ram_hist.push(self.summary.ram_pct);
        let io_mb = (self.summary.total_io_bytes_per_sec as f64 / (1024.0 * 1024.0)) as f32;
        self.io_hist.push(io_mb);
        self.rebuild_rows();
    }

    fn wake_from_standby(&mut self) {
        self.standby = false;
        self.refresh_wallpaper_backdrop(true);
        if self.tab == Tab::Startup {
            self.startup_items = list_startup_items();
        } else if self.tab == Tab::Services {
            self.services = list_services();
        }
        self.sample_telemetry_fast();
        self.ram_hist.fill(self.summary.ram_pct);
        self.render();
        self.fast_first_tick_pending = true;
        unsafe {
            SetTimer(self.hwnd, TIMER_TELEMETRY, 120, None);
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    fn sync_window_origin(&mut self) {
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_ok() {
            self.surface.set_origin(wr.left, wr.top);
        }
    }

    fn sample_telemetry(&mut self) {
        let (sum, procs) = self.sampler.sample();
        let vis_pids = visible_window_pids();
        self.groups = group_processes(&procs, &vis_pids);
        self.summary = sum;
        self.processes = procs;
        self.gpu_info = self.gpu_sampler.sample();
        if self.tab == Tab::Performance {
            self.net_info = self.net_sampler.sample_throughput();
        }
        self.mem_lists = query_memory_lists();

        self.cpu_hist.push(self.summary.cpu_pct);
        self.ram_hist.push(self.summary.ram_pct);
        if let Some(pct) = gpu_percent(&self.gpu_info) {
            self.gpu_hist.push(pct);
        }
        self.io_hist
            .push(self.summary.total_io_bytes_per_sec as f32 / (1024.0 * 1024.0));

        // Prune exited or reused PIDs (matching both create_time and name) without extra Win32 calls.
        if !self.detail_meta_cache.is_empty() {
            let live: HashMap<u32, (i64, &str)> = self
                .processes
                .iter()
                .map(|p| (p.pid, (p.create_time, p.name.as_str())))
                .collect();
            let old_len = self.detail_meta_cache.len();
            self.detail_meta_cache.retain(|pid, meta| {
                live.get(pid)
                    .is_some_and(|&(ct, n)| ct == meta.create_time && n == meta.name)
            });
            if self.detail_meta_cache.len() < old_len {
                let paths: HashSet<&str> = self
                    .detail_meta_cache
                    .values()
                    .filter_map(|m| m.exe_path.as_deref())
                    .collect();
                self.icon_cache.retain(|(path, _), _| paths.contains(path.as_str()));
            }
        }

        self.rebuild_rows();
    }

    fn ensure_detail_meta(&mut self, pid: u32, name: &str, create_time: i64, allow_ttl_refresh: bool) {
        let now = Instant::now();
        if let Some(entry) = self.detail_meta_cache.get_mut(&pid) {
            if entry.create_time == create_time && entry.name == name {
                if allow_ttl_refresh && entry.refreshed_at.elapsed() >= DETAIL_META_TTL {
                    entry.priority = query_process_priority(pid);
                    entry.exe_path = query_process_path(pid);
                    entry.refreshed_at = now;
                }
                return;
            }
        }
        let priority = query_process_priority(pid);
        let exe_path = query_process_path(pid);
        evict_detail_meta_if_full(&mut self.detail_meta_cache, MAX_DETAIL_META_ENTRIES);
        self.detail_meta_cache.insert(
            pid,
            ProcessDetailMeta {
                name: name.to_string(),
                create_time,
                priority,
                exe_path,
                refreshed_at: now,
            },
        );
    }

    fn refresh_detail_meta_now(
        &mut self,
        pid: u32,
        name: &str,
        create_time: i64,
    ) -> (Option<ProcessPriority>, Option<String>) {
        let now = Instant::now();
        if let Some(entry) = self.detail_meta_cache.get_mut(&pid) {
            if entry.create_time == create_time && entry.name == name {
                entry.priority = query_process_priority(pid);
                entry.exe_path = query_process_path(pid);
                entry.refreshed_at = now;
                return (entry.priority, entry.exe_path.clone());
            }
        }
        let priority = query_process_priority(pid);
        let exe_path = query_process_path(pid);
        evict_detail_meta_if_full(&mut self.detail_meta_cache, MAX_DETAIL_META_ENTRIES);
        self.detail_meta_cache.insert(
            pid,
            ProcessDetailMeta {
                name: name.to_string(),
                create_time,
                priority,
                exe_path: exe_path.clone(),
                refreshed_at: now,
            },
        );
        (priority, exe_path)
    }

    fn rebuild_rows(&mut self) {
        let q = self.search.trim().to_lowercase();
        let col = self.sort_col;
        let desc = self.sort_desc;

        // Prune dead expanded group keys so long-running sessions don't leak memory
        prune_expanded_groups(&mut self.expanded_groups, &self.groups);

        match self.tab {
            Tab::Processes => {
                // Filter matching groups (match group name, exe key, or any child PID)
                let mut matched_indices: Vec<usize> = (0..self.groups.len())
                    .filter(|&gi| {
                        if q.is_empty() {
                            return true;
                        }
                        let g = &self.groups[gi];
                        contains_ci(&g.display_name, &q)
                            || contains_ci(&g.key, &q)
                            || g.member_indices
                                .iter()
                                .any(|&pi| self.processes.get(pi).is_some_and(|p| p.pid.to_string().contains(&q)))
                    })
                    .collect();

                // Sort within each native Windows 11 category (Apps -> Background -> Windows)
                let groups = &self.groups;
                matched_indices.sort_by(|&a, &b| {
                    let ga = &groups[a];
                    let gb = &groups[b];
                    ga.category
                        .cmp(&gb.category)
                        .then_with(|| {
                            let ord = match col {
                                SortCol::Name => cmp_ignore_case(&ga.display_name, &gb.display_name),
                                SortCol::Pid => ga.primary_pid.cmp(&gb.primary_pid),
                                SortCol::Cpu => ga
                                    .total_cpu_pct
                                    .partial_cmp(&gb.total_cpu_pct)
                                    .unwrap_or(std::cmp::Ordering::Equal)
                                    .then_with(|| ga.total_working_set_bytes.cmp(&gb.total_working_set_bytes)),
                                SortCol::Memory | SortCol::Priority | SortCol::Path => {
                                    ga.total_working_set_bytes.cmp(&gb.total_working_set_bytes)
                                }
                                SortCol::Io => ga.total_io_bytes_per_sec.cmp(&gb.total_io_bytes_per_sec),
                                SortCol::Threads => ga.total_threads.cmp(&gb.total_threads),
                            };
                            if desc { ord.reverse() } else { ord }
                        })
                        .then_with(|| ga.key.cmp(&gb.key))
                });

                self.rows.clear();
                // `matched_indices` is already grouped by `ProcessCategory`, so slice each range in-place.
                let mut cursor = 0usize;
                for cat in [ProcessCategory::App, ProcessCategory::Background, ProcessCategory::Windows] {
                    let start = cursor;
                    while cursor < matched_indices.len() && self.groups[matched_indices[cursor]].category == cat {
                        cursor += 1;
                    }
                    let cat_slice = &matched_indices[start..cursor];
                    if cat_slice.is_empty() {
                        continue;
                    }
                    self.rows.push(ProcRow::Section {
                        category: cat,
                        group_count: cat_slice.len(),
                    });
                    for &gi in cat_slice {
                        self.rows.push(ProcRow::Group { group_idx: gi });
                        let g = &self.groups[gi];
                        if g.member_indices.len() > 1 && self.expanded_groups.contains(&g.key) {
                            let procs = &self.processes;
                            let mut children: Vec<usize> = g
                                .member_indices
                                .iter()
                                .copied()
                                .filter(|&pi| pi < procs.len())
                                .collect();
                            children.sort_by(|&a, &b| {
                                let pa = &procs[a];
                                let pb = &procs[b];
                                let ord = match col {
                                    SortCol::Name | SortCol::Pid => pa.pid.cmp(&pb.pid),
                                    SortCol::Cpu => pa
                                        .cpu_pct
                                        .partial_cmp(&pb.cpu_pct)
                                        .unwrap_or(std::cmp::Ordering::Equal),
                                    SortCol::Memory | SortCol::Priority | SortCol::Path => {
                                        pa.working_set_bytes.cmp(&pb.working_set_bytes)
                                    }
                                    SortCol::Io => pa.io_bytes_per_sec.cmp(&pb.io_bytes_per_sec),
                                    SortCol::Threads => pa.threads.cmp(&pb.threads),
                                };
                                if desc { ord.reverse() } else { ord }
                            });
                            for pi in children {
                                self.rows.push(ProcRow::Child { proc_idx: pi });
                            }
                        }
                    }
                }
            }
            Tab::Startup => {
                self.filtered_startup.clear();
                for (i, s) in self.startup_items.iter().enumerate() {
                    if q.is_empty() || contains_ci(&s.name, &q) || contains_ci(&s.command, &q) {
                        self.filtered_startup.push(i);
                    }
                }
            }
            Tab::Services => {
                self.filtered_services.clear();
                for (i, s) in self.services.iter().enumerate() {
                    if q.is_empty() || contains_ci(&s.name, &q) || contains_ci(&s.display_name, &q) {
                        self.filtered_services.push(i);
                    }
                }
            }
            Tab::Details => {
                if !q.is_empty() || matches!(col, SortCol::Priority | SortCol::Path) {
                    // Warm only missing entries once so image-path search & priority/path sort stay accurate
                    // without causing per-frame handle storms.
                    let missing: Vec<(u32, String, i64)> = self
                        .processes
                        .iter()
                        .filter(|p| cached_detail_meta_for(&self.detail_meta_cache, p).is_none())
                        .map(|p| (p.pid, p.name.clone(), p.create_time))
                        .collect();
                    for (pid, name, create_time) in missing {
                        self.ensure_detail_meta(pid, &name, create_time, false);
                    }
                }
                self.filtered_details = build_details_rows(
                    &self.processes,
                    &self.detail_meta_cache,
                    &self.search,
                    col,
                    desc,
                );
            }
            Tab::Performance => {}
        }

        let count = match self.tab {
            Tab::Processes => self.rows.len(),
            Tab::Details => self.filtered_details.len(),
            Tab::Startup => self.filtered_startup.len(),
            Tab::Services => self.filtered_services.len(),
            Tab::Performance => 0,
        };
        self.viewport.total_rows = count;
        self.viewport.set_scroll(self.viewport.scroll_y);
        if self.scrollbar_dragging && self.viewport.max_scroll() <= 0.0 {
            self.scrollbar_dragging = false;
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        self.hover_row = self.hover_row.filter(|&r| r < count);
        if let Some(selected) = self.selection.as_deref() {
            let exited = selected
                .members()
                .iter()
                .any(|p| matches!(p.pin, ProcessPin::Pinned(_)) && p.gate() != MemberGate::Live);
            if exited || self.selected_row().is_none() {
                self.clear_selection();
            }
        }
        if self.ctx_menu.as_ref().is_some_and(|menu| !menu.matches_selection(self.selection.as_ref())) {
            self.ctx_menu = None;
        }
    }

    fn group_icon(&mut self, group: &ProcessGroup, size: u32) -> Option<CachedIcon> {
        let pid = group.primary_pid;
        let primary = group
            .member_indices
            .iter()
            .filter_map(|&i| self.processes.get(i))
            .find(|p| p.pid == pid)?;
        let name = primary.name.clone();
        let create_time = primary.create_time;
        if cached_detail_meta_for(&self.detail_meta_cache, primary).is_none() {
            self.ensure_detail_meta(pid, &name, create_time, false);
        }
        let path = self
            .detail_meta_cache
            .get(&pid)
            .filter(|m| m.create_time == create_time && m.name == name)?
            .exe_path
            .as_deref();
        cached_exe_icon(&mut self.icon_cache, path, size, extract_exe_icon_bgra)
    }

    fn selected_row(&self) -> Option<usize> {
        let selected = self.selection.as_deref()?;
        match (self.tab, selected) {
            (Tab::Startup, Selection::Startup(item)) => self.filtered_startup.iter().position(|&i| {
                self.startup_items.get(i).is_some_and(|s| same_startup_item(s, item))
            }),
            (Tab::Services, Selection::Service(svc)) => self.filtered_services.iter().position(|&i| {
                self.services.get(i)
                    .is_some_and(|s| s.name == svc.name && s.pid == svc.pid && s.state == svc.state)
            }),
            _ => selected.process_row(self.tab, &self.rows, &self.filtered_details, &self.groups, &self.processes),
        }
    }

    fn visible_selected_row(&self) -> Option<usize> {
        self.selected_row().filter(|&row| row_in_view(&self.viewport, row))
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.selected_path_cache = None;
        if self.ctx_menu.as_ref().is_some_and(|menu| menu.target.is_some()) {
            self.ctx_menu = None;
        }
    }

    fn select_row(&mut self, row: usize) -> Option<Rc<Selection>> {
        let process_at = |i: usize| {
            let p = self.processes.get(i)?;
            let expected_ctime = (p.create_time > 0).then_some(p.create_time as u64);
            Some(SelectedProcess::new(p, pin_process(p.pid, expected_ctime)))
        };
        let selected = match self.tab {
            Tab::Processes => match self.rows.get(row)? {
                ProcRow::Group { group_idx } => Selection::group(self.groups.get(*group_idx)?, process_at)?,
                ProcRow::Child { proc_idx } => Selection::Pid(process_at(*proc_idx)?),
                ProcRow::Section { .. } => return None,
            },
            Tab::Details => Selection::Pid(process_at(*self.filtered_details.get(row)?)?),
            Tab::Startup => Selection::Startup(self.startup_items.get(*self.filtered_startup.get(row)?)?.clone()),
            Tab::Services => Selection::Service(self.services.get(*self.filtered_services.get(row)?)?.clone()),
            Tab::Performance => return None,
        };
        let selected = Rc::new(selected);
        self.ctx_menu = None;
        self.selected_path_cache = selected.primary_pid().map(|pid| (pid, query_process_path(pid)));
        self.selection = Some(selected.clone());
        Some(selected)
    }

    fn prepare_table(&mut self, list_r: RectF, row_h: f32, count: usize) -> Option<usize> {
        self.table_rect = list_r;
        self.viewport.row_height = row_h;
        self.viewport.viewport_height = list_r.h;
        self.viewport.total_rows = count;
        self.viewport.set_scroll(self.viewport.scroll_y);
        let selected = self.visible_selected_row();
        if selected.is_none() && self.selection.is_some() {
            self.clear_selection();
        }
        selected
    }

    fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_msg = Some((msg.into(), is_error, Instant::now()));
    }

    fn palette(&self) -> Palette {
        Palette::for_mode(self.dark_mode)
    }

    fn subtle(&self, alpha: f32) -> [f32; 4] {
        if self.dark_mode {
            [0.92, 0.95, 1.0, alpha]
        } else {
            [0.06, 0.09, 0.16, alpha]
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(&mut self, s: &str, px: u32, weight: i32, x: f32, y: f32, rgb: [u8; 3], alpha: f32) -> f32 {
        if let Some(m) = self.text.get_or_rasterize(s, px, weight) {
            self.surface.push_text_ct(&m, x, y, rgb, alpha);
            m.w as f32
        } else {
            0.0
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_right(&mut self, s: &str, px: u32, weight: i32, right_x: f32, y: f32, rgb: [u8; 3], alpha: f32) {
        if let Some(m) = self.text.get_or_rasterize(s, px, weight) {
            self.surface.push_text_ct(&m, right_x - m.w as f32, y, rgb, alpha);
        }
    }

    fn hist_slice(&self, kind: HistKind) -> &[f32] {
        match kind {
            HistKind::Cpu => self.cpu_hist.as_slice(),
            HistKind::Ram => self.ram_hist.as_slice(),
            HistKind::Gpu => self.gpu_hist.as_slice(),
            HistKind::Io => self.io_hist.as_slice(),
            HistKind::None => &[],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_history_sparkline(
        &mut self,
        kind: HistKind,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        max_v: f32,
        thickness: f32,
        stroke: [f32; 4],
        fill: Option<[f32; 4]>,
    ) -> Option<f32> {
        let hist = match kind {
            HistKind::Cpu => self.cpu_hist.as_slice(),
            HistKind::Ram => self.ram_hist.as_slice(),
            HistKind::Gpu => self.gpu_hist.as_slice(),
            HistKind::Io => self.io_hist.as_slice(),
            HistKind::None => &[],
        };
        if w.is_finite() && h.is_finite() && w > 2.0 && h > 2.0 {
            let safe_max = if max_v.is_finite() && max_v > 1e-5 { max_v } else { 1.0 };
            self.surface
                .push_sparkline(x, y, w, h, hist, safe_max, thickness, stroke, fill);
        }
        hist.last().copied()
    }

    fn draw_icon(&mut self, glyph: &str, px: u32, x: f32, y: f32, rgb: [u8; 3], alpha: f32) -> f32 {
        if let Some(m) = self.text.get_fluent_icon(glyph, px) {
            self.surface.push_text_ct(&m, x, y, rgb, alpha);
            m.w as f32
        } else {
            0.0
        }
    }

    fn draw_icon_centered(&mut self, glyph: &str, px: u32, r: RectF, rgb: [u8; 3], alpha: f32) {
        if let Some(m) = self.text.get_fluent_icon(glyph, px) {
            self.surface.push_text_ct(
                &m,
                r.x + (r.w - m.w as f32) * 0.5,
                r.y + (r.h - m.h as f32) * 0.5,
                rgb,
                alpha,
            );
        }
    }

    fn render(&mut self) {
        let dpi = self.dpi;
        let w = self.width as f32;
        let h = self.height as f32;
        if self.standby || w < 16.0 || h < 16.0 {
            return;
        }

        if self
            .status_msg
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= Duration::from_secs(5))
        {
            self.status_msg = None;
        }

        self.hit_spots.clear();
        self.chevron_rects.clear();
        self.surface.begin_frame();

        let (wx, wy) = self.surface.origin();
        let (bd_xform, has_bd) = match self.backdrop.as_ref() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        // Oversize plate slightly past window edges so glass.hlsl's outer specular rim NEVER paints a bright white frame;
        // Windows 11 DWM DWMWCP_ROUND + DWMWA_COLOR_NONE provides crisp borderless rounded corners and native drop shadow.
        let bleed = (28.0 * dpi).round();
        let mut plate = PlateParams {
            win_size: [w, h],
            plate_pos: [-bleed, -bleed],
            plate_size: [w + bleed * 2.0, h + bleed * 2.0],
            plate_radius: 0.0,
            dpi,
            tint_rgba: if self.dark_mode {
                [0.075, 0.082, 0.095, 0.82]
            } else {
                [0.955, 0.962, 0.974, 0.86]
            },
            lens_pos: [w * 0.5, 0.0],
            lens_power: 0.0,
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if self.dark_mode { 1.0 } else { 0.0 },
            frost_strength: if self.dark_mode { 0.56 } else { 0.54 },
            bevel_scale: 0.35,
            shadow_scale: 0.0,
            shadow_alpha: 0.0,
            _plate_pad: [0.0, 0.0],
        };

        let pal = self.palette();
        let ink = pal.ink;
        let muted = pal.muted;
        let pad = (18.0 * dpi).round();
        let title_h = (48.0 * dpi).round();
        let kpi_h = (60.0 * dpi).round();
        let footer_h = (46.0 * dpi).round();

        let font_xs = (10.5 * dpi).round() as u32;
        let font_sm = (11.5 * dpi).round() as u32;
        let font_md = (12.5 * dpi).round() as u32;
        let font_lg = (14.0 * dpi).round() as u32;
        let font_kpi = (18.0 * dpi).round() as u32;
        let ico_sm = (12.5 * dpi).round() as u32;

        // ---- 1. Open Borderless Titlebar (NO boxes wrapping text, NO green Admin badge)
        let app_ico_w = self.draw_icon(
            "\u{E9D9}",
            (16.0 * dpi).round() as u32,
            pad,
            ((title_h - 16.0 * dpi) * 0.5).round(),
            pal.secondary,
            0.95,
        );
        let title_x = pad + app_ico_w + (8.0 * dpi).round();
        let tw = self.draw_text("任务管理器", font_lg, 600, title_x, ((title_h - 18.0 * dpi) * 0.5).round(), ink, 1.0);

        // Open borderless tab strip with sleek bottom accent underline (NO outer box, NO solid fill box!)
        let tabs = [
            (Tab::Processes, "\u{E71D}", "进程"),
            (Tab::Performance, "\u{E9D9}", "性能"),
            (Tab::Startup, "\u{E7E8}", "启动"),
            (Tab::Services, "\u{E713}", "服务"),
            (Tab::Details, "\u{E8FD}", "详细信息"),
        ];
        let mut tx = title_x + tw + (20.0 * dpi).round();
        for (t, icon, label) in tabs {
            let lbl_w = self
                .text
                .get_or_rasterize(label, font_md, 600)
                .map(|m| m.w as f32)
                .unwrap_or(28.0 * dpi);
            let tab_w = (lbl_w + ico_sm as f32 + (24.0 * dpi).round()).max((66.0 * dpi).round());
            let r = RectF { x: tx, y: 0.0, w: tab_w, h: title_h };
            let active = self.tab == t;
            let hovered = self.hover_hit == Some(HitId::Tab(t));
            if hovered && !active {
                self.surface.push_rrect(
                    r.x + 2.0,
                    (8.0 * dpi).round(),
                    r.w - 4.0,
                    r.h - (16.0 * dpi).round(),
                    6.0 * dpi,
                    self.subtle(0.08),
                    0.0,
                    0.0,
                );
            }
            let col = if active { ink } else { muted };
            let ic_col = if active { pal.accent_rgb } else { muted };
            let ix = r.x + (9.0 * dpi).round();
            let iw = self.draw_icon(icon, ico_sm, ix, ((title_h - ico_sm as f32) * 0.5).round(), ic_col, 1.0);
            if let Some(m) = self.text.get_or_rasterize(label, font_md, if active { 600 } else { 400 }) {
                self.surface
                    .push_text_ct(&m, ix + iw + (6.0 * dpi).round(), ((title_h - m.h as f32) * 0.5).round(), col, 1.0);
            }
            if active {
                let ul_w = (r.w * 0.52).max((34.0 * dpi).round()).round();
                let ul_h = (2.5 * dpi).round().max(2.0);
                self.surface.push_rrect(
                    r.x + (r.w - ul_w) * 0.5,
                    title_h - ul_h,
                    ul_w,
                    ul_h,
                    ul_h * 0.5,
                    pal.accent_rgba,
                    0.0,
                    0.0,
                );
            }
            self.hit_spots.push((HitId::Tab(t), r));
            tx += tab_w + (2.0 * dpi).round();
        }
        let tabs_end_x = tx;

        // Window Controls (far right, borderless Fluent glyphs)
        let btn_w = (36.0 * dpi).round();
        let btn_h = (28.0 * dpi).round();
        let btn_y = ((title_h - btn_h) * 0.5).round();
        let is_max = unsafe { IsZoomed(self.hwnd).as_bool() };
        let mut bx = w - pad - btn_w;
        for (id, glyph, danger) in [
            (HitId::WinClose, "\u{E8BB}", true),
            (HitId::WinMax, if is_max { "\u{E923}" } else { "\u{E922}" }, false),
            (HitId::WinMin, "\u{E921}", false),
        ] {
            let r = RectF { x: bx, y: btn_y, w: btn_w, h: btn_h };
            let hov = self.hover_hit == Some(id);
            if hov {
                let bg = if danger {
                    pal.close_hover_bg
                } else {
                    self.subtle(0.11)
                };
                self.surface.push_rrect(r.x, r.y, r.w, r.h, 6.0 * dpi, bg, 0.0, 0.0);
            }
            let col = if hov && danger { [255, 255, 255] } else { ink };
            self.draw_icon_centered(glyph, (11.0 * dpi).round() as u32, r, col, 0.90);
            self.hit_spots.push((id, r));
            bx -= btn_w + (2.0 * dpi).round();
        }

        // Open Underline Search Field (NO surrounding pill/box!)
        let avail_search = bx + btn_w - tabs_end_x - (24.0 * dpi).round();
        let search_w = (220.0 * dpi).min(avail_search).round();
        if search_w >= 100.0 * dpi {
            let sr = RectF {
                x: bx + btn_w - search_w - (14.0 * dpi).round(),
                y: ((title_h - (28.0 * dpi).round()) * 0.5).round(),
                w: search_w,
                h: (28.0 * dpi).round(),
            };
            let focused = self.search_focused || !self.search.is_empty();
            let line_col = if focused {
                [pal.accent_rgba[0], pal.accent_rgba[1], pal.accent_rgba[2], 0.85]
            } else {
                self.subtle(0.16)
            };
            self.surface.push_rrect(
                sr.x,
                sr.y + sr.h - 1.5,
                sr.w,
                if focused { 1.5 } else { 1.0 },
                0.0,
                line_col,
                0.0,
                0.0,
            );
            let iw = self.draw_icon("\u{E721}", ico_sm, sr.x + 2.0, sr.y + ((sr.h - ico_sm as f32) * 0.5).round(), muted, 0.88);
            let placeholder = if self.tab == Tab::Details {
                "筛选名称、PID 或路径 (Ctrl+F)"
            } else {
                "筛选进程或 PID (Ctrl+F)"
            };
            let (s_txt, s_col) = if self.search.is_empty() {
                (placeholder.to_string(), muted)
            } else {
                (truncate_str(&self.search, 18), ink)
            };
            if let Some(m) = self.text.get_or_rasterize(&s_txt, font_sm, 400) {
                self.surface
                    .push_text_ct(&m, sr.x + iw + (8.0 * dpi).round(), sr.y + (sr.h - m.h as f32) * 0.5, s_col, 1.0);
            }
            self.hit_spots.push((HitId::SearchBox, sr));
            if !self.search.is_empty() {
                let clr = RectF {
                    x: sr.x + sr.w - (22.0 * dpi).round(),
                    y: sr.y,
                    w: (22.0 * dpi).round(),
                    h: sr.h,
                };
                self.draw_icon_centered("\u{E711}", (10.0 * dpi).round() as u32, clr, muted, 0.9);
                self.hit_spots.push((HitId::ClearSearch, clr));
            }
        }

        // Thin 1px horizontal divider below titlebar
        self.surface
            .push_rrect(pad, title_h, w - pad * 2.0, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);

        // ---- 2. Open Borderless 4-Column KPI Strip (unified neutral silver/slate; semantic shift only >= 80% / >= 92%)
        let kpi_y = title_h + (6.0 * dpi).round();
        let kpi_w = ((w - pad * 2.0).max(0.0) / 4.0).floor();
        let io_max = self.io_hist.max_val(10.0);
        let (cpu_val_rgb, cpu_stroke, cpu_fill) = pal.metric_chart(self.summary.cpu_pct, false);
        let (ram_val_rgb, ram_stroke, ram_fill) = pal.metric_chart(self.summary.ram_pct, false);
        let (gpu_val_rgb, gpu_stroke, gpu_fill) = pal.metric_chart(self.gpu_info.vram_pct, false);
        let gpu_pct = gpu_percent(&self.gpu_info);
        let (io_val_rgb, io_stroke, io_fill) = if self.summary.total_io_bytes_per_sec >= 200 * 1024 * 1024 {
            (pal.warn_rgb, pal.warn_rgba, pal.warn_fill)
        } else {
            (ink, pal.chart_stroke, pal.chart_fill)
        };
        let kpi_cols = [
            (
                "\u{E950}",
                "CPU",
                format!("{:.1}%", self.summary.cpu_pct),
                format!("{} 核 · {} 进程", self.summary.logical_cores, self.summary.process_count),
                cpu_val_rgb,
                cpu_stroke,
                cpu_fill,
                HistKind::Cpu,
                100.0f32,
            ),
            (
                "\u{E964}",
                "内存",
                format!("{:.0}%", self.summary.ram_pct),
                if let Some(ml) = self.mem_lists {
                    format!(
                        "{} / {} · 备用 {}",
                        format_bytes_gb(self.summary.ram_used_bytes),
                        format_bytes_gb(self.summary.ram_total_bytes),
                        format_bytes_gb(ml.standby_bytes),
                    )
                } else {
                    format!(
                        "{} / {}",
                        format_bytes_gb(self.summary.ram_used_bytes),
                        format_bytes_gb(self.summary.ram_total_bytes)
                    )
                },
                ram_val_rgb,
                ram_stroke,
                ram_fill,
                HistKind::Ram,
                100.0f32,
            ),
            (
                "\u{E7F4}",
                "GPU 显存",
                gpu_pct.map_or_else(|| "—".to_string(), |pct| format!("{pct:.0}%")),
                if self.gpu_info.memory_usage_available {
                    gpu_memory_label(&self.gpu_info)
                } else {
                    "显存用量不可用".to_string()
                },
                gpu_val_rgb,
                gpu_stroke,
                gpu_fill,
                if gpu_pct.is_some() { HistKind::Gpu } else { HistKind::None },
                100.0f32,
            ),
            (
                "\u{EDA2}",
                "磁盘 I/O",
                format_rate(self.summary.total_io_bytes_per_sec),
                format!("{} 线程 · {}", self.summary.thread_count, format_uptime(self.summary.uptime_secs)),
                io_val_rgb,
                io_stroke,
                io_fill,
                HistKind::Io,
                io_max,
            ),
        ];

        for (idx, (icon, lbl, big, sub, val_rgb, stroke, fill, hist_kind, max_v)) in kpi_cols.into_iter().enumerate() {
            let rx = pad + idx as f32 * kpi_w;
            let r = RectF { x: rx, y: kpi_y, w: kpi_w, h: kpi_h };
            let hov = self.hover_hit == Some(HitId::Kpi(idx));
            if hov {
                self.surface
                    .push_rrect(r.x + 2.0, r.y + 2.0, r.w - 4.0, r.h - 4.0, 8.0 * dpi, self.subtle(0.06), 0.0, 0.0);
            }
            if idx > 0 {
                self.surface
                    .push_rrect(r.x, r.y + (10.0 * dpi).round(), 1.0, r.h - (20.0 * dpi).round(), 0.0, self.subtle(0.09), 0.0, 0.0);
            }
            let lx = r.x + if idx == 0 { 2.0 } else { (14.0 * dpi).round() };
            let ly = r.y + (5.0 * dpi).round();
            let iw = self.draw_icon(icon, (11.5 * dpi).round() as u32, lx, ly + 1.0, pal.muted, 0.95);
            self.draw_text(lbl, font_sm, 600, lx + iw + (6.0 * dpi).round(), ly, muted, 1.0);
            self.draw_text(&big, font_kpi, 700, lx, r.y + (20.0 * dpi).round(), val_rgb, 1.0);
            self.draw_text(&sub, font_xs, 400, lx, r.y + (43.0 * dpi).round(), muted, 0.88);

            let sp_w = (r.w * 0.36).min(88.0 * dpi);
            let sp_h = (r.h - (24.0 * dpi).round()).max(0.0);
            if sp_w > 32.0 * dpi && sp_h > 4.0 {
                let sp_x = r.x + r.w - sp_w - (14.0 * dpi).round();
                let sp_y = r.y + (12.0 * dpi).round();
                self.push_history_sparkline(hist_kind, sp_x, sp_y, sp_w, sp_h, max_v, 1.5 * dpi, stroke, Some(fill));
            }
            self.hit_spots.push((HitId::Kpi(idx), r));
        }

        // Thin 1px horizontal divider between KPI strip and main content
        let body_y = kpi_y + kpi_h + (6.0 * dpi).round();
        self.surface
            .push_rrect(pad, body_y, w - pad * 2.0, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);

        // ---- 3. Open Borderless Content Area
        let body_h = (h - body_y - footer_h - (2.0 * dpi).round()).max(80.0);
        let body_r = RectF {
            x: pad,
            y: body_y + 1.0,
            w: (w - pad * 2.0).max(0.0),
            h: body_h,
        };
        match self.tab {
            Tab::Processes => self.render_processes_tab(body_r),
            Tab::Performance => self.render_performance_tab(body_r),
            Tab::Startup => self.render_startup_tab(body_r),
            Tab::Services => self.render_services_tab(body_r),
            Tab::Details => self.render_details_tab(body_r),
        }

        // ---- 4. Open Borderless Bottom Action Toolbar (ZERO boxes around buttons!)
        let foot_top = h - footer_h;
        self.surface
            .push_rrect(pad, foot_top, w - pad * 2.0, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);
        let fy = foot_top + ((footer_h - (30.0 * dpi).round()) * 0.5).round();
        let bh = (30.0 * dpi).round();
        let mut ax = pad;

        let mut push_action = |this: &mut Self, id: HitId, icon: &str, label: &str, rest_rgb: [u8; 3]| {
            let icon_w = (14.0 * dpi).round();
            let text_w = this
                .text
                .get_or_rasterize(label, font_sm, 500)
                .map(|m| m.w as f32)
                .unwrap_or(52.0 * dpi);
            let bw = icon_w + text_w + (20.0 * dpi).round();
            let r = RectF { x: ax, y: fy, w: bw, h: bh };
            let hov = this.hover_hit == Some(id);
            if hov {
                this.surface
                    .push_rrect(r.x, r.y, r.w, r.h, 7.0 * dpi, this.subtle(0.10), 0.0, 0.0);
            }
            let fg = if hov { ink } else { rest_rgb };
            let ix = r.x + (8.0 * dpi).round();
            let iw = this.draw_icon(icon, (12.5 * dpi).round() as u32, ix, r.y + ((r.h - 12.5 * dpi) * 0.5).round(), fg, 1.0);
            if let Some(m) = this.text.get_or_rasterize(label, font_sm, 500) {
                this.surface.push_text_ct(
                    &m,
                    ix + iw + (6.0 * dpi).round(),
                    r.y + (r.h - m.h as f32) * 0.5,
                    fg,
                    1.0,
                );
            }
            this.hit_spots.push((id, r));
            ax += bw + (6.0 * dpi).round();
        };

        // Global RAM cleanup + borderless RAMMap dropdown chevron in calm neutral luminous ink
        push_action(self, HitId::ActCleanRam, "\u{E74D}", "一键清理内存", pal.secondary);
        {
            let chev_w = (24.0 * dpi).round();
            let chev_r = RectF {
                x: ax - (4.0 * dpi).round(),
                y: fy,
                w: chev_w,
                h: bh,
            };
            let hov = self.hover_hit == Some(HitId::ActRamMapMenu);
            if hov {
                self.surface
                    .push_rrect(chev_r.x, chev_r.y, chev_r.w, chev_r.h, 7.0 * dpi, self.subtle(0.10), 0.0, 0.0);
            }
            self.draw_icon_centered(
                "\u{E70D}",
                (10.0 * dpi).round() as u32,
                chev_r,
                if hov { ink } else { pal.secondary },
                if hov { 1.0 } else { 0.84 },
            );
            self.hit_spots.push((HitId::ActRamMapMenu, chev_r));
            ax = chev_r.x + chev_r.w + (6.0 * dpi).round();
        }

        // Right-aligned open actions: Elevate (if non-admin) + Stock TaskMgr
        let mut right_x = w - pad;
        let stock_lbl = "原生任务管理器";
        let stock_tw = self
            .text
            .get_or_rasterize(stock_lbl, font_sm, 400)
            .map(|m| m.w as f32)
            .unwrap_or(84.0 * dpi);
        let stock_w = stock_tw + (30.0 * dpi).round();
        let stock_r = RectF { x: right_x - stock_w, y: fy, w: stock_w, h: bh };
        let stock_hov = self.hover_hit == Some(HitId::ActStockTaskMgr);
        if stock_hov {
            self.surface
                .push_rrect(stock_r.x, stock_r.y, stock_r.w, stock_r.h, 7.0 * dpi, self.subtle(0.09), 0.0, 0.0);
        }
        let stock_fg = if stock_hov { ink } else { muted };
        let sx = stock_r.x + (8.0 * dpi).round();
        let siw = self.draw_icon("\u{E9D9}", (12.0 * dpi).round() as u32, sx, stock_r.y + ((stock_r.h - 12.0 * dpi) * 0.5).round(), stock_fg, 1.0);
        if let Some(m) = self.text.get_or_rasterize(stock_lbl, font_sm, 400) {
            self.surface
                .push_text_ct(&m, sx + siw + (6.0 * dpi).round(), stock_r.y + (stock_r.h - m.h as f32) * 0.5, stock_fg, 1.0);
        }
        self.hit_spots.push((HitId::ActStockTaskMgr, stock_r));
        right_x = stock_r.x - (6.0 * dpi).round();

        if !self.elevated {
            let e_lbl = "管理员提权";
            let etw = self
                .text
                .get_or_rasterize(e_lbl, font_sm, 500)
                .map(|m| m.w as f32)
                .unwrap_or(68.0 * dpi);
            let ew = etw + (30.0 * dpi).round();
            let er = RectF { x: right_x - ew, y: fy, w: ew, h: bh };
            let e_hov = self.hover_hit == Some(HitId::ActElevate);
            if e_hov {
                self.surface
                    .push_rrect(er.x, er.y, er.w, er.h, 7.0 * dpi, self.subtle(0.10), 0.0, 0.0);
            }
            let e_fg = if e_hov { ink } else { pal.secondary };
            let ex = er.x + (8.0 * dpi).round();
            let eiw = self.draw_icon("\u{E7EF}", (12.0 * dpi).round() as u32, ex, er.y + ((er.h - 12.0 * dpi) * 0.5).round(), e_fg, 1.0);
            if let Some(m) = self.text.get_or_rasterize(e_lbl, font_sm, 500) {
                self.surface.push_text_ct(
                    &m,
                    ex + eiw + (6.0 * dpi).round(),
                    er.y + (er.h - m.h as f32) * 0.5,
                    e_fg,
                    1.0,
                );
            }
            self.hit_spots.push((HitId::ActElevate, er));
            right_x = er.x - (8.0 * dpi).round();
        }

        // Inline status message (muted green/coral ONLY for transient feedback), selected path, or right-click hint
        if right_x > ax + (40.0 * dpi) {
            if let Some((ref msg, is_err, _)) = self.status_msg {
                let msg_copy = truncate_str(msg, 56);
                let scol = if is_err { pal.crit_rgb } else { pal.ok_rgb };
                self.draw_text(&msg_copy, font_sm, 500, ax + (10.0 * dpi).round(), fy + (7.0 * dpi).round(), scol, 1.0);
            } else if let Some(pid) = self.selection.as_deref().and_then(Selection::primary_pid) {
                if let Some((_, Some(ref pth))) = self.selected_path_cache.as_ref().filter(|(p, _)| *p == pid) {
                    let s = format!("右键操作  ·  {}", truncate_str(pth, 56));
                    self.draw_text(&s, font_xs, 400, ax + (10.0 * dpi).round(), fy + (8.0 * dpi).round(), muted, 0.85);
                } else {
                    self.draw_text(
                        "右键行可释放内存 · 效能模式 · 打开位置 · 结束任务",
                        font_xs,
                        400,
                        ax + (10.0 * dpi).round(),
                        fy + (8.0 * dpi).round(),
                        muted,
                        0.78,
                    );
                }
            } else {
                let hint = match self.tab {
                    Tab::Processes => "右键进程可操作 · 点 ▾ 或右键「一键清理内存」可选 RAMMap 深度清理",
                    Tab::Details => "右键进程可调优先级 · 暂停/恢复 · 复制路径 · 结束进程树",
                    Tab::Startup => "右键启动项可快速切换启用 / 禁用",
                    Tab::Services => "右键服务项可快速启动或停止服务",
                    Tab::Performance => "每 1 秒实时刷新 · 60 秒硬件遥测历史",
                };
                self.draw_text(hint, font_xs, 400, ax + (10.0 * dpi).round(), fy + (8.0 * dpi).round(), muted, 0.78);
            }
        }

        // ---- 5. Floating Liquid Glass Context Menu (rendered above all layers)
        self.render_context_menu(w, h);

        if self.surface.present(&[plate], self.backdrop.as_ref()).is_err() {
            // If `GlassSurface::present` recovered from a D3D11 device reset, the old SharedBackdrop
            // SRV belonged to the lost device — re-upload backdrop on the fresh device and retry once.
            self.backdrop = None;
            self.refresh_wallpaper_backdrop(true);
            let (rwx, rwy) = self.surface.origin();
            let (rbd_xform, rhas_bd) = match self.backdrop.as_ref() {
                Some(b) => (b.xform_for_window(rwx, rwy), 1.0),
                None => ([0.0, 0.0, 1.0, 1.0], 0.0),
            };
            plate.bd_xform = rbd_xform;
            plate.has_backdrop = rhas_bd;
            let _ = self.surface.present(&[plate], self.backdrop.as_ref());
        }
    }

    fn render_context_menu(&mut self, win_w: f32, win_h: f32) {
        let Some(menu) = self.ctx_menu.as_ref() else {
            return;
        };
        let dpi = self.dpi;
        let items = menu.items.clone();
        let pad_x = (6.0 * dpi).round();
        let pad_y = (6.0 * dpi).round();
        let row_h = if items.len() >= 9 {
            (28.0 * dpi).round()
        } else {
            (32.0 * dpi).round()
        };
        let sep_h = (8.0 * dpi).round();
        let font_sm = (12.0 * dpi).round() as u32;
        let max_label_w = items
            .iter()
            .filter_map(|it| self.text.get_or_rasterize(&it.label, font_sm, 400).map(|m| m.w as f32))
            .fold(0.0f32, f32::max);
        let menu_w = (max_label_w + (54.0 * dpi).round()).max((176.0 * dpi).round());
        let menu_h = pad_y * 2.0
            + items.len() as f32 * row_h
            + items.iter().filter(|i| i.separator_before).count() as f32 * sep_h;

        let (mx, my) = clamp_context_menu_pos(menu.x, menu.y, menu_w, menu_h, win_w, win_h, 8.0 * dpi);

        // Soft grounded elevation shadow + frosted obsidian / alabaster glass floating card
        let pal = self.palette();
        let sh = (10.0 * dpi).round();
        self.surface.push_rrect(
            mx - sh * 0.35,
            my + (4.0 * dpi).round(),
            menu_w + sh * 0.7,
            menu_h + sh * 0.45,
            13.0 * dpi,
            pal.menu_shadow,
            0.0,
            0.0,
        );
        self.surface
            .push_rrect(mx, my, menu_w, menu_h, 11.0 * dpi, pal.menu_bg, 1.0, pal.menu_border_a);

        let ink = pal.ink;
        let ico_px = (12.5 * dpi).round() as u32;
        let mut cy = my + pad_y;

        for item in items {
            if item.separator_before {
                self.surface.push_rrect(
                    mx + (12.0 * dpi).round(),
                    cy + (sep_h * 0.5).round(),
                    menu_w - (24.0 * dpi).round(),
                    1.0,
                    0.0,
                    self.subtle(0.11),
                    0.0,
                    0.0,
                );
                cy += sep_h;
            }
            let r = RectF {
                x: mx + pad_x,
                y: cy,
                w: menu_w - pad_x * 2.0,
                h: row_h,
            };
            let hit_id = HitId::CtxAction(item.cmd);
            let hov = self.hover_hit == Some(hit_id);
            if hov {
                let hbg = if item.danger {
                    pal.menu_danger_bg
                } else {
                    pal.menu_hover_bg
                };
                self.surface.push_rrect(r.x, r.y, r.w, r.h, 7.0 * dpi, hbg, 0.0, 0.0);
            }
            let col = if hov {
                [255, 255, 255]
            } else if item.danger {
                pal.menu_danger_rgb
            } else {
                ink
            };
            let ix = r.x + (10.0 * dpi).round();
            let iw = self.draw_icon(item.icon, ico_px, ix, r.y + ((r.h - ico_px as f32) * 0.5).round(), col, 1.0);
            if let Some(m) = self.text.get_or_rasterize(&item.label, font_sm, 500) {
                self.surface.push_text_ct(
                    &m,
                    ix + iw + (8.0 * dpi).round(),
                    r.y + (r.h - m.h as f32) * 0.5,
                    col,
                    1.0,
                );
            }
            self.hit_spots.push((hit_id, r));
            cy += row_h;
        }
    }

    fn render_processes_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (32.0 * dpi).round();
        let row_h = (30.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = (body.w - sb_w).max(0.0);

        let cols = [
            (SortCol::Name, "名称", 0.40, false),
            (SortCol::Pid, "PID", 0.08, true),
            (SortCol::Cpu, "CPU", 0.13, true),
            (SortCol::Memory, "内存", 0.15, true),
            (SortCol::Io, "磁盘", 0.14, true),
            (SortCol::Threads, "线程", 0.10, true),
        ];

        let font_hdr = (11.5 * dpi).round() as u32;
        let font_sec = (11.5 * dpi).round() as u32;
        let font_row = (12.0 * dpi).round() as u32;
        let pal = self.palette();
        let ink = pal.ink;
        let muted = pal.muted;

        // Column headers (borderless on open glass + 1px bottom hairline)
        let mut cx = body.x;
        for (col, label, frac, align_r) in cols {
            let cw = (inner_w * frac).floor();
            let hr = RectF { x: cx, y: body.y, w: cw, h: hdr_h };
            if self.hover_hit == Some(HitId::Sort(col)) {
                self.surface
                    .push_rrect(hr.x + 2.0, hr.y + 4.0, hr.w - 4.0, hr.h - 8.0, 5.0 * dpi, self.subtle(0.08), 0.0, 0.0);
            }
            let txt = if self.sort_col == col {
                format!("{label} {}", if self.sort_desc { "▼" } else { "▲" })
            } else {
                label.to_string()
            };
            let hcol = if self.sort_col == col { ink } else { muted };
            let hy = hr.y + ((hr.h - 14.0 * dpi) * 0.5).round();
            if align_r {
                self.draw_text_right(&txt, font_hdr, 600, hr.x + hr.w - (10.0 * dpi).round(), hy, hcol, 1.0);
            } else {
                self.draw_text(&txt, font_hdr, 600, hr.x + (6.0 * dpi).round(), hy, hcol, 1.0);
            }
            self.hit_spots.push((HitId::Sort(col), hr));
            cx += cw;
        }
        self.surface
            .push_rrect(body.x, body.y + hdr_h, body.w, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);

        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + 2.0,
            w: body.w,
            h: (body.h - hdr_h - (6.0 * dpi).round()).max(1.0),
        };
        let selected_row = self.prepare_table(list_r, row_h, self.rows.len());

        let mem_heat_cap = (self.summary.ram_total_bytes / 6).clamp(512 * 1024 * 1024, 3 * 1024 * 1024 * 1024) as f32;
        let vis = self.viewport.visible_rows();
        let bar_h = (2.0 * dpi).round().max(2.0);
        let rows_snapshot: Vec<ProcRow> = (vis.first..vis.end)
            .filter_map(|i| self.rows.get(i).cloned())
            .collect();

        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for (offset, row) in rows_snapshot.into_iter().enumerate() {
            let row_idx = vis.first + offset;
            let ry = list_r.y + self.viewport.row_y(row_idx);

            match row {
                ProcRow::Section { category, group_count } => {
                    let sec_txt = format!("{} ({group_count})", category.label());
                    let ty = ry + ((row_h - 14.0 * dpi) * 0.5).round();
                    let sec_col = match category {
                        ProcessCategory::App => pal.secondary,
                        ProcessCategory::Background | ProcessCategory::Windows => muted,
                    };
                    let sw = self.draw_text(&sec_txt, font_sec, 600, body.x + (6.0 * dpi).round(), ty, sec_col, 0.95);
                    let lx = body.x + (14.0 * dpi).round() + sw;
                    if lx < body.x + inner_w - (12.0 * dpi) {
                        self.surface.push_rrect(
                            lx,
                            ry + (row_h * 0.5).round(),
                            body.x + inner_w - lx - (8.0 * dpi).round(),
                            1.0,
                            0.0,
                            self.subtle(0.08),
                            0.0,
                            0.0,
                        );
                    }
                }
                ProcRow::Group { group_idx } => {
                    let Some(g) = self.groups.get(group_idx).cloned() else { continue };
                    let selected = selected_row == Some(row_idx);
                    let hovered = self.hover_row == Some(row_idx);
                    if selected || hovered {
                        let bg = if selected {
                            pal.selected_row_bg
                        } else {
                            self.subtle(0.07)
                        };
                        self.surface
                            .push_rrect(list_r.x, ry + 1.0, inner_w, row_h - 2.0, 6.0 * dpi, bg, 0.0, 0.0);
                        if selected {
                            let ind_w = (2.5 * dpi).round().max(2.0);
                            let ind_h = (row_h * 0.56).round();
                            self.surface.push_rrect(
                                list_r.x + 1.0,
                                ry + (row_h - ind_h) * 0.5,
                                ind_w,
                                ind_h,
                                ind_w * 0.5,
                                pal.accent_rgba,
                                0.0,
                                0.0,
                            );
                        }
                    }

                    let mut rx = body.x;
                    let ty = ry + ((row_h - 15.0 * dpi) * 0.5).round();
                    let w0 = (inner_w * cols[0].2).floor();

                    // Expand/collapse chevron for multi-process groups
                    let chev_x = rx + (4.0 * dpi).round();
                    let chev_w = (18.0 * dpi).round();
                    if g.member_indices.len() > 1 {
                        let expanded = self.expanded_groups.contains(&g.key);
                        let cr = RectF { x: chev_x, y: ry, w: chev_w, h: row_h };
                        self.draw_icon_centered(
                            if expanded { "\u{E70D}" } else { "\u{E76C}" },
                            (9.5 * dpi).round() as u32,
                            cr,
                            muted,
                            0.92,
                        );
                        self.chevron_rects.push((g.key.clone(), cr));
                    }

                    // Real extracted 16x16 Windows app icon (or clean Fluent fallback)
                    let ico_x = chev_x + chev_w + (2.0 * dpi).round();
                    let ico_sz = (16.0 * dpi).round();
                    let ico_y = ry + ((row_h - ico_sz) * 0.5).round();
                    if let Some((ikey, pm)) = self.group_icon(&g, ico_sz as u32) {
                        self.surface.push_pixmap(ikey, &pm, ico_x, ico_y, ico_sz, ico_sz, 1.0, 0.0);
                    } else {
                        let fallback = match g.category {
                            ProcessCategory::Windows => "\u{E713}",
                            _ => "\u{E756}",
                        };
                        self.draw_icon(fallback, (13.0 * dpi).round() as u32, ico_x + 1.0, ico_y + 1.0, muted, 0.85);
                    }

                    let name_x = ico_x + ico_sz + (8.0 * dpi).round();
                    let label = if g.member_indices.len() > 1 {
                        format!("{} ({})", truncate_str(&g.display_name, 26), g.member_indices.len())
                    } else {
                        truncate_str(&g.display_name, 30)
                    };
                    self.draw_text(
                        &label,
                        font_row,
                        if g.category == ProcessCategory::App || selected { 600 } else { 400 },
                        name_x,
                        ty,
                        if selected { pal.selected_ink } else { ink },
                        1.0,
                    );
                    rx += w0;

                    // PID (blank or primary when grouped with >1 children)
                    let w1 = (inner_w * cols[1].2).floor();
                    let pid_s = if g.member_indices.len() > 1 {
                        format!("×{}", g.member_indices.len())
                    } else {
                        g.primary_pid.to_string()
                    };
                    self.draw_text_right(&pid_s, font_row, 400, rx + w1 - (10.0 * dpi).round(), ty, muted, 0.85);
                    rx += w1;

                    // CPU % + subtle neutral micro-bar (shifts to amber/coral ONLY at >= 80% / >= 92%)
                    let w2 = (inner_w * cols[2].2).floor();
                    let bar_y = ry + row_h - (4.0 * dpi).round();
                    let (cpu_col, cpu_bar_col) = pal.metric_bar(g.total_cpu_pct);
                    if g.total_cpu_pct >= 0.4 {
                        let bw = (w2 - 18.0 * dpi).max(20.0 * dpi);
                        let fw = (bw * (g.total_cpu_pct / 60.0).clamp(0.06, 1.0)).max(bar_h);
                        self.surface.push_rrect(
                            rx + w2 - (10.0 * dpi).round() - fw,
                            bar_y,
                            fw,
                            bar_h,
                            bar_h * 0.5,
                            cpu_bar_col,
                            0.0,
                            0.0,
                        );
                    }
                    self.draw_text_right(
                        &format!("{:.1}%", g.total_cpu_pct),
                        font_row,
                        if g.total_cpu_pct >= 5.0 { 600 } else { 400 },
                        rx + w2 - (10.0 * dpi).round(),
                        ty,
                        cpu_col,
                        1.0,
                    );
                    rx += w2;

                    // Memory + subtle neutral micro-bar (shifts to amber/coral ONLY under heavy footprint)
                    let w3 = (inner_w * cols[3].2).floor();
                    let m_frac = (g.total_working_set_bytes as f32 / mem_heat_cap).clamp(0.0, 1.0);
                    let m_sys_pct = if self.summary.ram_total_bytes > 0 {
                        (g.total_working_set_bytes as f64 / self.summary.ram_total_bytes as f64 * 100.0) as f32
                    } else {
                        0.0
                    };
                    let (mem_col, mem_bar_col) = pal.metric_bar(m_sys_pct);
                    if m_frac >= 0.03 {
                        let bw = (w3 - 18.0 * dpi).max(24.0 * dpi);
                        let fw = (bw * m_frac).max(bar_h);
                        self.surface.push_rrect(
                            rx + w3 - (10.0 * dpi).round() - fw,
                            bar_y,
                            fw,
                            bar_h,
                            bar_h * 0.5,
                            mem_bar_col,
                            0.0,
                            0.0,
                        );
                    }
                    self.draw_text_right(
                        &format_bytes_mb(g.total_working_set_bytes),
                        font_row,
                        400,
                        rx + w3 - (10.0 * dpi).round(),
                        ty,
                        mem_col,
                        1.0,
                    );
                    rx += w3;

                    // Disk I/O (calm neutral ink when active; amber only under sustained heavy throughput)
                    let w4 = (inner_w * cols[4].2).floor();
                    let io_col = if g.total_io_bytes_per_sec >= 200 * 1024 * 1024 {
                        pal.warn_rgb
                    } else if g.total_io_bytes_per_sec >= 1024 * 1024 {
                        ink
                    } else {
                        muted
                    };
                    self.draw_text_right(
                        &format_rate(g.total_io_bytes_per_sec),
                        font_row,
                        if g.total_io_bytes_per_sec >= 1024 * 1024 { 500 } else { 400 },
                        rx + w4 - (10.0 * dpi).round(),
                        ty,
                        io_col,
                        1.0,
                    );
                    rx += w4;

                    // Threads
                    let w5 = (inner_w * cols[5].2).floor();
                    self.draw_text_right(
                        &g.total_threads.to_string(),
                        font_row,
                        400,
                        rx + w5 - (10.0 * dpi).round(),
                        ty,
                        muted,
                        0.9,
                    );
                }
                ProcRow::Child { proc_idx } => {
                    let Some(p) = self.processes.get(proc_idx).cloned() else { continue };
                    let selected = selected_row == Some(row_idx);
                    let hovered = self.hover_row == Some(row_idx);
                    if selected || hovered {
                        let bg = if selected {
                            pal.selected_child_bg
                        } else {
                            self.subtle(0.06)
                        };
                        self.surface
                            .push_rrect(list_r.x + (18.0 * dpi).round(), ry + 1.0, inner_w - (18.0 * dpi).round(), row_h - 2.0, 5.0 * dpi, bg, 0.0, 0.0);
                        if selected {
                            let ind_w = (2.0 * dpi).round().max(2.0);
                            let ind_h = (row_h * 0.52).round();
                            self.surface.push_rrect(
                                list_r.x + (19.0 * dpi).round(),
                                ry + (row_h - ind_h) * 0.5,
                                ind_w,
                                ind_h,
                                ind_w * 0.5,
                                pal.accent_rgba,
                                0.0,
                                0.0,
                            );
                        }
                    }
                    let mut rx = body.x;
                    let ty = ry + ((row_h - 14.0 * dpi) * 0.5).round();
                    let w0 = (inner_w * cols[0].2).floor();
                    // Subtle tree guide line
                    self.surface.push_rrect(
                        rx + (26.0 * dpi).round(),
                        ry,
                        1.0,
                        row_h,
                        0.0,
                        self.subtle(0.11),
                        0.0,
                        0.0,
                    );
                    self.draw_text(
                        &format!("{}  (PID {})", truncate_str(&p.name, 26), p.pid),
                        (11.5 * dpi).round() as u32,
                        400,
                        rx + (38.0 * dpi).round(),
                        ty,
                        if selected { pal.selected_ink } else { muted },
                        0.95,
                    );
                    rx += w0;

                    let w1 = (inner_w * cols[1].2).floor();
                    self.draw_text_right(&p.pid.to_string(), (11.5 * dpi).round() as u32, 400, rx + w1 - (10.0 * dpi).round(), ty, muted, 0.85);
                    rx += w1;

                    let w2 = (inner_w * cols[2].2).floor();
                    self.draw_text_right(&format!("{:.1}%", p.cpu_pct), (11.5 * dpi).round() as u32, 400, rx + w2 - (10.0 * dpi).round(), ty, muted, 0.95);
                    rx += w2;

                    let w3 = (inner_w * cols[3].2).floor();
                    self.draw_text_right(&format_bytes_mb(p.working_set_bytes), (11.5 * dpi).round() as u32, 400, rx + w3 - (10.0 * dpi).round(), ty, muted, 0.95);
                    rx += w3;

                    let w4 = (inner_w * cols[4].2).floor();
                    self.draw_text_right(&format_rate(p.io_bytes_per_sec), (11.5 * dpi).round() as u32, 400, rx + w4 - (10.0 * dpi).round(), ty, muted, 0.85);
                    rx += w4;

                    let w5 = (inner_w * cols[5].2).floor();
                    self.draw_text_right(&p.threads.to_string(), (11.5 * dpi).round() as u32, 400, rx + w5 - (10.0 * dpi).round(), ty, muted, 0.85);
                }
            }
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_performance_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let Some(layout) = compute_perf_quad_layout(body, dpi) else {
            return;
        };
        let pad = layout.pad;
        let gap = layout.gap;
        let cw = layout.cw;
        let ch = layout.ch;
        let pal = self.palette();
        let ink = pal.ink;
        let muted = pal.muted;
        let font_t = (13.5 * dpi).round() as u32;
        let font_s = (11.0 * dpi).round() as u32;
        let font_axis = (10.0 * dpi).round() as u32;
        let io_max = self.io_hist.max_val(10.0);

        // Open 2x2 quadrants separated by thin hairlines (no heavy box borders!)
        let v_div_h = (body.h - pad * 2.0).max(0.0);
        if v_div_h > 0.0 {
            self.surface.push_rrect(
                body.x + cw + (gap * 0.5).round(),
                body.y + pad,
                1.0,
                v_div_h,
                0.0,
                self.subtle(0.09),
                0.0,
                0.0,
            );
        }
        if body.w > 0.0 {
            self.surface.push_rrect(
                body.x,
                body.y + pad + ch + (gap * 0.5).round(),
                body.w,
                1.0,
                0.0,
                self.subtle(0.09),
                0.0,
                0.0,
            );
        }

        let (cpu_val_rgb, cpu_stroke, cpu_fill) = pal.metric_chart(self.summary.cpu_pct, true);
        let (ram_val_rgb, ram_stroke, ram_fill) = pal.metric_chart(self.summary.ram_pct, true);
        let (gpu_val_rgb, gpu_stroke, gpu_fill) = pal.metric_chart(self.gpu_info.vram_pct, true);
        let gpu_pct = gpu_percent(&self.gpu_info);
        let mut gpu_value = gpu_memory_label(&self.gpu_info);
        let mut adapter = truncate_str(&self.gpu_info.adapter_name, 34);
        if let Some(pct) = gpu_pct {
            gpu_value.push_str(&format!(" ({pct:.1}%)"));
            adapter.push_str(&format!(" · 共享已用 {}", format_bytes_mb(self.gpu_info.shared_used_bytes)));
        }
        let (io_val_rgb, io_stroke, io_fill) = if self.summary.total_io_bytes_per_sec >= 200 * 1024 * 1024 {
            (pal.warn_rgb, pal.warn_rgba, pal.warn_fill)
        } else {
            (ink, pal.chart_stroke, pal.chart_fill_lg)
        };

        let quads = [
            (
                "\u{E950}",
                "CPU 实时利用率",
                format!("{:.1}%", self.summary.cpu_pct),
                format!(
                    "{} 核心 · {} 进程 · {} 线程 · {} 句柄",
                    self.summary.logical_cores,
                    self.summary.process_count,
                    self.summary.thread_count,
                    self.summary.handle_count
                ),
                "100%",
                "50%",
                "0%",
                cpu_val_rgb,
                cpu_stroke,
                cpu_fill,
                HistKind::Cpu,
                100.0f32,
            ),
            (
                "\u{E964}",
                "物理内存",
                format!(
                    "{} / {} ({:.1}%)",
                    format_bytes_gb(self.summary.ram_used_bytes),
                    format_bytes_gb(self.summary.ram_total_bytes),
                    self.summary.ram_pct
                ),
                format!(
                    "可用 {} · 提交 {} / {}",
                    format_bytes_gb(self.summary.ram_total_bytes.saturating_sub(self.summary.ram_used_bytes)),
                    format_bytes_gb(self.summary.commit_used_bytes),
                    format_bytes_gb(self.summary.commit_limit_bytes)
                ),
                "100%",
                "50%",
                "0%",
                ram_val_rgb,
                ram_stroke,
                ram_fill,
                HistKind::Ram,
                100.0f32,
            ),
            (
                "\u{E7F4}",
                "GPU 显存",
                gpu_value,
                adapter,
                "100%",
                "50%",
                "0%",
                gpu_val_rgb,
                gpu_stroke,
                gpu_fill,
                if gpu_pct.is_some() { HistKind::Gpu } else { HistKind::None },
                100.0f32,
            ),
            (
                "\u{EDA2}",
                "磁盘与网络 I/O",
                format_rate(self.summary.total_io_bytes_per_sec),
                format!(
                    "网络 ↓{} ↑{} · 60s 峰值 {:.1} MB/s · {}",
                    format_rate(self.net_info.rx_bytes_per_sec),
                    format_rate(self.net_info.tx_bytes_per_sec),
                    self.io_hist.max_val(0.0),
                    format_uptime(self.summary.uptime_secs)
                ),
                "峰值",
                "50%",
                "0",
                io_val_rgb,
                io_stroke,
                io_fill,
                HistKind::Io,
                io_max,
            ),
        ];

        for (i, (icon, title, val, sub, y_top, y_mid, y_bot, val_rgb, stroke, fill, hist_kind, max_v)) in
            quads.into_iter().enumerate()
        {
            let col = (i % 2) as f32;
            let row = (i / 2) as f32;
            let x = body.x + col * (cw + gap);
            let y = body.y + pad + row * (ch + gap);
            let iw = self.draw_icon(icon, (13.0 * dpi).round() as u32, x + 2.0, y + (4.0 * dpi).round(), pal.secondary, 0.92);
            self.draw_text(title, font_t, 600, x + iw + (9.0 * dpi).round(), y + (2.0 * dpi).round(), ink, 1.0);
            self.draw_text_right(&val, font_t, 700, x + cw - (4.0 * dpi).round(), y + (2.0 * dpi).round(), val_rgb, 1.0);
            self.draw_text(&sub, font_s, 400, x + 2.0, y + (24.0 * dpi).round(), muted, 0.92);
            if self.hist_slice(hist_kind).is_empty() {
                continue;
            }

            let axis_w = layout.axis_w;
            let gw = layout.chart_w;
            let gh = layout.chart_h;
            if gw < 8.0 || gh < 8.0 {
                continue;
            }
            let gx = x + axis_w;
            let gy = y + (46.0 * dpi).round();

            self.draw_text_right(y_top, font_axis, 400, gx - (6.0 * dpi).round(), gy - 2.0, muted, 0.78);
            self.draw_text_right(y_mid, font_axis, 400, gx - (6.0 * dpi).round(), gy + gh * 0.5 - (6.0 * dpi).round(), muted, 0.78);
            self.draw_text_right(y_bot, font_axis, 400, gx - (6.0 * dpi).round(), gy + gh - (11.0 * dpi).round(), muted, 0.78);

            for frac in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
                let ly = (gy + gh * frac).round();
                self.surface
                    .push_rrect(gx, ly, gw, 1.0, 0.0, self.subtle(if frac == 0.0 || frac == 1.0 { 0.13 } else { 0.06 }), 0.0, 0.0);
            }
            let last_v = self.push_history_sparkline(
                hist_kind,
                gx,
                gy + 1.0,
                gw,
                gh - 2.0,
                max_v,
                2.0 * dpi,
                stroke,
                Some(fill),
            );
            if let Some(last_v) = last_v {
                let ny = chart_point_y(gy, gh, last_v, max_v);
                let glow = (10.0 * dpi).round();
                let dot = (5.0 * dpi).round();
                self.surface
                    .push_glow(gx + gw - glow * 0.5, ny - glow * 0.5, glow, glow, [stroke[0], stroke[1], stroke[2], 0.45]);
                self.surface.push_rrect(
                    gx + gw - dot * 0.5,
                    ny - dot * 0.5,
                    dot,
                    dot,
                    dot * 0.5,
                    pal.chart_dot,
                    0.0,
                    0.0,
                );
            }
        }
    }

    fn render_startup_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (32.0 * dpi).round();
        let row_h = (32.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = (body.w - sb_w).max(0.0);
        let pal = self.palette();
        let ink = pal.ink;
        let muted = pal.muted;
        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = (12.0 * dpi).round() as u32;

        let hy = body.y + ((hdr_h - 14.0 * dpi) * 0.5).round();
        self.draw_text("启动项名称", font_hdr, 600, body.x + (6.0 * dpi).round(), hy, muted, 1.0);
        self.draw_text("作用域", font_hdr, 600, body.x + (inner_w * 0.27).round(), hy, muted, 1.0);
        self.draw_text("状态", font_hdr, 600, body.x + (inner_w * 0.37).round(), hy, muted, 1.0);
        self.draw_text("启动命令", font_hdr, 600, body.x + (inner_w * 0.48).round(), hy, muted, 1.0);
        self.surface
            .push_rrect(body.x, body.y + hdr_h, body.w, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);

        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + 2.0,
            w: body.w,
            h: (body.h - hdr_h - (6.0 * dpi).round()).max(1.0),
        };
        let selected_row = self.prepare_table(list_r, row_h, self.filtered_startup.len());

        let vis = self.viewport.visible_rows();
        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for row_idx in vis.first..vis.end {
            let Some(&idx) = self.filtered_startup.get(row_idx) else { continue };
            let Some(item) = self.startup_items.get(idx).cloned() else { continue };
            let ry = list_r.y + self.viewport.row_y(row_idx);
            let selected = selected_row == Some(row_idx);
            let hovered = self.hover_row == Some(row_idx);
            if selected || hovered {
                let bg = if selected { pal.selected_row_bg } else { self.subtle(0.07) };
                self.surface
                    .push_rrect(list_r.x, ry + 1.0, inner_w, row_h - 2.0, 6.0 * dpi, bg, 0.0, 0.0);
                if selected {
                    let ind_w = (2.5 * dpi).round().max(2.0);
                    let ind_h = (row_h * 0.56).round();
                    self.surface.push_rrect(
                        list_r.x + 1.0,
                        ry + (row_h - ind_h) * 0.5,
                        ind_w,
                        ind_h,
                        ind_w * 0.5,
                        pal.accent_rgba,
                        0.0,
                        0.0,
                    );
                }
            }
            let ty = ry + ((row_h - 15.0 * dpi) * 0.5).round();
            self.draw_text(
                &truncate_str(&item.name, 25),
                font_row,
                500,
                body.x + (6.0 * dpi).round(),
                ty,
                if selected { pal.selected_ink } else { ink },
                1.0,
            );
            let scope_s = match item.scope {
                StartupScope::CurrentUser => "当前用户",
                StartupScope::LocalMachine => "本机系统",
            };
            self.draw_text(scope_s, font_row, 400, body.x + (inner_w * 0.27).round(), ty, muted, 1.0);
            let dot_sz = (6.0 * dpi).round();
            let sx = body.x + (inner_w * 0.37).round();
            let (dot_col, st_s, st_col) = if item.enabled {
                (pal.ok_rgba, "已启用", pal.secondary)
            } else {
                (self.subtle(0.28), "已禁用", muted)
            };
            self.surface
                .push_rrect(sx, ry + (row_h - dot_sz) * 0.5, dot_sz, dot_sz, dot_sz * 0.5, dot_col, 0.0, 0.0);
            self.draw_text(st_s, font_row, 500, sx + dot_sz + (6.0 * dpi).round(), ty, st_col, 1.0);
            self.draw_text(&truncate_str(&item.command, 56), (11.0 * dpi).round() as u32, 400, body.x + (inner_w * 0.48).round(), ty + 1.0, muted, 0.9);
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_services_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (32.0 * dpi).round();
        let row_h = (30.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = (body.w - sb_w).max(0.0);
        let pal = self.palette();
        let ink = pal.ink;
        let muted = pal.muted;
        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = (12.0 * dpi).round() as u32;

        let hy = body.y + ((hdr_h - 14.0 * dpi) * 0.5).round();
        self.draw_text("服务名称", font_hdr, 600, body.x + (6.0 * dpi).round(), hy, muted, 1.0);
        self.draw_text("PID", font_hdr, 600, body.x + (inner_w * 0.27).round(), hy, muted, 1.0);
        self.draw_text("状态", font_hdr, 600, body.x + (inner_w * 0.36).round(), hy, muted, 1.0);
        self.draw_text("显示描述", font_hdr, 600, body.x + (inner_w * 0.48).round(), hy, muted, 1.0);
        self.surface
            .push_rrect(body.x, body.y + hdr_h, body.w, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);

        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + 2.0,
            w: body.w,
            h: (body.h - hdr_h - (6.0 * dpi).round()).max(1.0),
        };
        let selected_row = self.prepare_table(list_r, row_h, self.filtered_services.len());

        let vis = self.viewport.visible_rows();
        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for row_idx in vis.first..vis.end {
            let Some(&idx) = self.filtered_services.get(row_idx) else { continue };
            let Some(svc) = self.services.get(idx).cloned() else { continue };
            let ry = list_r.y + self.viewport.row_y(row_idx);
            let selected = selected_row == Some(row_idx);
            let hovered = self.hover_row == Some(row_idx);
            if selected || hovered {
                let bg = if selected { pal.selected_row_bg } else { self.subtle(0.07) };
                self.surface
                    .push_rrect(list_r.x, ry + 1.0, inner_w, row_h - 2.0, 6.0 * dpi, bg, 0.0, 0.0);
                if selected {
                    let ind_w = (2.5 * dpi).round().max(2.0);
                    let ind_h = (row_h * 0.56).round();
                    self.surface.push_rrect(
                        list_r.x + 1.0,
                        ry + (row_h - ind_h) * 0.5,
                        ind_w,
                        ind_h,
                        ind_w * 0.5,
                        pal.accent_rgba,
                        0.0,
                        0.0,
                    );
                }
            }
            let ty = ry + ((row_h - 15.0 * dpi) * 0.5).round();
            self.draw_text(
                &truncate_str(&svc.name, 26),
                font_row,
                500,
                body.x + (6.0 * dpi).round(),
                ty,
                if selected { pal.selected_ink } else { ink },
                1.0,
            );
            let pid_s = if svc.pid > 0 { svc.pid.to_string() } else { "—".to_string() };
            self.draw_text(&pid_s, font_row, 400, body.x + (inner_w * 0.27).round(), ty, muted, 1.0);
            let dot_sz = (6.0 * dpi).round();
            let sx = body.x + (inner_w * 0.36).round();
            let (dot_col, st_col) = match svc.state {
                ServiceState::Running => (pal.ok_rgba, pal.secondary),
                ServiceState::Stopped => (self.subtle(0.28), muted),
                ServiceState::Paused | ServiceState::Pending => (pal.warn_rgba, pal.warn_rgb),
            };
            self.surface
                .push_rrect(sx, ry + (row_h - dot_sz) * 0.5, dot_sz, dot_sz, dot_sz * 0.5, dot_col, 0.0, 0.0);
            self.draw_text(svc.state.label(), font_row, 500, sx + dot_sz + (6.0 * dpi).round(), ty, st_col, 1.0);
            self.draw_text(&truncate_str(&svc.display_name, 48), (11.5 * dpi).round() as u32, 400, body.x + (inner_w * 0.48).round(), ty, muted, 0.92);
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_details_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (32.0 * dpi).round();
        let row_h = (28.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = (body.w - sb_w).max(0.0);

        let cols = [
            (SortCol::Name, "名称", 0.21, false),
            (SortCol::Pid, "PID", 0.07, true),
            (SortCol::Priority, "优先级", 0.09, false),
            (SortCol::Cpu, "CPU", 0.08, true),
            (SortCol::Memory, "内存", 0.11, true),
            (SortCol::Threads, "线程", 0.07, true),
            (SortCol::Path, "映像路径", 0.37, false),
        ];

        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = (11.5 * dpi).round() as u32;
        let font_path = (11.0 * dpi).round() as u32;
        let pal = self.palette();
        let ink = pal.ink;
        let muted = pal.muted;

        let mut cx = body.x;
        for (col, label, frac, align_r) in cols {
            let cw = (inner_w * frac).floor();
            let hr = RectF { x: cx, y: body.y, w: cw, h: hdr_h };
            if self.hover_hit == Some(HitId::Sort(col)) {
                self.surface
                    .push_rrect(hr.x + 2.0, hr.y + 4.0, hr.w - 4.0, hr.h - 8.0, 5.0 * dpi, self.subtle(0.08), 0.0, 0.0);
            }
            let txt = if self.sort_col == col {
                format!("{label} {}", if self.sort_desc { "▼" } else { "▲" })
            } else {
                label.to_string()
            };
            let hcol = if self.sort_col == col { ink } else { muted };
            let hy = hr.y + ((hr.h - 14.0 * dpi) * 0.5).round();
            if align_r {
                self.draw_text_right(&txt, font_hdr, 600, hr.x + hr.w - (10.0 * dpi).round(), hy, hcol, 1.0);
            } else {
                self.draw_text(&txt, font_hdr, 600, hr.x + (8.0 * dpi).round(), hy, hcol, 1.0);
            }
            self.hit_spots.push((HitId::Sort(col), hr));
            cx += cw;
        }
        self.surface
            .push_rrect(body.x, body.y + hdr_h, body.w, 1.0, 0.0, self.subtle(0.10), 0.0, 0.0);

        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + 2.0,
            w: body.w,
            h: (body.h - hdr_h - (6.0 * dpi).round()).max(1.0),
        };
        let selected_row = self.prepare_table(list_r, row_h, self.filtered_details.len());

        let mem_heat_cap = (self.summary.ram_total_bytes / 6).clamp(512 * 1024 * 1024, 3 * 1024 * 1024 * 1024) as f32;
        let vis = self.viewport.visible_rows();
        let bar_h = (2.0 * dpi).round().max(2.0);
        let vis_procs: Vec<(usize, ProcessEntry)> = (vis.first..vis.end)
            .filter_map(|row_idx| {
                let &proc_idx = self.filtered_details.get(row_idx)?;
                let proc_entry = self.processes.get(proc_idx)?.clone();
                Some((row_idx, proc_entry))
            })
            .collect();

        // Lazily populate / 3s-refresh priority & exe_path ONLY for currently visible rows.
        for (_, p) in &vis_procs {
            self.ensure_detail_meta(p.pid, &p.name, p.create_time, true);
        }

        let path_w_px = (inner_w * cols[6].2).floor();
        let path_max_chars = ((path_w_px / (6.6 * dpi).max(1.0)).floor() as usize).clamp(18, 96);
        let name_w_px = (inner_w * cols[0].2).floor();
        let name_max_chars = (((name_w_px - (34.0 * dpi)) / (7.2 * dpi).max(1.0)).floor() as usize).clamp(10, 34);

        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for (row_idx, p) in vis_procs {
            let ry = list_r.y + self.viewport.row_y(row_idx);
            let selected = selected_row == Some(row_idx);
            let hovered = self.hover_row == Some(row_idx);
            if selected || hovered {
                let bg = if selected { pal.selected_row_bg } else { self.subtle(0.07) };
                self.surface
                    .push_rrect(list_r.x, ry + 1.0, inner_w, row_h - 2.0, 6.0 * dpi, bg, 0.0, 0.0);
                if selected {
                    let ind_w = (2.5 * dpi).round().max(2.0);
                    let ind_h = (row_h * 0.56).round();
                    self.surface.push_rrect(
                        list_r.x + 1.0,
                        ry + (row_h - ind_h) * 0.5,
                        ind_w,
                        ind_h,
                        ind_w * 0.5,
                        pal.accent_rgba,
                        0.0,
                        0.0,
                    );
                }
            }

            let meta_snap = cached_detail_meta_for(&self.detail_meta_cache, &p)
                .map(|m| (m.priority, m.exe_path.clone()))
                .unwrap_or((None, None));
            let (prio, exe_path) = meta_snap;

            let mut rx = body.x;
            let ty = ry + ((row_h - 14.0 * dpi) * 0.5).round();

            // 1. Name + cached 16x16 app icon
            let w0 = (inner_w * cols[0].2).floor();
            let ico_x = rx + (8.0 * dpi).round();
            let ico_sz = (15.0 * dpi).round();
            let ico_y = ry + ((row_h - ico_sz) * 0.5).round();
            let icon = cached_exe_icon(
                &mut self.icon_cache, exe_path.as_deref(), ico_sz as u32, extract_exe_icon_bgra,
            );
            if let Some((ikey, pm)) = icon {
                self.surface.push_pixmap(ikey, &pm, ico_x, ico_y, ico_sz, ico_sz, 1.0, 0.0);
            } else {
                self.draw_icon("\u{E756}", (12.0 * dpi).round() as u32, ico_x + 1.0, ico_y + 1.0, muted, 0.80);
            }
            self.draw_text(
                &truncate_str(&p.name, name_max_chars),
                font_row,
                if selected { 600 } else { 500 },
                ico_x + ico_sz + (7.0 * dpi).round(),
                ty,
                if selected { pal.selected_ink } else { ink },
                1.0,
            );
            rx += w0;

            // 2. PID
            let w1 = (inner_w * cols[1].2).floor();
            self.draw_text_right(&p.pid.to_string(), font_row, 400, rx + w1 - (10.0 * dpi).round(), ty, muted, 0.90);
            rx += w1;

            // 3. Priority
            let w2 = (inner_w * cols[2].2).floor();
            let (prio_lbl, prio_col) = match prio {
                Some(ProcessPriority::Realtime) => (ProcessPriority::Realtime.label(), pal.crit_rgb),
                Some(ProcessPriority::High) => (ProcessPriority::High.label(), pal.warn_rgb),
                Some(ProcessPriority::AboveNormal) => (ProcessPriority::AboveNormal.label(), pal.secondary),
                Some(ProcessPriority::Normal) => (ProcessPriority::Normal.label(), muted),
                Some(ProcessPriority::BelowNormal) => (ProcessPriority::BelowNormal.label(), muted),
                Some(ProcessPriority::Idle) => (ProcessPriority::Idle.label(), muted),
                None => ("—", muted),
            };
            self.draw_text(prio_lbl, font_row, 400, rx + (8.0 * dpi).round(), ty, prio_col, 0.95);
            rx += w2;

            // 4. CPU
            let w3 = (inner_w * cols[3].2).floor();
            let bar_y = ry + row_h - (3.5 * dpi).round();
            let (cpu_col, cpu_bar_col) = pal.metric_bar(p.cpu_pct);
            if p.cpu_pct >= 0.4 {
                let bw = (w3 - 16.0 * dpi).max(16.0 * dpi);
                let fw = (bw * (p.cpu_pct / 60.0).clamp(0.06, 1.0)).max(bar_h);
                self.surface.push_rrect(
                    rx + w3 - (10.0 * dpi).round() - fw,
                    bar_y,
                    fw,
                    bar_h,
                    bar_h * 0.5,
                    cpu_bar_col,
                    0.0,
                    0.0,
                );
            }
            self.draw_text_right(
                &format!("{:.1}%", p.cpu_pct),
                font_row,
                if p.cpu_pct >= 5.0 { 600 } else { 400 },
                rx + w3 - (10.0 * dpi).round(),
                ty,
                cpu_col,
                1.0,
            );
            rx += w3;

            // 5. Memory
            let w4 = (inner_w * cols[4].2).floor();
            let m_frac = (p.working_set_bytes as f32 / mem_heat_cap).clamp(0.0, 1.0);
            let m_sys_pct = if self.summary.ram_total_bytes > 0 {
                (p.working_set_bytes as f64 / self.summary.ram_total_bytes as f64 * 100.0) as f32
            } else {
                0.0
            };
            let (mem_col, mem_bar_col) = pal.metric_bar(m_sys_pct);
            if m_frac >= 0.03 {
                let bw = (w4 - 16.0 * dpi).max(20.0 * dpi);
                let fw = (bw * m_frac).max(bar_h);
                self.surface.push_rrect(
                    rx + w4 - (10.0 * dpi).round() - fw,
                    bar_y,
                    fw,
                    bar_h,
                    bar_h * 0.5,
                    mem_bar_col,
                    0.0,
                    0.0,
                );
            }
            self.draw_text_right(
                &format_bytes_mb(p.working_set_bytes),
                font_row,
                400,
                rx + w4 - (10.0 * dpi).round(),
                ty,
                mem_col,
                1.0,
            );
            rx += w4;

            // 6. Threads
            let w5 = (inner_w * cols[5].2).floor();
            self.draw_text_right(&p.threads.to_string(), font_row, 400, rx + w5 - (10.0 * dpi).round(), ty, muted, 0.90);
            rx += w5;

            // 7. Image Path
            let path_display = exe_path
                .as_deref()
                .map(|pth| truncate_str(pth, path_max_chars))
                .unwrap_or_else(|| "—".to_string());
            self.draw_text(
                &path_display,
                font_path,
                400,
                rx + (8.0 * dpi).round(),
                ty + 0.5,
                muted,
                0.88,
            );
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_scrollbar(&mut self, list_r: RectF) {
        let dpi = self.dpi;
        let track_y = list_r.y + (4.0 * dpi).round();
        let track_h = (list_r.h - (8.0 * dpi).round()).max(10.0);
        let sw = (5.0 * dpi).round();
        let sx = list_r.x + list_r.w - sw - 2.0;
        self.scrollbar_track = RectF {
            x: sx - (4.0 * dpi).round(),
            y: track_y,
            w: sw + (8.0 * dpi).round(),
            h: track_h,
        };
        if let Some((ty, th)) = self.viewport.scrollbar_thumb(track_h, 28.0 * dpi) {
            self.scrollbar_thumb = RectF {
                x: sx - (4.0 * dpi).round(),
                y: track_y + ty,
                w: sw + (8.0 * dpi).round(),
                h: th,
            };
            let alpha = if self.scrollbar_dragging { 0.54 } else { 0.28 };
            self.surface
                .push_rrect(sx, track_y + ty, sw, th, sw * 0.5, self.subtle(alpha), 0.0, 0.0);
        } else {
            self.scrollbar_thumb = RectF::default();
        }
    }

    fn format_rammap_report(rep: &RamMapReport) -> String {
        let mut parts = Vec::new();
        if rep.standby_reclaimed_bytes > 0 {
            parts.push(format!("备用 -{}", format_bytes_mb(rep.standby_reclaimed_bytes)));
        }
        if rep.avail_delta_bytes > 0 {
            parts.push(format!("可用 +{}", format_bytes_mb(rep.avail_delta_bytes)));
        }
        if rep.modified_flushed_bytes > 0 {
            parts.push(format!("修改页刷盘 {}", format_bytes_mb(rep.modified_flushed_bytes)));
        }
        if rep.combined_bytes > 0 {
            parts.push(format!("合并页 {}", format_bytes_mb(rep.combined_bytes)));
        }
        if parts.is_empty() {
            format!("{}完成（内核已执行）", rep.action.display_name())
        } else {
            format!("{}完成：{}", rep.action.display_name(), parts.join(" · "))
        }
    }

    fn open_rammap_menu(&mut self, anchor_x: f32, anchor_y: f32) {
        let items = vec![
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::DeepCleanAll),
                icon: "\u{E74D}",
                label: "RAMMap 深度清理（全部 5 项）".to_string(),
                danger: false,
                separator_before: false,
            },
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::EmptyStandbyList),
                icon: "\u{E945}",
                label: "清空备用列表 (Standby List)".to_string(),
                danger: false,
                separator_before: true,
            },
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::EmptyPriority0StandbyList),
                icon: "\u{E9D9}",
                label: "清空低优先级备用列表 (P0)".to_string(),
                danger: false,
                separator_before: false,
            },
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::EmptyWorkingSets),
                icon: "\u{E7F4}",
                label: "清空全局工作集 (Working Sets)".to_string(),
                danger: false,
                separator_before: false,
            },
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::EmptySystemWorkingSet),
                icon: "\u{E958}",
                label: "清空系统文件缓存 (System WS)".to_string(),
                danger: false,
                separator_before: false,
            },
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::EmptyModifiedPageList),
                icon: "\u{E74E}",
                label: "刷盘修改页列表 (Modified)".to_string(),
                danger: false,
                separator_before: false,
            },
            CtxMenuItem {
                cmd: CtxCmd::RamMap(RamMapAction::CombineMemoryPages),
                icon: "\u{EA3C}",
                label: "合并重复内存页 (Combine)".to_string(),
                danger: false,
                separator_before: true,
            },
        ];
        // Pop cleanly upward above the bottom bar anchor
        let est_h = (12.0 + items.len() as f32 * 32.0 + 18.0) * self.dpi;
        self.ctx_menu = Some(ContextMenuState {
            x: anchor_x,
            y: (anchor_y - est_h - 8.0 * self.dpi).max(8.0 * self.dpi),
            items,
            target: None,
        });
        self.render();
    }

    fn format_rammap_outcome(res: &Result<RamMapReport, String>) -> (String, bool) {
        match res {
            Err(msg) => (msg.clone(), true),
            Ok(rep) => match rep.outcome() {
                RamMapOutcome::NeedsElevation => ("内核清理权限不足，请以管理员身份运行".to_string(), true),
                RamMapOutcome::KernelFailed => (
                    format!("{}失败（内核清理被拒绝或未生效）", rep.action.display_name()),
                    true,
                ),
                RamMapOutcome::PartialSuccess => (
                    format!(
                        "{}（部分成功：{}/{} 项）",
                        Self::format_rammap_report(rep),
                        rep.kernel_steps_ok,
                        rep.kernel_steps_ok + rep.kernel_steps_denied
                    ),
                    false,
                ),
                RamMapOutcome::Success => (Self::format_rammap_report(rep), false),
            },
        }
    }

    fn execute_rammap(&mut self, action: RamMapAction) {
        if self
            .rammap_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.set_status("内存清理正在后台执行，请稍候…", false);
            return;
        }
        self.set_status(format!("正在后台执行{}…", action.display_name()), false);

        let elevated = self.elevated;
        let req_gen = self.rammap_gen;
        let procs = if elevated { self.processes.clone() } else { Vec::new() };
        // Construct the RAII reset guard BEFORE spawning so `rammap_in_flight` can never stay stuck
        // even if OS thread creation fails.
        let reset_guard = ResetFlagGuard(self.rammap_in_flight.clone());
        let slot = self.pending_rammap.clone();
        let alive = self.ipc_alive.clone();
        let raw_hwnd = self.hwnd.0 as isize;

        let spawned = std::thread::Builder::new()
            .name("mactaskmgr-rammap".to_string())
            .spawn(move || {
                let _reset_guard = reset_guard;
                let result = if elevated {
                    Ok(run_rammap_action(action, &procs))
                } else {
                    run_rammap_elevated_oneshot(action)
                };
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                *lock_unpoisoned(&slot) = Some((req_gen, result));
                if alive.load(Ordering::SeqCst) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_RAMMAP_DONE, WPARAM(0), LPARAM(0));
                    }
                }
            });
        if spawned.is_err() {
            self.set_status("无法启动后台清理线程，请重试", true);
        }
    }

    fn apply_rammap_result(&mut self) -> bool {
        let Some((ready_gen, result)) = lock_unpoisoned(&self.pending_rammap).take() else {
            return false;
        };
        if !should_apply_rammap(self.standby, self.rammap_gen, ready_gen) {
            return false;
        }
        if let Ok(ref rep) = result {
            if rep.kernel_steps_ok > 0 || rep.user_procs_trimmed > 0 {
                self.sample_telemetry();
            }
        }
        let (msg, is_err) = Self::format_rammap_outcome(&result);
        self.set_status(msg, is_err);
        true
    }

    fn execute_service_action(&mut self, svc_name: String, start: bool) {
        if self
            .service_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.set_status("服务操作正在后台执行，请稍候…", false);
            return;
        }
        let action_label = if start { "启动" } else { "停止" };
        self.set_status(format!("正在后台{action_label}服务 {svc_name}…"), false);

        let req_gen = self.service_gen;
        // Construct RAII reset guard BEFORE spawning so `service_in_flight` never stays stuck
        // on OS thread-creation failure or worker panic.
        let reset_guard = ResetFlagGuard(self.service_in_flight.clone());
        let slot = self.pending_service.clone();
        let alive = self.ipc_alive.clone();
        let raw_hwnd = self.hwnd.0 as isize;

        let spawned = std::thread::Builder::new()
            .name("mactaskmgr-service".to_string())
            .spawn(move || {
                let _reset_guard = reset_guard;
                let ok = if start {
                    start_service(&svc_name)
                } else {
                    stop_service(&svc_name)
                };
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                let refreshed_services = ok.then(list_services);
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                *lock_unpoisoned(&slot) = Some((
                    req_gen,
                    ServiceActionOutcome {
                        service_name: svc_name,
                        action_label,
                        ok,
                        refreshed_services,
                    },
                ));
                if alive.load(Ordering::SeqCst) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_SERVICE_DONE, WPARAM(0), LPARAM(0));
                    }
                }
            });
        if spawned.is_err() {
            self.set_status("无法启动后台服务控制线程，请重试", true);
        }
    }

    fn apply_service_result(&mut self) -> bool {
        let Some((ready_gen, outcome)) = lock_unpoisoned(&self.pending_service).take() else {
            return false;
        };
        if !should_apply_service_action(self.standby, self.service_gen, ready_gen) {
            return false;
        }
        if outcome.ok {
            if let Some(svcs) = outcome.refreshed_services {
                self.services = svcs;
                self.rebuild_rows();
            }
            self.set_status(
                format!("已请求{}服务 {}", outcome.action_label, outcome.service_name),
                false,
            );
        } else {
            self.set_status(
                format_service_or_startup_err(self.elevated, outcome.action_label, "服务"),
                true,
            );
        }
        true
    }

    fn trigger_clean_ram(&mut self) {
        if self.elevated {
            self.execute_rammap(RamMapAction::DeepCleanAll);
            return;
        }
        let (cnt, freed) = trim_system_memory(&self.processes);
        self.sample_telemetry();
        self.set_status(
            format!(
                "已整理 {cnt} 个进程（释放 {}）· 点 ▾ 可用 RAMMap 清备用列表",
                format_bytes_mb(freed)
            ),
            false,
        );
    }

    fn trigger_trim_selected(&mut self, targets: &[(u32, Option<u64>)]) {
        let (cnt, freed) = if let &[(pid, expected_ctime)] = targets {
            match trim_process_memory_verified(pid, expected_ctime) {
                Some(b) => (1, b),
                None => (0, 0),
            }
        } else {
            trim_group_memory_verified(targets)
        };
        if cnt > 0 {
            self.sample_telemetry();
            self.set_status(format!("已释放 {cnt} 个进程的工作集：{}", format_bytes_mb(freed)), false);
        } else {
            self.set_status("权限不足：请点击「管理员提权」后重试", true);
        }
    }

    fn trigger_kill_selected(&mut self, targets: &[(u32, Option<u64>)]) {
        let mut ok_n = 0usize;
        let mut denied = 0usize;
        let mut not_found = 0usize;
        for &(pid, expected_ctime) in targets {
            match terminate_process_verified(pid, expected_ctime) {
                ActionResult::Ok => ok_n += 1,
                ActionResult::AccessDenied => denied += 1,
                ActionResult::NotFound => not_found += 1,
                ActionResult::Failed => {}
            }
        }
        if ok_n > 0 {
            self.sample_telemetry();
            self.set_status(format!("已结束 {ok_n} 个进程"), false);
        } else if denied > 0 {
            self.set_status("权限不足：请点击右下角「管理员提权」后重试", true);
        } else if not_found > 0 {
            self.sample_telemetry();
            self.set_status("目标进程已退出或 PID 已复用", true);
        } else {
            self.set_status("结束任务失败", true);
        }
    }

    fn trigger_kill_tree_selected(&mut self, targets: &[(u32, Option<u64>)]) {
        let mut total_killed = 0usize;
        let mut last_err: Option<String> = None;
        for &(pid, expected_ctime) in targets {
            match kill_process_tree_verified(pid, expected_ctime) {
                Ok(n) => total_killed = total_killed.saturating_add(n),
                Err(e) => last_err = Some(e),
            }
        }
        if total_killed > 0 {
            self.sample_telemetry();
            self.set_status(format!("已结束进程树（共 {total_killed} 个进程）"), false);
        } else if last_err.is_some() {
            self.set_status("结束进程树失败（系统保护进程或权限不足，可点击「管理员提权」）", true);
        } else {
            self.set_status("结束进程树失败", true);
        }
    }

    fn step_selection(&mut self, delta: isize) {
        let next = match (self.tab, self.selected_row()) {
            (Tab::Processes, Some(cur)) => compute_next_selectable_row(&self.rows, cur, delta),
            (Tab::Processes, None) => {
                if delta >= 0 {
                    compute_first_selectable_row(&self.rows)
                } else {
                    compute_last_selectable_row(&self.rows)
                }
            }
            (Tab::Details, cur) => Self::step_flat_row(self.filtered_details.len(), cur, delta),
            (Tab::Startup, cur) => Self::step_flat_row(self.filtered_startup.len(), cur, delta),
            (Tab::Services, cur) => Self::step_flat_row(self.filtered_services.len(), cur, delta),
            (Tab::Performance, _) => None,
        };
        if let Some(row) = next {
            self.select_row(row);
            self.viewport.ensure_row_visible(row);
            self.render();
        }
    }

    fn step_flat_row(len: usize, cur: Option<usize>, delta: isize) -> Option<usize> {
        if len == 0 {
            return None;
        }
        match cur {
            Some(c) => compute_next_detail_row(len, c, delta),
            None => Some(if delta >= 0 { 0 } else { len - 1 }),
        }
    }

    fn jump_selection_edge(&mut self, to_end: bool) {
        let next = match self.tab {
            Tab::Processes => {
                if to_end {
                    compute_last_selectable_row(&self.rows)
                } else {
                    compute_first_selectable_row(&self.rows)
                }
            }
            Tab::Details => Self::edge_flat_row(self.filtered_details.len(), to_end),
            Tab::Startup => Self::edge_flat_row(self.filtered_startup.len(), to_end),
            Tab::Services => Self::edge_flat_row(self.filtered_services.len(), to_end),
            Tab::Performance => None,
        };
        if let Some(row) = next {
            self.select_row(row);
            self.viewport.ensure_row_visible(row);
            self.render();
        }
    }

    fn edge_flat_row(len: usize, to_end: bool) -> Option<usize> {
        if len == 0 {
            None
        } else if to_end {
            Some(len - 1)
        } else {
            Some(0)
        }
    }

    fn toggle_group_expand(&mut self, key: &str) {
        if self.expanded_groups.contains(key) {
            self.expanded_groups.remove(key);
        } else {
            self.expanded_groups.insert(key.to_string());
        }
        self.rebuild_rows();
    }

    fn on_double_click(&mut self, x: f32, y: f32) {
        if self.ctx_menu.is_none()
            && self.tab == Tab::Processes
            && self.table_rect.contains(x, y)
            && !self.scrollbar_track.contains(x, y)
        {
            if let Some(row_idx) = self.viewport.hit_test(y - self.table_rect.y) {
                if let Some(ProcRow::Group { group_idx }) = self.rows.get(row_idx) {
                    if let Some(g) = self.groups.get(*group_idx) {
                        if g.member_indices.len() > 1 {
                            let key = g.key.clone();
                            self.toggle_group_expand(&key);
                            self.render();
                        }
                    }
                }
            }
        }
    }

    fn execute_ctx_cmd(&mut self, cmd: CtxCmd) {
        let Some(menu) = self.ctx_menu.take() else { return };
        if menu.matches_selection(self.selection.as_ref()) && menu.items.iter().any(|item| item.cmd == cmd) {
            match (menu.target.as_deref(), cmd) {
                (None, CtxCmd::RamMap(action)) => self.execute_rammap(action),
                (Some(target), _) => self.execute_selected_cmd(target, cmd),
                _ => {}
            }
        }
        self.render();
    }

    fn execute_selected_cmd(&mut self, target: &Selection, cmd: CtxCmd) {
        if self.visible_selected_row().is_none() {
            self.clear_selection();
            return;
        }
        match (target, cmd) {
            (Selection::Group { key, .. }, CtxCmd::ToggleExpand) => {
                self.toggle_group_expand(key);
                return;
            }
            (Selection::Startup(item), CtxCmd::ToggleStartup) => {
                self.startup_items = list_startup_items();
                match toggle_startup_item(item, &self.startup_items, set_startup_enabled_detailed) {
                    Some(Ok(())) => {
                        self.startup_items = list_startup_items();
                        self.selection = Some(Rc::new(Selection::Startup(StartupItem {
                            enabled: !item.enabled,
                            ..item.clone()
                        })));
                        let action = if item.enabled { "禁用" } else { "启用" };
                        self.set_status(format!("已{action}启动项 {}", item.name), false);
                    }
                    Some(Err(StartupToggleError::ElevationRequired)) => {
                        let scope_hint = if item.scope == StartupScope::LocalMachine {
                            "修改本机系统启动项 (HKLM) 需要管理员权限，请点击「管理员提权」后重试"
                        } else {
                            "修改启动项权限不足，请点击「管理员提权」后重试"
                        };
                        self.set_status(scope_hint, true);
                    }
                    Some(Err(StartupToggleError::InvalidName | StartupToggleError::RegistryFailed(_))) => {
                        self.set_status(format_service_or_startup_err(self.elevated, "修改", "启动项"), true);
                    }
                    None => self.set_status("启动项已变更，请重新选择", true),
                }
                self.rebuild_rows();
                return;
            }
            (Selection::Service(svc), CtxCmd::StartService | CtxCmd::StopService) => {
                self.services = list_services();
                self.rebuild_rows();
                if self.visible_selected_row().is_none() {
                    self.set_status("服务已变更，请重新选择", true);
                    return;
                }
                if cmd == CtxCmd::StopService && is_critical_service(&svc.name) {
                    self.set_status(format!("{} 为系统关键核心服务，禁止停止", svc.name), true);
                    return;
                }
                self.execute_service_action(svc.name.clone(), cmd == CtxCmd::StartService);
                return;
            }
            _ => {}
        }

        let Some(pid) = target.primary_pid() else { return };
        // Read-only inspection actions allow `UnpinnedAccessDenied` (elevated targets) but must still
        // reject known-exited/reused targets so stale PIDs are never inspected.
        match cmd {
            CtxCmd::CopyProcessPath => {
                if target.primary_gate(SelectedProcess::gate) == MemberGate::ExitedOrReused {
                    self.clear_selection();
                    self.set_status("进程已退出或 PID 已复用，请重新选择", true);
                    return;
                }
                if let Some(pth) = query_process_path(pid) {
                    if copy_text_to_clipboard(&pth) {
                        self.set_status(format!("已复制映像路径：{}", truncate_str(&pth, 42)), false);
                    } else {
                        self.set_status("复制到剪贴板失败，请重试", true);
                    }
                } else {
                    self.set_status("权限不足：无法读取映像路径，请点击「管理员提权」后重试", true);
                }
                return;
            }
            CtxCmd::OpenLocation => {
                if target.primary_gate(SelectedProcess::gate) == MemberGate::ExitedOrReused {
                    self.clear_selection();
                    self.set_status("进程已退出或 PID 已复用，请重新选择", true);
                    return;
                }
                if open_process_location(pid) != ActionResult::Ok {
                    self.set_status("无法读取该系统进程路径（可能需要管理员权限）", true);
                }
                return;
            }
            _ => {}
        }

        let primary_ctime = target.primary_expected_create_time();
        if matches!(
            cmd,
            CtxCmd::SetPriority(_) | CtxCmd::SuspendProcess | CtxCmd::ResumeProcess
        ) {
            match target.primary_gate(SelectedProcess::gate) {
                MemberGate::Live => {}
                MemberGate::UnpinnedAccessDenied => {
                    self.set_status("权限不足：请点击「管理员提权」后重试", true);
                    return;
                }
                MemberGate::ExitedOrReused => {
                    self.clear_selection();
                    self.set_status("进程已退出或无法核实进程身份，请重新选择", true);
                    return;
                }
            }
        } else {
            if matches!(target, Selection::Group { .. }) {
                // A new member can join between timer ticks without invalidating any held handle.
                let (_, processes) = SystemSampler::new().sample();
                let groups = group_processes(&processes, &visible_window_pids());
                if !groups.iter().any(|g| target.matches_group(g, &processes)) {
                    self.clear_selection();
                    self.set_status("进程组已变更，请重新选择", true);
                    return;
                }
            }
            let gated = target.actionable_targets(SelectedProcess::gate);
            if gated.targets.is_empty() {
                if gated.unpinned_denied > 0 {
                    self.set_status("权限不足：请点击「管理员提权」后重试", true);
                } else {
                    self.clear_selection();
                    self.set_status("进程已退出或无法核实进程身份，请重新选择", true);
                }
                return;
            }
            let targets = gated.targets;
            match cmd {
                CtxCmd::TrimSel => self.trigger_trim_selected(&targets),
                CtxCmd::EcoMode => {
                    let ok = targets
                        .iter()
                        .filter(|&&(p, ct)| set_efficiency_mode_verified(p, true, ct) == ActionResult::Ok)
                        .count();
                    if ok > 0 {
                        self.set_status(format!("已为 {ok} 个进程开启效能模式 (EcoQoS)"), false);
                    } else {
                        self.set_status("权限不足：请点击「管理员提权」后重试", true);
                    }
                }
                CtxCmd::KillTask => self.trigger_kill_selected(&targets),
                CtxCmd::KillTree => self.trigger_kill_tree_selected(&targets),
                _ => {}
            }
            return;
        }

        match cmd {
            CtxCmd::SetPriority(prio) => {
                if is_protected_pid(pid) {
                    self.set_status(format!("受保护的系统或自身进程 (PID {pid})，禁止修改优先级"), true);
                } else {
                    match set_process_priority_verified(pid, prio, primary_ctime) {
                        Ok(()) => {
                            if let Some(entry) = self.detail_meta_cache.get_mut(&pid) {
                                if primary_ctime.is_none_or(|ct| entry.create_time == ct as i64) {
                                    entry.priority = Some(prio);
                                    entry.refreshed_at = Instant::now();
                                }
                            }
                            if self.tab == Tab::Details && self.sort_col == SortCol::Priority {
                                self.rebuild_rows();
                            }
                            self.set_status(format!("已将 PID {pid} 优先级设为「{}」", prio.label()), false);
                        }
                        Err(e) => {
                            self.set_status(format_control_err(self.elevated, "修改优先级", &e), true);
                        }
                    }
                }
            }
            CtxCmd::SuspendProcess => {
                if is_protected_pid(pid) {
                    self.set_status(format!("受保护的系统或自身进程 (PID {pid})，禁止暂停"), true);
                } else {
                    match suspend_process_verified(pid, primary_ctime) {
                        Ok(()) => self.set_status(format!("已暂停进程 PID {pid}"), false),
                        Err(e) => self.set_status(format_control_err(self.elevated, "暂停进程", &e), true),
                    }
                }
            }
            CtxCmd::ResumeProcess => {
                if is_protected_pid(pid) {
                    self.set_status(format!("受保护的系统或自身进程 (PID {pid})，无需恢复"), true);
                } else {
                    match resume_process_verified(pid, primary_ctime) {
                        Ok(()) => self.set_status(format!("已恢复进程 PID {pid}"), false),
                        Err(e) => self.set_status(format_control_err(self.elevated, "恢复进程", &e), true),
                    }
                }
            }
            _ => {}
        }
    }

    fn on_right_click(&mut self, x: f32, y: f32) {
        self.ctx_menu = None;
        let hit_clean = self
            .hit_spots
            .iter()
            .rev()
            .find(|(id, r)| matches!(id, HitId::ActCleanRam | HitId::ActRamMapMenu) && r.contains(x, y))
            .map(|(_, r)| *r);
        if let Some(r) = hit_clean {
            self.open_rammap_menu(r.x, r.y);
            return;
        }
        if self.tab == Tab::Performance || !self.table_rect.contains(x, y) || self.scrollbar_track.contains(x, y) {
            self.render();
            return;
        }
        let Some(row) = self.viewport.hit_test(y - self.table_rect.y) else {
            self.render();
            return;
        };
        let Some(target) = self.select_row(row) else {
            self.render();
            return;
        };
        let mut items = Vec::new();
        match self.tab {
            Tab::Processes => {
                let is_multi_group = target.members().len() > 1;
                if is_multi_group {
                    let is_expanded = matches!(
                        target.as_ref(),
                        Selection::Group { key, .. } if self.expanded_groups.contains(key)
                    );
                    items.push(CtxMenuItem {
                        cmd: CtxCmd::ToggleExpand,
                        icon: if is_expanded { "\u{E70D}" } else { "\u{E76C}" },
                        label: if is_expanded { "折叠子进程" } else { "展开子进程" }.to_string(),
                        danger: false,
                        separator_before: false,
                    });
                }
                items.push(CtxMenuItem {
                    cmd: CtxCmd::TrimSel,
                    icon: "\u{E945}",
                    label: "释放选中内存".to_string(),
                    danger: false,
                    separator_before: is_multi_group,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::EcoMode,
                    icon: "\u{EA80}",
                    label: "开启效能模式".to_string(),
                    danger: false,
                    separator_before: false,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::CopyProcessPath,
                    icon: "\u{E8C8}",
                    label: "复制映像路径".to_string(),
                    danger: false,
                    separator_before: false,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::OpenLocation,
                    icon: "\u{E8DA}",
                    label: "打开文件位置".to_string(),
                    danger: false,
                    separator_before: false,
                });
                if let [p] = target.members() {
                    let (cur_prio, _) = self.refresh_detail_meta_now(p.pid, &p.name, p.create_time);
                    items.extend(build_priority_menu_items(cur_prio, true));
                    items.push(CtxMenuItem {
                        cmd: CtxCmd::SuspendProcess,
                        icon: "\u{E769}",
                        label: "暂停进程".to_string(),
                        danger: false,
                        separator_before: true,
                    });
                    items.push(CtxMenuItem {
                        cmd: CtxCmd::ResumeProcess,
                        icon: "\u{E768}",
                        label: "恢复进程".to_string(),
                        danger: false,
                        separator_before: false,
                    });
                }
                items.push(CtxMenuItem {
                    cmd: CtxCmd::KillTask,
                    icon: "\u{E711}",
                    label: "结束任务".to_string(),
                    danger: true,
                    separator_before: true,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::KillTree,
                    icon: "\u{E894}",
                    label: "结束进程树".to_string(),
                    danger: true,
                    separator_before: false,
                });
            }
            Tab::Details => {
                let Selection::Pid(p) = target.as_ref() else { return };
                let (cur_prio, _) = self.refresh_detail_meta_now(p.pid, &p.name, p.create_time);

                items.push(CtxMenuItem {
                    cmd: CtxCmd::CopyProcessPath,
                    icon: "\u{E8C8}",
                    label: "复制映像路径".to_string(),
                    danger: false,
                    separator_before: false,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::OpenLocation,
                    icon: "\u{E8DA}",
                    label: "打开文件位置".to_string(),
                    danger: false,
                    separator_before: false,
                });
                items.extend(build_priority_menu_items(cur_prio, true));
                items.push(CtxMenuItem {
                    cmd: CtxCmd::SuspendProcess,
                    icon: "\u{E769}",
                    label: "暂停进程".to_string(),
                    danger: false,
                    separator_before: true,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::ResumeProcess,
                    icon: "\u{E768}",
                    label: "恢复进程".to_string(),
                    danger: false,
                    separator_before: false,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::KillTask,
                    icon: "\u{E711}",
                    label: "结束任务".to_string(),
                    danger: true,
                    separator_before: true,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::KillTree,
                    icon: "\u{E894}",
                    label: "结束进程树".to_string(),
                    danger: true,
                    separator_before: false,
                });
            }
            Tab::Startup => {
                let Selection::Startup(item) = target.as_ref() else { return };
                items.push(CtxMenuItem {
                    cmd: CtxCmd::ToggleStartup,
                    icon: "\u{E7E8}",
                    label: if item.enabled { "禁用此启动项" } else { "启用此启动项" }.to_string(),
                    danger: item.enabled,
                    separator_before: false,
                });
            }
            Tab::Services => {
                items.push(CtxMenuItem {
                    cmd: CtxCmd::StartService,
                    icon: "\u{E768}",
                    label: "启动服务".to_string(),
                    danger: false,
                    separator_before: false,
                });
                items.push(CtxMenuItem {
                    cmd: CtxCmd::StopService,
                    icon: "\u{E71A}",
                    label: "停止服务".to_string(),
                    danger: true,
                    separator_before: false,
                });
            }
            Tab::Performance => {}
        }
        if !items.is_empty() {
            self.ctx_menu = Some(ContextMenuState { x, y, items, target: Some(target) });
        }
        self.render();
    }

    fn on_left_down(&mut self, x: f32, y: f32) {
        // If floating context menu is open, handle click on menu item or dismiss cleanly
        if self.ctx_menu.is_some() {
            let ctx_hit = self
                .hit_spots
                .iter()
                .rev()
                .find(|(id, r)| matches!(id, HitId::CtxAction(_)) && r.contains(x, y))
                .map(|(id, _)| *id);
            if let Some(HitId::CtxAction(cmd)) = ctx_hit {
                self.execute_ctx_cmd(cmd);
                return;
            }
            self.ctx_menu = None;
            self.render();
            return;
        }

        if self.tab != Tab::Performance && self.scrollbar_track.w > 0.0 && self.scrollbar_track.contains(x, y) {
            if self.scrollbar_thumb.h > 0.0 && self.scrollbar_thumb.contains(x, y) {
                self.scrollbar_dragging = true;
                self.scrollbar_drag_offset = y - self.scrollbar_thumb.y;
                unsafe {
                    let _ = SetCapture(self.hwnd);
                }
                self.render();
                return;
            } else if self.scrollbar_thumb.h > 0.0 {
                let usable = (self.scrollbar_track.h - self.scrollbar_thumb.h).max(1.0);
                let frac = ((y - self.scrollbar_track.y - self.scrollbar_thumb.h * 0.5) / usable).clamp(0.0, 1.0);
                self.viewport.set_scroll(frac * self.viewport.max_scroll());
                self.render();
                return;
            }
        }

        // Overscan rows also have chevrons, clipped by the table scissor.
        if self.table_rect.contains(x, y) {
            if let Some((key, _)) = self.chevron_rects.iter().find(|(_, r)| r.contains(x, y)).cloned() {
                self.toggle_group_expand(&key);
                self.render();
                return;
            }
        }

        let hit = self
            .hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);
        self.search_focused = matches!(hit, Some(HitId::SearchBox));

        if let Some(id) = hit {
            match id {
                HitId::SearchBox => {}
                HitId::Tab(t) => {
                    self.tab = t;
                    self.hover_row = None;
                    self.ctx_menu = None;
                    self.viewport.set_scroll(0.0);
                    if t == Tab::Startup {
                        self.startup_items = list_startup_items();
                    } else if t == Tab::Services {
                        self.services = list_services();
                    } else if t == Tab::Performance {
                        self.net_info = self.net_sampler.sample_throughput();
                    }
                    self.rebuild_rows();
                }
                HitId::Kpi(_) => {
                    self.tab = Tab::Performance;
                    self.hover_row = None;
                    self.ctx_menu = None;
                    self.net_info = self.net_sampler.sample_throughput();
                    self.rebuild_rows();
                }
                HitId::WinMin => unsafe {
                    // Defer via PostMessageW so re-entrant WM_SIZE runs outside APP.borrow_mut().
                    let _ = PostMessageW(self.hwnd, WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
                },
                HitId::WinMax => unsafe {
                    // Defer via PostMessageW(WM_SYSCOMMAND) so synchronous WM_SIZE is never dropped
                    // by APP.try_borrow_mut() re-entrancy.
                    let cmd = if IsZoomed(self.hwnd).as_bool() {
                        SC_RESTORE as usize
                    } else {
                        SC_MAXIMIZE as usize
                    };
                    let _ = PostMessageW(self.hwnd, WM_SYSCOMMAND, WPARAM(cmd), LPARAM(0));
                },
                HitId::WinClose => {
                    if self.smoke_only {
                        unsafe {
                            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    } else {
                        self.enter_standby();
                        return;
                    }
                }
                HitId::Sort(c) => {
                    if self.sort_col == c {
                        self.sort_desc = !self.sort_desc;
                    } else {
                        self.sort_col = c;
                        self.sort_desc = !matches!(c, SortCol::Name | SortCol::Pid | SortCol::Path);
                    }
                    self.rebuild_rows();
                }
                HitId::ClearSearch => {
                    self.search.clear();
                    self.rebuild_rows();
                }
                HitId::ActCleanRam => self.trigger_clean_ram(),
                HitId::ActRamMapMenu => {
                    let anchor = self
                        .hit_spots
                        .iter()
                        .find(|(id, _)| *id == HitId::ActCleanRam)
                        .map(|(_, r)| (r.x, r.y))
                        .unwrap_or((x, y));
                    self.open_rammap_menu(anchor.0, anchor.1);
                    return;
                }
                HitId::ActElevate => {
                    if relaunch_elevated("") {
                        unsafe {
                            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    } else {
                        self.set_status("已取消 UAC 提权", true);
                    }
                }
                HitId::ActStockTaskMgr => {
                    if !launch_stock_taskmgr() {
                        self.set_status("无法启动原生任务管理器", true);
                    }
                }
                HitId::CtxAction(_) => return,
            }
            self.render();
            return;
        }

        // Row selection
        if self.tab != Tab::Performance && self.table_rect.contains(x, y) {
            if let Some(row) = self.viewport.hit_test(y - self.table_rect.y) {
                self.select_row(row);
                self.render();
            }
        }
    }

    fn on_left_up(&mut self) {
        if self.scrollbar_dragging {
            self.scrollbar_dragging = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            self.render();
        }
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) {
        if self.scrollbar_dragging {
            let usable = (self.scrollbar_track.h - self.scrollbar_thumb.h).max(1.0);
            let frac = ((y - self.scrollbar_track.y - self.scrollbar_drag_offset) / usable).clamp(0.0, 1.0);
            self.viewport.set_scroll(frac * self.viewport.max_scroll());
            self.render();
            return;
        }
        if !self.tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking_mouse = true;
        }
        let next_hit = self
            .hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);
        let next_row = if self.tab != Tab::Performance
            && self.table_rect.contains(x, y)
            && !self.scrollbar_track.contains(x, y)
        {
            self.viewport.hit_test(y - self.table_rect.y)
        } else {
            None
        };
        if next_hit != self.hover_hit || next_row != self.hover_row {
            self.hover_hit = next_hit;
            self.hover_row = next_row;
            self.render();
        }
    }

    fn hit_test_nc(&self, screen_x: i32, screen_y: i32) -> isize {
        let mut pt = POINT { x: screen_x, y: screen_y };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let x = pt.x as f32;
        let y = pt.y as f32;
        let w = self.width as f32;
        let h = self.height as f32;
        let b = (6.0 * self.dpi).round();

        if !unsafe { IsZoomed(self.hwnd).as_bool() } {
            let left = x < b;
            let right = x >= w - b;
            let top = y < b;
            let bottom = y >= h - b;

            if top && left { return HTTOPLEFT as isize; }
            if top && right { return HTTOPRIGHT as isize; }
            if bottom && left { return HTBOTTOMLEFT as isize; }
            if bottom && right { return HTBOTTOMRIGHT as isize; }
            if left { return HTLEFT as isize; }
            if right { return HTRIGHT as isize; }
            if top { return HTTOP as isize; }
            if bottom { return HTBOTTOM as isize; }
        }

        let title_h = (48.0 * self.dpi).round();
        if y < title_h && !self.hit_spots.iter().any(|(_, r)| r.contains(x, y)) {
            return HTCAPTION as isize;
        }
        HTCLIENT as isize
    }
}

fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        wndproc_inner(hwnd, msg, wp, lp)
    }))
    .unwrap_or(LRESULT(0))
}

unsafe fn wndproc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        let _ = DestroyWindow(hwnd);
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if msg == WM_NCCALCSIZE && wp.0 != 0 {
        if IsZoomed(hwnd).as_bool() {
            let params = lp.0 as *mut NCCALCSIZE_PARAMS;
            if !params.is_null() {
                let dpi = GetDpiForWindow(hwnd);
                let dpi = if dpi == 0 { 96 } else { dpi };
                let padded = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let frame_x = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + padded;
                let frame_y = GetSystemMetricsForDpi(SM_CYFRAME, dpi) + padded;
                inset_maximized_client_rect(&mut (*params).rgrc[0], frame_x, frame_y);
            }
        }
        return LRESULT(0);
    }
    if msg == WM_NCHITTEST {
        let sx = (lp.0 & 0xFFFF) as i16 as i32;
        let sy = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
        let res = APP.with(|c| {
            c.try_borrow()
                .ok()
                .and_then(|g| g.as_ref().map(|a| a.hit_test_nc(sx, sy)))
        });
        if let Some(code) = res {
            return LRESULT(code);
        }
    }
    if msg == WM_GETMINMAXINFO {
        let mmi = lp.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO;
        if !mmi.is_null() {
            (*mmi).ptMinTrackSize.x = 840;
            (*mmi).ptMinTrackSize.y = 520;
        }
        return LRESULT(0);
    }

    APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(app) = guard.as_mut() else { return };
        match msg {
            WM_TIMER if wp.0 == TIMER_TELEMETRY => {
                if app.standby {
                    let _ = KillTimer(hwnd, TIMER_TELEMETRY);
                    return;
                }
                if app.fast_first_tick_pending {
                    app.fast_first_tick_pending = false;
                    SetTimer(hwnd, TIMER_TELEMETRY, 1000, None);
                }
                app.sample_telemetry();
                app.render();
            }
            WM_BACKDROP_READY => {
                if !app.standby && app.apply_ready_backdrop() {
                    app.render();
                }
            }
            WM_RAMMAP_DONE => {
                if app.apply_rammap_result() {
                    app.render();
                }
            }
            WM_SERVICE_DONE => {
                if app.apply_service_result() {
                    app.render();
                }
            }
            WM_MOVE => {
                app.sync_window_origin();
                if !app.standby {
                    app.render();
                }
            }
            WM_SIZE => {
                let w = (lp.0 & 0xFFFF) as u32;
                let h = ((lp.0 >> 16) & 0xFFFF) as u32;
                if w > 0 && h > 0 {
                    app.width = w;
                    app.height = h;
                    app.sync_window_origin();
                    let _ = app.surface.resize(w, h);
                    if !app.standby {
                        if wp.0 == SIZE_MAXIMIZED as usize || wp.0 == SIZE_RESTORED as usize {
                            app.refresh_wallpaper_backdrop(false);
                        }
                        app.render();
                    }
                }
            }
            WM_EXITSIZEMOVE | WM_DPICHANGED => {
                if !app.standby {
                    app.refresh_wallpaper_backdrop(msg == WM_DPICHANGED);
                    app.render();
                }
            }
            WM_SETTINGCHANGE => {
                if let Some(dark) = read_windows_dark_mode() {
                    if app.dark_mode != dark {
                        app.dark_mode = dark;
                        if !app.standby {
                            app.render();
                        }
                    }
                }
            }
            WM_IPC_THEME_SYNC => {
                let dark = wp.0 != 0;
                if app.dark_mode != dark {
                    app.dark_mode = dark;
                    if !app.standby {
                        app.render();
                    }
                }
            }
            WM_MOUSEMOVE if !app.standby => {
                let (x, y) = lparam_xy(lp);
                app.on_mouse_move(x, y);
            }
            WM_MOUSELEAVE if !app.standby => {
                app.tracking_mouse = false;
                app.hover_hit = None;
                app.hover_row = None;
                app.render();
            }
            WM_LBUTTONDOWN if !app.standby => {
                let (x, y) = lparam_xy(lp);
                app.on_left_down(x, y);
            }
            WM_LBUTTONDBLCLK if !app.standby => {
                let (x, y) = lparam_xy(lp);
                app.on_double_click(x, y);
            }
            WM_LBUTTONUP if !app.standby => {
                app.on_left_up();
            }
            WM_CAPTURECHANGED => {
                if app.scrollbar_dragging {
                    app.scrollbar_dragging = false;
                    if !app.standby {
                        app.render();
                    }
                }
            }
            WM_CANCELMODE => {
                let was_dragging = app.scrollbar_dragging;
                if was_dragging {
                    app.scrollbar_dragging = false;
                    let _ = ReleaseCapture();
                }
                let had_menu = app.ctx_menu.take().is_some();
                if (was_dragging || had_menu) && !app.standby {
                    app.render();
                }
            }
            WM_RBUTTONUP if !app.standby => {
                let (x, y) = lparam_xy(lp);
                app.on_right_click(x, y);
            }
            WM_MOUSEWHEEL if !app.standby => {
                app.ctx_menu = None;
                let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as f32;
                app.viewport.scroll_by(-delta / 120.0 * app.viewport.row_height * 3.0);
                app.render();
            }
            WM_CHAR if !app.standby => {
                if let Some(ch) = decode_wm_char(&mut app.pending_high_surrogate, wp.0 as u16) {
                    if ch == '\u{1b}' && app.ctx_menu.take().is_some() {
                        app.render();
                    } else if edit_search(&mut app.search, &mut app.search_focused, ch) {
                        app.ctx_menu = None;
                        app.rebuild_rows();
                        app.render();
                    }
                }
            }
            WM_KEYDOWN if !app.standby => {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                match wp.0 {
                    0x74 => {
                        if app.tab == Tab::Startup {
                            app.startup_items = list_startup_items();
                        } else if app.tab == Tab::Services {
                            app.services = list_services();
                        }
                        app.sample_telemetry();
                        app.render();
                    }
                    0x46 if ctrl => {
                        app.ctx_menu = None;
                        app.search_focused = true;
                        app.render();
                    }
                    _ if app.ctx_menu.is_some() => {}
                    0x26 => app.step_selection(-1),
                    0x28 => app.step_selection(1),
                    0x21 => app.step_selection(-10),
                    0x22 => app.step_selection(10),
                    0x24 if !app.search_focused => app.jump_selection_edge(false),
                    0x23 if !app.search_focused => app.jump_selection_edge(true),
                    0x0D if !app.search_focused && app.tab == Tab::Processes => {
                        if let Some(target) = app.selection.clone() {
                            if matches!(target.as_ref(), Selection::Group { members, .. } if members.len() > 1) {
                                app.execute_selected_cmd(&target, CtxCmd::ToggleExpand);
                                app.render();
                            }
                        }
                    }
                    0x2E if !app.search_focused && matches!(app.tab, Tab::Processes | Tab::Details) => {
                        if let Some(target) = app.selection.clone() {
                            app.execute_selected_cmd(&target, CtxCmd::KillTask);
                        } else {
                            app.set_status("请先选中一个应用或进程", true);
                        }
                        app.render();
                    }
                    _ => {}
                }
            }
            WM_IPC_ACTIVATE => {
                if app.standby {
                    app.wake_from_standby();
                } else {
                    let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            WM_IPC_SHUTDOWN_IF_HIDDEN if app.standby => {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            _ => {}
        }
    });

    DefWindowProcW(hwnd, msg, wp, lp)
}

fn create_main_window(visible: bool) -> windows::core::Result<HWND> {
    let disp = Display::primary();
    let w = (1040.0 * disp.scale).round() as i32;
    let h = (680.0 * disp.scale).round() as i32;
    let x = disp.rect.left + (disp.width_px() - w) / 2;
    let y = disp.rect.top + (disp.height_px() - h) / 2;

    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let app_icon = LoadIconW(hinst, PCWSTR(std::ptr::dangling::<u16>())).unwrap_or_default();
        let cls = w!("MacTaskMgrGlassWnd");
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hIcon: app_icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            cls,
            w!("MacTaskMgr"),
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )?;
        if !app_icon.0.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(app_icon.0 as isize));
            let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(app_icon.0 as isize));
        }
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        let no_border = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &no_border as *const _ as *const _,
            std::mem::size_of_val(&no_border) as u32,
        );
        if visible {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(hwnd)
    }
}

fn run_smoke_test() -> i32 {
    let _com = ComGuard::init_sta();
    let _app_guard = AppSlotGuard;
    let res = (|| -> Result<(), String> {
        let hwnd = create_main_window(false).map_err(|e| format!("create_main_window: {e}"))?;
        let mut app = match TaskMgrApp::new(hwnd, true, false) {
            Ok(a) => a,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return Err(format!("TaskMgrApp::new: {e}"));
            }
        };
        std::thread::sleep(Duration::from_millis(80));
        app.sample_telemetry();
        app.startup_items = list_startup_items();
        app.services = list_services();
        for tab in [Tab::Processes, Tab::Performance, Tab::Startup, Tab::Services, Tab::Details] {
            app.tab = tab;
            app.rebuild_rows();
            app.render();
        }
        println!(
            "SMOKE_OK mactaskmgr v3 procs={} groups={} rows={} startup={} services={}",
            app.processes.len(),
            app.groups.len(),
            app.rows.len(),
            app.startup_items.len(),
            app.services.len(),
        );
        drop(app);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    })();
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("SMOKE_FAIL: {e}");
            1
        }
    }
}

fn main() {
    harden_dll_search_order();
    let args: Vec<String> = std::env::args().collect();
    if let Some(mode) = args
        .iter()
        .find_map(|a| a.strip_prefix("--rammap-oneshot="))
    {
        let Some(action) = RamMapAction::from_cli_arg(mode) else {
            std::process::exit(2);
        };
        let mut sampler = SystemSampler::new();
        let (_, procs) = sampler.sample();
        let rep = run_rammap_action(action, &procs);
        if let Some(report_path) = args
            .iter()
            .find_map(|a| a.strip_prefix("--rammap-report="))
            .map(|p| p.trim_matches('"'))
            .filter(|p| !p.is_empty())
        {
            let _ = write_oneshot_report_safe(std::path::Path::new(report_path), &rep);
        }
        std::process::exit(oneshot_exit_code(&rep));
    }
    if args.iter().any(|a| a == "--smoke-test") {
        std::process::exit(run_smoke_test());
    }

    let req_standby = args.iter().any(|a| a.eq_ignore_ascii_case("--standby"));
    let ipc_cmd = if req_standby {
        IpcCommand::Ping
    } else {
        IpcCommand::Activate
    };
    if try_send(&pipe_path("MacTaskMgr"), &ipc_cmd, 120).is_ok() {
        return;
    }

    // `_app_guard` is declared AFTER `_com` so LIFO drop order guarantees `APP` (holding D3D11 /
    // DirectWrite / DXGI / Shell COM objects) is ALWAYS dropped BEFORE `CoUninitialize()` runs.
    let _com = ComGuard::init_sta();
    let _app_guard = AppSlotGuard;

    // Create window hidden first so DComp commits frame 1 before ShowWindow (zero invisible ghost window).
    let hwnd = match create_main_window(false) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("MacTaskMgr window error: {e}");
            return;
        }
    };
    let mut app = match TaskMgrApp::new(hwnd, false, req_standby) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("MacTaskMgr init error: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
    };

    if req_standby {
        APP.with(|c| {
            *c.borrow_mut() = Some(app);
        });
    } else {
        app.render();
        APP.with(|c| {
            *c.borrow_mut() = Some(app);
        });
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            // First fast tick fills in PDH GPU counters shortly after frame 1 is already visible.
            SetTimer(hwnd, TIMER_TELEMETRY, 120, None);
        }
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_gpu_counters_are_distinct_from_zero_usage_and_shared_only_adapters() {
        let mut info = GpuTelemetry { dedicated_total_bytes: 8 << 30, ..Default::default() };
        assert_eq!(gpu_percent(&info), None);
        assert_eq!(gpu_memory_label(&info), "—");
        info.memory_usage_available = true;
        assert_eq!(gpu_percent(&info), Some(0.0));
        assert_eq!(gpu_memory_label(&info), "0.0 GB / 8.0 GB");
        info.dedicated_total_bytes = 0;
        info.shared_used_bytes = 512 << 20;
        assert_eq!(gpu_percent(&info), None);
        assert_eq!(gpu_memory_label(&info), "共享已用 512 MB");
    }

    #[test]
    fn truncate_str_and_unicode_search_never_panic_on_multibyte_utf8() {
        let cjk = "微信客户端🚀任务管理器测试";
        assert_eq!(truncate_str(cjk, 4), "微信客户…");
        assert_eq!(truncate_str(cjk, 0), "…");
        assert_eq!(truncate_str("abc", 10), "abc");

        assert!(contains_ci("CaféApp.exe", "café"));
        assert!(contains_ci("任务管理器", "管理"));
        assert!(contains_ci("anything", ""));
    }

    #[test]
    fn context_menu_clamping_stays_within_small_windows_and_sanitizes_nan() {
        // Normal window, near bottom-right corner
        let (x, y) = clamp_context_menu_pos(980.0, 660.0, 168.0, 180.0, 1040.0, 680.0, 8.0);
        assert!(x >= 8.0 && x + 168.0 <= 1040.0 - 8.0 + 0.01);
        assert!(y >= 8.0 && y + 180.0 <= 680.0 - 8.0 + 0.01);

        // Tiny window smaller than menu itself: never panics, clamps to 0.0
        let (sx, sy) = clamp_context_menu_pos(500.0, 500.0, 200.0, 240.0, 120.0, 100.0, 8.0);
        assert_eq!((sx, sy), (0.0, 0.0));

        // NaN coordinates sanitized cleanly
        let (nx, ny) = clamp_context_menu_pos(f32::NAN, f32::INFINITY, 168.0, 180.0, 800.0, 600.0, 8.0);
        assert!(nx.is_finite() && ny.is_finite());
        assert!(nx >= 8.0 && ny <= 600.0 - 180.0);
    }

    #[test]
    fn step_selection_skips_section_headers_including_index_zero() {
        let rows = vec![
            ProcRow::Section { category: ProcessCategory::App, group_count: 1 },
            ProcRow::Group { group_idx: 0 },
            ProcRow::Section { category: ProcessCategory::Background, group_count: 1 },
            ProcRow::Group { group_idx: 1 },
        ];
        // Moving up from row 1 hits Section at index 0 -> must recover to row 1 (not stay stuck on Section)
        assert_eq!(compute_next_selectable_row(&rows, 1, -1), Some(1));
        // Moving down from row 1 hits Section at index 2 -> skips to row 3
        assert_eq!(compute_next_selectable_row(&rows, 1, 1), Some(3));
        // Moving up from row 3 hits Section at index 2 -> skips to row 1
        assert_eq!(compute_next_selectable_row(&rows, 3, -1), Some(1));
        // Empty rows returns None safely
        assert_eq!(compute_next_selectable_row(&[], 0, 1), None);
    }

    #[test]
    fn maximized_nccalcsize_inset_trims_frame_without_inverting_rect() {
        // Simulated 1920x1080 maximized window overhanging by 8px on each side (100% DPI).
        let mut r = RECT {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 1048,
        };
        inset_maximized_client_rect(&mut r, 8, 8);
        assert_eq!(r.left, 0);
        assert_eq!(r.top, 0);
        assert_eq!(r.right, 1920);
        assert_eq!(r.bottom, 1040);

        // Negative insets are ignored safely; tiny rects are never inverted.
        let mut tiny = RECT {
            left: 10,
            top: 10,
            right: 20,
            bottom: 20,
        };
        inset_maximized_client_rect(&mut tiny, -4, 12);
        assert_eq!(tiny.left, 10);
        assert_eq!(tiny.right, 20);
        assert_eq!(tiny.top, 10);
        assert_eq!(tiny.bottom, 20);
    }

    #[test]
    fn palette_metric_thresholds_stay_neutral_until_high_load() {
        for dark in [true, false] {
            let pal = Palette::for_mode(dark);
            // Normal load stays unified neutral silver/slate
            let (v0, s0, _) = pal.metric_chart(64.0, false);
            assert_eq!(v0, pal.ink);
            assert_eq!(s0, pal.chart_stroke);
            assert_eq!(pal.metric_bar(79.9), (pal.ink, pal.bar_neutral));
            // >= 80% shifts to muted amber warning
            assert_eq!(pal.metric_bar(80.0), (pal.warn_rgb, pal.warn_rgba));
            // >= 92% shifts to muted coral critical
            assert_eq!(pal.metric_bar(92.0), (pal.crit_rgb, pal.crit_rgba));
        }
    }

    fn sample_proc(pid: u32, name: &str, cpu_pct: f32, mem_mb: u64, threads: u32) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid: 4,
            name: name.to_string(),
            create_time: pid as i64 * 1000,
            cpu_pct,
            working_set_bytes: mem_mb * 1024 * 1024,
            io_bytes_per_sec: 0,
            threads,
            handles: 100,
            session_id: 1,
        }
    }

    #[test]
    fn table_hit_and_selection_exclude_the_clipped_overscan_row() {
        let table = RectF { x: 16.0, y: 155.0, w: 1120.0, h: 476.0 };
        let mut vp = VirtualViewport::new(40, 28.0, table.h);
        assert!(table.contains(table.x, table.y));
        assert!(table.contains(100.0, 630.0));
        assert!(!table.contains(100.0, 631.0));
        assert!(!table.contains(table.x + table.w, 630.0));
        assert!(row_in_view(&vp, 16));
        assert!(!row_in_view(&vp, 17));
        vp.set_scroll(28.0);
        assert!(!row_in_view(&vp, 0));
        assert!(row_in_view(&vp, 17));
        assert!(!row_in_view(&vp, 18));
    }

    #[test]
    fn group_actions_require_the_same_visible_group_primary_and_live_members() {
        let mut procs = vec![
            sample_proc(500003, "worker.exe", 1.0, 2, 1),
            sample_proc(500001, "worker.exe", 0.0, 1, 1),
        ];
        let mut groups = group_processes(&procs, &HashSet::new());
        let rows = [ProcRow::Group { group_idx: 0 }];
        let target = Selection::group(&groups[0], |i| Some(SelectedProcess::new(&procs[i], ProcessPin::Invalid))).unwrap();
        assert_eq!(target.process_row(Tab::Processes, &rows, &[], &groups, &procs), Some(0));
        assert_eq!(target.checked_pids(|_| true), Some(vec![500001, 500003]));
        assert_eq!(target.checked_pids(|p| p.pid != 500003), None);
        assert_eq!(target.checked_pids(SelectedProcess::is_running), None);
        assert_eq!(target.process_row(Tab::Details, &rows, &[0, 1], &groups, &procs), None);
        assert_eq!(target.process_row(Tab::Processes, &[], &[], &groups, &procs), None);

        groups[0].member_indices.reverse();
        procs[0].cpu_pct = 42.0;
        assert!(target.matches_group(&groups[0], &procs));
        groups[0].primary_pid = 500001;
        assert!(!target.matches_group(&groups[0], &procs));
        groups[0].primary_pid = 500003;
        procs[1].pid = 500015;
        assert!(!target.matches_group(&groups[0], &procs));
        procs[1].pid = 500001;
        procs.push(sample_proc(500015, "worker.exe", 0.0, 1, 1));
        assert!(!target.matches_group(&group_processes(&procs, &HashSet::new())[0], &procs));
    }

    #[test]
    fn typed_search_collapsing_a_group_and_pid_reuse_invalidate_hidden_targets() {
        let mut procs = vec![
            sample_proc(500001, "worker.exe", 1.0, 2, 1),
            sample_proc(500015, "worker.exe", 0.0, 1, 1),
        ];
        let target = Selection::Pid(SelectedProcess::new(&procs[0], ProcessPin::Invalid));
        let rows = [ProcRow::Group { group_idx: 0 }, ProcRow::Child { proc_idx: 0 }];
        assert_eq!(target.process_row(Tab::Processes, &rows, &[], &[], &procs), Some(1));
        assert_eq!(target.process_row(Tab::Processes, &rows[..1], &[], &[], &procs), None);
        assert_eq!(target.process_row(Tab::Details, &[], &[1, 0], &[], &procs), Some(1));
        assert_eq!(target.checked_pids(|_| true), Some(vec![500001]));

        let mut search = String::new();
        let mut focused = false;
        assert!(edit_search(&mut search, &mut focused, '1'));
        assert!(focused);
        assert!(edit_search(&mut search, &mut focused, '5'));
        let filtered = build_details_rows(&procs, &HashMap::new(), &search, SortCol::Pid, false);
        assert_eq!(filtered, vec![1]);
        assert_eq!(target.process_row(Tab::Details, &[], &filtered, &[], &procs), None);
        assert!(edit_search(&mut search, &mut focused, '\u{8}'));
        assert!(focused);
        assert!(edit_search(&mut search, &mut focused, '\u{1b}'));
        assert!(!focused && search.is_empty());
        procs[0].parent_pid = 55;
        assert_eq!(target.process_row(Tab::Details, &[], &[0], &[], &procs), None);
    }

    #[test]
    fn menu_is_bound_to_the_original_selection_even_if_a_pid_is_reselected() {
        let p = sample_proc(500001, "launch.exe", 0.0, 1, 1);
        let selected = Rc::new(Selection::Pid(SelectedProcess::new(&p, ProcessPin::Invalid)));
        let menu = ContextMenuState { x: 0.0, y: 0.0, items: vec![], target: Some(selected.clone()) };
        assert!(menu.matches_selection(Some(&selected)));
        assert!(!menu.matches_selection(None));
        let replacement = Rc::new(Selection::Pid(SelectedProcess::new(&p, ProcessPin::Invalid)));
        assert!(!menu.matches_selection(Some(&replacement)));
        let next = sample_proc(500003, "launch.exe", 0.0, 1, 1);
        let other = Rc::new(Selection::Pid(SelectedProcess::new(&next, ProcessPin::Invalid)));
        assert!(!menu.matches_selection(Some(&other)));
    }

    #[test]
    fn startup_toggle_rechecks_scope_state_and_command_before_writing() {
        let user = StartupItem {
            name: "Updater".into(),
            command: "update.exe".into(),
            scope: StartupScope::CurrentUser,
            enabled: true,
        };
        let machine = StartupItem { scope: StartupScope::LocalMachine, enabled: false, ..user.clone() };
        let mut items = vec![user.clone(), machine.clone()];
        let mut writes = Vec::new();
        for target in [&machine, &user] {
            let result = toggle_startup_item(target, &items, |item, enable| {
                writes.push((item.scope, enable));
                true
            });
            assert_eq!(result, Some(true));
        }
        assert_eq!(writes, [(StartupScope::LocalMachine, true), (StartupScope::CurrentUser, false)]);
        assert_eq!(toggle_startup_item(&machine, &items, |_, _| false), Some(false));
        items[1].enabled = true;
        assert_eq!(toggle_startup_item(&machine, &items, |_, _| panic!()), None);
        items[1].enabled = false;
        items[1].command = "replacement.exe".into();
        assert_eq!(toggle_startup_item(&machine, &items, |_, _| panic!()), None);
        items[0].enabled = false;
        assert_eq!(toggle_startup_item(&machine, &items[..1], |_, _| panic!()), None);
    }

    #[test]
    fn executable_icons_and_gpu_keys_are_scoped_to_full_path_and_pixel_size() {
        let mut cache = IconCache::new();
        let a = r"C:\First\launch.exe";
        let b = r"C:\Second\launch.exe";
        let extract = |path: &str| Some((1, 1, vec![if path == a { 1 } else { 2 }, 0, 0, 255]));
        assert!(cached_exe_icon(&mut cache, None, 15, |_| panic!()).is_none());
        assert!(cache.is_empty());
        assert!(cached_exe_icon(&mut cache, Some(r"C:\Missing\launch.exe"), 15, |_| None).is_none());
        let first = cached_exe_icon(&mut cache, Some(a), 15, extract).unwrap();
        let again = cached_exe_icon(&mut cache, Some(a), 15, |_| panic!()).unwrap();
        let second = cached_exe_icon(&mut cache, Some(b), 15, extract).unwrap();
        let group = cached_exe_icon(&mut cache, Some(a), 16, extract).unwrap();
        assert!(Arc::ptr_eq(&first.1, &again.1));
        assert_eq!(first.0, again.0);
        assert_ne!(first.1.data(), second.1.data());
        assert_ne!(first.0, second.0);
        assert_ne!(first.0, group.0);
    }

    #[test]
    fn details_rows_filter_matches_name_pid_and_cached_image_path() {
        let procs = vec![
            sample_proc(101, "chrome.exe", 4.5, 512, 32),
            sample_proc(202, "Code.exe", 1.2, 768, 48),
            sample_proc(303, "svchost.exe", 0.2, 64, 12),
        ];
        let now = Instant::now();
        let mut meta = HashMap::new();
        meta.insert(
            101,
            ProcessDetailMeta {
                name: "chrome.exe".to_string(),
                create_time: 101_000,
                priority: Some(ProcessPriority::Normal),
                exe_path: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
                refreshed_at: now,
            },
        );
        meta.insert(
            202,
            ProcessDetailMeta {
                name: "Code.exe".to_string(),
                create_time: 202_000,
                priority: Some(ProcessPriority::AboveNormal),
                exe_path: Some(r"D:\Tools\VSCode\Code.exe".to_string()),
                refreshed_at: now,
            },
        );
        meta.insert(
            303,
            ProcessDetailMeta {
                name: "svchost.exe".to_string(),
                create_time: 303_000,
                priority: Some(ProcessPriority::High),
                exe_path: Some(r"C:\Windows\System32\svchost.exe".to_string()),
                refreshed_at: now,
            },
        );

        // Name match (case-insensitive)
        let by_name = build_details_rows(&procs, &meta, "CODE", SortCol::Pid, false);
        assert_eq!(by_name, vec![1]);

        // PID substring match
        let by_pid = build_details_rows(&procs, &meta, "303", SortCol::Pid, false);
        assert_eq!(by_pid, vec![2]);

        // Cached image path match (folder name not in exe name!)
        let by_path = build_details_rows(&procs, &meta, "system32", SortCol::Pid, false);
        assert_eq!(by_path, vec![2]);
        let by_path2 = build_details_rows(&procs, &meta, "vscode", SortCol::Pid, false);
        assert_eq!(by_path2, vec![1]);
    }

    #[test]
    fn details_rows_sort_by_priority_memory_and_ignore_stale_pid_reuse_cache() {
        let procs = vec![
            sample_proc(10, "idle_worker.exe", 0.5, 100, 4),
            sample_proc(20, "normal_app.exe", 8.0, 400, 16),
            sample_proc(30, "high_audio.exe", 2.0, 200, 8),
            sample_proc(40, "new_proc_reused_pid.exe", 1.0, 50, 2),
        ];
        let now = Instant::now();
        let mut meta = HashMap::new();
        meta.insert(
            10,
            ProcessDetailMeta {
                name: "idle_worker.exe".to_string(),
                create_time: 10_000,
                priority: Some(ProcessPriority::Idle),
                exe_path: Some(r"C:\App\z_idle.exe".to_string()),
                refreshed_at: now,
            },
        );
        meta.insert(
            20,
            ProcessDetailMeta {
                name: "normal_app.exe".to_string(),
                create_time: 20_000,
                priority: Some(ProcessPriority::Normal),
                exe_path: Some(r"C:\App\a_normal.exe".to_string()),
                refreshed_at: now,
            },
        );
        meta.insert(
            30,
            ProcessDetailMeta {
                name: "high_audio.exe".to_string(),
                create_time: 30_000,
                priority: Some(ProcessPriority::High),
                exe_path: Some(r"C:\App\m_audio.exe".to_string()),
                refreshed_at: now,
            },
        );
        // Simulate stale PID 40 entry belonging to an older exited process
        meta.insert(
            40,
            ProcessDetailMeta {
                name: "old_exited_proc.exe".to_string(),
                create_time: 40_000,
                priority: Some(ProcessPriority::Realtime),
                exe_path: Some(r"C:\Secret\old_exited_proc.exe".to_string()),
                refreshed_at: now,
            },
        );

        // Stale cache entry for PID 40 must NOT match path search "Secret"
        assert!(build_details_rows(&procs, &meta, "Secret", SortCol::Pid, false).is_empty());

        // Sort by Priority descending: High (30) -> Normal (20) -> Idle (10) -> None/stale (40)
        let by_prio_desc = build_details_rows(&procs, &meta, "", SortCol::Priority, true);
        let pids_desc: Vec<u32> = by_prio_desc.iter().map(|&i| procs[i].pid).collect();
        assert_eq!(pids_desc, vec![30, 20, 10, 40]);

        // Sort by CPU descending: 20 (8.0) -> 30 (2.0) -> 40 (1.0) -> 10 (0.5)
        let by_cpu_desc = build_details_rows(&procs, &meta, "", SortCol::Cpu, true);
        let pids_cpu: Vec<u32> = by_cpu_desc.iter().map(|&i| procs[i].pid).collect();
        assert_eq!(pids_cpu, vec![20, 30, 40, 10]);

        // Sort by Path ascending: "" (stale PID 40) -> a_normal (20) -> m_audio (30) -> z_idle (10)
        let by_path_asc = build_details_rows(&procs, &meta, "", SortCol::Path, false);
        let pids_path: Vec<u32> = by_path_asc.iter().map(|&i| procs[i].pid).collect();
        assert_eq!(pids_path, vec![40, 20, 30, 10]);
    }

    #[test]
    fn priority_menu_formatting_marks_current_and_excludes_realtime() {
        assert_eq!(
            format_priority_menu_label(ProcessPriority::Normal, Some(ProcessPriority::Normal)),
            "优先级: 正常 ✓"
        );
        assert_eq!(
            format_priority_menu_label(ProcessPriority::High, Some(ProcessPriority::Normal)),
            "优先级: 高"
        );

        let items = build_priority_menu_items(Some(ProcessPriority::Normal), true);
        assert_eq!(items.len(), 5);
        assert!(items[0].separator_before);
        assert!(!items[1].separator_before);
        assert!(items.iter().all(|it| it.cmd != CtxCmd::SetPriority(ProcessPriority::Realtime)));
        let labels: Vec<&str> = items.iter().map(|it| it.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "优先级: 高",
                "优先级: 高于正常",
                "优先级: 正常 ✓",
                "优先级: 低于正常",
                "优先级: 低",
            ]
        );

        // When current process is Realtime or unknown, none of the 5 safe menu items is checked.
        let rt_items = build_priority_menu_items(Some(ProcessPriority::Realtime), false);
        assert!(rt_items.iter().all(|it| !it.label.contains('✓')));
        let none_items = build_priority_menu_items(None, false);
        assert!(none_items.iter().all(|it| !it.label.contains('✓')));
    }

    #[test]
    fn details_keyboard_navigation_and_control_error_messages() {
        assert_eq!(compute_next_detail_row(0, 0, 1), None);
        assert_eq!(compute_next_detail_row(5, 0, -1), Some(0));
        assert_eq!(compute_next_detail_row(5, 2, 10), Some(4));
        assert_eq!(compute_next_detail_row(5, 3, -2), Some(1));

        assert_eq!(
            format_control_err(false, "暂停进程", "OpenProcess failed: 0x80070005"),
            "权限不足：请点击「管理员提权」后重试"
        );
        assert_eq!(
            format_control_err(true, "暂停进程", "Process exited"),
            "暂停进程失败：目标进程受系统保护或已退出"
        );
    }

    #[test]
    fn detail_meta_cache_invalidates_same_name_pid_reuse_by_create_time_and_evicts_oldest() {
        let mut p = sample_proc(500, "python.exe", 1.0, 64, 4);
        p.create_time = 999_999;
        let now = Instant::now();
        let mut cache = HashMap::new();
        cache.insert(
            500,
            ProcessDetailMeta {
                name: "python.exe".to_string(),
                create_time: 111_111, // older process with identical name & PID
                priority: Some(ProcessPriority::High),
                exe_path: Some(r"C:\OldVenv\python.exe".to_string()),
                refreshed_at: now - Duration::from_secs(10),
            },
        );
        // Same PID + same exe name but different create_time MUST NOT match stale cache!
        assert!(cached_detail_meta_for(&cache, &p).is_none());

        cache.insert(
            501,
            ProcessDetailMeta {
                name: "newer.exe".to_string(),
                create_time: 501_000,
                priority: Some(ProcessPriority::Normal),
                exe_path: None,
                refreshed_at: now,
            },
        );
        evict_detail_meta_if_full(&mut cache, 2);
        assert_eq!(cache.len(), 1);
        assert!(!cache.contains_key(&500));
        assert!(cache.contains_key(&501));
    }

    #[test]
    fn backdrop_generation_guard_blocks_standby_and_stale_updates() {
        assert!(should_apply_backdrop(false, 5, 100, 5, 100));
        // Standby rejects all late backdrop completions.
        assert!(!should_apply_backdrop(true, 5, 100, 5, 100));
        // Stale generation from before standby/resize is rejected.
        assert!(!should_apply_backdrop(false, 6, 100, 5, 100));
        // Different monitor ID is rejected.
        assert!(!should_apply_backdrop(false, 5, 200, 5, 100));
    }

    #[test]
    fn service_and_startup_errors_distinguish_elevated_state() {
        let unelev = format_service_or_startup_err(false, "停止", "服务");
        let elev = format_service_or_startup_err(true, "停止", "服务");
        assert!(unelev.contains("管理员权限"));
        assert!(!elev.contains("管理员权限"));
        assert!(elev.contains("停止服务失败"));
    }

    #[test]
    fn mixed_privilege_group_keeps_healthy_siblings_actionable() {
        let procs = vec![
            sample_proc(1001, "mixed.exe", 1.0, 16, 4),
            sample_proc(1002, "mixed.exe", 2.0, 32, 4),
            sample_proc(1003, "mixed.exe", 0.5, 8, 2),
        ];
        let groups = group_processes(&procs, &HashSet::new());
        let sel = Selection::group(&groups[0], |i| {
            let pin = match procs[i].pid {
                1002 => ProcessPin::UnpinnedAccessDenied,
                _ => ProcessPin::Invalid,
            };
            Some(SelectedProcess::new(&procs[i], pin))
        })
        .unwrap();

        // Simulate 1001 live, 1002 elevated/unpinned, 1003 exited/reused.
        let gated = sel.actionable_targets(|p| match p.pid {
            1001 => MemberGate::Live,
            1002 => MemberGate::UnpinnedAccessDenied,
            _ => MemberGate::ExitedOrReused,
        });
        assert_eq!(gated.targets, vec![(1001, Some(1001 * 1000))]);
        assert_eq!(gated.unpinned_denied, 1);
        assert_eq!(gated.stale, 1);

        // When all members are access-denied, targets is empty but unpinned_denied > 0
        // so UI reports elevation required rather than falsely claiming process exited.
        let all_denied = sel.actionable_targets(|_| MemberGate::UnpinnedAccessDenied);
        assert!(all_denied.targets.is_empty());
        assert_eq!(all_denied.unpinned_denied, 3);
        assert_eq!(all_denied.stale, 0);
    }

    #[test]
    fn rammap_outcome_formatting_reports_failures_partial_and_success_honestly() {
        let failed = RamMapReport {
            action: RamMapAction::DeepCleanAll,
            kernel_steps_ok: 0,
            kernel_steps_denied: 5,
            user_procs_trimmed: 25,
            avail_delta_bytes: 50 * 1024 * 1024,
            standby_reclaimed_bytes: 0,
            modified_flushed_bytes: 0,
            combined_pages: 0,
            combined_bytes: 0,
            needs_elevation: false,
        };
        let (msg, is_err) = TaskMgrApp::format_rammap_outcome(&Ok(failed));
        assert!(is_err);
        assert!(msg.contains("失败"));

        let partial = RamMapReport {
            action: RamMapAction::DeepCleanAll,
            kernel_steps_ok: 3,
            kernel_steps_denied: 2,
            user_procs_trimmed: 5,
            avail_delta_bytes: 16 * 1024 * 1024,
            standby_reclaimed_bytes: 128 * 1024 * 1024,
            modified_flushed_bytes: 0,
            combined_pages: 0,
            combined_bytes: 0,
            needs_elevation: false,
        };
        let (msg, is_err) = TaskMgrApp::format_rammap_outcome(&Ok(partial));
        assert!(!is_err);
        assert!(msg.contains("3/5"));

        let (err_msg, is_err) = TaskMgrApp::format_rammap_outcome(&Err("已取消 UAC 提权授权".to_string()));
        assert!(is_err);
        assert_eq!(err_msg, "已取消 UAC 提权授权");
    }

    #[test]
    fn standby_reset_and_wake_history_invariants_prevent_stale_spikes_and_nans() {
        let mut cpu_hist = HistoryRing::new(60);
        let mut ram_hist = HistoryRing::new(60);
        let mut gpu_hist = HistoryRing::new(60);
        let mut io_hist = HistoryRing::new(60);

        cpu_hist.push(95.0);
        ram_hist.fill(82.0);
        gpu_hist.push(88.0);
        io_hist.push(450.0);

        // Standby reset clears all historical spikes cleanly.
        cpu_hist.reset();
        ram_hist.reset();
        gpu_hist.reset();
        io_hist.reset();
        assert!(cpu_hist.as_slice().iter().all(|&v| v == 0.0));
        assert!(ram_hist.as_slice().iter().all(|&v| v == 0.0));
        assert!(gpu_hist.as_slice().iter().all(|&v| v == 0.0));
        assert!(io_hist.as_slice().iter().all(|&v| v == 0.0));

        // Wake re-seeds RAM smoothly and sanitizes non-finite values.
        ram_hist.fill(54.5);
        assert!(ram_hist.as_slice().iter().all(|&v| (v - 54.5).abs() < 1e-4));
        cpu_hist.push(f32::NAN);
        assert!(cpu_hist.as_slice().iter().all(|v| v.is_finite()));

        // DirectWriteCache::trim_to(0) releases cached glyph entries cleanly.
        let mut text = DirectWriteCache::with_capacity(64);
        text.trim_to(0);
    }

    #[test]
    fn rammap_generation_guard_rejects_standby_and_pre_standby_late_completions() {
        // Active window with matching generation applies cleanly.
        assert!(should_apply_rammap(false, 1, 1));
        // Late WM_RAMMAP_DONE arriving while parked in standby must never apply or render.
        assert!(!should_apply_rammap(true, 1, 1));
        // Stale completion from before enter_standby() arriving after wake_from_standby() is dropped.
        assert!(!should_apply_rammap(false, 2, 1));
    }

    #[test]
    fn virtual_list_navigation_and_scroll_clamp_cleanly_on_home_end_shrink_and_empty() {
        let rows = vec![
            ProcRow::Section { category: ProcessCategory::App, group_count: 1 },
            ProcRow::Group { group_idx: 0 },
            ProcRow::Section { category: ProcessCategory::Background, group_count: 1 },
            ProcRow::Group { group_idx: 1 },
        ];
        assert_eq!(compute_first_selectable_row(&rows), Some(1));
        assert_eq!(compute_last_selectable_row(&rows), Some(3));
        // Saturating arithmetic on extreme deltas never overflows.
        assert_eq!(compute_next_selectable_row(&rows, 1, isize::MAX), Some(3));
        assert_eq!(compute_next_selectable_row(&rows, 3, isize::MIN), Some(1));
        assert_eq!(compute_next_detail_row(10, 5, isize::MAX), Some(9));
        assert_eq!(compute_next_detail_row(10, 5, isize::MIN), Some(0));

        // Flat list navigation (Details / Startup / Services) with None initial selection and Home/End.
        assert_eq!(TaskMgrApp::step_flat_row(5, None, 1), Some(0));
        assert_eq!(TaskMgrApp::step_flat_row(5, None, -1), Some(4));
        assert_eq!(TaskMgrApp::step_flat_row(0, None, 1), None);
        assert_eq!(TaskMgrApp::edge_flat_row(5, false), Some(0));
        assert_eq!(TaskMgrApp::edge_flat_row(5, true), Some(4));
        assert_eq!(TaskMgrApp::edge_flat_row(0, true), None);

        // Section-only or empty lists return None cleanly.
        let sections_only = vec![ProcRow::Section { category: ProcessCategory::App, group_count: 0 }];
        assert_eq!(compute_first_selectable_row(&sections_only), None);
        assert_eq!(compute_last_selectable_row(&sections_only), None);
        assert_eq!(compute_first_selectable_row(&[]), None);

        // Viewport scroll clamping when list shrinks or becomes empty.
        let mut vp = VirtualViewport::new(200, 30.0, 300.0);
        vp.set_scroll(5000.0);
        assert!(vp.scroll_y > 0.0);
        vp.total_rows = 5;
        vp.set_scroll(vp.scroll_y);
        assert_eq!(vp.scroll_y, 0.0);
        assert_eq!(vp.max_scroll(), 0.0);
        vp.total_rows = 0;
        vp.set_scroll(vp.scroll_y);
        assert_eq!(vp.scroll_y, 0.0);
        assert!(vp.hit_test(10.0).is_none());
    }

    #[test]
    fn zero_alloc_case_insensitive_compare_and_contains_match_ascii_and_unicode() {
        assert_eq!(cmp_ignore_case("Chrome.exe", "chrome.EXE"), std::cmp::Ordering::Equal);
        assert_eq!(cmp_ignore_case("alpha", "BETA"), std::cmp::Ordering::Less);
        assert_eq!(cmp_ignore_case("Café", "café"), std::cmp::Ordering::Equal);
        assert!(contains_ci("C:\\Program Files\\Chrome.EXE", "chrome"));
        assert!(!contains_ci("svchost.exe", "explorer"));
        assert!(contains_ci("任务管理器.exe", "管理"));
    }

    #[test]
    fn chart_scaling_and_tiny_window_layout_sanitize_nan_zero_inf_and_extreme_values() {
        // Zero, negative, NaN, and Inf values clamp cleanly into [0.0, 1.0].
        assert_eq!(normalize_chart_value(0.0, 100.0), 0.0);
        assert_eq!(normalize_chart_value(-50.0, 100.0), 0.0);
        assert_eq!(normalize_chart_value(f32::NAN, 100.0), 0.0);
        assert_eq!(normalize_chart_value(f32::INFINITY, 100.0), 0.0);
        assert_eq!(normalize_chart_value(50.0, 0.0), 0.0);
        assert_eq!(normalize_chart_value(50.0, -10.0), 0.0);
        assert_eq!(normalize_chart_value(50.0, f32::NAN), 0.0);
        assert_eq!(normalize_chart_value(50.0, f32::INFINITY), 0.0);
        assert!((normalize_chart_value(50.0, 100.0) - 0.5).abs() < 1e-6);
        assert_eq!(normalize_chart_value(f32::MAX, 100.0), 1.0);

        // chart_point_y always returns a finite coordinate within [gy + 1, gy + gh - 1].
        for (val, max_v) in [
            (0.0, 100.0),
            (100.0, 100.0),
            (f32::NAN, 100.0),
            (f32::INFINITY, f32::INFINITY),
            (f32::MAX, 1e-4),
            (-10.0, 0.0),
        ] {
            let y = chart_point_y(50.0, 120.0, val, max_v);
            assert!(y.is_finite());
            assert!((51.0..=169.0).contains(&y), "y={y} out of bounds for val={val}, max={max_v}");
        }
        // Degenerate height (gh = 0 or NaN) stays finite without inverting.
        assert!(chart_point_y(10.0, 0.0, 50.0, 100.0).is_finite());
        assert!(chart_point_y(f32::NAN, f32::NAN, f32::NAN, f32::NAN).is_finite());

        // Tiny window resize returns None or strictly non-negative, non-overflowing chart bounds.
        assert!(compute_perf_quad_layout(RectF { x: 0.0, y: 0.0, w: 16.0, h: 16.0 }, 1.0).is_none());
        assert!(compute_perf_quad_layout(RectF { x: 0.0, y: 0.0, w: 10.0, h: 10.0 }, 2.0).is_none());
        let cramped = compute_perf_quad_layout(RectF { x: 0.0, y: 0.0, w: 80.0, h: 100.0 }, 1.0).unwrap();
        assert!(cramped.cw >= 1.0 && cramped.ch >= 1.0);
        assert!(cramped.chart_w <= cramped.cw);
        assert!(cramped.chart_h <= cramped.ch);
        assert_eq!(cramped.chart_w, 0.0);
        assert_eq!(cramped.chart_h, 0.0);

        let normal = compute_perf_quad_layout(RectF { x: 18.0, y: 120.0, w: 1000.0, h: 500.0 }, 1.0).unwrap();
        assert!(normal.chart_w > 100.0 && normal.chart_w < normal.cw);
        assert!(normal.chart_h > 100.0 && normal.chart_h < normal.ch);
    }

    #[test]
    fn wm_char_surrogate_pair_and_utf8_search_editing_never_panic() {
        let mut pending = None;
        let mut search = String::new();
        let mut focused = false;

        // High surrogate (0xD83D) followed by low surrogate (0xDE80) -> '🚀'.
        assert_eq!(decode_wm_char(&mut pending, 0xD83D), None);
        assert_eq!(decode_wm_char(&mut pending, 0xDE80), Some('🚀'));
        assert_eq!(pending, None);

        // Unpaired low surrogate is ignored cleanly.
        assert_eq!(decode_wm_char(&mut pending, 0xDE80), None);
        // Unpaired high surrogate followed by CJK '微' (0x5FAE) drops orphan and yields '微'.
        assert_eq!(decode_wm_char(&mut pending, 0xD83D), None);
        assert_eq!(decode_wm_char(&mut pending, '微' as u16), Some('微'));

        assert!(edit_search(&mut search, &mut focused, '微'));
        assert!(edit_search(&mut search, &mut focused, '🚀'));
        assert_eq!(search, "微🚀");
        assert!(edit_search(&mut search, &mut focused, '\u{8}'));
        assert_eq!(search, "微");
    }

    #[test]
    fn prune_expanded_groups_drops_vanished_keys_and_preserves_live_ones() {
        let procs = vec![
            sample_proc(10, "chrome.exe", 1.0, 100, 4),
            sample_proc(11, "chrome.exe", 1.0, 100, 4),
            sample_proc(20, "code.exe", 0.5, 50, 2),
        ];
        let groups = group_processes(&procs, &HashSet::new());

        let mut expanded = HashSet::new();
        expanded.insert("chrome.exe".to_string());
        for i in 0..100 {
            expanded.insert(format!("vanished_{i}.exe"));
        }
        prune_expanded_groups(&mut expanded, &groups);
        assert_eq!(expanded.len(), 1);
        assert!(expanded.contains("chrome.exe"));
        assert!(expanded.capacity() <= 32);

        // Empty groups snapshot (e.g. transient query failure) does not wipe user state.
        prune_expanded_groups(&mut expanded, &[]);
        assert!(expanded.contains("chrome.exe"));
    }

    #[test]
    fn com_init_uninit_gating_matches_win32_apartment_contract() {
        use windows::Win32::Foundation::{E_OUTOFMEMORY, RPC_E_CHANGED_MODE};

        assert!(com_init_requires_uninit(S_OK));
        assert!(com_init_requires_uninit(S_FALSE));
        assert!(!com_init_requires_uninit(RPC_E_CHANGED_MODE));
        assert!(!com_init_requires_uninit(E_OUTOFMEMORY));
        assert!(!com_init_requires_uninit(HRESULT(0x8000_4005_u32 as i32)));
    }

    #[test]
    fn pin_open_error_classification_uses_captured_hresult() {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

        assert!(matches!(
            classify_pin_open_error(ERROR_INVALID_PARAMETER.to_hresult()),
            ProcessPin::Invalid
        ));
        assert!(matches!(
            classify_pin_open_error(ERROR_ACCESS_DENIED.to_hresult()),
            ProcessPin::UnpinnedAccessDenied
        ));
    }

    #[test]
    fn service_action_generation_concurrency_and_poison_guards_behave_safely() {
        // Generation & standby gate rejects stale/standby service results.
        assert!(should_apply_service_action(false, 4, 4));
        assert!(!should_apply_service_action(true, 4, 4));
        assert!(!should_apply_service_action(false, 5, 4));

        // ResetFlagGuard always clears in-flight flag on normal drop and panic unwind.
        let in_flight = Arc::new(AtomicBool::new(true));
        {
            let _guard = ResetFlagGuard(in_flight.clone());
            assert!(in_flight.load(Ordering::Acquire));
        }
        assert!(!in_flight.load(Ordering::Acquire));

        in_flight.store(true, Ordering::Release);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ResetFlagGuard(in_flight.clone());
            panic!("simulated worker failure");
        }));
        assert!(!in_flight.load(Ordering::Acquire));

        // lock_unpoisoned recovers cleanly after a worker panic poisons a pending slot.
        let slot: Mutex<Option<u64>> = Mutex::new(Some(42));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = slot.lock().unwrap();
            panic!("poison slot");
        }));
        assert!(slot.is_poisoned());
        assert_eq!(lock_unpoisoned(&slot).take(), Some(42));
        assert!(!slot.is_poisoned());
    }
}
