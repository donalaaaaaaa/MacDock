//! Real-time foreground IME (中/英) state reader and toggle for Windows 11.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::Ime::{ImmGetDefaultIMEWnd, IME_CMODE_NATIVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN, VK_RWIN, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, IsWindow, SendMessageTimeoutW, GUITHREADINFO,
    SMTO_ABORTIFHUNG, WM_IME_CONTROL,
};

const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IMC_SETOPENSTATUS: usize = 0x0006;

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
    matches!(lang_id, 0x0804 | 0x0404 | 0x0C04 | 0x1004 | 0x1404 | 0x0411 | 0x0412)
}

/// Pure IME Chinese/English decision logic.
/// When both `IMC_GETOPENSTATUS` and `IMC_GETCONVERSIONMODE` fail (for example under UIPI against
/// an elevated Administrator window or a hung UWP frame), preserve `prev_is_chinese` instead of
/// blindly forcing `"中"`.
fn resolve_ime_chinese(
    open_ok: bool,
    open: usize,
    conv_ok: bool,
    conv: u32,
    prev_is_chinese: Option<bool>,
) -> bool {
    let native = (conv & IME_CMODE_NATIVE.0) != 0;
    if open_ok && conv_ok {
        open != 0 && native
    } else if conv_ok {
        native
    } else if open_ok {
        open != 0
    } else {
        prev_is_chinese.unwrap_or(false)
    }
}

/// Resolve the true active input window and thread for UWP `ApplicationFrameWindow` hosts by
/// inspecting `GUITHREADINFO::hwndFocus` when available.
unsafe fn resolve_input_target(fg: HWND) -> (HWND, u32) {
    let tid = GetWindowThreadProcessId(fg, None);
    if tid == 0 {
        return (fg, 0);
    }
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if GetGUIThreadInfo(tid, &mut gui).is_ok() && !gui.hwndFocus.0.is_null() && IsWindow(gui.hwndFocus).as_bool() {
        let focus_tid = GetWindowThreadProcessId(gui.hwndFocus, None);
        if focus_tid != 0 {
            return (gui.hwndFocus, focus_tid);
        }
    }
    (fg, tid)
}

/// Probe the foreground application's active keyboard layout & IME conversion mode.
pub fn read_state(own_pid: u32, fallback_hwnd: isize, prev: Option<ImeState>) -> ImeState {
    let prev_same_lang = |lang_id: u16| prev.filter(|p| p.lang_id == lang_id).map(|p| p.is_chinese);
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

        if !fg.0.is_null() && !IsWindow(fg).as_bool() {
            fg = HWND::default();
        }

        if fg.0.is_null() {
            let hkl = GetKeyboardLayout(0);
            let lang_id = (hkl.0 as usize & 0xFFFF) as u16;
            return ImeState {
                is_chinese: if is_cjk_lang(lang_id) {
                    prev_same_lang(lang_id).unwrap_or(false)
                } else {
                    false
                },
                lang_id,
                target_hwnd: 0,
            };
        }

        let (input_wnd, tid) = resolve_input_target(fg);
        if tid == 0 {
            let hkl = GetKeyboardLayout(0);
            let lang_id = (hkl.0 as usize & 0xFFFF) as u16;
            return ImeState {
                is_chinese: if is_cjk_lang(lang_id) {
                    prev_same_lang(lang_id).unwrap_or(false)
                } else {
                    false
                },
                lang_id,
                target_hwnd: 0,
            };
        }
        let hkl = GetKeyboardLayout(tid);
        let lang_id = (hkl.0 as usize & 0xFFFF) as u16;

        if !is_cjk_lang(lang_id) {
            return ImeState {
                is_chinese: false,
                lang_id,
                target_hwnd: fg.0 as isize,
            };
        }

        let mut ime_wnd = ImmGetDefaultIMEWnd(input_wnd);
        if ime_wnd.0.is_null() && input_wnd != fg {
            ime_wnd = ImmGetDefaultIMEWnd(fg);
        }
        if ime_wnd.0.is_null() {
            return ImeState {
                is_chinese: prev_same_lang(lang_id).unwrap_or(false),
                lang_id,
                target_hwnd: fg.0 as isize,
            };
        }

        let mut open = 0usize;
        let open_ok = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_GETOPENSTATUS),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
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
            SMTO_ABORTIFHUNG,
            60,
            Some(&mut conv),
        )
        .0 != 0;

        let is_chinese = resolve_ime_chinese(open_ok, open, conv_ok, conv as u32, prev_same_lang(lang_id));

        ImeState {
            is_chinese,
            lang_id,
            target_hwnd: fg.0 as isize,
        }
    }
}

/// Toggle Chinese/English mode for the active window (or switch keyboard layout via Win+Space).
/// Returns `true` if a toggle command was accepted, or `false` if blocked (e.g. by UIPI).
pub fn toggle(current: ImeState) -> bool {
    unsafe {
        let fg = HWND(current.target_hwnd as *mut _);
        if is_cjk_lang(current.lang_id) && !fg.0.is_null() && IsWindow(fg).as_bool() {
            let (input_wnd, _) = resolve_input_target(fg);
            let mut ime_wnd = ImmGetDefaultIMEWnd(input_wnd);
            if ime_wnd.0.is_null() && input_wnd != fg {
                ime_wnd = ImmGetDefaultIMEWnd(fg);
            }
            if !ime_wnd.0.is_null() {
                let mut conv = 0usize;
                let got_conv = SendMessageTimeoutW(
                    ime_wnd,
                    WM_IME_CONTROL,
                    WPARAM(IMC_GETCONVERSIONMODE),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    60,
                    Some(&mut conv),
                )
                .0 != 0;
                let next_chinese = !current.is_chinese;
                let mut new_conv = if got_conv { conv as u32 } else { 0 };
                if next_chinese {
                    new_conv |= IME_CMODE_NATIVE.0;
                } else {
                    new_conv &= !IME_CMODE_NATIVE.0;
                }
                let open_sent = SendMessageTimeoutW(
                    ime_wnd,
                    WM_IME_CONTROL,
                    WPARAM(IMC_SETOPENSTATUS),
                    LPARAM(if next_chinese { 1 } else { 0 }),
                    SMTO_ABORTIFHUNG,
                    60,
                    None,
                )
                .0 != 0;
                let conv_sent = SendMessageTimeoutW(
                    ime_wnd,
                    WM_IME_CONTROL,
                    WPARAM(IMC_SETCONVERSIONMODE),
                    LPARAM(new_conv as isize),
                    SMTO_ABORTIFHUNG,
                    60,
                    None,
                )
                .0 != 0;
                if open_sent || conv_sent {
                    return true;
                }
                // UIPI blocked WM_IME_CONTROL to an elevated window: do not claim toggle succeeded.
                return false;
            }
        }
        send_chord(VK_LWIN, VK_SPACE)
    }
}

/// Determine which trailing KEYUP events from a 4-event `[mod_down, key_down, key_up, mod_up]`
/// chord still need to be emitted if `SendInput` partially succeeded (`sent` in `1..=3`).
fn chord_recovery_slice(sent: u32) -> std::ops::Range<usize> {
    match sent {
        1 => 3..4, // mod_down sent -> emit mod_up
        2 => 2..4, // mod_down + key_down sent -> emit key_up + mod_up
        3 => 3..4, // mod_down + key_down + key_up sent -> emit mod_up
        _ => 4..4, // 0 (nothing sent) or >=4 (all sent)
    }
}

fn send_chord(mod_vk: VIRTUAL_KEY, key_vk: VIRTUAL_KEY) -> bool {
    let inputs = [
        kbd_input(mod_vk, false),
        kbd_input(key_vk, false),
        kbd_input(key_vk, true),
        kbd_input(mod_vk, true),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    let recovery = chord_recovery_slice(sent);
    if !recovery.is_empty() {
        unsafe {
            let _ = SendInput(&inputs[recovery], std::mem::size_of::<INPUT>() as i32);
        }
    }
    sent == inputs.len() as u32
}

fn kbd_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let mut flags = if key_up { KEYEVENTF_KEYUP } else { Default::default() };
    if vk == VK_LWIN || vk == VK_RWIN {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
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

    #[test]
    fn uipi_blocked_ime_query_preserves_previous_state_instead_of_forcing_chinese() {
        assert!(!resolve_ime_chinese(false, 0, false, 0, None));
        assert!(!resolve_ime_chinese(false, 0, false, 0, Some(false)));
        assert!(resolve_ime_chinese(false, 0, false, 0, Some(true)));
        assert!(resolve_ime_chinese(true, 1, true, IME_CMODE_NATIVE.0, Some(false)));
        assert!(!resolve_ime_chinese(true, 0, true, IME_CMODE_NATIVE.0, Some(true)));
        assert!(!resolve_ime_chinese(true, 1, true, 0, Some(true)));
    }

    #[test]
    fn send_chord_recovery_releases_partial_modifiers_and_sets_extended_flag() {
        assert!(chord_recovery_slice(0).is_empty());
        assert_eq!(chord_recovery_slice(1), 3..4);
        assert_eq!(chord_recovery_slice(2), 2..4);
        assert_eq!(chord_recovery_slice(3), 3..4);
        assert!(chord_recovery_slice(4).is_empty());

        let win_down = kbd_input(VK_LWIN, false);
        let win_up = kbd_input(VK_LWIN, true);
        let space_up = kbd_input(VK_SPACE, true);
        unsafe {
            assert_eq!(win_down.Anonymous.ki.dwFlags, KEYEVENTF_EXTENDEDKEY);
            assert_eq!(win_up.Anonymous.ki.dwFlags, KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY);
            assert_eq!(space_up.Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
        assert!(is_cjk_lang(0x1404));
        assert!(!is_cjk_lang(0x0409));
    }
}
