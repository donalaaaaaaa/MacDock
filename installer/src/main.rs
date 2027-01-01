#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, COLORREF, HANDLE, HLOCAL, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GetStockObject, InvalidateRect,
    SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    FF_SWISS, HBRUSH, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT, WHITE_BRUSH,
};
use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows::Win32::Security::{
    GetTokenInformation, IsWellKnownSid, TokenElevation, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, WaitForMultipleObjects, CREATE_NO_WINDOW,
    PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs, FileOpenDialog, IFileOpenDialog, IShellLinkW,
    SHGetKnownFolderPath, ShellExecuteW, ShellLink, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, KNOWN_FOLDER_FLAG,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, DrawIconEx, FindWindowExW,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindow, LoadCursorW, LoadImageW, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassW, SendMessageW, SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, BM_GETCHECK,
    BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, DI_NORMAL, ES_AUTOHSCROLL, GWLP_USERDATA,
    HICON, HMENU, IDC_ARROW, IMAGE_ICON, LR_DEFAULTCOLOR, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION,
    MB_OK, MB_YESNO, MSG, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_PAINT, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_EX_CLIENTEDGE, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const MOVEFILE_DELAY_UNTIL_REBOOT: u32 = 0x0000_0004;

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(lp_existing_file_name: *const u16, lp_new_file_name: *const u16, dw_flags: u32) -> i32;
}

const APP_NAME: &str = "MacDock";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(any(not(test), macdock_supplied_payloads))]
const PAYLOAD_BINARIES: [&[u8]; 4] = [
    include_bytes!(env!("MACDOCK_EMBED_EXE")),
    include_bytes!(env!("MACDOCK_EMBED_TASKMGR_EXE")),
    include_bytes!(env!("MACDOCK_EMBED_EXPLORER_EXE")),
    include_bytes!(env!("MACDOCK_EMBED_IFEO_SHIM_EXE")),
];

// Distinct, non-PE fixtures for clean-checkout unit tests only.
#[cfg(all(test, not(macdock_supplied_payloads)))]
const PAYLOAD_BINARIES: [&[u8]; 4] = [
    &[b'D'; 1025],
    &[b'T'; 2050],
    &[b'E'; 3075],
    &[b'S'; 4100],
];

const fn is_pe_image(bytes: &[u8]) -> bool {
    if bytes.len() < 64 || !matches!(bytes, [b'M', b'Z', ..]) {
        return false;
    }
    let offset = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
    offset >= 64 && offset <= bytes.len() && matches!(bytes.split_at(offset).1, [b'P', b'E', 0, 0, ..])
}

// Enforce the payload check even for a manual installer build or -SkipTests.
#[cfg(not(test))]
const _: () = {
    let mut i = 0;
    while i < PAYLOAD_BINARIES.len() {
        assert!(is_pe_image(PAYLOAD_BINARIES[i]), "Invalid MacDock PE payload");
        i += 1;
    }
};

const PAYLOAD_NILESOFT_SHELL: &[u8] = include_bytes!("../../nilesoft/shell.nss");
const PAYLOAD_NILESOFT_THEME: &[u8] = include_bytes!("../../nilesoft/theme.nss");
const PAYLOAD_NILESOFT_MODIFY: &[u8] = include_bytes!("../../nilesoft/modify.nss");
const PAYLOAD_NILESOFT_ARCHIVE: &[u8] = include_bytes!("../../nilesoft/archive.nss");
const PAYLOAD_GUIDE_MD: &str = include_str!("../../docs/使用说明.md");
const RESTORE_CMD: &str = include_str!("../../scripts/restore-taskbar.cmd");

fn installed_payload_filenames() -> [&'static str; 4] {
    [
        "MacDock.exe",
        "MacTaskMgr.exe",
        "MacExplorer.exe",
        "macdock-ifeo-shim.exe",
    ]
}

fn installed_payload_binaries() -> [(&'static str, &'static [u8]); 4] {
    let names = installed_payload_filenames();
    std::array::from_fn(|i| (names[i], PAYLOAD_BINARIES[i]))
}

fn estimated_install_size_kb(uninst_bytes: usize) -> u32 {
    let bins_bytes: usize = installed_payload_binaries()
        .iter()
        .map(|(_, data)| data.len())
        .sum();
    let extra_bytes = PAYLOAD_NILESOFT_SHELL.len()
        + PAYLOAD_NILESOFT_THEME.len()
        + PAYLOAD_NILESOFT_MODIFY.len()
        + PAYLOAD_NILESOFT_ARCHIVE.len()
        + PAYLOAD_GUIDE_MD.len()
        + RESTORE_CMD.len()
        + macdock_ipc::ifeo::generate_offline_recovery_reg().len();
    bins_bytes
        .saturating_add(uninst_bytes)
        .saturating_add(extra_bytes)
        .div_ceil(1024)
        .min(u32::MAX as usize) as u32
}

const RUN_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("MacDock");
const UNINSTALL_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\MacDock");

const UNINSTALL_ALLOWLIST_FILES: &[&str] = &[
    "MacDock.exe",
    "MacTaskMgr.exe",
    "MacExplorer.exe",
    "macdock-ifeo-shim.exe",
    "Uninstall.exe",
    "portable.flag",
    "使用说明.md",
    "LICENSE",
    "恢复原生任务栏.cmd",
    "恢复原生任务管理器_IFEO.reg",
];

const UNINSTALL_ALLOWLIST_DIRS: &[&str] = &["nilesoft", "data"];

const STARTMENU_ALLOWLIST_FILES: &[&str] = &[
    "MacDock.lnk",
    "恢复原生任务栏.lnk",
    "卸载 MacDock.lnk",
];

fn normalize_win_path_for_check(raw: &str) -> Option<(char, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    // Reject UNC paths (`\\server\share`, `//server/share`) and Win32 device/extended paths (`\\?\`, `\\.\`).
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return None;
    }
    let drive = (bytes[0] as char).to_ascii_lowercase();
    let rest = &trimmed[3..];
    let mut segments = Vec::new();
    for seg in rest.split(['\\', '/']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return None;
        }
        segments.push(seg.to_ascii_lowercase());
    }
    Some((drive, segments))
}

fn format_normalized_win_path(drive: char, segments: &[String]) -> String {
    if segments.is_empty() {
        format!("{drive}:\\")
    } else {
        format!("{drive}:\\{}", segments.join("\\"))
    }
}

fn validate_install_dir_with_env(
    path: &Path,
    system_roots: &[String],
    exact_forbidden: &[String],
) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Err("安装目录不能为空。".to_string());
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err("不允许将 MacDock 安装到 UNC 网络路径或设备路径。".to_string());
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("安装目录不能包含上级目录跳转（..）。".to_string());
    }

    let Some((drive, segments)) = normalize_win_path_for_check(&raw) else {
        return Err("安装目录必须是有效的本地绝对路径（且不能包含相对路径或 .. 跳转）。".to_string());
    };

    if segments.is_empty() {
        return Err("不允许将 MacDock 安装到磁盘根目录。".to_string());
    }

    let normalized = format_normalized_win_path(drive, &segments);

    // Reject Windows / System32 / SysWOW64 directories and any subdirectory beneath them.
    if segments[0] == "windows" {
        return Err("不允许将 MacDock 安装到 Windows 系统目录内。".to_string());
    }
    for sys_root in system_roots {
        if let Some((sd, ssegs)) = normalize_win_path_for_check(sys_root) {
            if !ssegs.is_empty() {
                let sys_norm = format_normalized_win_path(sd, &ssegs);
                if normalized == sys_norm
                    || normalized.starts_with(&format!("{sys_norm}\\"))
                {
                    return Err("不允许将 MacDock 安装到 Windows 系统目录内。".to_string());
                }
            }
        }
    }

    // Reject well-known top-level roots directly (subdirectories like `C:\Program Files\MacDock` are allowed).
    if segments.len() == 1
        && matches!(
            segments[0].as_str(),
            "program files" | "program files (x86)" | "programdata" | "users"
        )
    {
        return Err("不允许直接安装到受保护的系统根目录，请指定专用子目录（例如 MacDock）。".to_string());
    }

    for forbidden in exact_forbidden {
        if let Some((fd, fsegs)) = normalize_win_path_for_check(forbidden) {
            if !fsegs.is_empty() {
                let f_norm = format_normalized_win_path(fd, &fsegs);
                if normalized == f_norm {
                    return Err(
                        "不允许直接安装到用户配置根目录或 Program Files 根目录，请指定专用子目录。".to_string(),
                    );
                }
            }
        }
    }

    Ok(())
}

fn validate_install_dir(path: &Path) -> Result<(), String> {
    let mut system_roots = Vec::new();
    for key in ["SystemRoot", "WINDIR"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                system_roots.push(v);
            }
        }
    }
    let mut exact_forbidden = Vec::new();
    for key in [
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                if key.eq_ignore_ascii_case("LOCALAPPDATA") {
                    exact_forbidden.push(format!(r"{}\Programs", v.trim_end_matches(['\\', '/'])));
                }
                exact_forbidden.push(v);
            }
        }
    }
    validate_install_dir_with_env(path, &system_roots, &exact_forbidden)
}

fn has_cmd_metacharacters(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c, '&' | '|' | '^' | '%' | '!' | '"' | '\r' | '\n' | '\0'))
}

fn system_cmd_exe() -> PathBuf {
    let sys_root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    sys_root.join("System32").join("cmd.exe")
}

fn build_self_delete_cmd_arg(uninst: &Path, install_dir: &Path) -> Result<String, String> {
    let uninst_str = uninst
        .to_str()
        .ok_or_else(|| "卸载程序路径包含无效字符。".to_string())?;
    let dir_str = install_dir
        .to_str()
        .ok_or_else(|| "安装目录路径包含无效字符。".to_string())?;
    if has_cmd_metacharacters(uninst_str) || has_cmd_metacharacters(dir_str) {
        return Err("路径包含不安全的命令元字符，已跳过自动自删除。".to_string());
    }
    // Use `rmdir` WITHOUT `/S` so non-empty directories containing unrelated user files are preserved.
    Ok(format!(
        "/C ping 127.0.0.1 -n 3 >NUL & del /F /Q \"{uninst_str}\" >NUL 2>&1 & rmdir \"{dir_str}\" >NUL 2>&1"
    ))
}

#[inline]
fn is_reparse_point_attrs(attrs: u32) -> bool {
    (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn is_reparse_point(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || is_reparse_point_attrs(meta.file_attributes()),
        Err(_) => false,
    }
}

fn ensure_not_reparse_point(path: &Path) -> Result<(), String> {
    if is_reparse_point(path) {
        return Err(format!(
            "检测到符号链接或 NTFS 联接点，已拒绝操作: {}",
            path.display()
        ));
    }
    Ok(())
}

/// Walks `path` and its existing ancestors (excluding drive roots) to ensure no NTFS junction
/// or symlink exists along the target directory chain.
fn ensure_path_chain_no_reparse(path: &Path) -> Result<(), String> {
    for anc in path.ancestors() {
        if anc.parent().is_none() {
            break;
        }
        ensure_not_reparse_point(anc)?;
    }
    Ok(())
}

fn is_regular_non_reparse_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.is_file()
                && !meta.file_type().is_symlink()
                && !is_reparse_point_attrs(meta.file_attributes())
        }
        Err(_) => false,
    }
}

fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn verify_owner_trusted(path: &Path) -> Result<(), String> {
    let wpath = to_wide(&path.to_string_lossy());
    unsafe {
        let mut owner_sid = PSID::default();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let status = GetNamedSecurityInfoW(
            PCWSTR(wpath.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner_sid),
            None,
            None,
            None,
            &mut sd,
        );
        if status.is_err() {
            if !sd.0.is_null() {
                let _ = LocalFree(HLOCAL(sd.0));
            }
            return Err(format!("无法验证路径所有者安全描述符: {}", path.display()));
        }
        let trusted = !owner_sid.0.is_null()
            && (IsWellKnownSid(owner_sid, WinBuiltinAdministratorsSid).as_bool()
                || IsWellKnownSid(owner_sid, WinLocalSystemSid).as_bool());
        if !sd.0.is_null() {
            let _ = LocalFree(HLOCAL(sd.0));
        }
        if trusted {
            Ok(())
        } else {
            Err(format!(
                "提权模式下拒绝信任非管理员/SYSTEM 所有的路径: {}",
                path.display()
            ))
        }
    }
}

fn program_files_roots() -> Vec<String> {
    let mut roots = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                roots.push(v);
            }
        }
    }
    if roots.is_empty() {
        roots.push(r"C:\Program Files".to_string());
        roots.push(r"C:\Program Files (x86)".to_string());
    }
    roots
}

/// Returns `true` only when `path` is a strict subdirectory beneath an ACL-protected Program Files root.
fn is_elevated_safe_install_location(path: &Path, pf_roots: &[String]) -> bool {
    let Some((drive, segs)) = normalize_win_path_for_check(&path.to_string_lossy()) else {
        return false;
    };
    if segs.len() < 2 {
        return false;
    }
    let norm = format_normalized_win_path(drive, &segs);
    for root in pf_roots {
        if let Some((rd, rsegs)) = normalize_win_path_for_check(root) {
            if !rsegs.is_empty() {
                let root_norm = format_normalized_win_path(rd, &rsegs);
                if norm.starts_with(&format!("{root_norm}\\")) {
                    return true;
                }
            }
        }
    }
    false
}

/// Resolves `MacDock.exe` strictly from the uninstaller's own directory (`self_exe.parent()`),
/// never from untrusted HKCU registry entries, rejecting invalid dirs, reparse points, and non-regular files.
fn resolve_trusted_restore_exe_with<FV, FR, FF>(
    self_exe: &Path,
    validate_dir: FV,
    is_reparse: FR,
    is_regular_file: FF,
) -> Option<PathBuf>
where
    FV: Fn(&Path) -> Result<(), String>,
    FR: Fn(&Path) -> bool,
    FF: Fn(&Path) -> bool,
{
    let self_dir = self_exe.parent()?;
    validate_dir(self_dir).ok()?;
    if is_reparse(self_dir) {
        return None;
    }
    let candidate = self_dir.join("MacDock.exe");
    if is_reparse(&candidate) || !is_regular_file(&candidate) {
        return None;
    }
    Some(candidate)
}

fn resolve_trusted_restore_exe(self_exe: &Path) -> Option<PathBuf> {
    let self_dir = self_exe.parent()?;
    if ensure_path_chain_no_reparse(self_dir).is_err() {
        return None;
    }
    let candidate = resolve_trusted_restore_exe_with(
        self_exe,
        validate_install_dir,
        is_reparse_point,
        is_regular_non_reparse_file,
    )?;
    if is_process_elevated()
        && (verify_owner_trusted(self_dir).is_err() || verify_owner_trusted(&candidate).is_err())
    {
        return None;
    }
    Some(candidate)
}

fn check_ifeo_disable_result(
    res: Result<macdock_ipc::ifeo::IfeoDisableReport, macdock_ipc::ifeo::IfeoError>,
    still_active: bool,
) -> Option<String> {
    match res {
        Ok(report) => {
            if report.needs_elevation {
                Some(
                    "清理任务管理器 IFEO 接管需要管理员权限，请以管理员身份重新运行卸载程序，或双击「恢复原生任务管理器_IFEO.reg」恢复。"
                        .to_string(),
                )
            } else if report.manifest_remaining > 0 {
                Some(format!(
                    "任务管理器 IFEO 恢复清单仍有 {} 项未能还原。",
                    report.manifest_remaining
                ))
            } else if still_active {
                Some("复查发现任务管理器 IFEO 接管仍在生效。".to_string())
            } else {
                None
            }
        }
        Err(e) => Some(format!("清理任务管理器 IFEO 接管失败: {e}")),
    }
}

fn check_explorer_l2_disable_result(
    res: Result<macdock_ipc::explorer_l2::ExplorerL2DisableReport, macdock_ipc::explorer_l2::ExplorerL2Error>,
    still_active: bool,
) -> Option<String> {
    match res {
        Ok(report) => {
            if report.manifest_remaining > 0 {
                Some(format!(
                    "文件资源管理器接管恢复清单仍有 {} 项未能还原。",
                    report.manifest_remaining
                ))
            } else if still_active {
                Some("复查发现文件资源管理器接管仍在生效。".to_string())
            } else {
                None
            }
        }
        Err(e) => Some(format!("恢复文件资源管理器接管失败: {e}")),
    }
}

fn remove_file_retry(path: &Path) -> Result<(), String> {
    let mut last_err = None;
    for _ in 0..8 {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
    Err(format!(
        "无法删除文件 {}: {}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Safely removes an allowlisted subdirectory without EVER traversing NTFS junctions or symlinks.
fn remove_dir_no_reparse(dir: &Path, failures: &mut Vec<String>) {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(e) => {
            failures.push(format!("无法读取目录元数据 {}: {e}", dir.display()));
            return;
        }
    };
    if meta.file_type().is_symlink() || is_reparse_point_attrs(meta.file_attributes()) {
        if let Err(e) = fs::remove_dir(dir).or_else(|_| fs::remove_file(dir)) {
            if e.kind() != ErrorKind::NotFound {
                failures.push(format!("无法移除符号链接/联接点 {}: {e}", dir.display()));
            }
        }
        return;
    }
    if !meta.is_dir() {
        if let Err(e) = remove_file_retry(dir) {
            failures.push(e);
        }
        return;
    }

    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let p = entry.path();
                match fs::symlink_metadata(&p) {
                    Ok(em) => {
                        if em.file_type().is_symlink() || is_reparse_point_attrs(em.file_attributes()) {
                            if let Err(e) = fs::remove_dir(&p).or_else(|_| fs::remove_file(&p)) {
                                if e.kind() != ErrorKind::NotFound {
                                    failures.push(format!("无法移除符号链接/联接点 {}: {e}", p.display()));
                                }
                            }
                        } else if em.is_dir() {
                            remove_dir_no_reparse(&p, failures);
                        } else if let Err(e) = remove_file_retry(&p) {
                            failures.push(e);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => failures.push(format!("无法读取文件元数据 {}: {e}", p.display())),
                }
            }
        }
        Err(e) => {
            failures.push(format!("无法遍历目录 {}: {e}", dir.display()));
            return;
        }
    }

    if let Err(e) = fs::remove_dir(dir) {
        if e.kind() != ErrorKind::NotFound {
            failures.push(format!("无法删除目录 {}: {e}", dir.display()));
        }
    }
}

fn is_allowlisted_hot_replace_backup(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    UNINSTALL_ALLOWLIST_FILES.iter().any(|&base| {
        let prefix = format!("{}.old.", base.to_ascii_lowercase());
        lower.starts_with(&prefix)
    })
}

fn schedule_delete_on_reboot(path: &Path) {
    let wpath = to_wide(&path.to_string_lossy());
    unsafe {
        let _ = MoveFileExW(wpath.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
    }
}

fn remove_allowlisted_contents(install_dir: &Path, skip_uninstall_exe: bool) -> Result<bool, String> {
    ensure_not_reparse_point(install_dir)?;
    let mut failures = Vec::new();

    for &name in UNINSTALL_ALLOWLIST_FILES {
        if skip_uninstall_exe && name.eq_ignore_ascii_case("Uninstall.exe") {
            continue;
        }
        let target = install_dir.join(name);
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                let is_reparse =
                    meta.file_type().is_symlink() || is_reparse_point_attrs(meta.file_attributes());
                if meta.is_dir() && is_reparse {
                    if let Err(e) = fs::remove_dir(&target).or_else(|_| fs::remove_file(&target)) {
                        if e.kind() != ErrorKind::NotFound {
                            failures.push(format!("无法移除符号链接/联接点 {}: {e}", target.display()));
                        }
                    }
                } else if !meta.is_dir() || is_reparse {
                    if let Err(e) = remove_file_retry(&target) {
                        failures.push(e);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => failures.push(format!("无法读取文件元数据 {}: {e}", target.display())),
        }
    }

    // Also remove any leftover `<allowlisted_file>.old.<pid>.<seq>` hot-replace backups
    // without touching unrelated user files.
    if let Ok(entries) = fs::read_dir(install_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let fname_str = fname.to_string_lossy();
            if is_allowlisted_hot_replace_backup(&fname_str) {
                let p = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if !meta.is_dir() && remove_file_retry(&p).is_err() {
                        schedule_delete_on_reboot(&p);
                    }
                }
            }
        }
    }

    for &dir_name in UNINSTALL_ALLOWLIST_DIRS {
        let sub = install_dir.join(dir_name);
        remove_dir_no_reparse(&sub, &mut failures);
    }

    if !failures.is_empty() {
        return Err(failures.join("\n"));
    }

    if !skip_uninstall_exe {
        let is_empty = fs::read_dir(install_dir)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if is_empty {
            if let Err(e) = fs::remove_dir(install_dir) {
                if e.kind() != ErrorKind::NotFound {
                    return Err(format!("无法删除安装目录 {}: {e}", install_dir.display()));
                }
            }
            return Ok(true);
        }
    }
    Ok(false)
}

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

fn default_install_dir() -> PathBuf {
    if let Some(existing) = read_existing_install_dir() {
        return existing;
    }
    known_folder(&FOLDERID_LocalAppData)
        .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
        .join("Programs")
        .join(APP_NAME)
}

fn read_reg_sz(subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_READ, &mut hkey).ok().ok()?;
        let mut len = 0u32;
        let res = RegQueryValueExW(hkey, value_name, None, None, None, Some(&mut len));
        if res.is_err() || len < 2 {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (len as usize + 1) / 2];
        let ok = RegQueryValueExW(
            hkey,
            value_name,
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..n]).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

fn write_reg_sz(hkey: HKEY, name: PCWSTR, val: &str) -> Result<(), String> {
    let wv = to_wide(val);
    unsafe {
        let bytes = std::slice::from_raw_parts(wv.as_ptr() as *const u8, wv.len() * 2);
        RegSetValueExW(hkey, name, 0, REG_SZ, Some(bytes))
            .ok()
            .map_err(|e| format!("写注册表项失败: {e}"))
    }
}

fn write_reg_dword(hkey: HKEY, name: PCWSTR, val: u32) -> Result<(), String> {
    let bytes = val.to_le_bytes();
    unsafe {
        RegSetValueExW(hkey, name, 0, REG_DWORD, Some(&bytes))
            .ok()
            .map_err(|e| format!("写注册表 DWORD 失败: {e}"))
    }
}

fn read_existing_install_dir() -> Option<PathBuf> {
    let p = read_reg_sz(UNINSTALL_SUBKEY, w!("InstallLocation"))?;
    let pb = PathBuf::from(p);
    if validate_install_dir(&pb).is_err() || ensure_path_chain_no_reparse(&pb).is_err() {
        return None;
    }
    if !is_regular_non_reparse_file(&pb.join("MacDock.exe")) {
        return None;
    }
    // When running elevated, never blindly reuse an unprivileged HKCU InstallLocation
    // unless it resides under an ACL-protected Program Files root and is owned by Admin/SYSTEM.
    if is_process_elevated()
        && (!is_elevated_safe_install_location(&pb, &program_files_roots())
            || verify_owner_trusted(&pb).is_err())
    {
        return None;
    }
    Some(pb)
}

fn stop_running_apps() {
    // 1. Send IPC Shutdown to companion Named Pipes first so standby/hidden MacExplorer & MacTaskMgr
    //    processes exit cleanly even if their window is hidden or not yet created.
    for app_id in ["MacExplorer", "MacTaskMgr"] {
        let pipe = macdock_ipc::pipe::pipe_path(app_id);
        let _ = macdock_ipc::pipe::try_send(&pipe, &macdock_ipc::pipe::IpcCommand::Shutdown, 200);
    }

    // 2. Discover all suite windows, open their process handles (SYNCHRONIZE), and post WM_CLOSE.
    const WINDOW_CLASSES: [PCWSTR; 3] = [
        w!("WinBarACtrl"),
        w!("MacTaskMgrGlassWnd"),
        w!("MacExplorerGlassWnd"),
    ];
    unsafe {
        let mut hwnds = Vec::new();
        let mut seen_pids = Vec::new();
        let mut proc_handles: Vec<HANDLE> = Vec::new();
        for cls in WINDOW_CLASSES {
            let mut prev = HWND::default();
            while let Ok(hwnd) = FindWindowExW(HWND::default(), prev, cls, PCWSTR::null()) {
                if hwnd.0.is_null() {
                    break;
                }
                let mut pid = 0u32;
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid != 0 && !seen_pids.contains(&pid) {
                    seen_pids.push(pid);
                    if let Ok(hproc) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                        if !hproc.0.is_null() {
                            proc_handles.push(hproc);
                        }
                    }
                }
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                hwnds.push(hwnd);
                prev = hwnd;
            }
        }

        // 3. Wait for actual process exit (not just window destruction) so binary image locks release.
        if !proc_handles.is_empty() {
            let wait_count = proc_handles.len().min(64);
            let _ = WaitForMultipleObjects(&proc_handles[..wait_count], true, 3000);
            for h in proc_handles {
                let _ = CloseHandle(h);
            }
        } else if !hwnds.is_empty() {
            let deadline = Instant::now() + Duration::from_millis(3000);
            while Instant::now() < deadline {
                if hwnds.iter().all(|&h| !IsWindow(h).as_bool()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(Duration::from_millis(120));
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
        ensure_not_reparse_point(parent)?;
        fs::create_dir_all(parent).map_err(|e| format!("创建快捷方式目录失败: {e}"))?;
        ensure_not_reparse_point(parent)?;
    }
    ensure_not_reparse_point(lnk_path)?;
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
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    ensure_not_reparse_point(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("无效的目标文件路径: {}", path.display()))?;
    ensure_not_reparse_point(parent)?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("payload");
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".{base_name}.{pid}.{seq}.tmp"));
    ensure_not_reparse_point(&tmp_path)?;

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("写入临时文件失败 {}: {e}", tmp_path.display()));
    }

    ensure_not_reparse_point(path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })?;

    // Fast path: atomic rename into place (with brief retries for transient locks).
    let mut last_err = None;
    for attempt in 0..8 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 7 {
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        }
    }

    // Locked-binary hot-replace fallback: Windows permits renaming a running .exe on the same
    // volume, then moving the new binary into place and scheduling the old one for deletion.
    if path.exists() && !is_reparse_point(path) {
        let old_path = parent.join(format!("{base_name}.old.{pid}.{seq}"));
        if !is_reparse_point(&old_path) && fs::rename(path, &old_path).is_ok() {
            match fs::rename(&tmp_path, path) {
                Ok(()) => {
                    if fs::remove_file(&old_path).is_err() {
                        schedule_delete_on_reboot(&old_path);
                    }
                    return Ok(());
                }
                Err(e) => {
                    let _ = fs::rename(&old_path, path);
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!("热替换文件失败 {}: {e}", path.display()));
                }
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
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
    validate_install_dir(&opts.dir)?;
    ensure_path_chain_no_reparse(&opts.dir)?;
    stop_running_apps();

    fs::create_dir_all(&opts.dir).map_err(|e| format!("创建安装目录失败: {e}"))?;
    ensure_path_chain_no_reparse(&opts.dir)?;
    let nilesoft_dir = opts.dir.join("nilesoft");
    ensure_not_reparse_point(&nilesoft_dir)?;
    fs::create_dir_all(&nilesoft_dir).map_err(|e| format!("创建 nilesoft 目录失败: {e}"))?;
    ensure_not_reparse_point(&nilesoft_dir)?;

    let exe_dst = opts.dir.join("MacDock.exe");
    for (filename, data) in installed_payload_binaries() {
        write_file_retry(&opts.dir.join(filename), data)?;
    }
    write_file_retry(&nilesoft_dir.join("shell.nss"), PAYLOAD_NILESOFT_SHELL)?;
    write_file_retry(&nilesoft_dir.join("theme.nss"), PAYLOAD_NILESOFT_THEME)?;
    write_file_retry(&nilesoft_dir.join("modify.nss"), PAYLOAD_NILESOFT_MODIFY)?;
    write_file_retry(&nilesoft_dir.join("archive.nss"), PAYLOAD_NILESOFT_ARCHIVE)?;
    write_file_retry(&opts.dir.join("使用说明.md"), PAYLOAD_GUIDE_MD.as_bytes())?;
    write_file_retry(&opts.dir.join("恢复原生任务栏.cmd"), RESTORE_CMD.as_bytes())?;
    write_file_retry(
        &opts.dir.join(macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME),
        macdock_ipc::ifeo::generate_offline_recovery_reg().as_bytes(),
    )?;

    // Copy self as Uninstall.exe inside the install directory
    let uninst_dst = opts.dir.join("Uninstall.exe");
    let mut uninst_bytes = 0usize;
    if let Ok(cur_exe) = std::env::current_exe() {
        let same_file = fs::canonicalize(&cur_exe).ok() == fs::canonicalize(&uninst_dst).ok();
        if !same_file {
            let self_bytes = fs::read(&cur_exe)
                .map_err(|e| format!("读取安装程序自身失败 {}: {e}", cur_exe.display()))?;
            write_file_retry(&uninst_dst, &self_bytes)?;
            uninst_bytes = self_bytes.len();
        } else if let Ok(meta) = fs::metadata(&uninst_dst) {
            uninst_bytes = meta.len() as usize;
        }
    }
    if uninst_bytes == 0 {
        uninst_bytes = fs::metadata(&uninst_dst)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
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
                0,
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
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .map_err(|e| format!("注册卸载信息失败: {e}"))?;

            let total_kb = estimated_install_size_kb(uninst_bytes);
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
        ensure_path_chain_no_reparse(&opts.dir)?;
        ensure_not_reparse_point(&exe_dst)?;
        if is_process_elevated() {
            verify_owner_trusted(&opts.dir)?;
            verify_owner_trusted(&exe_dst)?;
        }
        unsafe {
            let op = to_wide("open");
            let file = to_wide(&exe_dst.to_string_lossy());
            let dir = to_wide(&opts.dir.to_string_lossy());
            let _ = ShellExecuteW(
                HWND::default(),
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

fn perform_uninstall(explicit_dir: Option<PathBuf>, touch_system: bool) -> Result<(), String> {
    let install_dir = explicit_dir
        .or_else(read_existing_install_dir)
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
        .ok_or_else(|| "未找到已安装的 MacDock 目录".to_string())?;
    validate_install_dir(&install_dir)?;
    ensure_path_chain_no_reparse(&install_dir)?;
    stop_running_apps();

    // SECURITY (P0): NEVER execute MacDock.exe from the unprivileged HKCU InstallLocation!
    // Resolve MacDock.exe strictly from the uninstaller's own executable directory after
    // verifying directory trust and non-reparse-point safety.
    let restore = std::env::current_exe()
        .ok()
        .and_then(|cur| resolve_trusted_restore_exe(&cur))
        .map(|exe| {
            Command::new(exe)
                .arg("--restore")
                .creation_flags(CREATE_NO_WINDOW.0)
                .status()
        });

    finish_uninstall(&install_dir, restore, touch_system, rollback_takeovers, unregister_windows)
}

fn rollback_takeovers(install_dir: &Path) -> [Option<String>; 2] {
    let local_data = install_dir.join("data");
    let data_dir = if install_dir.join("portable.flag").is_file() || local_data.join("config.json").is_file() {
        local_data
    } else {
        std::env::var_os("APPDATA")
            .map(|dir| PathBuf::from(dir).join("WinBarA"))
            .unwrap_or(local_data)
    };
    let manifest = macdock_ipc::restore::RestoreManifest::manifest_path(&data_dir);
    let ifeo = macdock_ipc::ifeo::disable_taskmgr_ifeo(&manifest);
    let explorer = macdock_ipc::explorer_l2::disable_explorer_l2(&manifest);
    [
        check_ifeo_disable_result(ifeo, macdock_ipc::ifeo::is_taskmgr_ifeo_enabled()),
        check_explorer_l2_disable_result(explorer, macdock_ipc::explorer_l2::is_explorer_l2_enabled()),
    ]
}

fn unregister_windows() {
    if let Some(desktop) = known_folder(&FOLDERID_Desktop) {
        let lnk = desktop.join("MacDock.lnk");
        if ensure_not_reparse_point(&lnk).is_ok() {
            let _ = fs::remove_file(lnk);
        }
    }
    if let Some(programs) = known_folder(&FOLDERID_Programs) {
        let sm_dir = programs.join(APP_NAME);
        if ensure_not_reparse_point(&sm_dir).is_ok() {
            for &lnk in STARTMENU_ALLOWLIST_FILES {
                let p = sm_dir.join(lnk);
                if ensure_not_reparse_point(&p).is_ok() {
                    let _ = fs::remove_file(p);
                }
            }
            if fs::read_dir(&sm_dir).map(|mut rd| rd.next().is_none()).unwrap_or(false) {
                let _ = fs::remove_dir(&sm_dir);
            }
        }
    }

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_SET_VALUE, &mut hkey).is_ok() {
            let _ = RegDeleteValueW(hkey, RUN_VALUE);
            let _ = RegCloseKey(hkey);
        }
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, UNINSTALL_SUBKEY);
    }
}

fn finish_uninstall(
    install_dir: &Path,
    restore: Option<std::io::Result<std::process::ExitStatus>>,
    touch_system: bool,
    rollback: impl FnOnce(&Path) -> [Option<String>; 2],
    unregister: impl FnOnce(),
) -> Result<(), String> {
    if let Some(result) = restore {
        let status = result.map_err(|e| format!("无法运行 MacDock.exe --restore：{e}"))?;
        if !status.success() {
            return Err(format!("MacDock.exe --restore 恢复失败 ({status})，请重试卸载。"));
        }
    }
    if touch_system {
        let failures: Vec<_> = rollback(install_dir).into_iter().flatten().collect();
        if !failures.is_empty() {
            return Err(failures.join("\n"));
        }
    }

    // Delete only explicitly allowlisted MacDock files and directories; preserve unrelated user files.
    let uninst = install_dir.join("Uninstall.exe");
    let running_from_inside = std::env::current_exe()
        .ok()
        .and_then(|cur| fs::canonicalize(cur).ok())
        .zip(fs::canonicalize(install_dir).ok())
        .is_some_and(|(cur, dir)| cur.starts_with(&dir));

    remove_allowlisted_contents(install_dir, running_from_inside)?;
    if touch_system {
        unregister();
    }

    if running_from_inside && ensure_not_reparse_point(install_dir).is_ok() {
        if let Ok(raw) = build_self_delete_cmd_arg(&uninst, install_dir) {
            let _ = Command::new(system_cmd_exe())
                .current_dir(std::env::temp_dir())
                .raw_arg(raw)
                .creation_flags(CREATE_NO_WINDOW.0)
                .spawn();
        }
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
                let _ = DeleteObject(self.font_title);
            }
            if !self.font_sub.0.is_null() {
                let _ = DeleteObject(self.font_sub);
            }
            if !self.font_ui.0.is_null() {
                let _ = DeleteObject(self.font_ui);
            }
            if !self.font_hint.0.is_null() {
                let _ = DeleteObject(self.font_hint);
            }
            if !self.icon_big.0.is_null() {
                let _ = DestroyIcon(self.icon_big);
            }
            if !self.header_brush.0.is_null() {
                let _ = DeleteObject(self.header_brush);
            }
            if !self.divider_brush.0.is_null() {
                let _ = DeleteObject(self.divider_brush);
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
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Microsoft YaHei UI"),
        )
    }
}

fn set_ctrl_font(ctrl: HWND, font: HFONT) {
    unsafe {
        let _ = SendMessageW(ctrl, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
}

fn is_checked(ctrl: HWND) -> bool {
    unsafe { SendMessageW(ctrl, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 as usize == BST_CHECKED_VAL }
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
        dlg.Show(owner).ok()?;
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
    unsafe { MessageBoxW(owner, PCWSTR(t.as_ptr()), PCWSTR(cap.as_ptr()), flags).0 }
}

unsafe extern "system" fn setup_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut UiState;
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            // Copy all needed handle/DPI fields before calling Win32 GDI APIs so no reference
            // to `UiState` stays live across re-entrant window messages.
            let paint_snap = if ptr.is_null() {
                None
            } else {
                let st = &*ptr;
                Some((
                    st.dpi,
                    st.header_brush,
                    st.divider_brush,
                    st.icon_big,
                    st.font_title,
                    st.font_sub,
                ))
            };
            if let Some((dpi, header_brush, divider_brush, icon_big, font_title, font_sub)) = paint_snap {
                let mut rc = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                let header_h = s_px(82, dpi);
                let header_rc = RECT { left: 0, top: 0, right: rc.right, bottom: header_h };
                let body_rc = RECT { left: 0, top: header_h, right: rc.right, bottom: rc.bottom };
                let div_rc = RECT { left: 0, top: header_h, right: rc.right, bottom: header_h + 1 };

                let _ = FillRect(hdc, &header_rc, header_brush);
                let _ = FillRect(hdc, &body_rc, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                let _ = FillRect(hdc, &div_rc, divider_brush);

                // Draw app icon in header
                let ic_sz = s_px(48, dpi);
                if !icon_big.0.is_null() {
                    let _ = DrawIconEx(
                        hdc,
                        s_px(22, dpi),
                        s_px(17, dpi),
                        icon_big,
                        ic_sz,
                        ic_sz,
                        0,
                        HBRUSH::default(),
                        DI_NORMAL,
                    );
                }

                // Header title & subtitle
                SetBkMode(hdc, TRANSPARENT);
                let old_f = SelectObject(hdc, font_title);
                SetTextColor(hdc, COLORREF(0x00241A12));
                let mut title_rc = RECT {
                    left: s_px(82, dpi),
                    top: s_px(18, dpi),
                    right: rc.right - s_px(20, dpi),
                    bottom: s_px(48, dpi),
                };
                let mut title_w: Vec<u16> = format!("{APP_NAME}  v{APP_VERSION}").encode_utf16().collect();
                let _ = windows::Win32::Graphics::Gdi::DrawTextW(
                    hdc,
                    &mut title_w,
                    &mut title_rc,
                    windows::Win32::Graphics::Gdi::DT_LEFT | windows::Win32::Graphics::Gdi::DT_SINGLELINE,
                );

                SelectObject(hdc, font_sub);
                SetTextColor(hdc, COLORREF(0x00746455));
                let mut sub_rc = RECT {
                    left: s_px(82, dpi),
                    top: s_px(48, dpi),
                    right: rc.right - s_px(20, dpi),
                    bottom: s_px(72, dpi),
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
            // Snapshot Copy HWND fields before invoking any re-entrant Win32 calls (MessageBoxW,
            // FileOpenDialog, DestroyWindow) so no `&` or `&mut UiState` can alias or dangle.
            let handles = if ptr.is_null() {
                None
            } else {
                let st = &*ptr;
                Some((
                    st.h_edit_dir,
                    st.h_chk_desktop,
                    st.h_chk_startmenu,
                    st.h_chk_autostart,
                    st.h_chk_launch,
                    st.h_btn_install,
                    st.h_btn_uninstall,
                ))
            };
            if let Some((
                h_edit_dir,
                h_chk_desktop,
                h_chk_startmenu,
                h_chk_autostart,
                h_chk_launch,
                h_btn_install,
                h_btn_uninstall,
            )) = handles
            {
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
                        let dir_path = PathBuf::from(&dir_txt);
                        if let Err(err) = validate_install_dir(&dir_path) {
                            msg_box(hwnd, &err, "提示", MB_OK | MB_ICONINFORMATION);
                            return LRESULT(0);
                        }
                        let _ = EnableWindow(h_btn_install, false);
                        let _ = EnableWindow(h_btn_uninstall, false);
                        let opts = InstallOpts {
                            dir: dir_path,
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
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            PostQuitMessage(0);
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
            hinst,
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
            HWND::default(),
            HMENU::default(),
            hinst,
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
            HWND::default(),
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
            hinst,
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
            hwnd,
            HMENU::default(),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(lbl_dir, font_ui);

        let init_dir_w = to_wide(&init_dir.to_string_lossy());
        let h_edit_dir = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            PCWSTR(init_dir_w.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            s_px(24, dpi),
            s_px(124, dpi),
            s_px(382, dpi),
            s_px(28, dpi),
            hwnd,
            HMENU(ID_EDIT_DIR as *mut _),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(h_edit_dir, font_ui);

        let h_btn_browse = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("浏览..."),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
            s_px(416, dpi),
            s_px(124, dpi),
            s_px(80, dpi),
            s_px(28, dpi),
            hwnd,
            HMENU(ID_BTN_BROWSE as *mut _),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(h_btn_browse, font_ui);

        let mk_check = |id: usize, y: i32, text: PCWSTR, checked: bool| -> HWND {
            let h = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                text,
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                s_px(24, dpi),
                s_px(y, dpi),
                s_px(470, dpi),
                s_px(22, dpi),
                hwnd,
                HMENU(id as *mut _),
                hinst,
                None,
            )
            .unwrap();
            set_ctrl_font(h, font_ui);
            let _ = SendMessageW(
                h,
                BM_SETCHECK,
                WPARAM(if checked { BST_CHECKED_VAL } else { BST_UNCHECKED_VAL }),
                LPARAM(0),
            );
            h
        };

        let h_chk_desktop = mk_check(ID_CHK_DESKTOP, 166, w!("创建桌面快捷方式"), true);
        let h_chk_startmenu = mk_check(
            ID_CHK_STARTMENU,
            194,
            w!("创建开始菜单程序组（含「恢复原生任务栏」与「卸载」）"),
            true,
        );
        let h_chk_autostart = mk_check(ID_CHK_AUTOSTART, 222, w!("开机自动启动 MacDock"), true);
        let h_chk_launch = mk_check(ID_CHK_LAUNCH, 250, w!("安装完成后立即启动 MacDock"), true);

        let lbl_hint = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!("安全兜底：随时按 Ctrl+Alt+Shift+Q 或运行「恢复原生任务栏」即可无损恢复系统任务栏。"),
            WS_CHILD | WS_VISIBLE,
            s_px(24, dpi),
            s_px(282, dpi),
            s_px(472, dpi),
            s_px(20, dpi),
            hwnd,
            HMENU::default(),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(lbl_hint, font_hint);

        let install_lbl = if existing.is_some() {
            w!("升级覆盖安装")
        } else {
            w!("立即安装")
        };
        let h_btn_install = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            install_lbl,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            s_px(282, dpi),
            s_px(308, dpi),
            s_px(120, dpi),
            s_px(32, dpi),
            hwnd,
            HMENU(ID_BTN_INSTALL as *mut _),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(h_btn_install, font_ui);

        let h_btn_uninstall = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("卸载已安装版本"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
            s_px(24, dpi),
            s_px(308, dpi),
            s_px(122, dpi),
            s_px(32, dpi),
            hwnd,
            HMENU(ID_BTN_UNINSTALL as *mut _),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(h_btn_uninstall, font_ui);
        let _ = EnableWindow(h_btn_uninstall, existing.is_some());

        let h_btn_cancel = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("取消"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
            s_px(412, dpi),
            s_px(308, dpi),
            s_px(84, dpi),
            s_px(32, dpi),
            hwnd,
            HMENU(ID_BTN_CANCEL as *mut _),
            hinst,
            None,
        )
        .unwrap();
        set_ctrl_font(h_btn_cancel, font_ui);

        let state = Box::new(UiState {
            _hwnd: hwnd,
            dpi,
            h_edit_dir,
            h_chk_desktop,
            h_chk_startmenu,
            h_chk_autostart,
            h_chk_launch,
            h_btn_install,
            h_btn_uninstall,
            font_title,
            font_sub,
            font_ui,
            font_hint,
            icon_big,
            header_brush: CreateSolidBrush(COLORREF(0x00FCF6F0)), // soft ice-blue tint (BGR)
            divider_brush: CreateSolidBrush(COLORREF(0x00EBE2D8)),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(hwnd, None, true);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    0
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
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

    unsafe {
        CoUninitialize();
    }
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env_validate(p: &str) -> Result<(), String> {
        let sys_roots = vec![r"C:\Windows".to_string()];
        let forbidden = vec![
            r"C:\Users\Alice".to_string(),
            r"C:\Users\Alice\AppData\Local".to_string(),
            r"C:\Users\Alice\AppData\Local\Programs".to_string(),
            r"C:\Users\Alice\AppData\Roaming".to_string(),
            r"C:\Program Files".to_string(),
            r"C:\Program Files (x86)".to_string(),
            r"C:\ProgramData".to_string(),
        ];
        validate_install_dir_with_env(Path::new(p), &sys_roots, &forbidden)
    }

    #[test]
    fn validate_install_dir_rejects_dangerous_paths() {
        for bad in [
            "",
            "   ",
            r"C:\",
            "D:/",
            r"C:\\\",
            r"C:\Windows",
            r"C:\Windows\System32",
            r"c:\windows\SysWOW64\MacDock",
            r"C:\Program Files",
            r"C:\Program Files\",
            r"C:\Program Files (x86)",
            r"C:\ProgramData",
            r"C:\Users",
            r"C:\Users\Alice",
            r"C:\Users\Alice\AppData\Local",
            r"C:\Users\Alice\AppData\Local\Programs",
            r"C:\Users\Alice\AppData\Roaming",
            "MacDock",
            r".\MacDock",
            r"C:MacDock",
            r"\MacDock",
            r"C:\Apps\..\Windows",
            r"C:\Users\Alice\..\Bob\MacDock",
            r"\\server\share\MacDock",
            "//server/share/MacDock",
            r"\\?\C:\MacDock",
        ] {
            assert!(
                test_env_validate(bad).is_err(),
                "expected validate_install_dir to reject {bad:?}"
            );
        }
    }

    #[test]
    fn validate_install_dir_accepts_safe_subdirectories() {
        for good in [
            r"C:\Program Files\MacDock",
            r"C:\Users\Alice\AppData\Local\Programs\MacDock",
            r"C:\Users\Alice\MacDock",
            r"D:\Apps\MacDock",
            r"D:\My Apps\MacDock",
        ] {
            assert!(
                test_env_validate(good).is_ok(),
                "expected validate_install_dir to accept {good:?}"
            );
        }
    }

    #[test]
    fn allowlist_uninstall_preserves_unrelated_user_files() {
        let unique = format!(
            "macdock_allowlist_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(dir.join("nilesoft")).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        fs::create_dir_all(dir.join("user_notes")).unwrap();

        for &name in UNINSTALL_ALLOWLIST_FILES {
            fs::write(dir.join(name), b"payload").unwrap();
        }
        fs::write(dir.join("nilesoft").join("shell.nss"), b"settings{}").unwrap();
        fs::write(dir.join("data").join("config.json"), b"{}").unwrap();
        fs::write(dir.join("keep_me.txt"), b"user data").unwrap();
        fs::write(dir.join("user_notes").join("todo.txt"), b"important").unwrap();

        // First pass: unrelated files exist -> allowlisted removed, unrelated preserved, dir kept.
        let removed_dir = remove_allowlisted_contents(&dir, false).unwrap();
        assert!(!removed_dir, "non-empty install dir must not be removed");
        assert!(dir.is_dir());
        for &name in UNINSTALL_ALLOWLIST_FILES {
            assert!(!dir.join(name).exists(), "{name} should have been removed");
        }
        assert!(!dir.join("nilesoft").exists());
        assert!(!dir.join("data").exists());
        assert!(dir.join("keep_me.txt").is_file());
        assert!(dir.join("user_notes").join("todo.txt").is_file());

        // Remove unrelated user files, then verify install dir is removed cleanly when empty.
        fs::remove_file(dir.join("keep_me.txt")).unwrap();
        fs::remove_dir_all(dir.join("user_notes")).unwrap();
        let removed_dir = remove_allowlisted_contents(&dir, false).unwrap();
        assert!(removed_dir, "empty install dir should be removed");
        assert!(!dir.exists());
    }

    #[test]
    fn self_delete_cmd_rejects_metacharacters_and_avoids_recursive_rmdir() {
        for bad in [
            r"C:\Apps\Mac&calc",
            r"C:\Apps\Mac|calc",
            r"C:\Apps\Mac^Dock",
            r"C:\Apps\%TEMP%\MacDock",
            r"C:\Apps\Mac!Dock",
            "C:\\Apps\\Mac\"Dock",
        ] {
            let dir = Path::new(bad);
            assert!(
                build_self_delete_cmd_arg(&dir.join("Uninstall.exe"), dir).is_err(),
                "expected metacharacter rejection for {bad:?}"
            );
        }

        let dir = Path::new(r"C:\Program Files\MacDock");
        let cmd = build_self_delete_cmd_arg(&dir.join("Uninstall.exe"), dir).unwrap();
        assert!(cmd.contains("\"C:\\Program Files\\MacDock\\Uninstall.exe\""));
        assert!(cmd.contains("rmdir \"C:\\Program Files\\MacDock\""));
        assert!(!cmd.contains("rmdir /S"), "self-delete must not use rmdir /S");
    }

    #[test]
    fn uninstaller_restore_exe_trust_rejects_invalid_and_reparse_paths() {
        let self_exe = Path::new(r"C:\Program Files\MacDock\Uninstall.exe");

        // Valid trusted sibling MacDock.exe accepted
        let trusted = resolve_trusted_restore_exe_with(
            self_exe,
            |p| test_env_validate(&p.to_string_lossy()),
            |_| false,
            |_| true,
        );
        assert_eq!(trusted, Some(PathBuf::from(r"C:\Program Files\MacDock\MacDock.exe")));

        // Directory is a reparse point / junction -> rejected
        let reparse_dir = resolve_trusted_restore_exe_with(
            self_exe,
            |p| test_env_validate(&p.to_string_lossy()),
            |p| p == Path::new(r"C:\Program Files\MacDock"),
            |_| true,
        );
        assert!(reparse_dir.is_none());

        // MacDock.exe itself is a symlink / reparse point -> rejected
        let reparse_exe = resolve_trusted_restore_exe_with(
            self_exe,
            |p| test_env_validate(&p.to_string_lossy()),
            |p| p == Path::new(r"C:\Program Files\MacDock\MacDock.exe"),
            |_| true,
        );
        assert!(reparse_exe.is_none());

        // Dangerous parent directory (e.g. C:\Windows\Uninstall.exe) -> rejected
        let bad_dir = resolve_trusted_restore_exe_with(
            Path::new(r"C:\Windows\Uninstall.exe"),
            |p| test_env_validate(&p.to_string_lossy()),
            |_| false,
            |_| true,
        );
        assert!(bad_dir.is_none());

        // Missing or non-regular MacDock.exe -> rejected
        let missing_exe = resolve_trusted_restore_exe_with(
            self_exe,
            |p| test_env_validate(&p.to_string_lossy()),
            |_| false,
            |_| false,
        );
        assert!(missing_exe.is_none());
    }

    #[test]
    fn elevated_install_location_trust_rejects_user_writable_and_root_paths() {
        let pf = vec![
            r"C:\Program Files".to_string(),
            r"C:\Program Files (x86)".to_string(),
        ];
        assert!(is_elevated_safe_install_location(
            Path::new(r"C:\Program Files\MacDock"),
            &pf
        ));
        assert!(is_elevated_safe_install_location(
            Path::new(r"c:\program files (x86)\MacDock"),
            &pf
        ));
        for untrusted in [
            r"C:\Program Files",
            r"C:\Users\Alice\AppData\Local\Programs\MacDock",
            r"C:\Users\Public\MacDock",
            r"\\attacker\share\MacDock",
            r"C:\Program Files\..\Users\Alice\MacDock",
        ] {
            assert!(
                !is_elevated_safe_install_location(Path::new(untrusted), &pf),
                "expected elevated trust guard to reject {untrusted:?}"
            );
        }
    }

    #[test]
    fn reparse_point_attribute_guard_detects_junctions_and_symlinks() {
        assert!(is_reparse_point_attrs(FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(is_reparse_point_attrs(0x0010 | FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(!is_reparse_point_attrs(0x0010)); // normal directory
        assert!(!is_reparse_point_attrs(0x0020)); // normal archive file
    }

    #[test]
    fn uninstall_error_reporting_surfaces_ifeo_elevation_and_explorer_l2_failures() {
        let elev_report = macdock_ipc::ifeo::IfeoDisableReport {
            manifest_restored: 0,
            manifest_remaining: 1,
            cleared_native64: false,
            cleared_wow6432: false,
            needs_elevation: true,
        };
        assert!(check_ifeo_disable_result(Ok(elev_report), false).is_some());

        let ok_ifeo = macdock_ipc::ifeo::IfeoDisableReport {
            manifest_restored: 2,
            manifest_remaining: 0,
            cleared_native64: true,
            cleared_wow6432: true,
            needs_elevation: false,
        };
        assert!(check_ifeo_disable_result(Ok(ok_ifeo.clone()), true).is_some());
        assert!(check_ifeo_disable_result(Ok(ok_ifeo), false).is_none());

        let partial_l2 = macdock_ipc::explorer_l2::ExplorerL2DisableReport {
            manifest_restored: 1,
            manifest_remaining: 1,
            cleared_directory: true,
            cleared_drive: false,
        };
        assert!(check_explorer_l2_disable_result(Ok(partial_l2), false).is_some());

        let ok_l2 = macdock_ipc::explorer_l2::ExplorerL2DisableReport {
            manifest_restored: 2,
            manifest_remaining: 0,
            cleared_directory: true,
            cleared_drive: true,
        };
        assert!(check_explorer_l2_disable_result(Ok(ok_l2.clone()), true).is_some());
        assert!(check_explorer_l2_disable_result(Ok(ok_l2), false).is_none());
    }

    #[test]
    fn failed_restore_preserves_registration_and_recovery_files_until_retry() {
        use std::os::windows::process::ExitStatusExt;
        use std::process::ExitStatus;

        let dir = std::env::temp_dir().join(format!("macdock_uninstall_retry_{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("data")).unwrap();
        let files = [
            "Uninstall.exe",
            "MacDock.exe",
            "MacExplorer.exe",
            "MacTaskMgr.exe",
            "macdock-ifeo-shim.exe",
            "恢复原生任务栏.cmd",
            "恢复原生任务管理器_IFEO.reg",
            "data/restore_manifest.json",
        ];
        for file in files {
            fs::write(dir.join(file), b"original").unwrap();
        }

        for failure in [Err(ErrorKind::PermissionDenied.into()), Ok(ExitStatus::from_raw(1223))] {
            let err = finish_uninstall(
                &dir,
                Some(failure),
                true,
                |_| panic!("failed --restore must stop before further changes"),
                || panic!("unregistered after failed --restore"),
            ).unwrap_err();
            assert!(err.contains("--restore"));
        }

        let err = finish_uninstall(
            &dir,
            Some(Ok(ExitStatus::from_raw(0))),
            true,
            |_| {
                let failed = macdock_ipc::explorer_l2::ExplorerL2Error::RegistryWriteFailed("DelegateExecute".into());
                [None, check_explorer_l2_disable_result(Err(failed), false)]
            },
            || panic!("unregistered after failed rollback"),
        ).unwrap_err();
        assert!(err.contains("DelegateExecute"));
        for file in files {
            assert_eq!(fs::read(dir.join(file)).unwrap(), b"original");
        }

        let mut registered = true;
        finish_uninstall(
            &dir,
            Some(Ok(ExitStatus::from_raw(0))),
            true,
            |_| [None, None],
            || registered = false,
        ).unwrap();
        assert!(!registered);
        assert!(!dir.exists());
    }

    #[test]
    fn installed_payloads_and_estimated_size_cover_all_four_binaries() {
        let names = installed_payload_filenames();
        assert_eq!(
            names,
            [
                "MacDock.exe",
                "MacTaskMgr.exe",
                "MacExplorer.exe",
                "macdock-ifeo-shim.exe",
            ]
        );
        for name in names {
            assert!(
                UNINSTALL_ALLOWLIST_FILES.contains(&name),
                "installed payload {name} must be listed in UNINSTALL_ALLOWLIST_FILES"
            );
        }

        let binaries = installed_payload_binaries();
        for (name, bytes) in binaries {
            assert_eq!(is_pe_image(bytes), cfg!(macdock_supplied_payloads), "unexpected payload {name}");
        }
        #[cfg(not(macdock_supplied_payloads))]
        assert_eq!(binaries.map(|(_, bytes)| bytes[0]), *b"DTES");

        let all_bins_bytes: usize = binaries.iter().map(|(_, data)| data.len()).sum();
        let extra_bytes = PAYLOAD_NILESOFT_SHELL.len()
            + PAYLOAD_NILESOFT_THEME.len()
            + PAYLOAD_NILESOFT_MODIFY.len()
            + PAYLOAD_NILESOFT_ARCHIVE.len()
            + PAYLOAD_GUIDE_MD.len()
            + RESTORE_CMD.len()
            + macdock_ipc::ifeo::generate_offline_recovery_reg().len();

        let base_kb = estimated_install_size_kb(0);
        assert_eq!(base_kb, (all_bins_bytes + extra_bytes).div_ceil(1024) as u32);
        assert!(base_kb > (binaries[0].1.len() / 1024) as u32);

        let sample_uninst_bytes = 512 * 1024;
        assert_eq!(
            estimated_install_size_kb(sample_uninst_bytes),
            (all_bins_bytes + extra_bytes + sample_uninst_bytes).div_ceil(1024) as u32
        );
    }

    #[test]
    fn allowlisted_hot_replace_backup_matcher_only_matches_known_files() {
        assert!(is_allowlisted_hot_replace_backup("MacDock.exe.old.1234.0"));
        assert!(is_allowlisted_hot_replace_backup("mactaskmgr.exe.old.99.2"));
        assert!(is_allowlisted_hot_replace_backup("Uninstall.exe.old.1.0"));
        assert!(!is_allowlisted_hot_replace_backup("user_notes.txt.old.1.0"));
        assert!(!is_allowlisted_hot_replace_backup("MacDock.exe"));
        assert!(!is_allowlisted_hot_replace_backup("MacDock.exe.bak"));
    }

    #[test]
    fn write_file_retry_atomically_replaces_and_leaves_no_tmp_files() {
        let dir = std::env::temp_dir().join(format!("macdock_write_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("MacDock.exe");

        write_file_retry(&target, b"version-1").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"version-1");

        write_file_retry(&target, b"version-2-longer").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"version-2-longer");

        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["MacDock.exe"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
