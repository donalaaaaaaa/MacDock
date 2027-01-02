//! Dedicated low-level Windows keyboard hook (`WH_KEYBOARD_LL`) that cleanly takes over
//! `Win+X` (Compact Liquid Glass System/Power menu), `Win+A` (Quick Control),
//! and `Win+N` (Notification Center + Lunar Calendar) while leaving standalone `Win`
//! (native Windows 11 Start Menu) and all other `Win+*` shortcuts 100% native.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_A, VK_E,
    VK_ESCAPE, VK_F24, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_N, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_X,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    PM_NOREMOVE, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
};

pub const WM_GLOBAL_HOTKEY: u32 = WM_APP + 52;
const WM_MASK_WIN: u32 = WM_APP + 53;
const WM_REINSTALL_HOOK: u32 = WM_APP + 54;
pub const HOTKEY_WIN_X: usize = 2;
pub const HOTKEY_WIN_A: usize = 3;
pub const HOTKEY_WIN_N: usize = 4;
pub const HOTKEY_TASKMGR: usize = 5;
pub const HOTKEY_WIN_E: usize = 6;

const HOOK_TID_STARTING: u32 = u32::MAX;

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_TID: AtomicU32 = AtomicU32::new(0);
static HOOK_ENABLED: AtomicBool = AtomicBool::new(true);
static TASKMGR_INTERCEPT: AtomicBool = AtomicBool::new(false);
static EXPLORER_INTERCEPT: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct KeyState {
    lwin: bool,
    rwin: bool,
    lctrl: bool,
    rctrl: bool,
    lshift: bool,
    rshift: bool,
    lalt: bool,
    ralt: bool,
    swallowed_combo_vk: Option<u16>,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Pass,
    SwallowOnly,
    Trigger { action: usize, mask_win: bool },
}

impl KeyState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn win_down(&self) -> bool {
        self.lwin || self.rwin
    }

    fn ctrl_down(&self) -> bool {
        self.lctrl || self.rctrl
    }

    fn shift_down(&self) -> bool {
        self.lshift || self.rshift
    }

    fn alt_down(&self) -> bool {
        self.lalt || self.ralt
    }

    fn any_modifier_down(&self) -> bool {
        self.win_down() || self.ctrl_down() || self.shift_down() || self.alt_down()
    }

    /// Clear any tracked modifier that is no longer physically pressed (e.g. after Win+L,
    /// UAC secure desktop, or Ctrl+Alt+Del swallowed the KEYUP). If any modifier was cleared,
    /// also clear `swallowed_combo_vk` so a lost KEYUP never swallows future normal typing.
    fn reconcile_modifiers(&mut self, is_down_fn: impl Fn(VIRTUAL_KEY) -> bool) {
        let mut cleared = false;
        if self.lwin && !is_down_fn(VK_LWIN) {
            self.lwin = false;
            cleared = true;
        }
        if self.rwin && !is_down_fn(VK_RWIN) {
            self.rwin = false;
            cleared = true;
        }
        if self.lctrl && !is_down_fn(VK_LCONTROL) {
            self.lctrl = false;
            cleared = true;
        }
        if self.rctrl && !is_down_fn(VK_RCONTROL) {
            self.rctrl = false;
            cleared = true;
        }
        if self.lshift && !is_down_fn(VK_LSHIFT) {
            self.lshift = false;
            cleared = true;
        }
        if self.rshift && !is_down_fn(VK_RSHIFT) {
            self.rshift = false;
            cleared = true;
        }
        if self.lalt && !is_down_fn(VK_LMENU) {
            self.lalt = false;
            cleared = true;
        }
        if self.ralt && !is_down_fn(VK_RMENU) {
            self.ralt = false;
            cleared = true;
        }
        if cleared || (!self.win_down() && !(self.ctrl_down() && self.shift_down())) {
            self.swallowed_combo_vk = None;
        }
    }

    fn is_modifier_vk(vk: u16) -> bool {
        matches!(
            VIRTUAL_KEY(vk),
            VK_LWIN | VK_RWIN | VK_LCONTROL | VK_RCONTROL | VK_LSHIFT | VK_RSHIFT | VK_LMENU | VK_RMENU
        )
    }

    fn process(&mut self, vk: u16, is_down: bool) -> Decision {
        self.process_with_flags(
            vk,
            is_down,
            TASKMGR_INTERCEPT.load(Ordering::Relaxed),
            EXPLORER_INTERCEPT.load(Ordering::Relaxed),
        )
    }

    fn process_with_flags(
        &mut self,
        vk: u16,
        is_down: bool,
        intercept_taskmgr: bool,
        intercept_explorer: bool,
    ) -> Decision {
        if vk == VK_LCONTROL.0 {
            self.lctrl = is_down;
            return Decision::Pass;
        }
        if vk == VK_RCONTROL.0 {
            self.rctrl = is_down;
            return Decision::Pass;
        }
        if vk == VK_LSHIFT.0 {
            self.lshift = is_down;
            return Decision::Pass;
        }
        if vk == VK_RSHIFT.0 {
            self.rshift = is_down;
            return Decision::Pass;
        }
        if vk == VK_LMENU.0 {
            self.lalt = is_down;
            return Decision::Pass;
        }
        if vk == VK_RMENU.0 {
            self.ralt = is_down;
            return Decision::Pass;
        }
        if vk == VK_LWIN.0 || vk == VK_RWIN.0 {
            if is_down {
                if vk == VK_LWIN.0 {
                    self.lwin = true;
                } else {
                    self.rwin = true;
                }
                return Decision::Pass;
            } else {
                if vk == VK_LWIN.0 {
                    self.lwin = false;
                } else {
                    self.rwin = false;
                }
                if !self.win_down() {
                    self.swallowed_combo_vk = None;
                }
                // Always pass standalone Win release through so native Windows 11 Start Menu stays untouched.
                return Decision::Pass;
            }
        }

        // Suppress key auto-repeat flooding while an intercepted combo key is held down,
        // but only if its combo modifiers are still held (otherwise clear stale state).
        if is_down && self.swallowed_combo_vk == Some(vk) {
            if self.win_down() || (self.ctrl_down() && self.shift_down()) {
                return Decision::SwallowOnly;
            }
            self.swallowed_combo_vk = None;
        }

        if intercept_taskmgr
            && !self.win_down()
            && !self.alt_down()
            && self.ctrl_down()
            && self.shift_down()
            && vk == VK_ESCAPE.0
        {
            if is_down {
                self.swallowed_combo_vk = Some(vk);
                return Decision::Trigger {
                    action: HOTKEY_TASKMGR,
                    mask_win: false,
                };
            } else if self.swallowed_combo_vk == Some(vk) {
                self.swallowed_combo_vk = None;
                return Decision::SwallowOnly;
            }
        }

        if self.win_down() && !self.ctrl_down() && !self.shift_down() && !self.alt_down() {
            if is_down {
                let action = match VIRTUAL_KEY(vk) {
                    VK_X => Some(HOTKEY_WIN_X),
                    VK_A => Some(HOTKEY_WIN_A),
                    VK_N => Some(HOTKEY_WIN_N),
                    VK_E if intercept_explorer => Some(HOTKEY_WIN_E),
                    _ => None,
                };
                if let Some(act) = action {
                    self.swallowed_combo_vk = Some(vk);
                    return Decision::Trigger {
                        action: act,
                        mask_win: true,
                    };
                }
            } else if self.swallowed_combo_vk == Some(vk) {
                self.swallowed_combo_vk = None;
                return Decision::SwallowOnly;
            }
        } else if !is_down && self.swallowed_combo_vk == Some(vk) {
            self.swallowed_combo_vk = None;
            return Decision::SwallowOnly;
        }

        Decision::Pass
    }
}

static STATE: Mutex<KeyState> = Mutex::new(KeyState {
    lwin: false,
    rwin: false,
    lctrl: false,
    rctrl: false,
    lshift: false,
    rshift: false,
    lalt: false,
    ralt: false,
    swallowed_combo_vk: None,
});

fn lock_state() -> std::sync::MutexGuard<'static, KeyState> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn send_mask_key() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_F24,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_F24,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        if sent == 1 {
            // If only key-down succeeded, emit a recovery key-up so VK_F24 is never left stuck.
            let _ = SendInput(&inputs[1..], std::mem::size_of::<INPUT>() as i32);
        }
    }
}

unsafe extern "system" fn ll_kbd_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if code >= 0 && lp.0 != 0 && HOOK_ENABLED.load(Ordering::Relaxed) {
            let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
            // Ignore our own injected mask keys so we never recurse or interfere with programmatic shortcuts.
            if (kb.flags.0 & LLKHF_INJECTED.0) == 0 {
                let msg = wp.0 as u32;
                let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
                if is_down || is_up {
                    let vk = kb.vkCode as u16;
                    let decision = {
                        // Never block the WH_KEYBOARD_LL callback on a contended lock (LowLevelHooksTimeout guard).
                        let Ok(mut s) = STATE.try_lock() else {
                            return None;
                        };
                        if is_down && !KeyState::is_modifier_vk(vk) && (s.any_modifier_down() || s.swallowed_combo_vk.is_some()) {
                            s.reconcile_modifiers(|m| (GetAsyncKeyState(m.0 as i32) as u16 & 0x8000) != 0);
                        }
                        s.process(vk, is_down)
                    };
                    match decision {
                        Decision::Pass => {}
                        Decision::SwallowOnly => return Some(LRESULT(1)),
                        Decision::Trigger { action, mask_win } => {
                            if mask_win {
                                // Dispatch SendInput asynchronously on the hook thread's message loop
                                // after ll_kbd_proc returns, avoiding synchronous hook re-entrancy
                                // and LowLevelHooksTimeout risk.
                                let tid = HOOK_TID.load(Ordering::Acquire);
                                if tid != 0 && tid != HOOK_TID_STARTING {
                                    let _ = PostThreadMessageW(tid, WM_MASK_WIN, WPARAM(0), LPARAM(0));
                                }
                            }
                            let target = HWND(TARGET_HWND.load(Ordering::Acquire) as *mut _);
                            if !target.0.is_null() {
                                let _ = PostMessageW(target, WM_GLOBAL_HOTKEY, WPARAM(action), LPARAM(0));
                            }
                            return Some(LRESULT(1));
                        }
                    }
                }
            }
        }
        None
    }));
    if let Ok(Some(res)) = handled {
        return res;
    }
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

pub fn set_enabled(enabled: bool) {
    let prev = HOOK_ENABLED.swap(enabled, Ordering::AcqRel);
    if prev != enabled {
        lock_state().reset();
    }
}

pub fn set_taskmgr_intercept(enabled: bool) {
    TASKMGR_INTERCEPT.store(enabled, Ordering::Relaxed);
}

pub fn set_explorer_intercept(enabled: bool) {
    EXPLORER_INTERCEPT.store(enabled, Ordering::Relaxed);
}

pub fn start(ctrl_hwnd: HWND) {
    TARGET_HWND.store(ctrl_hwnd.0 as isize, Ordering::Release);
    if HOOK_TID
        .compare_exchange(0, HOOK_TID_STARTING, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("winbar-hotkeys".into())
        .spawn(move || unsafe {
            let tid = windows::Win32::System::Threading::GetCurrentThreadId();
            let mut hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_kbd_proc), None, 0) {
                Ok(h) => h,
                Err(_) => {
                    HOOK_TID.store(0, Ordering::Release);
                    return;
                }
            };
            // Force Win32 message queue creation BEFORE publishing HOOK_TID so a concurrent
            // stop() -> PostThreadMessageW(tid, WM_QUIT, ...) cannot fail with ERROR_INVALID_THREAD_ID.
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, HWND::default(), WM_USER, WM_USER, PM_NOREMOVE);
            // Only publish tid if stop() wasn't called while starting up.
            if HOOK_TID
                .compare_exchange(HOOK_TID_STARTING, tid, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                let _ = UnhookWindowsHookEx(hook);
                return;
            }
            while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                if msg.message == WM_MASK_WIN {
                    send_mask_key();
                    continue;
                }
                if msg.message == WM_REINSTALL_HOOK {
                    lock_state().reset();
                    let _ = UnhookWindowsHookEx(hook);
                    if let Ok(new_hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_kbd_proc), None, 0) {
                        hook = new_hook;
                    } else {
                        hook = HHOOK::default();
                    }
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if !hook.0.is_null() {
                let _ = UnhookWindowsHookEx(hook);
            }
            let _ = HOOK_TID.compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Acquire);
        });
    if spawned.is_err() {
        HOOK_TID.store(0, Ordering::Release);
    }
}

/// Re-install the low-level keyboard hook and reset modifier state (e.g. after sleep/resume
/// or desktop switch where Windows may silently drop the hook due to LowLevelHooksTimeout).
pub fn refresh_hook() {
    let tid = HOOK_TID.load(Ordering::Acquire);
    if tid != 0 && tid != HOOK_TID_STARTING {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_REINSTALL_HOOK, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn stop() {
    TARGET_HWND.store(0, Ordering::Release);
    lock_state().reset();
    let tid = HOOK_TID.swap(0, Ordering::AcqRel);
    if tid != 0 && tid != HOOK_TID_STARTING {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_win_tap_passes_through_to_native_start() {
        let mut s = KeyState::default();
        assert_eq!(s.process(VK_LWIN.0, true), Decision::Pass);
        assert_eq!(s.process(VK_LWIN.0, false), Decision::Pass);

        // Win + E also passes through untouched
        assert_eq!(s.process(VK_LWIN.0, true), Decision::Pass);
        assert_eq!(s.process(b'E' as u16, true), Decision::Pass);
        assert_eq!(s.process(b'E' as u16, false), Decision::Pass);
        assert_eq!(s.process(VK_LWIN.0, false), Decision::Pass);
    }

    #[test]
    fn win_x_a_n_intercept_cleanly_without_triggering_start() {
        let mut s = KeyState::default();
        assert_eq!(s.process(VK_LWIN.0, true), Decision::Pass);
        assert_eq!(
            s.process(VK_X.0, true),
            Decision::Trigger {
                action: HOTKEY_WIN_X,
                mask_win: true
            }
        );
        assert_eq!(s.process(VK_X.0, false), Decision::SwallowOnly);
        assert_eq!(s.process(VK_LWIN.0, false), Decision::Pass);

        assert_eq!(s.process(VK_LWIN.0, true), Decision::Pass);
        assert_eq!(
            s.process(VK_A.0, true),
            Decision::Trigger {
                action: HOTKEY_WIN_A,
                mask_win: true
            }
        );
        assert_eq!(s.process(VK_A.0, false), Decision::SwallowOnly);
        assert_eq!(s.process(VK_LWIN.0, false), Decision::Pass);

        assert_eq!(s.process(VK_LWIN.0, true), Decision::Pass);
        assert_eq!(
            s.process(VK_N.0, true),
            Decision::Trigger {
                action: HOTKEY_WIN_N,
                mask_win: true
            }
        );
        assert_eq!(s.process(VK_N.0, false), Decision::SwallowOnly);
        assert_eq!(s.process(VK_LWIN.0, false), Decision::Pass);
    }

    #[test]
    fn ctrl_shift_esc_intercepts_only_when_taskmgr_enabled() {
        let mut s = KeyState::default();
        assert_eq!(s.process_with_flags(VK_LCONTROL.0, true, false, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LSHIFT.0, true, false, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_ESCAPE.0, true, false, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_ESCAPE.0, false, false, false), Decision::Pass);

        assert_eq!(
            s.process_with_flags(VK_ESCAPE.0, true, true, false),
            Decision::Trigger {
                action: HOTKEY_TASKMGR,
                mask_win: false,
            }
        );
        assert_eq!(s.process_with_flags(VK_ESCAPE.0, false, true, false), Decision::SwallowOnly);
        assert_eq!(s.process_with_flags(VK_LSHIFT.0, false, true, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LCONTROL.0, false, true, false), Decision::Pass);
    }

    #[test]
    fn win_e_intercepts_only_when_explorer_enabled() {
        let mut s = KeyState::default();
        // Disabled -> 100% pass-through
        assert_eq!(s.process_with_flags(VK_LWIN.0, true, false, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_E.0, true, false, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_E.0, false, false, false), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LWIN.0, false, false, false), Decision::Pass);

        // Enabled -> triggers HOTKEY_WIN_E cleanly with Win mask
        assert_eq!(s.process_with_flags(VK_LWIN.0, true, false, true), Decision::Pass);
        assert_eq!(
            s.process_with_flags(VK_E.0, true, false, true),
            Decision::Trigger {
                action: HOTKEY_WIN_E,
                mask_win: true,
            }
        );
        assert_eq!(s.process_with_flags(VK_E.0, false, false, true), Decision::SwallowOnly);
        assert_eq!(s.process_with_flags(VK_LWIN.0, false, false, true), Decision::Pass);
    }

    #[test]
    fn stuck_modifiers_reconcile_and_key_repeat_does_not_flood() {
        let mut s = KeyState::default();
        // Simulate Win+L where Win KEYUP was lost on secure desktop
        assert_eq!(s.process_with_flags(VK_LWIN.0, true, true, true), Decision::Pass);
        assert!(s.win_down());
        // Physical state says no modifiers are pressed -> reconcile clears stuck Win
        s.reconcile_modifiers(|_| false);
        assert!(!s.win_down());
        assert_eq!(s.process_with_flags(VK_X.0, true, true, true), Decision::Pass);

        // Key auto-repeat while holding Win+X triggers only once and swallows repeats
        assert_eq!(s.process_with_flags(VK_LWIN.0, true, true, true), Decision::Pass);
        assert_eq!(
            s.process_with_flags(VK_X.0, true, true, true),
            Decision::Trigger {
                action: HOTKEY_WIN_X,
                mask_win: true,
            }
        );
        assert_eq!(s.process_with_flags(VK_X.0, true, true, true), Decision::SwallowOnly);
        assert_eq!(s.process_with_flags(VK_X.0, false, true, true), Decision::SwallowOnly);
        assert_eq!(s.process_with_flags(VK_LWIN.0, false, true, true), Decision::Pass);

        // Extra Alt/Ctrl modifiers prevent false hijacking of Ctrl+Alt+Shift+Esc or Win+Alt+X
        assert_eq!(s.process_with_flags(VK_LCONTROL.0, true, true, true), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LSHIFT.0, true, true, true), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LMENU.0, true, true, true), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_ESCAPE.0, true, true, true), Decision::Pass);
        s.reset();
        assert!(!s.any_modifier_down());
    }

    #[test]
    fn uac_or_desktop_switch_clears_stuck_swallowed_combo_vk() {
        let mut s = KeyState::default();
        // Trigger Win+X, then simulate UAC/Lock Screen stealing both Win and X KEYUPs
        assert_eq!(s.process_with_flags(VK_LWIN.0, true, true, true), Decision::Pass);
        assert_eq!(
            s.process_with_flags(VK_X.0, true, true, true),
            Decision::Trigger {
                action: HOTKEY_WIN_X,
                mask_win: true,
            }
        );
        // After returning from UAC, physical modifiers are all released -> reconcile clears stuck Win AND swallowed_combo_vk
        s.reconcile_modifiers(|_| false);
        assert_eq!(s.swallowed_combo_vk, None);
        assert_eq!(s.process_with_flags(VK_X.0, true, true, true), Decision::Pass);

        // Trigger Ctrl+Shift+Esc, then release Ctrl & Shift while Esc KEYUP is lost on UAC desktop
        assert_eq!(s.process_with_flags(VK_LCONTROL.0, true, true, true), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LSHIFT.0, true, true, true), Decision::Pass);
        assert_eq!(
            s.process_with_flags(VK_ESCAPE.0, true, true, true),
            Decision::Trigger {
                action: HOTKEY_TASKMGR,
                mask_win: false,
            }
        );
        assert_eq!(s.process_with_flags(VK_LSHIFT.0, false, true, true), Decision::Pass);
        assert_eq!(s.process_with_flags(VK_LCONTROL.0, false, true, true), Decision::Pass);
        // Next standalone Esc press must NOT be swallowed by stale swallowed_combo_vk!
        assert_eq!(s.process_with_flags(VK_ESCAPE.0, true, true, true), Decision::Pass);
    }
}
