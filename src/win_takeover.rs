//! Native Rust Windows Shell Takeover & Memory Guardian.
//!
//! Inspired by the Rust Windows shell replacement ecosystem (Win-lite / WinRust):
//! 1. Intercepts Windows shell hotkeys (`Win` tap → Apps, `Win+S`/`Win+Q` → Spotlight,
//!    `Win+A` → Control Center, `Win+N` → Notifications, `Win+V` → Rust Clipboard History,
//!    and hardware volume keys → Rust Volume OSD) on a dedicated low-latency `WH_KEYBOARD_LL`
//!    thread while preserving all standard Windows chords (`Win+E`, `Win+D`, `Win+L`, `Win+Arrows`,
//!    `Win+Shift+S`, `Win+Tab`, etc.).
//! 2. Reclaims memory wasted by redundant Windows 11 XAML/WebView2 shell UI hosts that MacDock
//!    replaces (`StartMenuExperienceHost.exe`, `SearchHost.exe`, `SearchApp.exe`, `SearchUI.exe`,
//!    `Widgets.exe`, `WidgetService.exe`, `ShellExperienceHost.exe`).
//! 3. Applies reversible per-user HKCU suppression policies (backed up before change and restored
//!    cleanly on exit or `--restore`) and trims idle working sets of `explorer.exe` and MacDock.
//! 4. Provides lightweight live CPU, RAM, and process-memory telemetry for `fly_sysmon.rs`.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetSystemTimes, OpenProcess, TerminateProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL,
    VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Thread message posted to the main UI thread when an intercepted Windows hotkey fires.
pub const WM_TAKEOVER_ACT: u32 = WM_APP + 77;

pub const ACT_APPS: usize = 1;
pub const ACT_SPOTLIGHT: usize = 2;
pub const ACT_CONTROL_CENTER: usize = 3;
pub const ACT_NOTICES: usize = 4;
pub const ACT_CLIPBOARD: usize = 5;
pub const ACT_VOLUME_OSD: usize = 6;
pub const ACT_SNIP: usize = 7;

/// Harmless unassigned virtual key used to suppress Explorer's Start Menu on Win key release
/// without sticking the Win modifier or triggering any application shortcut.
const VK_MASK: u16 = 0xFC; // VK_NONAME

#[derive(Clone, Copy)]
pub struct TakeoverFlags {
    pub shell_hotkeys: bool,
    pub memory_guardian: bool,
    pub rust_clipboard: bool,
    pub rust_osd: bool,
}

static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static HOOK_TID: AtomicU32 = AtomicU32::new(0);
static ENABLE_HOTKEYS: AtomicBool = AtomicBool::new(true);
static ENABLE_GUARDIAN: AtomicBool = AtomicBool::new(true);
static ENABLE_CLIPBOARD: AtomicBool = AtomicBool::new(true);
static ENABLE_OSD: AtomicBool = AtomicBool::new(true);
static SWEEP_RUNNING: AtomicBool = AtomicBool::new(false);
static POLICIES_APPLIED: AtomicBool = AtomicBool::new(false);

// Hook state (only mutated on the single WH_KEYBOARD_LL thread)
static LWIN_DOWN: AtomicBool = AtomicBool::new(false);
static RWIN_DOWN: AtomicBool = AtomicBool::new(false);
static WIN_CHORD: AtomicBool = AtomicBool::new(false);

// Cumulative session memory-reclamation counters
static TOTAL_RECLAIMED_BYTES: AtomicU64 = AtomicU64::new(0);
static TOTAL_HOST_KILLS: AtomicU64 = AtomicU64::new(0);
static TOTAL_WS_TRIMS: AtomicU64 = AtomicU64::new(0);

/// Redundant Windows 11 XAML/WebView2 shell UI hosts that MacDock replaces.
/// Windows automatically restarts any of these on demand if ever needed later, so reclaiming
/// them while MacDock is active is 100% safe and reversible.
pub const SHELL_HOST_TARGETS: &[(&str, &str)] = &[
    ("StartMenuExperienceHost.exe", "Start Menu → MacDock Apps"),
    ("SearchHost.exe", "Windows Search → Spotlight"),
    ("SearchApp.exe", "Windows Search → Spotlight"),
    ("SearchUI.exe", "Windows Search → Spotlight"),
    ("Widgets.exe", "Widgets Board (WebView2)"),
    ("WidgetService.exe", "Widgets Service"),
    ("ShellExperienceHost.exe", "Quick Settings / Volume OSD"),
    ("ScreenClippingHost.exe", "Snipping Overlay → Native Rust Snip"),
];

#[derive(Clone, Debug)]
pub struct HostStatus {
    pub name: &'static str,
    pub role: &'static str,
    pub running: bool,
    pub working_set_mb: f64,
}

#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub pid: u32,
    pub name: String,
    pub working_set_mb: f64,
}

#[derive(Clone, Debug)]
pub struct SystemSnapshot {
    pub cpu_percent: f32,
    pub ram_used_gb: f64,
    pub ram_total_gb: f64,
    pub ram_percent: u32,
    pub self_ram_mb: f64,
    pub explorer_ram_mb: f64,
    pub reclaimed_mb: f64,
    pub host_kills: u64,
    pub ws_trims: u64,
    pub hosts: Vec<HostStatus>,
    pub top_procs: Vec<ProcInfo>,
    pub guardian_enabled: bool,
    pub hotkeys_enabled: bool,
}

struct CpuSample {
    idle: u64,
    kernel: u64,
    user: u64,
    last_pct: f32,
}

static CPU_STATE: LazyLock<Mutex<CpuSample>> = LazyLock::new(|| {
    Mutex::new(CpuSample { idle: 0, kernel: 0, user: 0, last_pct: 0.0 })
});

static LAST_SWEEP: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

// ------------------------------------------------------------------ lifecycle

pub fn start(flags: TakeoverFlags) {
    MAIN_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    update_flags(flags);

    // Spawn dedicated ultra-low-latency keyboard hook thread once
    if HOOK_TID.load(Ordering::Acquire) == 0 {
        std::thread::spawn(hook_thread);
    }

    if flags.memory_guardian {
        apply_policies();
        reclaim_async();
    }
}

pub fn update_flags(flags: TakeoverFlags) {
    ENABLE_HOTKEYS.store(flags.shell_hotkeys, Ordering::Relaxed);
    ENABLE_CLIPBOARD.store(flags.rust_clipboard, Ordering::Relaxed);
    ENABLE_OSD.store(flags.rust_osd, Ordering::Relaxed);
    let prev_guard = ENABLE_GUARDIAN.swap(flags.memory_guardian, Ordering::Relaxed);
    if flags.memory_guardian && !prev_guard {
        apply_policies();
        reclaim_async();
    } else if !flags.memory_guardian && prev_guard {
        restore_policies();
    }
}

pub fn shutdown() {
    let tid = HOOK_TID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    restore_policies();
}

/// Periodic non-blocking maintenance hook called from the main refresh loop.
/// Only sweeps every 20 seconds when the Memory Guardian is active.
pub fn periodic_tick() {
    if !ENABLE_GUARDIAN.load(Ordering::Relaxed) {
        return;
    }
    let due = {
        let g = LAST_SWEEP.lock().unwrap();
        g.is_none_or(|t| t.elapsed() >= Duration::from_secs(20))
    };
    if due {
        reclaim_async();
    }
}

/// Spawn a non-blocking sweep (debounced so concurrent calls never pile up).
pub fn reclaim_async() {
    if SWEEP_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    *LAST_SWEEP.lock().unwrap() = Some(Instant::now());
    std::thread::spawn(|| {
        let _ = reclaim_now();
        SWEEP_RUNNING.store(false, Ordering::Release);
    });
}

// ------------------------------------------------------------------ WH_KEYBOARD_LL shell hotkey interceptor

fn hook_thread() {
    unsafe {
        let tid = GetCurrentThreadId();
        HOOK_TID.store(tid, Ordering::Release);
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let Ok(hook): windows::core::Result<HHOOK> = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hinst, 0) else {
            HOOK_TID.store(0, Ordering::Release);
            return;
        };
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(hook);
        HOOK_TID.store(0, Ordering::Release);
    }
}

fn post_action(act: usize) {
    let tid = MAIN_TID.load(Ordering::Relaxed);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_TAKEOVER_ACT, WPARAM(act), LPARAM(0));
        }
    }
}

fn send_mask_key() {
    unsafe {
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT { wVk: VIRTUAL_KEY(VK_MASK), ..Default::default() },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(VK_MASK),
                        dwFlags: KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            },
        ];
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn mod_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.0 as i32) < 0 }
}

unsafe extern "system" fn kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }
    let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
    // Ignore our own synthetic mask key or MenuBar shortcuts so we never recurse.
    if (kb.flags.0 & LLKHF_INJECTED.0) != 0 {
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }

    let msg = wp.0 as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    let vk = kb.vkCode as u16;

    // 1. Hardware Volume / Mute keys → pass through to OS Core Audio + trigger lightweight Rust OSD
    if is_down
        && ENABLE_OSD.load(Ordering::Relaxed)
        && (vk == VK_VOLUME_UP.0 || vk == VK_VOLUME_DOWN.0 || vk == VK_VOLUME_MUTE.0)
    {
        post_action(ACT_VOLUME_OSD);
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }

    if !ENABLE_HOTKEYS.load(Ordering::Relaxed) {
        LWIN_DOWN.store(false, Ordering::Relaxed);
        RWIN_DOWN.store(false, Ordering::Relaxed);
        WIN_CHORD.store(false, Ordering::Relaxed);
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }

    // 2. Track Win key press & single-tap release
    if vk == VK_LWIN.0 || vk == VK_RWIN.0 {
        let slot = if vk == VK_LWIN.0 { &LWIN_DOWN } else { &RWIN_DOWN };
        if is_down {
            if !slot.swap(true, Ordering::Relaxed) {
                WIN_CHORD.store(false, Ordering::Relaxed);
            }
            return CallNextHookEx(HHOOK::default(), code, wp, lp);
        } else if is_up {
            let was_down = slot.swap(false, Ordering::Relaxed);
            let other_down = if vk == VK_LWIN.0 {
                RWIN_DOWN.load(Ordering::Relaxed)
            } else {
                LWIN_DOWN.load(Ordering::Relaxed)
            };
            let chord = WIN_CHORD.swap(false, Ordering::Relaxed);
            let other_mods = mod_down(VK_CONTROL) || mod_down(VK_MENU) || mod_down(VK_SHIFT);
            if was_down && !other_down && !chord && !other_mods {
                // Suppress Windows Start Menu cleanly while still letting Win key-up release modifier state
                send_mask_key();
                post_action(ACT_APPS);
            }
            return CallNextHookEx(HHOOK::default(), code, wp, lp);
        }
    }

    // 3. Intercept targeted Win+<key> shell chords while letting Win+E/D/L/Arrows/Shift+S/Tab pass through
    // Auto-clear stale Win flags if a key-up was missed across Lock Screen (Win+L) or UAC secure desktop.
    if LWIN_DOWN.load(Ordering::Relaxed) && !mod_down(VK_LWIN) {
        LWIN_DOWN.store(false, Ordering::Relaxed);
    }
    if RWIN_DOWN.load(Ordering::Relaxed) && !mod_down(VK_RWIN) {
        RWIN_DOWN.store(false, Ordering::Relaxed);
    }
    let win_held = LWIN_DOWN.load(Ordering::Relaxed) || RWIN_DOWN.load(Ordering::Relaxed);
    if win_held && is_down {
        WIN_CHORD.store(true, Ordering::Relaxed);
        let shift = mod_down(VK_SHIFT);
        let no_ctrl_alt = !mod_down(VK_CONTROL) && !mod_down(VK_MENU);
        if no_ctrl_alt && shift && vk == b'S' as u16 {
            send_mask_key();
            post_action(ACT_SNIP);
            return LRESULT(1); // Handled by native zero-RAM Rust region capture (no ScreenClippingHost bloat)
        }
        if no_ctrl_alt && !shift {
            let act = match vk {
                x if x == b'S' as u16 || x == b'Q' as u16 => Some(ACT_SPOTLIGHT),
                x if x == b'A' as u16 => Some(ACT_CONTROL_CENTER),
                x if x == b'N' as u16 => Some(ACT_NOTICES),
                x if x == b'V' as u16 && ENABLE_CLIPBOARD.load(Ordering::Relaxed) => Some(ACT_CLIPBOARD),
                _ => None,
            };
            if let Some(a) = act {
                send_mask_key();
                post_action(a);
                return LRESULT(1); // Swallow so SearchHost / ShellExperienceHost / TextInputHost never wake!
            }
        }
    }

    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

// ------------------------------------------------------------------ Reversible HKCU Policy Suppression

struct RegPolicy {
    key_id: &'static str,
    subkey: &'static str,
    value_name: &'static str,
    desired: u32,
}

const HKCU_POLICIES: &[RegPolicy] = &[
    // Prevent Windows 11 Widgets (Edge WebView2) from auto-launching in the background
    RegPolicy {
        key_id: "TaskbarDa",
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        value_name: "TaskbarDa",
        desired: 0,
    },
    // Prevent SearchHost from warming Bing WebView2 suggestions in the background
    RegPolicy {
        key_id: "BingSearchEnabled",
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Search",
        value_name: "BingSearchEnabled",
        desired: 0,
    },
];

fn backup_path() -> String {
    format!("{}\\win_policy_backup.json", crate::config::dir())
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn read_hkcu_dword(subkey: &str, name: &str) -> Option<u32> {
    unsafe {
        let sk = wide_z(subkey);
        let vn = wide_z(name);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sk.as_ptr()), 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut val = 0u32;
        let mut len = size_of::<u32>() as u32;
        let mut kind = REG_VALUE_TYPE::default();
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(vn.as_ptr()),
            None,
            Some(&mut kind),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut len),
        )
        .is_ok()
            && kind == REG_DWORD;
        let _ = RegCloseKey(hkey);
        ok.then_some(val)
    }
}

fn write_hkcu_dword(subkey: &str, name: &str, value: u32) {
    unsafe {
        let sk = wide_z(subkey);
        let vn = wide_z(name);
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            0,
            PWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .is_ok()
        {
            let bytes = value.to_le_bytes();
            let _ = RegSetValueExW(hkey, PCWSTR(vn.as_ptr()), 0, REG_DWORD, Some(&bytes));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn delete_hkcu_value(subkey: &str, name: &str) {
    unsafe {
        let sk = wide_z(subkey);
        let vn = wide_z(name);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sk.as_ptr()), 0, KEY_WRITE, &mut hkey).is_ok() {
            let _ = RegDeleteValueW(hkey, PCWSTR(vn.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

/// Apply reversible per-user HKCU policies, saving exact original values first.
pub fn apply_policies() {
    if POLICIES_APPLIED.swap(true, Ordering::AcqRel) {
        return;
    }
    let bp = backup_path();
    // Never overwrite an existing backup (preserves true pre-MacDock Windows defaults across crashes).
    if !std::path::Path::new(&bp).exists() {
        let mut map = serde_json::Map::new();
        for p in HKCU_POLICIES {
            match read_hkcu_dword(p.subkey, p.value_name) {
                Some(v) => {
                    map.insert(p.key_id.to_string(), json!(v));
                }
                None => {
                    map.insert(p.key_id.to_string(), Value::Null);
                }
            }
        }
        let _ = std::fs::create_dir_all(crate::config::dir());
        if let Ok(s) = serde_json::to_string_pretty(&Value::Object(map)) {
            let _ = std::fs::write(&bp, s);
        }
    }
    for p in HKCU_POLICIES {
        write_hkcu_dword(p.subkey, p.value_name, p.desired);
    }
}

/// Restore exact original per-user HKCU values from backup (called on exit, toggle-off, and `--restore`).
pub fn restore_policies() {
    POLICIES_APPLIED.store(false, Ordering::Release);
    let bp = backup_path();
    let Ok(raw) = std::fs::read_to_string(&bp) else { return };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else { return };
    for p in HKCU_POLICIES {
        match map.get(p.key_id) {
            Some(Value::Number(n)) => {
                if let Some(v) = n.as_u64() {
                    write_hkcu_dword(p.subkey, p.value_name, v as u32);
                }
            }
            Some(Value::Null) => delete_hkcu_value(p.subkey, p.value_name),
            _ => {}
        }
    }
    let _ = std::fs::remove_file(&bp);
}

// ------------------------------------------------------------------ Process Guardian & Working Set Trimmer

fn is_shell_bloat_target(name: &str) -> bool {
    SHELL_HOST_TARGETS.iter().any(|(target, _)| target.eq_ignore_ascii_case(name))
}

fn proc_working_set(h: HANDLE) -> u64 {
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

/// Enumerate all active processes via ToolHelp32 snapshot: `(pid, exe_name)`.
fn enum_processes() -> Vec<(u32, String)> {
    let mut out = Vec::with_capacity(256);
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut pe = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut pe).is_ok() {
            loop {
                let len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                let name = String::from_utf16_lossy(&pe.szExeFile[..len]);
                out.push((pe.th32ProcessID, name));
                if Process32NextW(snap, &mut pe).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Immediately reclaim redundant Windows shell UI hosts and trim idle working sets of
/// `explorer.exe` and MacDock itself. Returns bytes reclaimed during this sweep.
pub fn reclaim_now() -> u64 {
    let mut reclaimed = 0u64;
    let procs = enum_processes();
    let self_pid = std::process::id();

    for (pid, name) in procs {
        if pid == 0 || pid == self_pid {
            continue;
        }
        if is_shell_bloat_target(&name) {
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
        } else if name.eq_ignore_ascii_case("explorer.exe") {
            // Never kill explorer.exe (needed for desktop & file dialogs) — gently trim its hidden taskbar RAM.
            unsafe {
                if let Ok(h) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    reclaimed += trim_handle(h);
                    let _ = CloseHandle(h);
                }
            }
        }
    }

    // Trim MacDock's own idle working set too so our resident RAM stays ultra-lean.
    reclaimed += trim_self_working_set();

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

    // Collapse the 3 Search* aliases into one clean status entry for readability
    let display_targets: &[(&str, &str, &[&str])] = &[
        ("StartMenuExperienceHost", "Start Menu → Apps", &["startmenuexperiencehost.exe"]),
        ("SearchHost", "Windows Search → Spotlight", &["searchhost.exe", "searchapp.exe", "searchui.exe"]),
        ("Widgets / WebView2", "Widgets Bloat", &["widgets.exe", "widgetservice.exe"]),
        ("ShellExperienceHost", "Quick Settings / OSD", &["shellexperiencehost.exe"]),
    ];
    let hosts = display_targets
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
        .collect();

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_bloat_target_matching_is_case_insensitive_and_safe() {
        assert!(is_shell_bloat_target("StartMenuExperienceHost.exe"));
        assert!(is_shell_bloat_target("searchhost.exe"));
        assert!(is_shell_bloat_target("WIDGETS.EXE"));
        assert!(is_shell_bloat_target("ShellExperienceHost.exe"));
        // Explorer & critical system processes must NEVER be in the kill target list
        assert!(!is_shell_bloat_target("explorer.exe"));
        assert!(!is_shell_bloat_target("dwm.exe"));
        assert!(!is_shell_bloat_target("csrss.exe"));
        assert!(!is_shell_bloat_target("chrome.exe"));
    }
}
