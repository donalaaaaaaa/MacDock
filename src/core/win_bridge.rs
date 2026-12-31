//! Lightweight hidden Win32 controller window (`WinBarACtrl`) running on GPUI's UI thread.
//! Receives AppBar callbacks, `TaskbarCreated` (Explorer restart self-healing), global hotkeys
//! (`Win+X`/`Win+A`/`Win+N` and emergency `Ctrl+Alt+Shift+Q`), `Shell_TrayWnd` proxy updates,
//! display/DPI change notifications, and `--quit` / `WM_ENDSESSION` shutdown signals,
//! forwarding them lock-free over `async_channel` into GPUI's main executor.

use std::cell::RefCell;

use async_channel::{Receiver, Sender};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT,
};
use windows::Win32::UI::Shell::{ABN_FULLSCREENAPP, ABN_POSCHANGED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, RegisterWindowMessageW, WM_APP, WM_CLOSE,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_HOTKEY, WM_QUERYENDSESSION, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::{hotkeys, tray};

pub const CB_APPBAR: u32 = WM_APP + 10;
const HOTKEY_EXIT_ID: i32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeEvent {
    TaskbarCreated,
    AppBarPosChanged,
    AppBarFullscreen(bool),
    HotkeyWinX,
    HotkeyWinA,
    HotkeyWinN,
    EmergencyExit,
    TrayDataUpdated,
    DisplayChanged,
    ShutdownRequested,
}

struct BridgeSlot {
    tx: Sender<BridgeEvent>,
    taskbar_created_msg: u32,
}

thread_local! {
    static BRIDGE: RefCell<Option<BridgeSlot>> = const { RefCell::new(None) };
}

pub struct WinBridge {
    pub hwnd: HWND,
    hotkey_registered: bool,
}

impl WinBridge {
    pub fn create(register_exit_hotkey: bool) -> windows::core::Result<(Self, Receiver<BridgeEvent>)> {
        let (tx, rx) = async_channel::bounded(128);
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let hwnd = unsafe {
            let hinst = GetModuleHandleW(None)?;
            let cls = w!("WinBarACtrl");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(bridge_wndproc),
                hInstance: hinst.into(),
                lpszClassName: cls,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                cls,
                w!("WinBarA Controller"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinst.into()),
                None,
            )?
        };
        BRIDGE.with(|slot| {
            *slot.borrow_mut() = Some(BridgeSlot {
                tx,
                taskbar_created_msg,
            });
        });

        let hotkey_registered = if register_exit_hotkey {
            unsafe {
                RegisterHotKey(
                    Some(hwnd),
                    HOTKEY_EXIT_ID,
                    HOT_KEY_MODIFIERS((MOD_CONTROL | MOD_ALT | MOD_SHIFT).0),
                    b'Q' as u32,
                )
                .is_ok()
            }
        } else {
            false
        };

        Ok((
            Self {
                hwnd,
                hotkey_registered,
            },
            rx,
        ))
    }
}

impl Drop for WinBridge {
    fn drop(&mut self) {
        if self.hotkey_registered && !self.hwnd.0.is_null() {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_EXIT_ID);
            }
        }
        BRIDGE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
    }
}

unsafe extern "system" fn bridge_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ev = BRIDGE.with(|slot| {
        let borrow = slot.borrow();
        let b = borrow.as_ref()?;
        let event = if msg == b.taskbar_created_msg && b.taskbar_created_msg != 0 {
            Some(BridgeEvent::TaskbarCreated)
        } else if msg == hotkeys::WM_GLOBAL_HOTKEY {
            match wp.0 {
                hotkeys::HOTKEY_WIN_X => Some(BridgeEvent::HotkeyWinX),
                hotkeys::HOTKEY_WIN_A => Some(BridgeEvent::HotkeyWinA),
                hotkeys::HOTKEY_WIN_N => Some(BridgeEvent::HotkeyWinN),
                _ => None,
            }
        } else if msg == CB_APPBAR {
            match wp.0 as u32 {
                ABN_POSCHANGED => Some(BridgeEvent::AppBarPosChanged),
                ABN_FULLSCREENAPP => Some(BridgeEvent::AppBarFullscreen(lp.0 != 0)),
                _ => None,
            }
        } else if msg == tray::WM_TRAY_DATA {
            Some(BridgeEvent::TrayDataUpdated)
        } else {
            match msg {
                WM_HOTKEY if wp.0 as i32 == HOTKEY_EXIT_ID => Some(BridgeEvent::EmergencyExit),
                WM_DISPLAYCHANGE | WM_DPICHANGED => Some(BridgeEvent::DisplayChanged),
                WM_CLOSE | WM_QUERYENDSESSION | WM_ENDSESSION | WM_DESTROY => {
                    Some(BridgeEvent::ShutdownRequested)
                }
                _ => None,
            }
        };
        if let Some(e) = event {
            let _ = b.tx.try_send(e);
        }
        event
    });

    if msg == WM_QUERYENDSESSION {
        return LRESULT(1);
    }
    if matches!(ev, Some(BridgeEvent::ShutdownRequested)) && msg == WM_CLOSE {
        return LRESULT(0);
    }
    DefWindowProcW(h, msg, wp, lp)
}
