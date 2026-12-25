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


mod hotkey;
mod monitor;
mod policy;

pub use monitor::{reclaim_now, system_snapshot, terminate_pid, trim_pid, trim_self_working_set};
pub use policy::{backup_save_once_i64, backup_take_i64, restore_policies};
use hotkey::hook_thread;
use monitor::{enum_processes, is_snipping_editor_proc, pid_has_active_window, proc_working_set};
use policy::{apply_policy_group, restore_policy_group, PolicyGroup};

#[cfg(test)]
mod tests {
    use super::*;
    use super::hotkey::{classify_hotkey, HookState, HotkeyDecision, KeyInput};
    use super::monitor::{collapse_display_targets, is_shell_bloat_target, should_terminate_host};
    use super::policy::{apply_policies_with, restore_policies_with, PolicyStore};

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
