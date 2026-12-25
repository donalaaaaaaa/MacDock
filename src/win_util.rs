//! Shared thin Win32 window-class registration helper (`src/win_util.rs`).
//!
//! Eliminates duplicated `GetModuleHandleW` + `WNDCLASSW` + `RegisterClassW` boilerplate across
//! all Dock, MenuBar, Flyout, Alert, OSD, Snip, Picker, Switcher, Genie, Tray, and Clipboard windows.

use windows::core::PCWSTR;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, RegisterClassW, WNDCLASSW, WNDPROC};

/// Register a Win32 window class (idempotent: Windows ignores duplicate registrations for the same class)
/// and return the current module handle `HMODULE` for `CreateWindowExW`.
pub(crate) unsafe fn register_class(
    class: PCWSTR,
    wndproc: WNDPROC,
    cursor: Option<PCWSTR>,
) -> windows::core::Result<HMODULE> {
    let hinst = GetModuleHandleW(None)?;
    let h_cursor = match cursor {
        Some(c) => LoadCursorW(None, c).unwrap_or_default(),
        None => Default::default(),
    };
    let wc = WNDCLASSW {
        lpfnWndProc: wndproc,
        hInstance: hinst.into(),
        lpszClassName: class,
        hCursor: h_cursor,
        ..Default::default()
    };
    RegisterClassW(&wc);
    Ok(hinst)
}
