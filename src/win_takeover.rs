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
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, CloseHandle, FILETIME, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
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
    GetCurrentProcess, GetCurrentThread, GetCurrentThreadId, GetSystemTimes, OpenProcess, SetThreadPriority,
    TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL,
    VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_SNAPSHOT, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EnumChildWindows, EnumWindows, GetClassNameW, GetMessageW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_APP,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
}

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
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_TID: AtomicU32 = AtomicU32::new(0);
static HOOK_STARTING: AtomicBool = AtomicBool::new(false);
static HOOK_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static ENABLE_HOTKEYS: AtomicBool = AtomicBool::new(true);
static ENABLE_GUARDIAN: AtomicBool = AtomicBool::new(true);
static ENABLE_CLIPBOARD: AtomicBool = AtomicBool::new(true);
static ENABLE_OSD: AtomicBool = AtomicBool::new(true);
static SWEEP_RUNNING: AtomicBool = AtomicBool::new(false);
static TAKEOVER_POLICIES_APPLIED: AtomicBool = AtomicBool::new(false);
static GUARDIAN_POLICIES_APPLIED: AtomicBool = AtomicBool::new(false);

// Hook state (only mutated on the single WH_KEYBOARD_LL thread)
static LWIN_DOWN: AtomicBool = AtomicBool::new(false);
static RWIN_DOWN: AtomicBool = AtomicBool::new(false);
static WIN_CHORD: AtomicBool = AtomicBool::new(false);
static PRTSC_SWALLOWED: AtomicBool = AtomicBool::new(false);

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
    ("SnippingTool.exe", "Snipping Overlay → Native Rust Snip"),
    ("ScreenSketch.exe", "Snipping Overlay → Native Rust Snip"),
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

#[derive(Clone, Debug, Default)]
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

/// Bind the resident main UI HWND so intercepted hotkeys are delivered via `PostMessageW`
/// instead of `PostThreadMessageW` (which modal menu/drag loops silently discard).
pub fn set_main_hwnd(hwnd: HWND) {
    MAIN_HWND.store(hwnd.0 as isize, Ordering::Release);
}

fn needs_keyboard_hook(flags: TakeoverFlags) -> bool {
    flags.shell_hotkeys || flags.rust_clipboard || flags.rust_osd
}

fn ensure_hook_running(want: bool) {
    let _g = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if want {
        if HOOK_TID.load(Ordering::Acquire) == 0 && !HOOK_STARTING.swap(true, Ordering::AcqRel) {
            let _ = std::thread::Builder::new().name("takeover-kb-hook".into()).spawn(hook_thread);
        }
    } else {
        let tid = HOOK_TID.swap(0, Ordering::AcqRel);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn start(flags: TakeoverFlags) {
    MAIN_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    ENABLE_HOTKEYS.store(flags.shell_hotkeys, Ordering::Relaxed);
    ENABLE_CLIPBOARD.store(flags.rust_clipboard, Ordering::Relaxed);
    ENABLE_OSD.store(flags.rust_osd, Ordering::Relaxed);
    ENABLE_GUARDIAN.store(flags.memory_guardian, Ordering::Relaxed);

    ensure_hook_running(needs_keyboard_hook(flags));

    if flags.shell_hotkeys {
        apply_policy_group(PolicyGroup::Takeover);
    } else {
        restore_policy_group(PolicyGroup::Takeover);
    }

    if flags.memory_guardian {
        apply_policy_group(PolicyGroup::Guardian);
        reclaim_async();
    } else {
        restore_policy_group(PolicyGroup::Guardian);
    }
}

pub fn update_flags(flags: TakeoverFlags) {
    let prev_hotkeys = ENABLE_HOTKEYS.swap(flags.shell_hotkeys, Ordering::Relaxed);
    ENABLE_CLIPBOARD.store(flags.rust_clipboard, Ordering::Relaxed);
    ENABLE_OSD.store(flags.rust_osd, Ordering::Relaxed);
    let prev_guard = ENABLE_GUARDIAN.swap(flags.memory_guardian, Ordering::Relaxed);

    ensure_hook_running(needs_keyboard_hook(flags));

    if flags.shell_hotkeys && !prev_hotkeys {
        apply_policy_group(PolicyGroup::Takeover);
    } else if !flags.shell_hotkeys && prev_hotkeys {
        restore_policy_group(PolicyGroup::Takeover);
    }

    if flags.memory_guardian && !prev_guard {
        apply_policy_group(PolicyGroup::Guardian);
        reclaim_async();
    } else if !flags.memory_guardian && prev_guard {
        restore_policy_group(PolicyGroup::Guardian);
    }
}

pub fn shutdown() {
    ensure_hook_running(false);
    restore_policies();
}

/// Periodic non-blocking maintenance hook called from the main refresh loop.
/// Only checks headless Windows Snipping Tool background processes every 60 seconds so we never
/// trigger a DWM/taskbar flicker by repeatedly killing auto-respawning shell hosts.
pub fn periodic_tick() {
    if !ENABLE_GUARDIAN.load(Ordering::Relaxed) {
        return;
    }
    let due = {
        let g = LAST_SWEEP.lock().unwrap();
        g.is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
    };
    if due {
        reclaim_snip_background_async();
    }
}

/// Dispatch a gentle background sweep onto a single persistent worker (no per-minute OS thread churn).
fn reclaim_snip_background_async() {
    static SWEEP_TX: LazyLock<std::sync::mpsc::SyncSender<()>> = LazyLock::new(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let _ = std::thread::Builder::new().name("takeover-sweep".into()).spawn(move || {
            while rx.recv().is_ok() {
                let _ = reclaim_snip_background_now();
                SWEEP_RUNNING.store(false, Ordering::Release);
            }
        });
        tx
    });
    if SWEEP_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    *LAST_SWEEP.lock().unwrap() = Some(Instant::now());
    if SWEEP_TX.try_send(()).is_err() {
        SWEEP_RUNNING.store(false, Ordering::Release);
    }
}

fn reclaim_snip_background_now() -> u64 {
    let mut reclaimed = 0u64;
    let procs = enum_processes();
    let self_pid = std::process::id();
    for (pid, name) in procs {
        if pid == 0 || pid == self_pid {
            continue;
        }
        let is_snip_host = name.eq_ignore_ascii_case("ScreenClippingHost.exe")
            || (is_snipping_editor_proc(&name) && !pid_has_active_window(pid, &name));
        if is_snip_host {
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
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let Ok(hook): windows::core::Result<HHOOK> = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hinst, 0) else {
            HOOK_STARTING.store(false, Ordering::Release);
            HOOK_TID.store(0, Ordering::Release);
            return;
        };
        HOOK_TID.store(tid, Ordering::Release);
        HOOK_STARTING.store(false, Ordering::Release);
        if !needs_keyboard_hook(TakeoverFlags {
            shell_hotkeys: ENABLE_HOTKEYS.load(Ordering::Relaxed),
            memory_guardian: ENABLE_GUARDIAN.load(Ordering::Relaxed),
            rust_clipboard: ENABLE_CLIPBOARD.load(Ordering::Relaxed),
            rust_osd: ENABLE_OSD.load(Ordering::Relaxed),
        }) {
            let _ = UnhookWindowsHookEx(hook);
            HOOK_TID.store(0, Ordering::Release);
            return;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(hook);
        HOOK_TID.compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Relaxed).ok();
    }
}

fn post_action(act: usize) {
    let hwnd = MAIN_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_TAKEOVER_ACT, WPARAM(act), LPARAM(0));
        }
        return;
    }
    let tid = MAIN_TID.load(Ordering::Relaxed);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_TAKEOVER_ACT, WPARAM(act), LPARAM(0));
        }
    }
}

/// Dispatch `VK_MASK` synthesis onto a dedicated high-priority worker thread so `kb_proc`
/// never executes blocking `SendInput` synchronously inside `WH_KEYBOARD_LL`.
fn send_mask_key_async() {
    static MASK_TX: LazyLock<std::sync::mpsc::SyncSender<()>> = LazyLock::new(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(2);
        let _ = std::thread::Builder::new().name("takeover-mask".into()).spawn(move || {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            while rx.recv().is_ok() {
                send_mask_key();
            }
        });
        tx
    });
    let _ = MASK_TX.try_send(());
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HookState {
    lwin_down: bool,
    rwin_down: bool,
    win_chord: bool,
    prtsc_swallowed: bool,
}

#[derive(Clone, Copy, Debug)]
struct KeyInput {
    vk: u16,
    is_down: bool,
    is_up: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
    lwin_async: bool,
    rwin_async: bool,
    enable_hotkeys: bool,
    enable_clipboard: bool,
    enable_osd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HotkeyDecision {
    PassThrough,
    ActionPassThrough(usize),
    MaskActionPassThrough(usize),
    SwallowOnly,
    SwallowWithAction(usize),
    SwallowWithMaskAndAction(usize),
}

fn classify_hotkey(st: &mut HookState, inp: KeyInput) -> HotkeyDecision {
    // 1. Hardware Volume / Mute keys → pass through to OS Core Audio + trigger lightweight Rust OSD
    if inp.is_down
        && inp.enable_osd
        && (inp.vk == VK_VOLUME_UP.0 || inp.vk == VK_VOLUME_DOWN.0 || inp.vk == VK_VOLUME_MUTE.0)
    {
        return HotkeyDecision::ActionPassThrough(ACT_VOLUME_OSD);
    }

    if !inp.enable_hotkeys {
        st.lwin_down = false;
        st.rwin_down = false;
        st.win_chord = false;
        st.prtsc_swallowed = false;
        return HotkeyDecision::PassThrough;
    }

    // 2. Track Win key press & single-tap release
    if inp.vk == VK_LWIN.0 || inp.vk == VK_RWIN.0 {
        let is_lwin = inp.vk == VK_LWIN.0;
        let (slot, other_down) = if is_lwin {
            (&mut st.lwin_down, st.rwin_down)
        } else {
            (&mut st.rwin_down, st.lwin_down)
        };
        if inp.is_down {
            if !*slot {
                *slot = true;
                st.win_chord = false;
            }
            return HotkeyDecision::PassThrough;
        } else if inp.is_up {
            let was_down = std::mem::take(slot);
            let chord = std::mem::take(&mut st.win_chord);
            let other_mods = inp.ctrl || inp.alt || inp.shift;
            if was_down && !other_down && !chord && !other_mods {
                // Suppress Windows Start Menu cleanly while still letting Win key-up release modifier state
                return HotkeyDecision::MaskActionPassThrough(ACT_APPS);
            }
            return HotkeyDecision::PassThrough;
        }
    }

    // 3. Auto-clear stale Win flags if a key-up was missed across Lock Screen (Win+L) or UAC secure desktop.
    if st.lwin_down && !inp.lwin_async {
        st.lwin_down = false;
    }
    if st.rwin_down && !inp.rwin_async {
        st.rwin_down = false;
    }
    let win_held = st.lwin_down || st.rwin_down;

    // Run WIN_CHORD tracking before intercepting VK_SNAPSHOT so Win+PrtSc marks WIN_CHORD = true
    // and never triggers ACT_APPS on Win release.
    if win_held && inp.is_down {
        st.win_chord = true;
        let no_ctrl_alt = !inp.ctrl && !inp.alt;
        if no_ctrl_alt && inp.shift && inp.vk == b'S' as u16 {
            return HotkeyDecision::SwallowWithMaskAndAction(ACT_SNIP);
        }
        if no_ctrl_alt && !inp.shift {
            let act = match inp.vk {
                x if x == b'S' as u16 || x == b'Q' as u16 => Some(ACT_SPOTLIGHT),
                x if x == b'A' as u16 => Some(ACT_CONTROL_CENTER),
                x if x == b'N' as u16 => Some(ACT_NOTICES),
                x if x == b'V' as u16 && inp.enable_clipboard => Some(ACT_CLIPBOARD),
                _ => None,
            };
            if let Some(a) = act {
                return HotkeyDecision::SwallowWithMaskAndAction(a);
            }
        }
    }

    // 4. Intercept standalone PrtSc (VK_SNAPSHOT) with auto-repeat suppression
    if inp.vk == VK_SNAPSHOT.0 {
        if inp.is_down && !inp.ctrl && !inp.alt && !win_held {
            if !std::mem::replace(&mut st.prtsc_swallowed, true) {
                return HotkeyDecision::SwallowWithAction(ACT_SNIP);
            }
            return HotkeyDecision::SwallowOnly;
        } else if inp.is_up && std::mem::take(&mut st.prtsc_swallowed) {
            return HotkeyDecision::SwallowOnly;
        }
    }

    HotkeyDecision::PassThrough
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

    let mut st = HookState {
        lwin_down: LWIN_DOWN.load(Ordering::Relaxed),
        rwin_down: RWIN_DOWN.load(Ordering::Relaxed),
        win_chord: WIN_CHORD.load(Ordering::Relaxed),
        prtsc_swallowed: PRTSC_SWALLOWED.load(Ordering::Relaxed),
    };
    let decision = classify_hotkey(
        &mut st,
        KeyInput {
            vk,
            is_down,
            is_up,
            ctrl: mod_down(VK_CONTROL),
            alt: mod_down(VK_MENU),
            shift: mod_down(VK_SHIFT),
            lwin_async: mod_down(VK_LWIN),
            rwin_async: mod_down(VK_RWIN),
            enable_hotkeys: ENABLE_HOTKEYS.load(Ordering::Relaxed),
            enable_clipboard: ENABLE_CLIPBOARD.load(Ordering::Relaxed),
            enable_osd: ENABLE_OSD.load(Ordering::Relaxed),
        },
    );
    LWIN_DOWN.store(st.lwin_down, Ordering::Relaxed);
    RWIN_DOWN.store(st.rwin_down, Ordering::Relaxed);
    WIN_CHORD.store(st.win_chord, Ordering::Relaxed);
    PRTSC_SWALLOWED.store(st.prtsc_swallowed, Ordering::Relaxed);

    match decision {
        HotkeyDecision::PassThrough => CallNextHookEx(HHOOK::default(), code, wp, lp),
        HotkeyDecision::ActionPassThrough(act) => {
            post_action(act);
            CallNextHookEx(HHOOK::default(), code, wp, lp)
        }
        HotkeyDecision::MaskActionPassThrough(act) => {
            send_mask_key_async();
            post_action(act);
            CallNextHookEx(HHOOK::default(), code, wp, lp)
        }
        HotkeyDecision::SwallowOnly => LRESULT(1),
        HotkeyDecision::SwallowWithAction(act) => {
            post_action(act);
            LRESULT(1)
        }
        HotkeyDecision::SwallowWithMaskAndAction(act) => {
            send_mask_key_async();
            post_action(act);
            LRESULT(1)
        }
    }
}

// ------------------------------------------------------------------ Reversible HKCU Policy Suppression

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PolicyGroup {
    Takeover,
    Guardian,
}

struct RegPolicy {
    key_id: &'static str,
    group: PolicyGroup,
    subkey: &'static str,
    value_name: &'static str,
    desired: u32,
}

const HKCU_POLICIES: &[RegPolicy] = &[
    // Unbind Windows Snipping Tool from PrtSc while MacDock shell takeover owns PrtSc
    RegPolicy {
        key_id: "PrintScreenKeyForSnippingEnabled",
        group: PolicyGroup::Takeover,
        subkey: r"Control Panel\Keyboard",
        value_name: "PrintScreenKeyForSnippingEnabled",
        desired: 0,
    },
    // Prevent Windows 11 Widgets (Edge WebView2) from auto-launching in the background
    RegPolicy {
        key_id: "TaskbarDa",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        value_name: "TaskbarDa",
        desired: 0,
    },
    // Prevent SearchHost from warming Bing WebView2 suggestions in the background
    RegPolicy {
        key_id: "BingSearchEnabled",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Search",
        value_name: "BingSearchEnabled",
        desired: 0,
    },
    // Disable background residency for Microsoft Snipping Tool (ScreenSketch UWP)
    RegPolicy {
        key_id: "ScreenSketchBgDisabled",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
        value_name: "Disabled",
        desired: 1,
    },
    RegPolicy {
        key_id: "ScreenSketchBgDisabledByUser",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
        value_name: "DisabledByUser",
        desired: 1,
    },
];

trait PolicyStore {
    fn read_dword(&self, subkey: &str, name: &str) -> Option<u32>;
    fn write_dword(&mut self, subkey: &str, name: &str, value: u32);
    fn delete_value(&mut self, subkey: &str, name: &str);
}

struct HkcuStore;

impl PolicyStore for HkcuStore {
    fn read_dword(&self, subkey: &str, name: &str) -> Option<u32> {
        read_hkcu_dword(subkey, name)
    }

    fn write_dword(&mut self, subkey: &str, name: &str, value: u32) {
        write_hkcu_dword(subkey, name, value);
    }

    fn delete_value(&mut self, subkey: &str, name: &str) {
        delete_hkcu_value(subkey, name);
    }
}

static BACKUP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn backup_path() -> String {
    format!("{}\\win_policy_backup.json", crate::config::dir())
}

/// Atomically persist an integer system setting into `win_policy_backup.json` if not already recorded,
/// so `--restore` and cross-thread panic hooks can restore the user's exact pre-MacDock value.
pub fn backup_save_once_i64(key: &str, value: i64) {
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let path = Path::new(&bp);
    let mut map = load_backup_map(path);
    if !map.contains_key(key) {
        map.insert(key.to_string(), json!(value));
        write_backup_atomic(path, &map);
    }
}

/// Atomically read and remove a persisted integer setting from `win_policy_backup.json`.
pub fn backup_take_i64(key: &str) -> Option<i64> {
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let path = Path::new(&bp);
    let mut map = load_backup_map(path);
    let val = map.remove(key).and_then(|v| v.as_i64());
    if val.is_some() {
        if map.is_empty() {
            let _ = std::fs::remove_file(path);
        } else {
            write_backup_atomic(path, &map);
        }
    }
    val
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

fn write_backup_atomic(path: &Path, map: &serde_json::Map<String, Value>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(s) = serde_json::to_string_pretty(&Value::Object(map.clone())) else { return };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn load_backup_map(path: &Path) -> serde_json::Map<String, Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return serde_json::Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

fn apply_policies_with(store: &mut dyn PolicyStore, bp: &Path, groups: &[PolicyGroup]) {
    let mut map = load_backup_map(bp);
    let mut dirty = !bp.exists();
    for p in HKCU_POLICIES.iter().filter(|p| groups.contains(&p.group)) {
        // Merge only missing key_ids so already-recorded pre-MacDock values are never overwritten.
        if !map.contains_key(p.key_id) {
            match store.read_dword(p.subkey, p.value_name) {
                Some(v) => {
                    map.insert(p.key_id.to_string(), json!(v));
                }
                None => {
                    map.insert(p.key_id.to_string(), Value::Null);
                }
            }
            dirty = true;
        }
    }
    if dirty {
        write_backup_atomic(bp, &map);
    }
    for p in HKCU_POLICIES.iter().filter(|p| groups.contains(&p.group)) {
        store.write_dword(p.subkey, p.value_name, p.desired);
    }
}

fn restore_policies_with(store: &mut dyn PolicyStore, bp: &Path, groups: &[PolicyGroup]) {
    let Ok(raw) = std::fs::read_to_string(bp) else { return };
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&raw) else { return };
    let mut changed = false;
    for p in HKCU_POLICIES.iter().filter(|p| groups.contains(&p.group)) {
        if let Some(orig) = map.remove(p.key_id) {
            changed = true;
            match orig {
                Value::Number(n) => {
                    if let Some(v) = n.as_u64() {
                        store.write_dword(p.subkey, p.value_name, v as u32);
                    }
                }
                Value::Null => store.delete_value(p.subkey, p.value_name),
                _ => {}
            }
        }
    }
    if map.is_empty() {
        let _ = std::fs::remove_file(bp);
    } else if changed {
        write_backup_atomic(bp, &map);
    }
}

fn apply_policy_group(group: PolicyGroup) {
    let flag = match group {
        PolicyGroup::Takeover => &TAKEOVER_POLICIES_APPLIED,
        PolicyGroup::Guardian => &GUARDIAN_POLICIES_APPLIED,
    };
    if flag.swap(true, Ordering::AcqRel) {
        return;
    }
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let mut store = HkcuStore;
    apply_policies_with(&mut store, Path::new(&bp), &[group]);
}

fn restore_policy_group(group: PolicyGroup) {
    match group {
        PolicyGroup::Takeover => TAKEOVER_POLICIES_APPLIED.store(false, Ordering::Release),
        PolicyGroup::Guardian => GUARDIAN_POLICIES_APPLIED.store(false, Ordering::Release),
    }
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let mut store = HkcuStore;
    restore_policies_with(&mut store, Path::new(&bp), &[group]);
}

/// Apply reversible per-user HKCU policies, saving exact original values first.
#[allow(dead_code)]
pub fn apply_policies() {
    if ENABLE_HOTKEYS.load(Ordering::Relaxed) {
        apply_policy_group(PolicyGroup::Takeover);
    }
    if ENABLE_GUARDIAN.load(Ordering::Relaxed) {
        apply_policy_group(PolicyGroup::Guardian);
    }
}

/// Restore exact original per-user HKCU values from backup (called on exit, toggle-off, and `--restore`).
pub fn restore_policies() {
    TAKEOVER_POLICIES_APPLIED.store(false, Ordering::Release);
    GUARDIAN_POLICIES_APPLIED.store(false, Ordering::Release);
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let mut store = HkcuStore;
    restore_policies_with(&mut store, Path::new(&bp), &[PolicyGroup::Takeover, PolicyGroup::Guardian]);
}

// ------------------------------------------------------------------ Process Guardian & Working Set Trimmer

fn is_shell_bloat_target(name: &str) -> bool {
    SHELL_HOST_TARGETS.iter().any(|(target, _)| target.eq_ignore_ascii_case(name))
}

fn is_snipping_editor_proc(name: &str) -> bool {
    name.eq_ignore_ascii_case("SnippingTool.exe") || name.eq_ignore_ascii_case("ScreenSketch.exe")
}

/// Returns true if `target_pid` currently owns a visible or minimized top-level window,
/// or (for UWP apps like `ScreenSketch.exe` / `SnippingTool.exe`) a child `CoreWindow` hosted
/// inside a visible or minimized `ApplicationFrameWindow`.
fn pid_has_active_window(target_pid: u32, proc_name: &str) -> bool {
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

fn should_terminate_host(name: &str, has_visible_window: impl FnOnce() -> bool) -> bool {
    if !is_shell_bloat_target(name) {
        return false;
    }
    if is_snipping_editor_proc(name) {
        return !has_visible_window();
    }
    true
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

/// Enumerate active processes in the current interactive user session via ToolHelp32 snapshot.
/// Filters by `ProcessIdToSessionId` so other RDP/multi-user or Session 0 processes are never touched.
fn enum_processes() -> Vec<(u32, String)> {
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

fn collapse_display_targets(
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

#[cfg(test)]
mod tests {
    use super::*;

    struct InMemoryRegStore {
        vals: HashMap<(String, String), u32>,
    }

    impl InMemoryRegStore {
        fn new() -> Self {
            Self { vals: HashMap::new() }
        }
    }

    impl PolicyStore for InMemoryRegStore {
        fn read_dword(&self, subkey: &str, name: &str) -> Option<u32> {
            self.vals.get(&(subkey.to_string(), name.to_string())).copied()
        }

        fn write_dword(&mut self, subkey: &str, name: &str, value: u32) {
            self.vals.insert((subkey.to_string(), name.to_string()), value);
        }

        fn delete_value(&mut self, subkey: &str, name: &str) {
            self.vals.remove(&(subkey.to_string(), name.to_string()));
        }
    }

    fn base_input(vk: u16, is_down: bool) -> KeyInput {
        KeyInput {
            vk,
            is_down,
            is_up: !is_down,
            ctrl: false,
            alt: false,
            shift: false,
            lwin_async: false,
            rwin_async: false,
            enable_hotkeys: true,
            enable_clipboard: true,
            enable_osd: true,
        }
    }

    #[test]
    fn keyboard_hook_only_needed_when_any_hotkey_feature_enabled() {
        assert!(!needs_keyboard_hook(TakeoverFlags {
            shell_hotkeys: false,
            memory_guardian: true,
            rust_clipboard: false,
            rust_osd: false,
        }));
        assert!(needs_keyboard_hook(TakeoverFlags {
            shell_hotkeys: true,
            memory_guardian: false,
            rust_clipboard: false,
            rust_osd: false,
        }));
        assert!(needs_keyboard_hook(TakeoverFlags {
            shell_hotkeys: false,
            memory_guardian: false,
            rust_clipboard: true,
            rust_osd: false,
        }));
        assert!(needs_keyboard_hook(TakeoverFlags {
            shell_hotkeys: false,
            memory_guardian: false,
            rust_clipboard: false,
            rust_osd: true,
        }));
    }

    #[test]
    fn enum_processes_scopes_to_current_user_session() {
        let procs = enum_processes();
        let self_pid = std::process::id();
        assert!(procs.iter().any(|(pid, _)| *pid == self_pid), "self process should appear");
        // Session 0 System process (PID 4) must be excluded when running in an interactive session
        let mut my_sid = 0u32;
        if unsafe { ProcessIdToSessionId(self_pid, &mut my_sid) != 0 } && my_sid != 0 {
            assert!(!procs.iter().any(|(pid, _)| *pid == 4), "Session 0 PID 4 should be filtered out");
        }
    }

    #[test]
    fn shell_bloat_target_matching_is_case_insensitive_and_safe() {
        assert!(is_shell_bloat_target("StartMenuExperienceHost.exe"));
        assert!(is_shell_bloat_target("searchhost.exe"));
        assert!(is_shell_bloat_target("WIDGETS.EXE"));
        assert!(is_shell_bloat_target("ShellExperienceHost.exe"));
        assert!(is_shell_bloat_target("ScreenClippingHost.exe"));
        assert!(is_shell_bloat_target("SnippingTool.exe"));
        assert!(is_shell_bloat_target("ScreenSketch.exe"));
        // Explorer & critical system processes must NEVER be in the kill target list
        assert!(!is_shell_bloat_target("explorer.exe"));
        assert!(!is_shell_bloat_target("dwm.exe"));
        assert!(!is_shell_bloat_target("csrss.exe"));
        assert!(!is_shell_bloat_target("chrome.exe"));
    }

    #[test]
    fn snipping_editor_only_terminated_when_background_only() {
        assert!(should_terminate_host("SnippingTool.exe", || false));
        assert!(!should_terminate_host("SnippingTool.exe", || true));
        assert!(should_terminate_host("ScreenSketch.exe", || false));
        assert!(!should_terminate_host("ScreenSketch.exe", || true));
        assert!(should_terminate_host("ScreenClippingHost.exe", || false));
        assert!(should_terminate_host("StartMenuExperienceHost.exe", || false));
        assert!(!should_terminate_host("explorer.exe", || false));
    }

    #[test]
    fn display_targets_collapse_snipping_hosts() {
        let mut mem = HashMap::new();
        mem.insert("snippingtool.exe".to_string(), 60.0);
        mem.insert("screenclippinghost.exe".to_string(), 30.0);
        mem.insert("screensketch.exe".to_string(), 6.8);
        let targets: &[(&str, &str, &[&str])] = &[(
            "SnippingTool / ScreenClipping",
            "Snipping Overlay → Native Rust Snip",
            &["snippingtool.exe", "screenclippinghost.exe", "screensketch.exe"],
        )];
        let hosts = collapse_display_targets(targets, &mem);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "SnippingTool / ScreenClipping");
        assert!(hosts[0].running);
        assert!((hosts[0].working_set_mb - 96.8).abs() < 1e-6);
    }

    #[test]
    fn prtsc_and_win_shift_s_trigger_snip_and_swallow() {
        let mut st = HookState::default();

        // Standalone PrtSc down triggers ACT_SNIP and swallows
        assert_eq!(
            classify_hotkey(&mut st, base_input(VK_SNAPSHOT.0, true)),
            HotkeyDecision::SwallowWithAction(ACT_SNIP)
        );
        // Key auto-repeat while held swallows without re-posting ACT_SNIP
        assert_eq!(
            classify_hotkey(&mut st, base_input(VK_SNAPSHOT.0, true)),
            HotkeyDecision::SwallowOnly
        );
        // Key up swallows and resets PRTSC_SWALLOWED
        assert_eq!(
            classify_hotkey(&mut st, base_input(VK_SNAPSHOT.0, false)),
            HotkeyDecision::SwallowOnly
        );
        // Subsequent PrtSc down triggers ACT_SNIP again
        assert_eq!(
            classify_hotkey(&mut st, base_input(VK_SNAPSHOT.0, true)),
            HotkeyDecision::SwallowWithAction(ACT_SNIP)
        );
        assert_eq!(
            classify_hotkey(&mut st, base_input(VK_SNAPSHOT.0, false)),
            HotkeyDecision::SwallowOnly
        );

        // Win+Shift+S swallows with mask and triggers ACT_SNIP
        let mut lwin_dn = base_input(VK_LWIN.0, true);
        lwin_dn.lwin_async = true;
        assert_eq!(classify_hotkey(&mut st, lwin_dn), HotkeyDecision::PassThrough);

        let mut shift_s = base_input(b'S' as u16, true);
        shift_s.shift = true;
        shift_s.lwin_async = true;
        assert_eq!(
            classify_hotkey(&mut st, shift_s),
            HotkeyDecision::SwallowWithMaskAndAction(ACT_SNIP)
        );
        let lwin_up = base_input(VK_LWIN.0, false);
        assert_eq!(classify_hotkey(&mut st, lwin_up), HotkeyDecision::PassThrough);
    }

    #[test]
    fn win_prtsc_alt_prtsc_and_disabled_hook_passthrough() {
        let mut st = HookState::default();

        // Win+PrtSc must mark WIN_CHORD=true and pass through, so releasing Win won't open ACT_APPS
        let mut lwin_dn = base_input(VK_LWIN.0, true);
        lwin_dn.lwin_async = true;
        assert_eq!(classify_hotkey(&mut st, lwin_dn), HotkeyDecision::PassThrough);

        let mut win_prtsc = base_input(VK_SNAPSHOT.0, true);
        win_prtsc.lwin_async = true;
        assert_eq!(classify_hotkey(&mut st, win_prtsc), HotkeyDecision::PassThrough);
        assert!(st.win_chord);
        assert!(!st.prtsc_swallowed);

        // Releasing PrtSc and LWin must both pass through without ACT_APPS
        let mut prtsc_up = base_input(VK_SNAPSHOT.0, false);
        prtsc_up.lwin_async = true;
        assert_eq!(classify_hotkey(&mut st, prtsc_up), HotkeyDecision::PassThrough);
        assert_eq!(
            classify_hotkey(&mut st, base_input(VK_LWIN.0, false)),
            HotkeyDecision::PassThrough
        );

        // Alt+PrtSc passes through
        let mut alt_prtsc = base_input(VK_SNAPSHOT.0, true);
        alt_prtsc.alt = true;
        assert_eq!(classify_hotkey(&mut st, alt_prtsc), HotkeyDecision::PassThrough);
        assert!(!st.prtsc_swallowed);

        // Disabled hook passes through and resets any latched state
        st.prtsc_swallowed = true;
        st.lwin_down = true;
        let mut disabled = base_input(VK_SNAPSHOT.0, true);
        disabled.enable_hotkeys = false;
        assert_eq!(classify_hotkey(&mut st, disabled), HotkeyDecision::PassThrough);
        assert!(!st.prtsc_swallowed);
        assert!(!st.lwin_down);
    }

    #[test]
    fn policy_backup_merge_and_restore_preserves_existing_and_restores_snipping_keys() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "macdock_policy_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bp = tmp_dir.join("win_policy_backup.json");

        // Simulate a legacy backup file that already recorded pre-MacDock TaskbarDa=1, BingSearchEnabled=1
        // while the current registry already has MacDock's 0 values, plus SnippingTool original=1 and absent ScreenSketch keys.
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(
            &bp,
            r#"{
  "TaskbarDa": 1,
  "BingSearchEnabled": 1
}"#,
        )
        .unwrap();

        let mut store = InMemoryRegStore::new();
        store.write_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
            "TaskbarDa",
            0,
        );
        store.write_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Search",
            "BingSearchEnabled",
            0,
        );
        store.write_dword(r"Control Panel\Keyboard", "PrintScreenKeyForSnippingEnabled", 1);

        // Apply both groups; must merge missing keys without overwriting TaskbarDa=1 / BingSearchEnabled=1
        apply_policies_with(&mut store, &bp, &[PolicyGroup::Takeover, PolicyGroup::Guardian]);

        assert_eq!(
            store.read_dword(r"Control Panel\Keyboard", "PrintScreenKeyForSnippingEnabled"),
            Some(0)
        );
        assert_eq!(
            store.read_dword(
                r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
                "Disabled"
            ),
            Some(1)
        );
        assert_eq!(
            store.read_dword(
                r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
                "DisabledByUser"
            ),
            Some(1)
        );

        let merged: serde_json::Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(&bp).unwrap()).unwrap();
        assert_eq!(merged.get("TaskbarDa"), Some(&json!(1)));
        assert_eq!(merged.get("BingSearchEnabled"), Some(&json!(1)));
        assert_eq!(merged.get("PrintScreenKeyForSnippingEnabled"), Some(&json!(1)));
        assert_eq!(merged.get("ScreenSketchBgDisabled"), Some(&Value::Null));
        assert_eq!(merged.get("ScreenSketchBgDisabledByUser"), Some(&Value::Null));

        // Restore Takeover only: PrintScreenKeyForSnippingEnabled returns to 1, backup still retains Guardian keys
        restore_policies_with(&mut store, &bp, &[PolicyGroup::Takeover]);
        assert_eq!(
            store.read_dword(r"Control Panel\Keyboard", "PrintScreenKeyForSnippingEnabled"),
            Some(1)
        );
        assert!(bp.exists());
        assert_eq!(
            store.read_dword(
                r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
                "Disabled"
            ),
            Some(1)
        );

        // Restore Guardian: TaskbarDa & BingSearchEnabled return to 1, originally Null ScreenSketch values are deleted, backup file removed
        restore_policies_with(&mut store, &bp, &[PolicyGroup::Guardian]);
        assert_eq!(
            store.read_dword(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced", "TaskbarDa"),
            Some(1)
        );
        assert_eq!(
            store.read_dword(r"Software\Microsoft\Windows\CurrentVersion\Search", "BingSearchEnabled"),
            Some(1)
        );
        assert_eq!(
            store.read_dword(
                r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
                "Disabled"
            ),
            None
        );
        assert_eq!(
            store.read_dword(
                r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
                "DisabledByUser"
            ),
            None
        );
        assert!(!bp.exists());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
