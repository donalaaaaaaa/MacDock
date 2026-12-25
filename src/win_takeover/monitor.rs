//! Session-scoped process guardian, working-set trimmer, and live CPU/RAM snapshot.

use super::*;

// ------------------------------------------------------------------ Process Guardian & Working Set Trimmer

pub(super) fn is_shell_bloat_target(name: &str) -> bool {
    SHELL_HOST_TARGETS.iter().any(|(target, _)| target.eq_ignore_ascii_case(name))
}

pub(super) fn is_snipping_editor_proc(name: &str) -> bool {
    name.eq_ignore_ascii_case("SnippingTool.exe") || name.eq_ignore_ascii_case("ScreenSketch.exe")
}

/// Returns true if `target_pid` currently owns a visible or minimized top-level window,
/// or (for UWP apps like `ScreenSketch.exe` / `SnippingTool.exe`) a child `CoreWindow` hosted
/// inside a visible or minimized `ApplicationFrameWindow`.
pub(super) fn pid_has_active_window(target_pid: u32, proc_name: &str) -> bool {
    struct Probe {
        target_pid: u32,
        check_uwp_frame: bool,
        found: bool,
    }
    unsafe extern "system" fn each_child(child: HWND, lp: LPARAM) -> BOOL {
        let probe = &mut *(lp.0 as *mut Probe);
        let mut cpid = 0u32;
        GetWindowThreadProcessId(child, Some(&mut cpid));
        if cpid == probe.target_pid {
            probe.found = true;
            return false.into();
        }
        true.into()
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let probe = &mut *(lp.0 as *mut Probe);
        if IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == probe.target_pid {
                probe.found = true;
                return false.into();
            }
            if probe.check_uwp_frame {
                let mut cls = [0u16; 32];
                let n = GetClassNameW(hwnd, &mut cls) as usize;
                if n == "ApplicationFrameWindow".len()
                    && String::from_utf16_lossy(&cls[..n]) == "ApplicationFrameWindow"
                {
                    let _ = EnumChildWindows(hwnd, Some(each_child), lp);
                    if probe.found {
                        return false.into();
                    }
                }
            }
        }
        true.into()
    }
    let mut probe = Probe {
        target_pid,
        check_uwp_frame: is_snipping_editor_proc(proc_name),
        found: false,
    };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut probe as *mut Probe as isize));
    }
    probe.found
}

pub(super) fn should_terminate_host(name: &str, has_visible_window: impl FnOnce() -> bool) -> bool {
    if !is_shell_bloat_target(name) {
        return false;
    }
    if is_snipping_editor_proc(name) {
        return !has_visible_window();
    }
    true
}

pub(super) fn proc_working_set(h: HANDLE) -> u64 {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb).as_bool() {
            pmc.WorkingSetSize as u64
        } else {
            0
        }
    }
}

fn trim_handle(h: HANDLE) -> u64 {
    let before = proc_working_set(h);
    let ok = unsafe { K32EmptyWorkingSet(h) }.as_bool();
    if !ok {
        return 0;
    }
    let after = proc_working_set(h);
    TOTAL_WS_TRIMS.fetch_add(1, Ordering::Relaxed);
    before.saturating_sub(after)
}

/// Enumerate active processes in the current interactive user session via ToolHelp32 snapshot.
/// Filters by `ProcessIdToSessionId` so other RDP/multi-user or Session 0 processes are never touched.
pub(super) fn enum_processes() -> Vec<(u32, String)> {
    let mut out = Vec::with_capacity(256);
    let mut my_sid = 0u32;
    let filter_sid = unsafe { ProcessIdToSessionId(std::process::id(), &mut my_sid) != 0 };
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut pe = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut pe).is_ok() {
            loop {
                let mut same_session = true;
                if filter_sid {
                    let mut sid = 0u32;
                    same_session = ProcessIdToSessionId(pe.th32ProcessID, &mut sid) != 0 && sid == my_sid;
                }
                if same_session {
                    let len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                    let name = String::from_utf16_lossy(&pe.szExeFile[..len]);
                    out.push((pe.th32ProcessID, name));
                }
                if Process32NextW(snap, &mut pe).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Immediately reclaim redundant Windows shell UI hosts in the current user session.
/// Never kills or unconditionally empties `explorer.exe`'s working set (avoiding DWM/desktop
/// hard page-fault spikes); manual trim remains available via `trim_pid`.
pub fn reclaim_now() -> u64 {
    let mut reclaimed = 0u64;
    let procs = enum_processes();
    let self_pid = std::process::id();

    for (pid, name) in procs {
        if pid == 0 || pid == self_pid {
            continue;
        }
        if should_terminate_host(&name, || pid_has_active_window(pid, &name)) {
            unsafe {
                if let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    let ws = proc_working_set(h);
                    if TerminateProcess(h, 0).is_ok() {
                        reclaimed += ws;
                        TOTAL_HOST_KILLS.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = CloseHandle(h);
                }
            }
        }
    }

    if reclaimed > 0 {
        TOTAL_RECLAIMED_BYTES.fetch_add(reclaimed, Ordering::Relaxed);
    }
    reclaimed
}

pub fn trim_self_working_set() -> u64 {
    unsafe { trim_handle(GetCurrentProcess()) }
}

pub fn trim_pid(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let saved = trim_handle(h);
        let _ = CloseHandle(h);
        if saved > 0 {
            TOTAL_RECLAIMED_BYTES.fetch_add(saved, Ordering::Relaxed);
        }
        true
    }
}

pub fn terminate_pid(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let ws = proc_working_set(h);
        let ok = TerminateProcess(h, 0).is_ok();
        let _ = CloseHandle(h);
        if ok && ws > 0 {
            TOTAL_RECLAIMED_BYTES.fetch_add(ws, Ordering::Relaxed);
        }
        ok
    }
}

// ------------------------------------------------------------------ Live CPU / RAM / Process Snapshot

fn filetime_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn sample_cpu_percent() -> f32 {
    unsafe {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        if GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_err() {
            return 0.0;
        }
        let (i, k, u) = (filetime_u64(idle), filetime_u64(kernel), filetime_u64(user));
        let mut st = CPU_STATE.lock().unwrap();
        let di = i.saturating_sub(st.idle);
        let dk = k.saturating_sub(st.kernel);
        let du = u.saturating_sub(st.user);
        let total = dk.saturating_add(du);
        if st.kernel != 0 && total > 0 {
            let busy = total.saturating_sub(di);
            st.last_pct = ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32;
        }
        st.idle = i;
        st.kernel = k;
        st.user = u;
        st.last_pct
    }
}

pub fn system_snapshot() -> SystemSnapshot {
    let cpu_percent = sample_cpu_percent();
    let (ram_used_gb, ram_total_gb, ram_percent) = unsafe {
        let mut ms = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut ms).is_ok() && ms.ullTotalPhys > 0 {
            let total = ms.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0);
            let used = ms.ullTotalPhys.saturating_sub(ms.ullAvailPhys) as f64 / (1024.0 * 1024.0 * 1024.0);
            (used, total, ms.dwMemoryLoad)
        } else {
            (0.0, 0.0, 0)
        }
    };

    let self_ram_mb = unsafe { proc_working_set(GetCurrentProcess()) } as f64 / (1024.0 * 1024.0);
    let mut explorer_ram_mb = 0.0f64;

    let procs = enum_processes();
    let mut host_mem: HashMap<String, f64> = HashMap::new();
    let mut all_procs: Vec<ProcInfo> = Vec::with_capacity(procs.len());

    for (pid, name) in procs {
        if pid <= 4 {
            continue;
        }
        let ws_mb = unsafe {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => {
                    let b = proc_working_set(h);
                    let _ = CloseHandle(h);
                    b as f64 / (1024.0 * 1024.0)
                }
                Err(_) => 0.0,
            }
        };
        if ws_mb <= 0.1 {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "explorer.exe" {
            explorer_ram_mb += ws_mb;
        }
        if is_shell_bloat_target(&name) {
            *host_mem.entry(lower).or_insert(0.0) += ws_mb;
        }
        all_procs.push(ProcInfo { pid, name, working_set_mb: ws_mb });
    }

    all_procs.sort_by(|a, b| b.working_set_mb.total_cmp(&a.working_set_mb));
    all_procs.truncate(8);

    // Collapse related aliases into clean status entries for readability
    let display_targets: &[(&str, &str, &[&str])] = &[
        ("StartMenuExperienceHost", "Start Menu → Apps", &["startmenuexperiencehost.exe"]),
        ("SearchHost", "Windows Search → Spotlight", &["searchhost.exe", "searchapp.exe", "searchui.exe"]),
        ("Widgets / WebView2", "Widgets Bloat", &["widgets.exe", "widgetservice.exe"]),
        ("ShellExperienceHost", "Quick Settings / OSD", &["shellexperiencehost.exe"]),
        (
            "SnippingTool / ScreenClipping",
            "Snipping Overlay → Native Rust Snip",
            &["snippingtool.exe", "screenclippinghost.exe", "screensketch.exe"],
        ),
    ];
    let hosts = collapse_display_targets(display_targets, &host_mem);

    SystemSnapshot {
        cpu_percent,
        ram_used_gb,
        ram_total_gb,
        ram_percent,
        self_ram_mb,
        explorer_ram_mb,
        reclaimed_mb: TOTAL_RECLAIMED_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
        host_kills: TOTAL_HOST_KILLS.load(Ordering::Relaxed),
        ws_trims: TOTAL_WS_TRIMS.load(Ordering::Relaxed),
        hosts,
        top_procs: all_procs,
        guardian_enabled: ENABLE_GUARDIAN.load(Ordering::Relaxed),
        hotkeys_enabled: ENABLE_HOTKEYS.load(Ordering::Relaxed),
    }
}

pub(super) fn collapse_display_targets(
    display_targets: &[(&'static str, &'static str, &[&'static str])],
    host_mem: &HashMap<String, f64>,
) -> Vec<HostStatus> {
    display_targets
        .iter()
        .map(|&(name, role, aliases)| {
            let mut mb = 0.0;
            let mut running = false;
            for &a in aliases {
                if let Some(&v) = host_mem.get(a) {
                    mb += v;
                    running = true;
                }
            }
            HostStatus { name, role, running, working_set_mb: mb }
        })
        .collect()
}

