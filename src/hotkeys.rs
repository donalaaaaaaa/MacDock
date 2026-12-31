//! Dedicated low-level Windows keyboard hook (`WH_KEYBOARD_LL`) that cleanly takes over
//! `Win+X` (Compact Liquid Glass System/Power menu), `Win+A` (Quick Control),
//! and `Win+N` (Notification Center + Lunar Calendar) while leaving standalone `Win`
//! (native Windows 11 Start Menu) and all other `Win+*` shortcuts 100% native.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{mpsc, LazyLock, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_A, VK_F24, VK_LWIN,
    VK_N, VK_RWIN, VK_X,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

pub const WM_GLOBAL_HOTKEY: u32 = WM_APP + 52;
pub const HOTKEY_WIN_X: usize = 2;
pub const HOTKEY_WIN_A: usize = 3;
pub const HOTKEY_WIN_N: usize = 4;

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_TID: AtomicU32 = AtomicU32::new(0);
static HOOK_ENABLED: AtomicBool = AtomicBool::new(true);

#[derive(Default)]
struct KeyState {
    lwin: bool,
    rwin: bool,
    other_used: bool,
    swallowed_combo_vk: Option<u16>,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Pass,
    SwallowOnly,
    Trigger { action: usize, mask_win: bool },
}

impl KeyState {
    fn win_down(&self) -> bool {
        self.lwin || self.rwin
    }

    fn process(&mut self, vk: u16, is_down: bool) -> Decision {
        if vk == VK_LWIN.0 || vk == VK_RWIN.0 {
            if is_down {
                if !self.win_down() {
                    self.other_used = false;
                }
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
                    self.other_used = false;
                    self.swallowed_combo_vk = None;
                }
                // Always pass standalone Win release through so native Windows 11 Start Menu stays untouched.
                return Decision::Pass;
            }
        }

        if self.win_down() {
            if is_down {
                self.other_used = true;
                let action = match VIRTUAL_KEY(vk) {
                    VK_X => Some(HOTKEY_WIN_X),
                    VK_A => Some(HOTKEY_WIN_A),
                    VK_N => Some(HOTKEY_WIN_N),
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
    other_used: false,
    swallowed_combo_vk: None,
});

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
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

static MASK_TX: LazyLock<mpsc::SyncSender<()>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::sync_channel::<()>(8);
    let _ = std::thread::Builder::new()
        .name("winbar-hotkey-mask".into())
        .spawn(move || {
            while rx.recv().is_ok() {
                send_mask_key();
            }
        });
    tx
});

unsafe extern "system" fn ll_kbd_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && HOOK_ENABLED.load(Ordering::Relaxed) && lp.0 != 0 {
        let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        // Ignore our own injected mask keys so we never recurse or interfere with programmatic shortcuts.
        if (kb.flags.0 & LLKHF_INJECTED.0) == 0 {
            let msg = wp.0 as u32;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if is_down || is_up {
                let decision = STATE
                    .lock()
                    .map(|mut s| s.process(kb.vkCode as u16, is_down))
                    .unwrap_or(Decision::Pass);
                match decision {
                    Decision::Pass => {}
                    Decision::SwallowOnly => return LRESULT(1),
                    Decision::Trigger { action, mask_win } => {
                        if mask_win {
                            // Dispatch SendInput off the WH_KEYBOARD_LL callback to avoid 300ms hook eviction.
                            let _ = MASK_TX.try_send(());
                        }
                        let target = HWND(TARGET_HWND.load(Ordering::Relaxed) as *mut _);
                        if !target.0.is_null() {
                            let _ = PostMessageW(Some(target), WM_GLOBAL_HOTKEY, WPARAM(action), LPARAM(0));
                        }
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

pub fn set_enabled(enabled: bool) {
    let prev = HOOK_ENABLED.swap(enabled, Ordering::AcqRel);
    if prev != enabled {
        // Clear tracked modifier state across fullscreen/UAC transitions so Win never sticks down.
        if let Ok(mut s) = STATE.lock() {
            *s = KeyState::default();
        }
    }
}

pub fn start(ctrl_hwnd: HWND) {
    TARGET_HWND.store(ctrl_hwnd.0 as isize, Ordering::Release);
    if HOOK_TID.load(Ordering::Acquire) != 0 {
        return;
    }
    let _ = LazyLock::force(&MASK_TX);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<u32>(1);
    let spawned = std::thread::Builder::new()
        .name("winbar-hotkeys".into())
        .spawn(move || unsafe {
            let tid = windows::Win32::System::Threading::GetCurrentThreadId();
            let mut msg = MSG::default();
            // Force Win32 message queue creation before publishing TID so an immediate stop() never drops WM_QUIT.
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_kbd_proc), None, 0) else {
                let _ = ready_tx.send(0);
                return;
            };
            HOOK_TID.store(tid, Ordering::Release);
            let _ = ready_tx.send(tid);
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(hook);
            HOOK_TID.compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Acquire).ok();
        });
    if spawned.is_ok() {
        let _ = ready_rx.recv_timeout(std::time::Duration::from_millis(250));
    }
}

pub fn stop() {
    TARGET_HWND.store(0, Ordering::Release);
    let tid = HOOK_TID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    if let Ok(mut s) = STATE.lock() {
        *s = KeyState::default();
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
}
