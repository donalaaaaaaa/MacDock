//! Real-time foreground IME (中/英) state reader and toggle for Windows 11.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::Ime::{ImmGetDefaultIMEWnd, IME_CMODE_NATIVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN,
    VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
    SendMessageTimeoutW, GUITHREADINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_IME_CONTROL,
};

const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IMC_SETOPENSTATUS: usize = 0x0006;

static LAST_CJK_NATIVE: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImeState {
    pub is_chinese: bool,
    pub lang_id: u16,
    pub target_hwnd: isize,
}

impl ImeState {
    pub fn label(self) -> &'static str {
        if self.is_chinese {
            "中"
        } else {
            "英"
        }
    }
}

fn is_cjk_lang(lang_id: u16) -> bool {
    matches!(lang_id, 0x0804 | 0x0404 | 0x0C04 | 0x1004 | 0x0411 | 0x0412)
}

/// Resolve the focused child window for UWP (`ApplicationFrameWindow`) or multi-pane apps so
/// `GetKeyboardLayout` and `ImmGetDefaultIMEWnd` query the real editing thread.
unsafe fn resolve_ime_target(fg: HWND) -> HWND {
    let mut fg_pid = 0u32;
    let tid = GetWindowThreadProcessId(fg, Some(&mut fg_pid));
    if tid != 0 {
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gui).is_ok() && !gui.hwndFocus.0.is_null() {
            return gui.hwndFocus;
        }
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(fg, &mut cls) as usize;
    if String::from_utf16_lossy(&cls[..n]) == "ApplicationFrameWindow" && fg_pid != 0 {
        let mut state = (fg_pid, HWND::default());
        unsafe extern "system" fn find_uwp_child(c: HWND, lp: LPARAM) -> BOOL {
            let st = &mut *(lp.0 as *mut (u32, HWND));
            let mut cp = 0u32;
            GetWindowThreadProcessId(c, Some(&mut cp));
            if cp != 0 && cp != st.0 {
                st.1 = c;
                return false.into();
            }
            true.into()
        }
        let _ = EnumChildWindows(Some(fg), Some(find_uwp_child), LPARAM(&mut state as *mut _ as isize));
        if !state.1 .0.is_null() {
            return state.1;
        }
    }
    fg
}

/// Probe the foreground application's active keyboard layout & IME conversion mode.
pub fn read_state(own_pid: u32, fallback_hwnd: isize) -> ImeState {
    unsafe {
        let mut fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            if pid == own_pid {
                fg = HWND(fallback_hwnd as *mut _);
            }
        } else if fallback_hwnd != 0 {
            fg = HWND(fallback_hwnd as *mut _);
        }

        if fg.0.is_null() {
            let hkl = GetKeyboardLayout(0);
            let lang_id = (hkl.0 as usize & 0xFFFF) as u16;
            return ImeState {
                is_chinese: is_cjk_lang(lang_id) && LAST_CJK_NATIVE.load(Ordering::Relaxed),
                lang_id,
                target_hwnd: 0,
            };
        }

        let target = resolve_ime_target(fg);
        let tid = GetWindowThreadProcessId(target, None);
        let hkl = GetKeyboardLayout(tid);
        let lang_id = (hkl.0 as usize & 0xFFFF) as u16;

        if !is_cjk_lang(lang_id) {
            return ImeState {
                is_chinese: false,
                lang_id,
                target_hwnd: target.0 as isize,
            };
        }

        let ime_wnd = ImmGetDefaultIMEWnd(target);
        if ime_wnd.0.is_null() {
            return ImeState {
                is_chinese: LAST_CJK_NATIVE.load(Ordering::Relaxed),
                lang_id,
                target_hwnd: target.0 as isize,
            };
        }

        let flags = SMTO_ABORTIFHUNG | SMTO_BLOCK;
        let mut open = 0usize;
        let open_ok = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_GETOPENSTATUS),
            LPARAM(0),
            flags,
            60,
            Some(&mut open),
        )
        .0 != 0;

        let mut conv = 0usize;
        let conv_ok = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_GETCONVERSIONMODE),
            LPARAM(0),
            flags,
            60,
            Some(&mut conv),
        )
        .0 != 0;

        let native = (conv as u32 & IME_CMODE_NATIVE.0) != 0;
        let is_chinese = if open_ok && conv_ok {
            let val = open != 0 && native;
            LAST_CJK_NATIVE.store(val, Ordering::Relaxed);
            val
        } else if conv_ok {
            LAST_CJK_NATIVE.store(native, Ordering::Relaxed);
            native
        } else if open_ok {
            let val = open != 0;
            LAST_CJK_NATIVE.store(val, Ordering::Relaxed);
            val
        } else {
            // UIPI blocked or target hung — preserve last known state instead of snapping to Chinese
            LAST_CJK_NATIVE.load(Ordering::Relaxed)
        };

        ImeState {
            is_chinese,
            lang_id,
            target_hwnd: target.0 as isize,
        }
    }
}

/// Toggle Chinese/English mode for the active window (or fall back to Win+Space when UIPI blocks messages).
pub fn toggle(current: ImeState) {
    unsafe {
        let fg = HWND(current.target_hwnd as *mut _);
        if is_cjk_lang(current.lang_id) && !fg.0.is_null() {
            let target = resolve_ime_target(fg);
            let ime_wnd = ImmGetDefaultIMEWnd(target);
            if !ime_wnd.0.is_null() {
                let flags = SMTO_ABORTIFHUNG | SMTO_BLOCK;
                let mut conv = 0usize;
                let got_conv = SendMessageTimeoutW(
                    ime_wnd,
                    WM_IME_CONTROL,
                    WPARAM(IMC_GETCONVERSIONMODE),
                    LPARAM(0),
                    flags,
                    60,
                    Some(&mut conv),
                )
                .0 != 0;
                if got_conv {
                    let next_chinese = !current.is_chinese;
                    let mut new_conv = conv as u32;
                    if next_chinese {
                        new_conv |= IME_CMODE_NATIVE.0;
                        let _ = SendMessageTimeoutW(
                            ime_wnd,
                            WM_IME_CONTROL,
                            WPARAM(IMC_SETOPENSTATUS),
                            LPARAM(1),
                            flags,
                            60,
                            None,
                        );
                    } else {
                        new_conv &= !IME_CMODE_NATIVE.0;
                    }
                    let set_ok = SendMessageTimeoutW(
                        ime_wnd,
                        WM_IME_CONTROL,
                        WPARAM(IMC_SETCONVERSIONMODE),
                        LPARAM(new_conv as isize),
                        flags,
                        60,
                        None,
                    )
                    .0 != 0;
                    if set_ok {
                        LAST_CJK_NATIVE.store(next_chinese, Ordering::Relaxed);
                        return;
                    }
                }
            }
        }
        LAST_CJK_NATIVE.store(!current.is_chinese, Ordering::Relaxed);
        send_chord(VK_LWIN, VK_SPACE);
    }
}

fn send_chord(mod_vk: VIRTUAL_KEY, key_vk: VIRTUAL_KEY) {
    let inputs = [
        kbd_input(mod_vk, false),
        kbd_input(key_vk, false),
        kbd_input(key_vk, true),
        kbd_input(mod_vk, true),
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn kbd_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if key_up { KEYEVENTF_KEYUP } else { Default::default() },
                ..Default::default()
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_formats_chinese_and_english() {
        assert_eq!(ImeState { is_chinese: true, lang_id: 0x0804, target_hwnd: 0 }.label(), "中");
        assert_eq!(ImeState { is_chinese: false, lang_id: 0x0409, target_hwnd: 0 }.label(), "英");
    }
}
