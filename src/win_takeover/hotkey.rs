//! Dedicated `WH_KEYBOARD_LL` hotkey interceptor and async `VK_MASK` injector.

use super::*;

// ------------------------------------------------------------------ WH_KEYBOARD_LL shell hotkey interceptor

pub(super) fn hook_thread() {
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
pub(super) struct HookState {
    pub(super) lwin_down: bool,
    pub(super) rwin_down: bool,
    pub(super) win_chord: bool,
    pub(super) prtsc_swallowed: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct KeyInput {
    pub(super) vk: u16,
    pub(super) is_down: bool,
    pub(super) is_up: bool,
    pub(super) ctrl: bool,
    pub(super) alt: bool,
    pub(super) shift: bool,
    pub(super) lwin_async: bool,
    pub(super) rwin_async: bool,
    pub(super) enable_hotkeys: bool,
    pub(super) enable_clipboard: bool,
    pub(super) enable_osd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HotkeyDecision {
    PassThrough,
    ActionPassThrough(usize),
    MaskActionPassThrough(usize),
    SwallowOnly,
    SwallowWithAction(usize),
    SwallowWithMaskAndAction(usize),
}

pub(super) fn classify_hotkey(st: &mut HookState, inp: KeyInput) -> HotkeyDecision {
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

