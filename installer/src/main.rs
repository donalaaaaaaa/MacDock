#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GetStockObject, InvalidateRect,
    SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    FF_SWISS, HBRUSH, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT, WHITE_BRUSH,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_Programs,
    FileOpenDialog, IFileOpenDialog, IShellLinkW, SHGetKnownFolderPath, ShellExecuteW, ShellLink,
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, KNOWN_FOLDER_FLAG, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, DrawIconEx, FindWindowW,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IsWindow, LoadCursorW,
    LoadImageW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON,
    BS_PUSHBUTTON, DI_NORMAL, ES_AUTOHSCROLL, GWLP_USERDATA, HICON, HMENU, IDC_ARROW, IMAGE_ICON, LR_DEFAULTCOLOR,
    MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MSG, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_NCDESTROY, WM_PAINT, WM_SETFONT,
    WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const APP_NAME: &str = "MacDock";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const PAYLOAD_EXE: &[u8] = include_bytes!(env!("MACDOCK_EMBED_EXE"));
const PAYLOAD_NILESOFT_SHELL: &[u8] = include_bytes!("../../nilesoft/shell.nss");
const PAYLOAD_NILESOFT_THEME: &[u8] = include_bytes!("../../nilesoft/theme.nss");
const PAYLOAD_NILESOFT_MODIFY: &[u8] = include_bytes!("../../nilesoft/modify.nss");
const PAYLOAD_NILESOFT_ARCHIVE: &[u8] = include_bytes!("../../nilesoft/archive.nss");
const PAYLOAD_GUIDE_MD: &str = include_str!("../../docs/使用说明.md");
const RESTORE_CMD: &str = "@echo off\r\nchcp 65001 >nul\r\n\"%~dp0MacDock.exe\" --restore\r\necho Windows 11 原生任务栏已恢复。\r\ntimeout /t 2 >nul\r\n";

const RUN_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("MacDock");
const UNINSTALL_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\MacDock");

const ID_EDIT_DIR: usize = 101;
const ID_BTN_BROWSE: usize = 102;
const ID_CHK_DESKTOP: usize = 103;
const ID_CHK_STARTMENU: usize = 104;
const ID_CHK_AUTOSTART: usize = 105;
const ID_CHK_LAUNCH: usize = 106;
const ID_BTN_INSTALL: usize = 201;
const ID_BTN_UNINSTALL: usize = 202;
const ID_BTN_CANCEL: usize = 203;

const BST_CHECKED_VAL: usize = 1;
const BST_UNCHECKED_VAL: usize = 0;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const _));
        s.map(PathBuf::from)
    }
}

struct ComStaGuard(bool);

impl ComStaGuard {
    fn init() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        Self(ok)
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn default_install_dir() -> PathBuf {
    if let Some(existing) = read_existing_install_dir() {
        return existing;
    }
    known_folder(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| {
            std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData").join("Local"))
        })
        .unwrap_or_else(|| std::env::temp_dir().join("MacDockLocal"))
        .join("Programs")
        .join(APP_NAME)
}

fn read_reg_sz(subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(HKEY_CURRENT_USER, subkey, Some(0), KEY_READ, &mut hkey).ok().ok()?;
        let mut ty = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let res = RegQueryValueExW(hkey, value_name, None, Some(&mut ty), None, Some(&mut len));
        if res.is_err() || len < 2 || (ty != REG_SZ && ty != REG_EXPAND_SZ) {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (len as usize + 1) / 2];
        let ok = RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok || (ty != REG_SZ && ty != REG_EXPAND_SZ) {
            return None;
        }
        let units = (len as usize / 2).min(buf.len());
        let slice = &buf[..units];
        let n = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let s = String::from_utf16_lossy(&slice[..n]).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

fn write_reg_sz(hkey: HKEY, name: PCWSTR, val: &str) -> Result<(), String> {
    let wv = to_wide(val);
    unsafe {
        let bytes = std::slice::from_raw_parts(wv.as_ptr() as *const u8, wv.len() * 2);
        RegSetValueExW(hkey, name, Some(0), REG_SZ, Some(bytes))
            .ok()
            .map_err(|e| format!("写注册表项失败: {e}"))
    }
}

fn write_reg_dword(hkey: HKEY, name: PCWSTR, val: u32) -> Result<(), String> {
    let bytes = val.to_le_bytes();
    unsafe {
        RegSetValueExW(hkey, name, Some(0), REG_DWORD, Some(&bytes))
            .ok()
            .map_err(|e| format!("写注册表 DWORD 失败: {e}"))
    }
}

fn read_existing_install_dir() -> Option<PathBuf> {
    let p = read_reg_sz(UNINSTALL_SUBKEY, w!("InstallLocation"))?;
    let pb = PathBuf::from(p);
    pb.join("MacDock.exe").is_file().then_some(pb)
}

fn stop_running_macdock() {
    unsafe {
        if let Ok(hwnd) = FindWindowW(w!("WinBarACtrl"), None) {
            if !hwnd.0.is_null() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                let deadline = Instant::now() + Duration::from_millis(3000);
                while Instant::now() < deadline {
                    if !IsWindow(Some(hwnd)).as_bool() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_millis(120));
            }
        }
    }
}

fn create_shortcut(
    lnk_path: &Path,
    target: &Path,
    args: &str,
    work_dir: &Path,
    icon_path: &Path,
    desc: &str,
) -> Result<(), String> {
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建快捷方式目录失败: {e}"))?;
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("创建 ShellLink 失败: {e}"))?;
        let t_w = to_wide(&target.to_string_lossy());
        let a_w = to_wide(args);
        let d_w = to_wide(&work_dir.to_string_lossy());
        let i_w = to_wide(&icon_path.to_string_lossy());
        let desc_w = to_wide(desc);
        link.SetPath(PCWSTR(t_w.as_ptr())).map_err(|e| e.to_string())?;
        if !args.is_empty() {
            link.SetArguments(PCWSTR(a_w.as_ptr())).map_err(|e| e.to_string())?;
        }
        link.SetWorkingDirectory(PCWSTR(d_w.as_ptr())).map_err(|e| e.to_string())?;
        link.SetIconLocation(PCWSTR(i_w.as_ptr()), 0).map_err(|e| e.to_string())?;
        link.SetDescription(PCWSTR(desc_w.as_ptr())).map_err(|e| e.to_string())?;
        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let l_w = to_wide(&lnk_path.to_string_lossy());
        pf.Save(PCWSTR(l_w.as_ptr()), true)
            .map_err(|e| format!("保存快捷方式 {} 失败: {e}", lnk_path.display()))?;
    }
    Ok(())
}

fn write_file_retry(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut last_err = None;
    for _ in 0..12 {
        match fs::write(path, data) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(120));
            }
        }
    }
    Err(format!(
        "写入文件失败 {}: {}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

#[derive(Clone)]
struct InstallOpts {
    dir: PathBuf,
    desktop_shortcut: bool,
    startmenu_shortcuts: bool,
    autostart: bool,
    launch_after: bool,
    register_windows: bool,
}

fn perform_install(opts: &InstallOpts) -> Result<(), String> {
    if PAYLOAD_EXE.is_empty() {
        return Err("调试占位安装包不包含 MacDock.exe 载荷，请先执行 Release 构建。".to_string());
    }
    stop_running_macdock();

    fs::create_dir_all(&opts.dir).map_err(|e| format!("创建安装目录失败: {e}"))?;
    let nilesoft_dir = opts.dir.join("nilesoft");
    fs::create_dir_all(&nilesoft_dir).map_err(|e| format!("创建 nilesoft 目录失败: {e}"))?;

    let exe_dst = opts.dir.join("MacDock.exe");
    write_file_retry(&exe_dst, PAYLOAD_EXE)?;
    write_file_retry(&nilesoft_dir.join("shell.nss"), PAYLOAD_NILESOFT_SHELL)?;
    write_file_retry(&nilesoft_dir.join("theme.nss"), PAYLOAD_NILESOFT_THEME)?;
    write_file_retry(&nilesoft_dir.join("modify.nss"), PAYLOAD_NILESOFT_MODIFY)?;
    write_file_retry(&nilesoft_dir.join("archive.nss"), PAYLOAD_NILESOFT_ARCHIVE)?;
    write_file_retry(&opts.dir.join("使用说明.md"), PAYLOAD_GUIDE_MD.as_bytes())?;
    write_file_retry(&opts.dir.join("恢复原生任务栏.cmd"), RESTORE_CMD.as_bytes())?;

    // Copy self as Uninstall.exe inside the install directory
    let uninst_dst = opts.dir.join("Uninstall.exe");
    if let Ok(cur_exe) = std::env::current_exe() {
        let same_file = fs::canonicalize(&cur_exe).ok() == fs::canonicalize(&uninst_dst).ok();
        if !same_file {
            if let Ok(self_bytes) = fs::read(&cur_exe) {
                let _ = write_file_retry(&uninst_dst, &self_bytes);
            }
        }
    }

    if opts.desktop_shortcut {
        if let Some(desktop) = known_folder(&FOLDERID_Desktop) {
            create_shortcut(
                &desktop.join("MacDock.lnk"),
                &exe_dst,
                "",
                &opts.dir,
                &exe_dst,
                "MacDock - Windows 11 液态透明玻璃任务栏",
            )?;
        }
    }

    if opts.startmenu_shortcuts {
        if let Some(programs) = known_folder(&FOLDERID_Programs) {
            let sm_dir = programs.join(APP_NAME);
            let _ = fs::create_dir_all(&sm_dir);
            create_shortcut(
                &sm_dir.join("MacDock.lnk"),
                &exe_dst,
                "",
                &opts.dir,
                &exe_dst,
                "启动 MacDock 液态玻璃任务栏",
            )?;
            create_shortcut(
                &sm_dir.join("恢复原生任务栏.lnk"),
                &exe_dst,
                "--restore",
                &opts.dir,
                &exe_dst,
                "退出 MacDock 并恢复 Windows 11 原生任务栏",
            )?;
            if uninst_dst.is_file() {
                create_shortcut(
                    &sm_dir.join("卸载 MacDock.lnk"),
                    &uninst_dst,
                    "--uninstall",
                    &opts.dir,
                    &uninst_dst,
                    "卸载 MacDock 并恢复原生任务栏",
                )?;
            }
        }
    }

    if opts.register_windows {
        // Autostart registry entry
        unsafe {
            let mut hkey = HKEY::default();
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
            .is_ok()
            {
                if opts.autostart {
                    let cmd = format!("\"{}\"", exe_dst.display());
                    let _ = write_reg_sz(hkey, RUN_VALUE, &cmd);
                } else {
                    let _ = RegDeleteValueW(hkey, RUN_VALUE);
                }
                let _ = RegCloseKey(hkey);
            }
        }

        // Standard Windows Settings -> Installed Apps Uninstall entry
        unsafe {
            let mut hkey = HKEY::default();
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                UNINSTALL_SUBKEY,
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .map_err(|e| format!("注册卸载信息失败: {e}"))?;

            let total_kb = ((PAYLOAD_EXE.len() * 2 + 65536) / 1024) as u32;
            let _ = write_reg_sz(hkey, w!("DisplayName"), APP_NAME);
            let _ = write_reg_sz(hkey, w!("DisplayVersion"), APP_VERSION);
            let _ = write_reg_sz(hkey, w!("Publisher"), "MacDock");
            let _ = write_reg_sz(hkey, w!("DisplayIcon"), &format!("{},0", exe_dst.display()));
            let _ = write_reg_sz(hkey, w!("InstallLocation"), &opts.dir.to_string_lossy());
            let _ = write_reg_sz(
                hkey,
                w!("UninstallString"),
                &format!("\"{}\" --uninstall", uninst_dst.display()),
            );
            let _ = write_reg_sz(
                hkey,
                w!("QuietUninstallString"),
                &format!("\"{}\" --uninstall --silent", uninst_dst.display()),
            );
            let _ = write_reg_dword(hkey, w!("EstimatedSize"), total_kb);
            let _ = write_reg_dword(hkey, w!("NoModify"), 1);
            let _ = write_reg_dword(hkey, w!("NoRepair"), 1);
            let _ = RegCloseKey(hkey);
        }
    }

    if opts.launch_after {
        unsafe {
            let op = to_wide("open");
            let file = to_wide(&exe_dst.to_string_lossy());
            let dir = to_wide(&opts.dir.to_string_lossy());
            let _ = ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR(dir.as_ptr()),
                SW_SHOW,
            );
        }
    }

    Ok(())
}

fn is_safe_uninstall_dir(dir: &Path) -> bool {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return false;
    }
    let Ok(canon) = fs::canonicalize(dir) else {
        return false;
    };
    // Refuse drive roots or shallow system/user folders (e.g. C:\, C:\Users\X, Desktop, Downloads).
    if canon.components().count() < 3 {
        return false;
    }
    let has_marker = canon.join("MacDock.exe").is_file()
        || canon.join("Uninstall.exe").is_file()
        || canon.join("恢复原生任务栏.cmd").is_file();
    if !has_marker {
        return false;
    }
    let forbidden = [
        known_folder(&FOLDERID_Desktop),
        known_folder(&FOLDERID_Downloads),
        known_folder(&FOLDERID_Documents),
        known_folder(&FOLDERID_LocalAppData),
        known_folder(&FOLDERID_Programs),
        std::env::var_os("USERPROFILE").map(PathBuf::from),
        std::env::var_os("SystemRoot").map(PathBuf::from),
        std::env::var_os("ProgramFiles").map(PathBuf::from),
        std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        Some(std::env::temp_dir()),
    ];
    for f in forbidden.into_iter().flatten() {
        if let Ok(fc) = fs::canonicalize(f) {
            if canon == fc {
                return false;
            }
        }
    }
    true
}

fn contains_cmd_metachars(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c, '"' | '&' | '|' | '^' | '%' | '!' | '<' | '>' | '\r' | '\n' | '\0'))
}

fn perform_uninstall(explicit_dir: Option<PathBuf>, touch_system: bool) -> Result<(), String> {
    stop_running_macdock();

    let install_dir = explicit_dir
        .or_else(read_existing_install_dir)
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
        .ok_or_else(|| "未找到已安装的 MacDock 目录".to_string())?;

    if !is_safe_uninstall_dir(&install_dir) {
        return Err(format!(
            "拒绝卸载：目标目录 {} 未通过 MacDock 安装标记校验，已中止以保护用户文件。",
            install_dir.display()
        ));
    }

    // Guarantee native Win11 taskbar is restored
    let exe_path = install_dir.join("MacDock.exe");
    if exe_path.is_file() {
        let _ = Command::new(&exe_path)
            .arg("--restore")
            .creation_flags(CREATE_NO_WINDOW.0)
            .status();
    }

    if touch_system {
        if let Some(desktop) = known_folder(&FOLDERID_Desktop) {
            let _ = fs::remove_file(desktop.join("MacDock.lnk"));
        }
        if let Some(programs) = known_folder(&FOLDERID_Programs) {
            let _ = fs::remove_dir_all(programs.join(APP_NAME));
        }

        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_SET_VALUE, &mut hkey).is_ok() {
                let _ = RegDeleteValueW(hkey, RUN_VALUE);
                let _ = RegCloseKey(hkey);
            }
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, UNINSTALL_SUBKEY);
        }
    }

    // Delete only known installed payload files (never blindly wipe unrelated user files!)
    let _ = fs::remove_file(install_dir.join("MacDock.exe"));
    let _ = fs::remove_file(install_dir.join("恢复原生任务栏.cmd"));
    let _ = fs::remove_file(install_dir.join("使用说明.md"));
    let nilesoft_dir = install_dir.join("nilesoft");
    for f in ["shell.nss", "theme.nss", "modify.nss", "archive.nss"] {
        let _ = fs::remove_file(nilesoft_dir.join(f));
    }
    let _ = fs::remove_dir(&nilesoft_dir);

    // Delete Uninstall.exe and remove install directory ONLY if empty (safe non-recursive rmdir)
    let uninst = install_dir.join("Uninstall.exe");
    let running_from_inside = std::env::current_exe()
        .ok()
        .and_then(|cur| fs::canonicalize(cur).ok())
        .zip(fs::canonicalize(&install_dir).ok())
        .is_some_and(|(cur, dir)| cur.starts_with(&dir));

    if running_from_inside {
        let dir_str = install_dir.to_string_lossy();
        let uninst_str = uninst.to_string_lossy();
        if !contains_cmd_metachars(&dir_str) && !contains_cmd_metachars(&uninst_str) {
            let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
            let cmd_exe = PathBuf::from(&sys_root).join("System32").join("cmd.exe");
            let ping_exe = PathBuf::from(&sys_root).join("System32").join("ping.exe");
            let raw = format!(
                "/C \"{}\" 127.0.0.1 -n 3 >NUL & del /F /Q \"{}\" >NUL 2>&1 & rmdir /Q \"{}\" >NUL 2>&1",
                ping_exe.display(),
                uninst_str,
                dir_str
            );
            let _ = Command::new(cmd_exe)
                .current_dir(std::env::temp_dir())
                .raw_arg(raw)
                .creation_flags(CREATE_NO_WINDOW.0)
                .spawn();
        }
    } else {
        let _ = fs::remove_file(&uninst);
        let _ = fs::remove_dir(&install_dir);
    }

    Ok(())
}

// ============================================================================
// Modern DPI-Aware Win32 Setup UI
// ============================================================================

struct UiState {
    _hwnd: HWND,
    dpi: f32,
    h_edit_dir: HWND,
    h_chk_desktop: HWND,
    h_chk_startmenu: HWND,
    h_chk_autostart: HWND,
    h_chk_launch: HWND,
    h_btn_install: HWND,
    h_btn_uninstall: HWND,
    font_title: HFONT,
    font_sub: HFONT,
    font_ui: HFONT,
    font_hint: HFONT,
    icon_big: HICON,
    header_brush: HBRUSH,
    divider_brush: HBRUSH,
}

impl Drop for UiState {
    fn drop(&mut self) {
        unsafe {
            if !self.font_title.0.is_null() {
                let _ = DeleteObject(self.font_title.into());
            }
            if !self.font_sub.0.is_null() {
                let _ = DeleteObject(self.font_sub.into());
            }
            if !self.font_ui.0.is_null() {
                let _ = DeleteObject(self.font_ui.into());
            }
            if !self.font_hint.0.is_null() {
                let _ = DeleteObject(self.font_hint.into());
            }
            if !self.icon_big.0.is_null() {
                let _ = DestroyIcon(self.icon_big);
            }
            if !self.header_brush.0.is_null() {
                let _ = DeleteObject(self.header_brush.into());
            }
            if !self.divider_brush.0.is_null() {
                let _ = DeleteObject(self.divider_brush.into());
            }
        }
    }
}

fn s_px(dip: i32, dpi: f32) -> i32 {
    (dip as f32 * dpi).round() as i32
}

fn make_font(pt: i32, weight: i32, dpi: f32) -> HFONT {
    unsafe {
        let h = -((pt as f32 * dpi * 96.0 / 72.0).round() as i32);
        CreateFontW(
            h,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Microsoft YaHei UI"),
        )
    }
}

fn set_ctrl_font(ctrl: HWND, font: HFONT) {
    unsafe {
        let _ = SendMessageW(ctrl, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

fn is_checked(ctrl: HWND) -> bool {
    unsafe { SendMessageW(ctrl, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize == BST_CHECKED_VAL }
}

fn get_edit_text(ctrl: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(ctrl);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(ctrl, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..n]).trim().to_string()
    }
}

fn pick_folder_dialog(owner: HWND) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().ok()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let title = to_wide("选择 MacDock 安装目录");
        let _ = dlg.SetTitle(PCWSTR(title.as_ptr()));
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const _));
        s.map(PathBuf::from)
    }
}

fn msg_box(owner: HWND, text: &str, title: &str, flags: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) -> i32 {
    let t = to_wide(text);
    let cap = to_wide(title);
    unsafe { MessageBoxW(Some(owner), PCWSTR(t.as_ptr()), PCWSTR(cap.as_ptr()), flags).0 }
}

unsafe extern "system" fn setup_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut UiState;
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(st) = ptr.as_ref() {
                let mut rc = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                let header_h = s_px(82, st.dpi);
                let header_rc = RECT { left: 0, top: 0, right: rc.right, bottom: header_h };
                let body_rc = RECT { left: 0, top: header_h, right: rc.right, bottom: rc.bottom };
                let div_rc = RECT { left: 0, top: header_h, right: rc.right, bottom: header_h + 1 };

                let _ = FillRect(hdc, &header_rc, st.header_brush);
                let _ = FillRect(hdc, &body_rc, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                let _ = FillRect(hdc, &div_rc, st.divider_brush);

                // Draw app icon in header
                let ic_sz = s_px(48, st.dpi);
                if !st.icon_big.0.is_null() {
                    let _ = DrawIconEx(
                        hdc,
                        s_px(22, st.dpi),
                        s_px(17, st.dpi),
                        st.icon_big,
                        ic_sz,
                        ic_sz,
                        0,
                        None,
                        DI_NORMAL,
                    );
                }

                // Header title & subtitle
                SetBkMode(hdc, TRANSPARENT);
                let old_f = SelectObject(hdc, st.font_title.into());
                SetTextColor(hdc, COLORREF(0x00241A12));
                let mut title_rc = RECT {
                    left: s_px(82, st.dpi),
                    top: s_px(18, st.dpi),
                    right: rc.right - s_px(20, st.dpi),
                    bottom: s_px(48, st.dpi),
                };
                let mut title_w: Vec<u16> = format!("{APP_NAME}  v{APP_VERSION}").encode_utf16().collect();
                let _ = windows::Win32::Graphics::Gdi::DrawTextW(
                    hdc,
                    &mut title_w,
                    &mut title_rc,
                    windows::Win32::Graphics::Gdi::DT_LEFT | windows::Win32::Graphics::Gdi::DT_SINGLELINE,
                );

                SelectObject(hdc, st.font_sub.into());
                SetTextColor(hdc, COLORREF(0x00746455));
                let mut sub_rc = RECT {
                    left: s_px(82, st.dpi),
                    top: s_px(48, st.dpi),
                    right: rc.right - s_px(20, st.dpi),
                    bottom: s_px(72, st.dpi),
                };
                let mut sub_w: Vec<u16> = "Windows 11 液态透明玻璃任务栏 · 双胶囊原位体验"
                    .encode_utf16()
                    .collect();
                let _ = windows::Win32::Graphics::Gdi::DrawTextW(
                    hdc,
                    &mut sub_w,
                    &mut sub_rc,
                    windows::Win32::Graphics::Gdi::DT_LEFT | windows::Win32::Graphics::Gdi::DT_SINGLELINE,
                );

                SelectObject(hdc, old_f);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = windows::Win32::Graphics::Gdi::HDC(wp.0 as *mut _);
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, COLORREF(0x0024201E));
            LRESULT(GetStockObject(WHITE_BRUSH).0 as isize)
        }
        WM_COMMAND => {
            let id = wp.0 & 0xFFFF;
            if !ptr.is_null() {
                // Copy only Win32 control handles by value BEFORE any modal dialog or DestroyWindow
                // so no Rust reference to `UiState` is alive across re-entrant window messages.
                let (h_edit_dir, h_chk_desktop, h_chk_startmenu, h_chk_autostart, h_chk_launch, h_btn_install, h_btn_uninstall) = {
                    let st = &*ptr;
                    (
                        st.h_edit_dir,
                        st.h_chk_desktop,
                        st.h_chk_startmenu,
                        st.h_chk_autostart,
                        st.h_chk_launch,
                        st.h_btn_install,
                        st.h_btn_uninstall,
                    )
                };
                match id {
                    ID_BTN_BROWSE => {
                        if let Some(mut picked) = pick_folder_dialog(hwnd) {
                            let ends_macdock = picked
                                .file_name()
                                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(APP_NAME));
                            if !ends_macdock {
                                picked = picked.join(APP_NAME);
                            }
                            let wtxt = to_wide(&picked.to_string_lossy());
                            let _ = SetWindowTextW(h_edit_dir, PCWSTR(wtxt.as_ptr()));
                        }
                    }
                    ID_BTN_INSTALL => {
                        let dir_txt = get_edit_text(h_edit_dir);
                        if dir_txt.is_empty() {
                            msg_box(hwnd, "请选择有效的安装目录。", "提示", MB_OK | MB_ICONINFORMATION);
                            return LRESULT(0);
                        }
                        let _ = EnableWindow(h_btn_install, false);
                        let _ = EnableWindow(h_btn_uninstall, false);
                        let opts = InstallOpts {
                            dir: PathBuf::from(&dir_txt),
                            desktop_shortcut: is_checked(h_chk_desktop),
                            startmenu_shortcuts: is_checked(h_chk_startmenu),
                            autostart: is_checked(h_chk_autostart),
                            launch_after: is_checked(h_chk_launch),
                            register_windows: true,
                        };
                        match perform_install(&opts) {
                            Ok(()) => {
                                let msg = format!(
                                    "MacDock v{APP_VERSION} 安装完成！\n\n安装位置：{}\n\n提示：随时可按 Ctrl+Alt+Shift+Q 或运行「恢复原生任务栏」还原 Windows 11 原生任务栏。",
                                    opts.dir.display()
                                );
                                msg_box(hwnd, &msg, "安装完成", MB_OK | MB_ICONINFORMATION);
                                let _ = DestroyWindow(hwnd);
                            }
                            Err(e) => {
                                let _ = EnableWindow(h_btn_install, true);
                                let _ = EnableWindow(h_btn_uninstall, read_existing_install_dir().is_some());
                                msg_box(hwnd, &format!("安装失败：\n{e}"), "安装错误", MB_OK | MB_ICONERROR);
                            }
                        }
                    }
                    ID_BTN_UNINSTALL => {
                        let ans = msg_box(
                            hwnd,
                            "确定要卸载 MacDock 并恢复 Windows 11 原生任务栏吗？",
                            "卸载 MacDock",
                            MB_YESNO | MB_ICONQUESTION,
                        );
                        if ans == 6 {
                            match perform_uninstall(None, true) {
                                Ok(()) => {
                                    msg_box(
                                        hwnd,
                                        "MacDock 已成功卸载，Windows 11 原生任务栏已恢复。",
                                        "卸载完成",
                                        MB_OK | MB_ICONINFORMATION,
                                    );
                                    let _ = DestroyWindow(hwnd);
                                }
                                Err(e) => {
                                    msg_box(hwnd, &format!("卸载失败：\n{e}"), "卸载错误", MB_OK | MB_ICONERROR);
                                }
                            }
                        }
                    }
                    ID_BTN_CANCEL => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            // Free GDI fonts/brushes/icons only after all child controls are already destroyed.
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn run_gui() -> i32 {
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let Ok(hinst) = GetModuleHandleW(None) else {
            return 1;
        };
        let cls = w!("MacDockSetupWindow");
        let hicon_sm = LoadImageW(
            Some(hinst.into()),
            PCWSTR(1usize as *const u16),
            IMAGE_ICON,
            32,
            32,
            LR_DEFAULTCOLOR,
        )
        .ok()
        .map(|h| HICON(h.0))
        .unwrap_or_default();

        let wc = WNDCLASSW {
            lpfnWndProc: Some(setup_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: hicon_sm,
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let title_w = to_wide(&format!("{APP_NAME} 安装程序 v{APP_VERSION}"));
        let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            cls,
            PCWSTR(title_w.as_ptr()),
            style,
            100,
            100,
            520,
            400,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return 1;
        };

        let raw_dpi = GetDpiForWindow(hwnd);
        let dpi = if raw_dpi > 0 { raw_dpi as f32 / 96.0 } else { 1.0 };

        // Compute exact outer window rect for desired client area 520x355 DIPs
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: s_px(520, dpi),
            bottom: s_px(355, dpi),
        };
        let _ = AdjustWindowRectExForDpi(&mut wr, style, false, Default::default(), raw_dpi.max(96));
        let win_w = wr.right - wr.left;
        let win_h = wr.bottom - wr.top;
        let sx = (GetSystemMetrics(SM_CXSCREEN) - win_w) / 2;
        let sy = (GetSystemMetrics(SM_CYSCREEN) - win_h) / 2;
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            sx.max(0),
            sy.max(0),
            win_w,
            win_h,
            Default::default(),
        );

        let font_title = make_font(15, 700, dpi);
        let font_sub = make_font(9, 400, dpi);
        let font_ui = make_font(9, 400, dpi);
        let font_hint = make_font(8, 400, dpi);

        let ic_sz = s_px(48, dpi);
        let icon_big = LoadImageW(
            Some(hinst.into()),
            PCWSTR(1usize as *const u16),
            IMAGE_ICON,
            ic_sz,
            ic_sz,
            LR_DEFAULTCOLOR,
        )
        .ok()
        .map(|h| HICON(h.0))
        .unwrap_or_default();

        let existing = read_existing_install_dir();
        let init_dir = default_install_dir();

        let mut state = Box::new(UiState {
            _hwnd: hwnd,
            dpi,
            h_edit_dir: HWND::default(),
            h_chk_desktop: HWND::default(),
            h_chk_startmenu: HWND::default(),
            h_chk_autostart: HWND::default(),
            h_chk_launch: HWND::default(),
            h_btn_install: HWND::default(),
            h_btn_uninstall: HWND::default(),
            font_title,
            font_sub,
            font_ui,
            font_hint,
            icon_big,
            header_brush: CreateSolidBrush(COLORREF(0x00FCF6F0)), // soft ice-blue tint (BGR)
            divider_brush: CreateSolidBrush(COLORREF(0x00EBE2D8)),
        });

        let mut init_controls = || -> Result<(), ()> {
            // Install location label + edit + browse button
            let lbl_dir = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("安装位置："),
                WS_CHILD | WS_VISIBLE,
                s_px(24, dpi),
                s_px(102, dpi),
                s_px(100, dpi),
                s_px(20, dpi),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(lbl_dir, font_ui);

            let init_dir_w = to_wide(&init_dir.to_string_lossy());
            state.h_edit_dir = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                w!("EDIT"),
                PCWSTR(init_dir_w.as_ptr()),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_BORDER
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                s_px(24, dpi),
                s_px(124, dpi),
                s_px(382, dpi),
                s_px(28, dpi),
                Some(hwnd),
                Some(HMENU(ID_EDIT_DIR as *mut _)),
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(state.h_edit_dir, font_ui);

            let h_btn_browse = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("浏览..."),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
                s_px(416, dpi),
                s_px(124, dpi),
                s_px(80, dpi),
                s_px(28, dpi),
                Some(hwnd),
                Some(HMENU(ID_BTN_BROWSE as *mut _)),
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(h_btn_browse, font_ui);

            let mk_check = |id: usize, y: i32, text: PCWSTR, checked: bool| -> Result<HWND, ()> {
                let h = CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    text,
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                    s_px(24, dpi),
                    s_px(y, dpi),
                    s_px(470, dpi),
                    s_px(22, dpi),
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(hinst.into()),
                    None,
                )
                .map_err(|_| ())?;
                set_ctrl_font(h, font_ui);
                let _ = SendMessageW(
                    h,
                    BM_SETCHECK,
                    Some(WPARAM(if checked { BST_CHECKED_VAL } else { BST_UNCHECKED_VAL })),
                    Some(LPARAM(0)),
                );
                Ok(h)
            };

            state.h_chk_desktop = mk_check(ID_CHK_DESKTOP, 166, w!("创建桌面快捷方式"), true)?;
            state.h_chk_startmenu = mk_check(
                ID_CHK_STARTMENU,
                194,
                w!("创建开始菜单程序组（含「恢复原生任务栏」与「卸载」）"),
                true,
            )?;
            state.h_chk_autostart = mk_check(ID_CHK_AUTOSTART, 222, w!("开机自动启动 MacDock"), true)?;
            state.h_chk_launch = mk_check(ID_CHK_LAUNCH, 250, w!("安装完成后立即启动 MacDock"), true)?;

            let lbl_hint = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("安全兜底：随时按 Ctrl+Alt+Shift+Q 或运行「恢复原生任务栏」即可无损恢复系统任务栏。"),
                WS_CHILD | WS_VISIBLE,
                s_px(24, dpi),
                s_px(282, dpi),
                s_px(472, dpi),
                s_px(20, dpi),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(lbl_hint, font_hint);

            let install_lbl = if existing.is_some() {
                w!("升级覆盖安装")
            } else {
                w!("立即安装")
            };
            state.h_btn_install = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                install_lbl,
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                s_px(282, dpi),
                s_px(308, dpi),
                s_px(120, dpi),
                s_px(32, dpi),
                Some(hwnd),
                Some(HMENU(ID_BTN_INSTALL as *mut _)),
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(state.h_btn_install, font_ui);

            state.h_btn_uninstall = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("卸载已安装版本"),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
                s_px(24, dpi),
                s_px(308, dpi),
                s_px(122, dpi),
                s_px(32, dpi),
                Some(hwnd),
                Some(HMENU(ID_BTN_UNINSTALL as *mut _)),
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(state.h_btn_uninstall, font_ui);
            let _ = EnableWindow(state.h_btn_uninstall, existing.is_some());

            let h_btn_cancel = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("取消"),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
                s_px(412, dpi),
                s_px(308, dpi),
                s_px(84, dpi),
                s_px(32, dpi),
                Some(hwnd),
                Some(HMENU(ID_BTN_CANCEL as *mut _)),
                Some(hinst.into()),
                None,
            )
            .map_err(|_| ())?;
            set_ctrl_font(h_btn_cancel, font_ui);
            Ok(())
        };

        if init_controls().is_err() {
            let _ = DestroyWindow(hwnd);
            drop(state);
            return 1;
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, true);

        let mut msg = MSG::default();
        loop {
            let ret = GetMessageW(&mut msg, None, 0, 0).0;
            if ret <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    0
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].trim())
        .filter(|v| !v.is_empty() && !v.starts_with("--"))
        .map(ToOwned::to_owned)
}

fn main() {
    let _com = ComStaGuard::init();
    let args: Vec<String> = std::env::args().collect();
    let silent = args.iter().any(|a| a == "--silent");
    let explicit_dir = arg_value(&args, "--dir").map(PathBuf::from);
    let no_reg = args.iter().any(|a| a == "--no-reg");

    let code = if args.iter().any(|a| a == "--uninstall") {
        let proceed = if silent {
            true
        } else {
            msg_box(
                HWND::default(),
                "确定要卸载 MacDock 并恢复 Windows 11 原生任务栏吗？",
                "卸载 MacDock",
                MB_YESNO | MB_ICONQUESTION,
            ) == 6
        };
        if proceed {
            match perform_uninstall(explicit_dir, !no_reg) {
                Ok(()) => {
                    if !silent {
                        msg_box(
                            HWND::default(),
                            "MacDock 已成功卸载，Windows 11 原生任务栏已恢复。",
                            "卸载完成",
                            MB_OK | MB_ICONINFORMATION,
                        );
                    }
                    0
                }
                Err(e) => {
                    if !silent {
                        msg_box(HWND::default(), &format!("卸载失败：\n{e}"), "卸载错误", MB_OK | MB_ICONERROR);
                    }
                    1
                }
            }
        } else {
            0
        }
    } else if args.iter().any(|a| a == "--install") {
        let opts = InstallOpts {
            dir: explicit_dir.unwrap_or_else(default_install_dir),
            desktop_shortcut: !args.iter().any(|a| a == "--no-desktop"),
            startmenu_shortcuts: !args.iter().any(|a| a == "--no-startmenu"),
            autostart: !args.iter().any(|a| a == "--no-autostart"),
            launch_after: !args.iter().any(|a| a == "--no-launch"),
            register_windows: !no_reg,
        };
        match perform_install(&opts) {
            Ok(()) => {
                if !silent {
                    msg_box(
                        HWND::default(),
                        &format!("MacDock v{APP_VERSION} 已安装到：\n{}", opts.dir.display()),
                        "安装完成",
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                0
            }
            Err(e) => {
                if !silent {
                    msg_box(HWND::default(), &format!("安装失败：\n{e}"), "安装错误", MB_OK | MB_ICONERROR);
                }
                1
            }
        }
    } else {
        run_gui()
    };

    drop(_com);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_value_rejects_missing_or_adjacent_flags() {
        let a = vec!["setup.exe".into(), "--dir".into(), "--silent".into()];
        assert_eq!(arg_value(&a, "--dir"), None);

        let b = vec!["setup.exe".into(), "--dir".into(), "   ".into()];
        assert_eq!(arg_value(&b, "--dir"), None);

        let c = vec!["setup.exe".into(), "--dir".into(), r"C:\Tools\MacDock".into(), "--silent".into()];
        assert_eq!(arg_value(&c, "--dir").as_deref(), Some(r"C:\Tools\MacDock"));
    }

    #[test]
    fn contains_cmd_metachars_blocks_shell_injection() {
        assert!(contains_cmd_metachars(r#"C:\Apps\Mac&calc.exe"#));
        assert!(contains_cmd_metachars(r#"C:\Apps\Mac"Dock"#));
        assert!(contains_cmd_metachars(r#"C:\Apps\%TEMP%\MacDock"#));
        assert!(contains_cmd_metachars("C:\\Apps\\Mac|Dock"));
        assert!(!contains_cmd_metachars(r"C:\Users\Alice\AppData\Local\Programs\MacDock"));
    }

    #[test]
    fn is_safe_uninstall_dir_rejects_roots_unc_and_unmarked_dirs() {
        assert!(!is_safe_uninstall_dir(Path::new(r"C:\")));
        assert!(!is_safe_uninstall_dir(Path::new(r"\\attacker\share\MacDock")));
        assert!(!is_safe_uninstall_dir(&std::env::temp_dir()));

        // A freshly created deep temp subfolder WITHOUT markers is rejected,
        // and WITH MacDock.exe marker is accepted.
        let probe = std::env::temp_dir().join(format!("macdock_uninst_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&probe);
        fs::create_dir_all(&probe).unwrap();
        assert!(!is_safe_uninstall_dir(&probe));
        fs::write(probe.join("MacDock.exe"), b"marker").unwrap();
        assert!(is_safe_uninstall_dir(&probe));
        let _ = fs::remove_dir_all(&probe);
    }
}
