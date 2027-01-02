//! L2 System Takeover orchestration for MacDock:
//! - Task Manager L2 (HKLM IFEO): enforces ACL-protected `C:\Program Files\MacDock\` deployment
//!   via UAC self-elevation, atomic binary sync (`macdock-ifeo-shim.exe` + `MacTaskMgr.exe`),
//!   and dual-view rollback via `macdock_ipc::ifeo`.
//! - Explorer L2 (HKCU Directory/Drive): zero-elevation toggle targeting standalone non-portable
//!   `MacExplorer.exe` via `macdock_ipc::explorer_l2`.
//! - Right-click submenu (`系统接管`), CLI commands, and emergency full restore.

use std::ffi::c_void;
use std::fs;
use std::io::Read;
use std::mem::size_of;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, HWND, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, MessageBoxW, HMENU, MB_ICONERROR, MB_ICONINFORMATION,
    MB_OK, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SW_HIDE,
};

use crate::{config, find_companion_exe_in, find_macexplorer_exe, find_mactaskmgr_exe};

const CMD_TOGGLE_IFEO_L2: u32 = 210;
const CMD_TOGGLE_EXPLORER_L2: u32 = 211;
const CMD_SYNC_IFEO_FILES: u32 = 212;
const CMD_SYNC_NILESOFT: u32 = 213;

const ERROR_CANCELLED: u32 = 1223;
const IFEO_SUBDIR_NAME: &str = "MacDock";
const SHIM_EXE_NAME: &str = "macdock-ifeo-shim.exe";
const TASKMGR_EXE_NAME: &str = "MacTaskMgr.exe";
const EXPLORER_EXE_NAME: &str = "MacExplorer.exe";

static DEPLOY_SEQ: AtomicU64 = AtomicU64::new(0);
static TAKEOVER_OP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
const MAX_NILESOFT_PRESET_BYTES: u64 = 1024 * 1024;

struct TakeoverOpGuard;

impl Drop for TakeoverOpGuard {
    fn drop(&mut self) {
        TAKEOVER_OP_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn try_begin_takeover_op() -> Option<TakeoverOpGuard> {
    TAKEOVER_OP_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| TakeoverOpGuard)
}

#[link(name = "shell32")]
extern "system" {
    fn IsUserAnAdmin() -> i32;
}

fn is_elevated() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn strip_verbatim_drive_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

fn is_reparse_point(path: &Path) -> bool {
    let w = wide_z(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

/// Walk `path` and every ancestor directory above the volume root, returning true if `pred`
/// matches any component. Used to reject symlinks/junctions anywhere in an ancestor chain.
fn any_ancestor_matches(path: &Path, mut pred: impl FnMut(&Path) -> bool) -> bool {
    for anc in path.ancestors() {
        if anc.file_name().is_none() {
            break;
        }
        if pred(anc) {
            return true;
        }
    }
    false
}

fn has_reparse_point_ancestor(path: &Path) -> bool {
    let clean = strip_verbatim_drive_prefix(path);
    any_ancestor_matches(&clean, is_reparse_point)
}

fn extract_drive_root(path_str: &str) -> Option<String> {
    let trimmed = path_str.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let b = stripped.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        let path_str = s.filter(|s| !s.is_empty() && !config::is_unc_or_device_path(s))?;
        let pb = PathBuf::from(path_str);
        pb.is_absolute().then_some(pb)
    }
}

/// Kernel-backed fallback to `<SystemDrive>:\Program Files` without trusting caller-mutable env vars.
fn system_drive_program_files_fallback() -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
    if n >= 2 && n < buf.len() {
        let win_dir = String::from_utf16_lossy(&buf[..n]);
        if let Some(drive) = extract_drive_root(&win_dir) {
            return PathBuf::from(format!("{drive}Program Files"));
        }
    }
    PathBuf::from(r"C:\Program Files")
}

fn program_files_install_dir() -> PathBuf {
    let base = known_folder_path(&FOLDERID_ProgramFiles)
        .unwrap_or_else(system_drive_program_files_fallback);
    base.join(IFEO_SUBDIR_NAME)
}

fn find_ifeo_shim_exe_in(
    dock_dir: &Path,
    env_override: Option<&str>,
    program_files_dir: &Path,
) -> Option<PathBuf> {
    if let Some(found) = find_companion_exe_in(
        dock_dir,
        env_override,
        "MacTaskMgr",
        &[SHIM_EXE_NAME],
    ) {
        return Some(found);
    }
    if let Some(parent) = dock_dir.parent() {
        let p = parent.join(SHIM_EXE_NAME);
        if p.is_file() {
            return Some(p);
        }
    }
    let pf_shim = program_files_dir.join(SHIM_EXE_NAME);
    if pf_shim.is_file() {
        return Some(pf_shim);
    }
    None
}

fn find_ifeo_shim_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let env_ov = std::env::var("MACDOCK_IFEO_SHIM_EXE").ok();
    find_ifeo_shim_exe_in(&dir, env_ov.as_deref(), &program_files_install_dir())
}

fn has_pe_mz_header(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).is_ok() && magic == *b"MZ"
}

fn is_untrusted_shared_dir(parts: &[String]) -> bool {
    if parts.len() >= 3 && parts[1] == "users" && parts[2] == "public" {
        return true;
    }
    if parts.len() >= 3 && parts[1] == "windows" && parts[2] == "temp" {
        return true;
    }
    parts.iter().skip(1).any(|seg| seg == "temp" || seg == "tmp")
}

/// Verify that a canonicalized source executable for elevated IFEO promotion resides in a trusted
/// location: either inside an OS Program Files root or directly co-located with the running
/// MacDock binary (`<exe_dir>` or `<exe_dir>\MacTaskMgr`) outside shared/temp directories.
fn is_trusted_ifeo_source_path(
    canonical_src: &Path,
    pf_roots: &[PathBuf],
    trusted_exe_dir: Option<&Path>,
) -> bool {
    let Some(src_parts) = normalized_path_components(canonical_src) else {
        return false;
    };
    if is_under_program_files_roots(canonical_src, pf_roots) {
        return true;
    }
    let Some(exe_dir) = trusted_exe_dir else {
        return false;
    };
    let Some(exe_parts) = normalized_path_components(exe_dir) else {
        return false;
    };
    if is_untrusted_shared_dir(&exe_parts) || is_untrusted_shared_dir(&src_parts) {
        return false;
    }
    let parent_parts = &src_parts[..src_parts.len().saturating_sub(1)];
    if parent_parts == exe_parts.as_slice() {
        return true;
    }
    if parent_parts.len() == exe_parts.len() + 1
        && parent_parts[..exe_parts.len()] == exe_parts[..]
        && parent_parts[exe_parts.len()] == "mactaskmgr"
    {
        return true;
    }
    false
}

fn validate_local_source_exe(path: &Path, expected_file_name: &str) -> Result<PathBuf, String> {
    let raw = path.to_string_lossy();
    if raw.is_empty() {
        return Err(format!("缺少 {expected_file_name} 路径"));
    }
    if raw.chars().any(|c| c.is_control() || c == '"') {
        return Err(format!("{expected_file_name} 路径包含非法字符"));
    }
    if config::is_unc_or_device_path(&raw) {
        return Err(format!("禁止从 UNC/设备路径部署 {expected_file_name}"));
    }
    if !path.is_absolute() {
        return Err(format!("{expected_file_name} 路径必须是绝对路径"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{expected_file_name} 路径包含非法目录穿越"));
    }
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !fname.eq_ignore_ascii_case(expected_file_name) {
        return Err(format!(
            "源文件必须是 {expected_file_name}，当前为：{}",
            path.display()
        ));
    }
    if !path.is_file() {
        return Err(format!("找不到文件：{}", path.display()));
    }
    if has_reparse_point_ancestor(path) {
        return Err(format!("拒绝从符号链接/重解析点路径部署：{}", path.display()));
    }
    Ok(path.to_path_buf())
}

fn validate_trusted_ifeo_source(
    path: &Path,
    expected_file_name: &str,
    pf_roots: &[PathBuf],
    trusted_exe_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let validated = validate_local_source_exe(path, expected_file_name)?;
    let canonical = fs::canonicalize(&validated)
        .map_err(|e| format!("解析 {expected_file_name} 真实路径失败：{e}"))?;
    let clean = strip_verbatim_drive_prefix(&canonical);
    if has_reparse_point_ancestor(&clean) {
        return Err(format!("拒绝从重解析点路径部署：{}", clean.display()));
    }
    let cname = clean.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if !cname.eq_ignore_ascii_case(expected_file_name) {
        return Err(format!("解析后的源文件名不匹配 {expected_file_name}：{}", clean.display()));
    }
    if !is_trusted_ifeo_source_path(&clean, pf_roots, trusted_exe_dir) {
        return Err(format!(
            "安全策略拒绝从未受信任位置部署 {expected_file_name}：{}",
            clean.display()
        ));
    }
    if !has_pe_mz_header(&clean) {
        return Err(format!("源文件不是有效的 Windows 可执行文件：{}", clean.display()));
    }
    Ok(clean)
}

fn validate_safe_dir_arg(path: &Path) -> Result<PathBuf, String> {
    let raw = path.to_string_lossy();
    if raw.is_empty()
        || raw.chars().any(|c| c.is_control() || c == '"')
        || config::is_unc_or_device_path(&raw)
        || !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!("无效的目录路径：{}", path.display()));
    }
    if has_reparse_point_ancestor(path) {
        return Err(format!("目录或祖先路径包含符号链接或联接点：{}", path.display()));
    }
    Ok(path.to_path_buf())
}

fn quote_cli_arg(value: &str) -> Result<String, String> {
    if value.chars().any(|c| c.is_control() || c == '"') {
        return Err(format!("参数包含非法字符：{value}"));
    }
    // Escape trailing backslashes so Windows CommandLineToArgvW never treats `\"` as an escaped quote.
    let trailing_bs = value.chars().rev().take_while(|&c| c == '\\').count();
    let mut out = String::with_capacity(value.len() + trailing_bs + 2);
    out.push('"');
    out.push_str(value);
    for _ in 0..trailing_bs {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    for (idx, arg) in args.iter().enumerate() {
        if let Some(rest) = arg.strip_prefix(&prefix) {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        } else if arg == flag {
            if let Some(next) = args.get(idx + 1) {
                if !next.starts_with("--") && !next.is_empty() {
                    return Some(next.clone());
                }
            }
        }
    }
    None
}

fn run_elevated_self(params: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    let exe_str = exe.to_string_lossy();
    let exe_clean = exe_str.strip_prefix(r"\\?\").unwrap_or(&exe_str);
    if config::is_unc_or_device_path(exe_clean) || exe_clean.chars().any(|c| c.is_control() || c == '"') {
        return Err("当前程序路径不安全，无法发起 UAC 提权".into());
    }
    if params.chars().any(|c| c.is_control()) {
        return Err("提权参数包含非法控制字符".into());
    }

    let w_verb = wide_z("runas");
    let w_file = wide_z(exe_clean);
    let w_params = wide_z(params);
    let safe_dir = crate::shell::safe_system_working_dir().map(|d| wide_z(&d.to_string_lossy()));

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: HWND::default(),
        lpVerb: PCWSTR(w_verb.as_ptr()),
        lpFile: PCWSTR(w_file.as_ptr()),
        lpParameters: PCWSTR(w_params.as_ptr()),
        lpDirectory: safe_dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    unsafe {
        if let Err(e) = ShellExecuteExW(&mut sei) {
            let err = windows::Win32::Foundation::WIN32_ERROR::from_error(&e)
                .map(|w| w.0)
                .unwrap_or_else(|| GetLastError().0);
            if err == ERROR_CANCELLED {
                return Err("已取消管理员授权 (UAC)".into());
            }
            return Err(format!("UAC 提权启动失败 (Win32 error {err})"));
        }
        if !sei.hProcess.is_invalid() {
            let wait = WaitForSingleObject(sei.hProcess, 30_000);
            let mut code = 1u32;
            let got_code = wait == WAIT_OBJECT_0 && GetExitCodeProcess(sei.hProcess, &mut code).is_ok();
            let _ = CloseHandle(sei.hProcess);
            if wait != WAIT_OBJECT_0 {
                return Err("等待管理员进程完成超时".into());
            }
            if !got_code || code != 0 {
                return Err(format!("管理员执行返回错误码 {code}"));
            }
        }
    }
    Ok(())
}

fn cleanup_stale_old_bins(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.contains(".exe.old.") && !is_reparse_point(&p) {
            let _ = fs::remove_file(&p);
        }
    }
}

fn move_file_replace(src: &Path, dst: &Path) -> bool {
    let w_src = wide_z(&src.to_string_lossy());
    let w_dst = wide_z(&dst.to_string_lossy());
    unsafe {
        MoveFileExW(
            PCWSTR(w_src.as_ptr()),
            PCWSTR(w_dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .is_ok()
    }
}

fn deploy_exe_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("目标路径缺少父目录：{}", dst.display()))?;
    if has_reparse_point_ancestor(parent) {
        return Err(format!("拒绝写入重解析点目录：{}", parent.display()));
    }
    if dst.exists() && is_reparse_point(dst) {
        return Err(format!("目标文件是符号链接，拒绝覆盖：{}", dst.display()));
    }

    // Skip copy when src and dst already resolve to the exact same canonical file.
    if let (Ok(cs), Ok(cd)) = (fs::canonicalize(src), fs::canonicalize(dst)) {
        if cs == cd {
            return Ok(());
        }
    }

    cleanup_stale_old_bins(parent);

    let pid = std::process::id();
    let seq = DEPLOY_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bin.exe");
    let tmp = parent.join(format!(".{fname}.tmp.{pid}.{seq}"));

    if let Err(e) = fs::copy(src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("复制 {} 失败：{e}", src.display()));
    }

    if move_file_replace(&tmp, dst) {
        return Ok(());
    }

    // Running executable fallback: rename active binary to `*.exe.old.*`, move new binary in,
    // and schedule the old binary for deletion on next reboot.
    if dst.exists() {
        let old = parent.join(format!("{fname}.old.{pid}.{seq}"));
        if move_file_replace(dst, &old) {
            if move_file_replace(&tmp, dst) {
                let w_old = wide_z(&old.to_string_lossy());
                unsafe {
                    let _ = MoveFileExW(PCWSTR(w_old.as_ptr()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
                }
                return Ok(());
            }
            // Roll back rename if moving new binary still failed.
            let _ = move_file_replace(&old, dst);
        }
    }

    let _ = fs::remove_file(&tmp);
    Err(format!("原子更新 {} 失败（文件可能被占用或权限不足）", dst.display()))
}

fn current_trusted_exe_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let canon = fs::canonicalize(exe).ok()?;
    let clean = strip_verbatim_drive_prefix(&canon);
    let dir = clean.parent()?.to_path_buf();
    if has_reparse_point_ancestor(&dir) {
        return None;
    }
    Some(dir)
}

fn enable_ifeo_elevated(
    manifest_dir: &Path,
    shim_src: &Path,
    taskmgr_src: &Path,
) -> Result<PathBuf, String> {
    if !is_elevated() {
        return Err("修改 HKLM IFEO 需要管理员权限".into());
    }

    let pf_roots = program_files_roots();
    let exe_dir = current_trusted_exe_dir();

    let manifest_dir = validate_safe_dir_arg(manifest_dir)?;
    let shim_src = validate_trusted_ifeo_source(shim_src, SHIM_EXE_NAME, &pf_roots, exe_dir.as_deref())?;
    let taskmgr_src = validate_trusted_ifeo_source(taskmgr_src, TASKMGR_EXE_NAME, &pf_roots, exe_dir.as_deref())?;

    let install_dir = program_files_install_dir();
    if has_reparse_point_ancestor(&install_dir) {
        return Err(format!("目标安装路径包含符号链接或联接点：{}", install_dir.display()));
    }
    fs::create_dir_all(&install_dir)
        .map_err(|e| format!("创建 {} 失败：{e}", install_dir.display()))?;
    let canon_install = fs::canonicalize(&install_dir)
        .map_err(|e| format!("解析目标安装目录 {} 失败：{e}", install_dir.display()))?;
    let install_dir = strip_verbatim_drive_prefix(&canon_install);
    if has_reparse_point_ancestor(&install_dir)
        || !is_under_program_files_roots(&install_dir, &pf_roots)
    {
        return Err(format!(
            "目标安装目录不在受信任 Program Files 边界内：{}",
            install_dir.display()
        ));
    }

    let dst_shim = install_dir.join(SHIM_EXE_NAME);
    let dst_taskmgr = install_dir.join(TASKMGR_EXE_NAME);
    deploy_exe_atomic(&shim_src, &dst_shim)?;
    deploy_exe_atomic(&taskmgr_src, &dst_taskmgr)?;

    let reg_out = install_dir.join(macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME);
    let _ = macdock_ipc::ifeo::write_offline_recovery_reg(&reg_out);

    let _ = fs::create_dir_all(&manifest_dir);
    let mpath = macdock_ipc::restore::RestoreManifest::manifest_path(&manifest_dir);
    macdock_ipc::ifeo::enable_taskmgr_ifeo(&dst_shim, &mpath)
        .map_err(|e| format!("启用任务管理器 IFEO 失败：{e}"))?;

    Ok(dst_shim)
}

fn enable_ifeo_flow(
    manifest_dir_override: Option<PathBuf>,
    shim_src_override: Option<PathBuf>,
    taskmgr_src_override: Option<PathBuf>,
    allow_elevate: bool,
) -> Result<(), String> {
    let manifest_dir = manifest_dir_override
        .or_else(config::data_dir)
        .ok_or_else(|| "无法定位 MacDock 数据目录".to_string())?;
    let shim_src = shim_src_override
        .or_else(find_ifeo_shim_exe)
        .ok_or_else(|| {
            format!("未找到 {SHIM_EXE_NAME}，请先运行 build-release.ps1 或将其放在 MacDock 同目录")
        })?;
    let taskmgr_src = taskmgr_src_override
        .or_else(find_mactaskmgr_exe)
        .ok_or_else(|| {
            format!("未找到 {TASKMGR_EXE_NAME}，请先构建或将其放在 dist\\MacTaskMgr\\ 目录")
        })?;

    let pf_roots = program_files_roots();
    let exe_dir = current_trusted_exe_dir();
    let manifest_dir = validate_safe_dir_arg(&manifest_dir)?;
    let shim_src = validate_trusted_ifeo_source(&shim_src, SHIM_EXE_NAME, &pf_roots, exe_dir.as_deref())?;
    let taskmgr_src = validate_trusted_ifeo_source(&taskmgr_src, TASKMGR_EXE_NAME, &pf_roots, exe_dir.as_deref())?;

    if is_elevated() {
        let _ = enable_ifeo_elevated(&manifest_dir, &shim_src, &taskmgr_src)?;
        return Ok(());
    }
    if !allow_elevate {
        return Err("需要管理员权限才能部署到 Program Files 并启用 IFEO".into());
    }

    let mut parts = vec!["--enable-ifeo".to_string(), "--no-elevate".to_string()];
    if config::is_portable_mode() {
        parts.push("--portable".to_string());
    }
    parts.push(format!("--manifest-dir={}", quote_cli_arg(&manifest_dir.to_string_lossy())?));
    parts.push(format!("--shim-src={}", quote_cli_arg(&shim_src.to_string_lossy())?));
    parts.push(format!("--taskmgr-src={}", quote_cli_arg(&taskmgr_src.to_string_lossy())?));

    run_elevated_self(&parts.join(" "))
}

fn disable_ifeo_flow(
    manifest_dir_override: Option<PathBuf>,
    allow_elevate: bool,
) -> Result<macdock_ipc::ifeo::IfeoDisableReport, String> {
    let manifest_dir = manifest_dir_override
        .or_else(config::data_dir)
        .ok_or_else(|| "无法定位 MacDock 数据目录".to_string())?;
    let manifest_dir = validate_safe_dir_arg(&manifest_dir)?;
    let mpath = macdock_ipc::restore::RestoreManifest::manifest_path(&manifest_dir);

    if is_elevated() {
        let rep = macdock_ipc::ifeo::disable_taskmgr_ifeo(&mpath)
            .map_err(|e| format!("关闭任务管理器 IFEO 失败：{e}"))?;
        if rep.needs_elevation || rep.manifest_remaining > 0 || macdock_ipc::ifeo::is_taskmgr_ifeo_enabled() {
            return Err(format!(
                "任务管理器 IFEO 仍处于开启状态，请双击导入 {}",
                macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME
            ));
        }
        return Ok(rep);
    }

    if !macdock_ipc::ifeo::is_taskmgr_ifeo_enabled() {
        // Nothing active in HKLM; clean up any stale manifest entry locally without UAC.
        let rep = macdock_ipc::ifeo::disable_taskmgr_ifeo(&mpath)
            .map_err(|e| format!("清理任务管理器 IFEO 记录失败：{e}"))?;
        if !rep.needs_elevation && rep.manifest_remaining == 0 {
            return Ok(rep);
        }
    }

    if !allow_elevate {
        return Err(format!(
            "关闭任务管理器 IFEO 需要管理员权限，请以管理员身份运行 --disable-ifeo 或导入 {}",
            macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME
        ));
    }

    let mut parts = vec!["--disable-ifeo".to_string(), "--no-elevate".to_string()];
    if config::is_portable_mode() {
        parts.push("--portable".to_string());
    }
    parts.push(format!("--manifest-dir={}", quote_cli_arg(&manifest_dir.to_string_lossy())?));

    run_elevated_self(&parts.join(" "))?;
    if macdock_ipc::ifeo::is_taskmgr_ifeo_enabled() {
        return Err(format!(
            "关闭后检测到 IFEO 仍未清空，请导入 {}",
            macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME
        ));
    }
    Ok(macdock_ipc::ifeo::IfeoDisableReport {
        manifest_restored: 0,
        manifest_remaining: 0,
        cleared_native64: true,
        cleared_wow6432: true,
        needs_elevation: false,
    })
}

fn enable_explorer_l2_flow(
    manifest_dir_override: Option<PathBuf>,
    explorer_src_override: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let manifest_dir = manifest_dir_override
        .or_else(config::data_dir)
        .ok_or_else(|| "无法定位 MacDock 数据目录".to_string())?;
    let manifest_dir = validate_safe_dir_arg(&manifest_dir)?;

    let exe = explorer_src_override
        .or_else(find_macexplorer_exe)
        .ok_or_else(|| {
            format!("未找到 {EXPLORER_EXE_NAME}，请先将其部署到独立目录（如 dist\\MacExplorer\\）")
        })?;
    let exe = validate_local_source_exe(&exe, EXPLORER_EXE_NAME)?;
    if macdock_ipc::explorer_l2::is_portable_install_dir(&exe) {
        return Err(format!(
            "安全策略禁止将 Explorer L2 指向含 portable.flag 的便携目录：{}\n请使用独立目录（如 dist\\MacExplorer\\MacExplorer.exe）",
            exe.display()
        ));
    }

    let _ = fs::create_dir_all(&manifest_dir);
    let mpath = macdock_ipc::restore::RestoreManifest::manifest_path(&manifest_dir);
    macdock_ipc::explorer_l2::enable_explorer_l2(&exe, &mpath)
        .map_err(|e| format!("启用双击文件夹/盘符接管失败：{e}"))?;
    Ok(exe)
}

fn disable_explorer_l2_flow(
    manifest_dir_override: Option<PathBuf>,
) -> Result<macdock_ipc::explorer_l2::ExplorerL2DisableReport, String> {
    let manifest_dir = manifest_dir_override
        .or_else(config::data_dir)
        .ok_or_else(|| "无法定位 MacDock 数据目录".to_string())?;
    let manifest_dir = validate_safe_dir_arg(&manifest_dir)?;
    let mpath = macdock_ipc::restore::RestoreManifest::manifest_path(&manifest_dir);
    check_explorer_l2_disable_result(macdock_ipc::explorer_l2::disable_explorer_l2(&mpath))
}

fn check_explorer_l2_disable_result(
    result: Result<macdock_ipc::ExplorerL2DisableReport, macdock_ipc::ExplorerL2Error>,
) -> Result<macdock_ipc::ExplorerL2DisableReport, String> {
    let report = result.map_err(|e| format!("关闭文件夹/盘符/回收站接管失败：{e}"))?;
    if report.manifest_remaining > 0 {
        return Err(format!(
            "Explorer L2 恢复清单仍有 {} 项待还原，请重试 --disable-explorer-l2。",
            report.manifest_remaining
        ));
    }
    Ok(report)
}

/// Emergency full L2 cleanup triggered by `Ctrl+Alt+Shift+Q` or `--restore`.
/// Immediately clears zero-elevation Explorer L2 and elevates if needed to clear HKLM IFEO.
pub fn emergency_disable_all_l2(allow_elevate: bool, show_ui_errors: bool) -> bool {
    let mut errs: Vec<String> = Vec::new();
    if let Err(e) = disable_explorer_l2_flow(None) {
        errs.push(e);
    }
    if let Err(e) = disable_ifeo_flow(None, allow_elevate) {
        errs.push(format!(
            "{e}\n离线恢复文件：{}",
            macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME
        ));
    }
    if !errs.is_empty() {
        let joined = errs.join("\n");
        eprintln!("WinBarA emergency L2 rollback notice:\n{joined}");
        if show_ui_errors {
            show_error_dialog("MacDock 紧急恢复提示", &joined);
        }
    }
    errs.is_empty()
}

// Install the menu only once all bundled imports are in place.
const NILESOFT_PRESET_FILES: &[&str] = &["theme.nss", "modify.nss", "archive.nss", "shell.nss"];

fn find_nilesoft_install_dir_in(roots: &[PathBuf]) -> Option<PathBuf> {
    for root in roots {
        let cand = root.join("Nilesoft Shell");
        if cand.is_dir()
            && !is_reparse_point(&cand)
            && (cand.join("shell.exe").is_file() || cand.join("shell.dll").is_file())
        {
            return Some(cand);
        }
    }
    None
}

fn program_files_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for id in [&FOLDERID_ProgramFiles, &FOLDERID_ProgramFilesX86] {
        if let Some(p) = known_folder_path(id) {
            if !roots
                .iter()
                .any(|existing: &PathBuf| existing.to_string_lossy().eq_ignore_ascii_case(&p.to_string_lossy()))
            {
                roots.push(p);
            }
        }
    }
    if roots.is_empty() {
        roots.push(system_drive_program_files_fallback());
    }
    roots
}

fn normalized_path_components(path: &Path) -> Option<Vec<String>> {
    let raw = path.to_string_lossy();
    let lower_raw = raw.to_ascii_lowercase();
    if lower_raw.starts_with(r"\\?\unc\") || lower_raw.starts_with(r"\\.\") {
        return None;
    }
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if stripped.is_empty() || config::is_unc_or_device_path(stripped) {
        return None;
    }
    let bytes = stripped.as_bytes();
    let has_drive_prefix = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    if !has_drive_prefix {
        return None;
    }
    let mut parts = Vec::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().to_ascii_lowercase()),
            Component::RootDir => {}
            Component::Normal(s) => parts.push(s.to_string_lossy().to_ascii_lowercase()),
            Component::CurDir => {}
            Component::ParentDir => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn is_under_program_files_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let Some(target_parts) = normalized_path_components(path) else {
        return false;
    };
    roots.iter().any(|root| {
        let Some(root_parts) = normalized_path_components(root) else {
            return false;
        };
        target_parts.len() > root_parts.len() && target_parts[..root_parts.len()] == root_parts[..]
    })
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("文件大小超过上限（{} 字节）", max_bytes),
        ));
    }
    Ok(buf)
}

fn find_nilesoft_install_dir() -> Option<PathBuf> {
    find_nilesoft_install_dir_in(&program_files_roots())
}

fn find_nilesoft_preset_dir_in(exe_dir: &Path) -> Option<PathBuf> {
    let mut cands = vec![exe_dir.join("nilesoft")];
    if let Some(p) = exe_dir.parent() {
        cands.push(p.join("nilesoft"));
        if let Some(gp) = p.parent() {
            cands.push(gp.join("nilesoft"));
        }
    }
    cands
        .into_iter()
        .find(|d| d.is_dir() && !has_reparse_point_ancestor(d) && d.join("shell.nss").is_file())
}

fn find_nilesoft_preset_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    find_nilesoft_preset_dir_in(&dir)
}

struct NilesoftPreset {
    dst: PathBuf,
    data: Vec<u8>,
    previous: Option<Vec<u8>>,
}

fn backup_nilesoft_original(dst: &Path, original: &[u8]) -> Result<(), String> {
    let backup = dst.with_extension("nss.macdock.bak");
    if has_reparse_point_ancestor(&backup) {
        return Err(format!("备份路径包含符号链接或联接点：{}", backup.display()));
    }
    match fs::symlink_metadata(&backup) {
        Ok(meta) if meta.is_file() && !is_reparse_point(&backup) => Ok(()),
        Ok(_) => Err(format!("备份路径不是普通文件：{}", backup.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            config::atomic_write_file(&backup, original)
                .map_err(|e| format!("备份 {} 失败：{e}", backup.display()))
        }
        Err(e) => Err(format!("检查备份 {} 失败：{e}", backup.display())),
    }
}

fn verify_nilesoft_shell_exe(canon_dst: &Path, trusted_roots: &[PathBuf]) -> Option<PathBuf> {
    let shell_exe = canon_dst.join("shell.exe");
    if !shell_exe.is_file() || has_reparse_point_ancestor(&shell_exe) {
        return None;
    }
    let canon_shell = fs::canonicalize(&shell_exe).ok()?;
    let clean_shell = strip_verbatim_drive_prefix(&canon_shell);
    if has_reparse_point_ancestor(&clean_shell) {
        return None;
    }
    let same_parent = clean_shell
        .parent()
        .and_then(normalized_path_components)
        .zip(normalized_path_components(canon_dst))
        .is_some_and(|(a, b)| a == b);
    let valid_name = clean_shell
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("shell.exe"));
    if same_parent && valid_name && is_under_program_files_roots(&clean_shell, trusted_roots) {
        Some(clean_shell)
    } else {
        None
    }
}

fn sync_nilesoft_presets_direct(src_dir: &Path, dst_dir: &Path) -> Result<(), String> {
    let pf_roots = program_files_roots();
    sync_nilesoft_presets_direct_in(src_dir, dst_dir, &pf_roots)
}

fn sync_nilesoft_presets_direct_in(
    src_dir: &Path,
    dst_dir: &Path,
    trusted_roots: &[PathBuf],
) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    let src_dir = validate_safe_dir_arg(src_dir)?;
    let dst_dir = validate_safe_dir_arg(dst_dir)?;
    // Canonicalize and enforce trusted Program Files boundary BEFORE any target directory/file mutation.
    let canon_dst_raw = fs::canonicalize(&dst_dir)
        .map_err(|e| format!("解析 Nilesoft 目标目录 {} 失败：{e}", dst_dir.display()))?;
    let canon_dst = strip_verbatim_drive_prefix(&canon_dst_raw);
    if has_reparse_point_ancestor(&canon_dst)
        || !is_under_program_files_roots(&canon_dst, trusted_roots)
    {
        return Err(format!(
            "安全策略拒绝写入受信任 Program Files 之外的 Nilesoft 目录：{}",
            canon_dst.display()
        ));
    }

    let imports_dst = canon_dst.join("imports");
    if has_reparse_point_ancestor(&imports_dst) {
        return Err(format!("Nilesoft imports 目录包含重解析点：{}", imports_dst.display()));
    }
    let mut files = Vec::new();
    for &name in NILESOFT_PRESET_FILES {
        let src = src_dir.join(name);
        if has_reparse_point_ancestor(&src) {
            return Err(format!("拒绝读取符号链接：{}", src.display()));
        }
        let data = read_bounded_bytes(&src, MAX_NILESOFT_PRESET_BYTES)
            .map_err(|e| format!("读取 {} 失败：{e}", src.display()))?;
        let parent = if name == "shell.nss" { &canon_dst } else { &imports_dst };
        files.push(NilesoftPreset {
            dst: parent.join(name),
            data,
            previous: None,
        });
    }

    fs::create_dir_all(&imports_dst)
        .map_err(|e| format!("创建目录 {} 失败：{e}", imports_dst.display()))?;
    let canon_imports = fs::canonicalize(&imports_dst)
        .map_err(|e| format!("解析目录 {} 失败：{e}", imports_dst.display()))?;
    let canon_imports = strip_verbatim_drive_prefix(&canon_imports);
    if has_reparse_point_ancestor(&canon_imports)
        || !is_under_program_files_roots(&canon_imports, trusted_roots)
    {
        return Err(format!("Nilesoft imports 目录不在受信任边界内：{}", canon_imports.display()));
    }

    // Concurrent menu and CLI syncs must not roll back each other's writes.
    let lock_path = canon_dst.join(".macdock-nilesoft.lock");
    if has_reparse_point_ancestor(&lock_path) {
        return Err(format!("锁文件路径包含重解析点：{}", lock_path.display()));
    }
    let _sync_lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
        .open(&lock_path)
        .map_err(|e| format!("锁定 Nilesoft 配置目录 {} 失败：{e}", canon_dst.display()))?;

    // The permanent backup may predate user edits. Keep a separate pre-sync image.
    for file in &mut files {
        if has_reparse_point_ancestor(&file.dst) {
            return Err(format!("拒绝覆盖符号链接或联接点路径：{}", file.dst.display()));
        }
        file.previous = match read_bounded_bytes(&file.dst, MAX_NILESOFT_PRESET_BYTES) {
            Ok(data) => Some(data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取原配置 {} 失败：{e}", file.dst.display())),
        };
    }
    for file in &files {
        if let Some(original) = &file.previous {
            backup_nilesoft_original(&file.dst, original)?;
        }
    }
    for (index, file) in files.iter().enumerate() {
        if has_reparse_point_ancestor(&file.dst) {
            return Err(format!("拒绝写入符号链接或联接点路径：{}", file.dst.display()));
        }
        if let Err(e) = config::atomic_write_file(&file.dst, &file.data) {
            let mut error = format!("写入 {} 失败：{e}", file.dst.display());
            for changed in files[..index].iter().rev() {
                if has_reparse_point_ancestor(&changed.dst) {
                    error.push_str(&format!("\n跳过重解析点回滚：{}", changed.dst.display()));
                    continue;
                }
                let result = match &changed.previous {
                    Some(original) => config::atomic_write_file(&changed.dst, original),
                    None => fs::remove_file(&changed.dst),
                };
                if let Err(e) = result {
                    error.push_str(&format!("\n回滚 {} 失败：{e}", changed.dst.display()));
                }
            }
            return Err(error);
        }
    }
    // Reload Nilesoft Shell silently only after canonicalizing shell.exe and confirming it lives
    // directly inside the canonical ACL-protected Program Files target directory.
    if let Some(canon_shell) = verify_nilesoft_shell_exe(&canon_dst, trusted_roots) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new(&canon_shell)
            .arg("-r")
            .current_dir(&canon_dst)
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    Ok(())
}

fn sync_nilesoft_presets_flow(
    src_override: Option<PathBuf>,
    dst_override: Option<PathBuf>,
    allow_elevate: bool,
) -> Result<PathBuf, String> {
    let src_dir = src_override
        .or_else(find_nilesoft_preset_dir)
        .ok_or_else(|| "未找到 MacDock 配套 nilesoft 预设目录（缺少 shell.nss）".to_string())?;
    let dst_dir = dst_override
        .or_else(find_nilesoft_install_dir)
        .ok_or_else(|| {
            "未检测到本机安装的 Nilesoft Shell（如 C:\\Program Files\\Nilesoft Shell）。\n请先安装 Nilesoft Shell 后再点击同步。".to_string()
        })?;

    let src_dir = validate_safe_dir_arg(&src_dir)?;
    let dst_dir = validate_safe_dir_arg(&dst_dir)?;
    let pf_roots = program_files_roots();
    let canon_dst = fs::canonicalize(&dst_dir)
        .map_err(|e| format!("解析 Nilesoft 目标目录 {} 失败：{e}", dst_dir.display()))?;
    let canon_dst = strip_verbatim_drive_prefix(&canon_dst);
    if has_reparse_point_ancestor(&canon_dst)
        || !is_under_program_files_roots(&canon_dst, &pf_roots)
    {
        return Err(format!(
            "安全策略拒绝同步到受信任 Program Files 之外的目录：{}",
            canon_dst.display()
        ));
    }

    if is_elevated() {
        sync_nilesoft_presets_direct(&src_dir, &canon_dst)?;
        return Ok(canon_dst);
    }
    if !allow_elevate {
        return Err(format!("写入 {} 需要管理员权限", canon_dst.display()));
    }

    let mut parts = vec!["--sync-nilesoft".to_string(), "--no-elevate".to_string()];
    if config::is_portable_mode() {
        parts.push("--portable".to_string());
    }
    parts.push(format!("--nilesoft-src={}", quote_cli_arg(&src_dir.to_string_lossy())?));
    parts.push(format!("--nilesoft-dst={}", quote_cli_arg(&canon_dst.to_string_lossy())?));

    run_elevated_self(&parts.join(" "))?;
    Ok(canon_dst)
}

fn print_takeover_status() {
    let ifeo = macdock_ipc::ifeo::read_taskmgr_ifeo_status();
    let exp = macdock_ipc::explorer_l2::read_explorer_l2_status();
    let pf_dir = program_files_install_dir();
    let pf_shim = pf_dir.join(SHIM_EXE_NAME);
    let pf_tm = pf_dir.join(TASKMGR_EXE_NAME);

    println!("=== MacDock System Takeover Status ===");
    println!(
        "Task Manager L2 (HKLM IFEO): {}",
        if ifeo.is_macdock_active() { "ENABLED" } else { "disabled" }
    );
    println!("  Native64 Debugger : {:?}", ifeo.native64);
    println!("  Wow6432  Debugger : {:?}", ifeo.wow6432);
    println!(
        "  Program Files dir : {} (shim={}, taskmgr={})",
        pf_dir.display(),
        pf_shim.is_file(),
        pf_tm.is_file()
    );
    println!(
        "Explorer L2 (HKCU Dir/Drive/RecycleBin): {}",
        if exp.is_fully_active() {
            "ENABLED (full)"
        } else if exp.is_macdock_active() {
            "PARTIAL"
        } else {
            "disabled"
        }
    );
    println!("  Directory  command : {:?}", exp.directory_command);
    println!("  Directory  Delegate: {:?}", exp.directory_delegate_execute);
    println!("  Drive      command : {:?}", exp.drive_command);
    println!("  Drive      Delegate: {:?}", exp.drive_delegate_execute);
    println!("  RecycleBin command : {:?}", exp.recycle_bin_command);
    println!("  RecycleBin Delegate: {:?}", exp.recycle_bin_delegate_execute);
    println!(
        "  Detected MacExplorer.exe : {:?}",
        find_macexplorer_exe()
    );
    println!(
        "  Detected MacTaskMgr.exe  : {:?}",
        find_mactaskmgr_exe()
    );
    println!(
        "  Detected IFEO shim       : {:?}",
        find_ifeo_shim_exe()
    );
    println!(
        "Nilesoft Shell detected    : {:?} (presets={:?})",
        find_nilesoft_install_dir(),
        find_nilesoft_preset_dir()
    );
}

/// Handle L2 takeover CLI commands (`--takeover-status`, `--enable-ifeo`, `--disable-ifeo`,
/// `--enable-explorer-l2`, `--disable-explorer-l2`). Returns `Some(exit_code)` if handled.
pub fn handle_cli_args(args: &[String]) -> Option<i32> {
    let no_elevate = args.iter().any(|a| a == "--no-elevate");
    let manifest_dir = parse_flag_value(args, "--manifest-dir").map(PathBuf::from);

    if args.iter().any(|a| a == "--takeover-status") {
        print_takeover_status();
        return Some(0);
    }
    if args.iter().any(|a| a == "--enable-ifeo") {
        let shim_src = parse_flag_value(args, "--shim-src").map(PathBuf::from);
        let taskmgr_src = parse_flag_value(args, "--taskmgr-src").map(PathBuf::from);
        return match enable_ifeo_flow(manifest_dir, shim_src, taskmgr_src, !no_elevate) {
            Ok(()) => {
                println!(
                    "WinBarA: Task Manager IFEO enabled (deployed under {}).",
                    program_files_install_dir().display()
                );
                Some(0)
            }
            Err(e) => {
                eprintln!("WinBarA: --enable-ifeo failed: {e}");
                Some(1)
            }
        };
    }
    if args.iter().any(|a| a == "--disable-ifeo") {
        return match disable_ifeo_flow(manifest_dir, !no_elevate) {
            Ok(_) => {
                println!("WinBarA: Task Manager IFEO disabled.");
                Some(0)
            }
            Err(e) => {
                eprintln!("WinBarA: --disable-ifeo failed: {e}");
                Some(1)
            }
        };
    }
    if args.iter().any(|a| a == "--enable-explorer-l2") {
        let explorer_src = parse_flag_value(args, "--explorer-src").map(PathBuf::from);
        return match enable_explorer_l2_flow(manifest_dir, explorer_src) {
            Ok(exe) => {
                println!("WinBarA: Explorer L2 enabled ({}).", exe.display());
                Some(0)
            }
            Err(e) => {
                eprintln!("WinBarA: --enable-explorer-l2 failed: {e}");
                Some(1)
            }
        };
    }
    if args.iter().any(|a| a == "--disable-explorer-l2") {
        return match disable_explorer_l2_flow(manifest_dir) {
            Ok(_) => {
                println!("WinBarA: Explorer L2 disabled.");
                Some(0)
            }
            Err(e) => {
                eprintln!("WinBarA: --disable-explorer-l2 failed: {e}");
                Some(1)
            }
        };
    }
    if args.iter().any(|a| a == "--sync-nilesoft") {
        let src = parse_flag_value(args, "--nilesoft-src").map(PathBuf::from);
        let dst = parse_flag_value(args, "--nilesoft-dst").map(PathBuf::from);
        return match sync_nilesoft_presets_flow(src, dst, !no_elevate) {
            Ok(dir) => {
                println!("WinBarA: Nilesoft dark glass presets synced to {}.", dir.display());
                Some(0)
            }
            Err(e) => {
                eprintln!("WinBarA: --sync-nilesoft failed: {e}");
                Some(1)
            }
        };
    }
    None
}

fn show_info_dialog(title: &str, body: &str) {
    let w_title = wide_z(title);
    let w_body = wide_z(body);
    unsafe {
        let _ = MessageBoxW(
            HWND::default(),
            PCWSTR(w_body.as_ptr()),
            PCWSTR(w_title.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub(crate) fn show_error_dialog(title: &str, body: &str) {
    let w_title = wide_z(title);
    let w_body = wide_z(body);
    unsafe {
        let _ = MessageBoxW(
            HWND::default(),
            PCWSTR(w_body.as_ptr()),
            PCWSTR(w_title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Append the shared `系统接管` popup submenu into a Dock or Status Capsule right-click menu.
/// Windows automatically destroys attached submenus when the parent menu is destroyed.
pub unsafe fn append_takeover_submenu(parent_menu: HMENU) {
    let Ok(sub) = CreatePopupMenu() else { return };

    let ifeo_on = macdock_ipc::ifeo::is_taskmgr_ifeo_enabled();
    let exp_on = macdock_ipc::explorer_l2::is_explorer_l2_enabled();

    let ifeo_flags = MF_STRING | if ifeo_on { MF_CHECKED } else { MF_UNCHECKED };
    let exp_flags = MF_STRING | if exp_on { MF_CHECKED } else { MF_UNCHECKED };
    let sync_flags = MF_STRING | if ifeo_on { MF_UNCHECKED } else { MF_GRAYED };

    let _ = AppendMenuW(
        sub,
        ifeo_flags,
        CMD_TOGGLE_IFEO_L2 as usize,
        w!("接管系统任务管理器 (IFEO · 需管理员)"),
    );
    let _ = AppendMenuW(
        sub,
        exp_flags,
        CMD_TOGGLE_EXPLORER_L2 as usize,
        w!("接管双击文件夹/盘符/回收站 (Explorer L2)"),
    );
    let _ = AppendMenuW(sub, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(
        sub,
        sync_flags,
        CMD_SYNC_IFEO_FILES as usize,
        w!("同步任务管理器副本到 Program Files"),
    );
    let _ = AppendMenuW(
        sub,
        MF_STRING,
        CMD_SYNC_NILESOFT as usize,
        w!("同步 Nilesoft 右键暗玻璃预设"),
    );

    if AppendMenuW(parent_menu, MF_POPUP, sub.0 as usize, w!("系统接管")).is_err() {
        let _ = DestroyMenu(sub);
    }
}

/// Execute a command selected from the `系统接管` submenu. Returns `true` if `cmd` belonged to it.
pub fn handle_menu_cmd(cmd: u32) -> bool {
    match cmd {
        CMD_TOGGLE_IFEO_L2 => {
            let Some(guard) = try_begin_takeover_op() else {
                return true;
            };
            let currently_on = macdock_ipc::ifeo::is_taskmgr_ifeo_enabled();
            // Run on a worker thread so the Dock message loop never freezes while UAC is displayed.
            if let Err(e) = std::thread::Builder::new()
                .name("winbar-takeover-ifeo".into())
                .spawn(move || {
                    let _guard = guard;
                    let res = if currently_on {
                        disable_ifeo_flow(None, true).map(|_| ())
                    } else {
                        enable_ifeo_flow(None, None, None, true)
                    };
                    if let Err(e) = res {
                        show_error_dialog("任务管理器 L2 接管", &e);
                    }
                })
            {
                show_error_dialog("任务管理器 L2 接管", &format!("无法启动后台线程: {e}"));
            }
            true
        }
        CMD_SYNC_IFEO_FILES => {
            let Some(guard) = try_begin_takeover_op() else {
                return true;
            };
            if let Err(e) = std::thread::Builder::new()
                .name("winbar-sync-ifeo".into())
                .spawn(move || {
                    let _guard = guard;
                    if let Err(e) = enable_ifeo_flow(None, None, None, true) {
                        show_error_dialog("同步任务管理器 IFEO 副本", &e);
                    }
                })
            {
                show_error_dialog("同步任务管理器 IFEO 副本", &format!("无法启动后台线程: {e}"));
            }
            true
        }
        CMD_SYNC_NILESOFT => {
            let Some(guard) = try_begin_takeover_op() else {
                return true;
            };
            if let Err(e) = std::thread::Builder::new()
                .name("winbar-sync-nilesoft".into())
                .spawn(move || {
                    let _guard = guard;
                    match sync_nilesoft_presets_flow(None, None, true) {
                        Ok(dir) => {
                            show_info_dialog(
                                "Nilesoft 右键暗玻璃预设",
                                &format!(
                                    "已同步暗玻璃右键预设到：\n{}\n\n原配置已备份为 *.nss.macdock.bak；如菜单未立即刷新，请按 Ctrl + 右键重载。",
                                    dir.display()
                                ),
                            );
                        }
                        Err(e) => show_error_dialog("同步 Nilesoft 右键预设", &e),
                    }
                })
            {
                show_error_dialog("同步 Nilesoft 右键预设", &format!("无法启动后台线程: {e}"));
            }
            true
        }
        CMD_TOGGLE_EXPLORER_L2 => {
            let currently_on = macdock_ipc::explorer_l2::is_explorer_l2_enabled();
            let res = if currently_on {
                disable_explorer_l2_flow(None).map(|_| ())
            } else {
                enable_explorer_l2_flow(None, None).map(|_| ())
            };
            if let Err(e) = res {
                show_error_dialog("资源管理器 L2 接管", &e);
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_files_guard_rejects_user_writable_and_traversal_dirs() {
        let roots = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        assert!(is_under_program_files_roots(
            Path::new(r"C:\Program Files\Nilesoft Shell"),
            &roots
        ));
        assert!(is_under_program_files_roots(
            Path::new(r"c:\program files (x86)\Nilesoft Shell"),
            &roots
        ));
        assert!(!is_under_program_files_roots(Path::new(r"C:\Program Files"), &roots));
        assert!(!is_under_program_files_roots(
            Path::new(r"C:\Users\alice\Temp\Nilesoft Shell"),
            &roots
        ));
        assert!(!is_under_program_files_roots(
            Path::new(r"C:\Program Files\..\Temp\Nilesoft Shell"),
            &roots
        ));
        assert!(!is_under_program_files_roots(
            Path::new(r"\\attacker\share\Nilesoft Shell"),
            &roots
        ));
        assert!(!is_under_program_files_roots(
            Path::new(r"\\?\UNC\attacker\share\Program Files\Nilesoft Shell"),
            &roots
        ));
    }

    #[test]
    fn extract_drive_root_and_ancestor_reparse_checks_handle_edge_cases() {
        assert_eq!(extract_drive_root(r"C:\Windows"), Some(r"C:\".to_string()));
        assert_eq!(extract_drive_root(r"d:\Windows"), Some(r"D:\".to_string()));
        assert_eq!(extract_drive_root(r"\\?\E:\Windows"), Some(r"E:\".to_string()));
        assert_eq!(extract_drive_root(r"\\server\share"), None);
        assert_eq!(extract_drive_root(""), None);

        let deep = Path::new(r"C:\Program Files\MacDock\sub\macdock-ifeo-shim.exe");
        assert!(any_ancestor_matches(deep, |p| p == Path::new(r"C:\Program Files\MacDock")));
        assert!(any_ancestor_matches(deep, |p| p == Path::new(r"C:\Program Files")));
        assert!(!any_ancestor_matches(deep, |p| p == Path::new(r"C:\")));
    }

    #[test]
    fn trusted_ifeo_source_guard_blocks_untrusted_and_temp_paths() {
        let pf_roots = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        let portable_dir = Path::new(r"D:\Apps\MacDock");
        let temp_dir = Path::new(r"C:\Users\alice\AppData\Local\Temp\MacDock");

        // Program Files sources are always trusted
        assert!(is_trusted_ifeo_source_path(
            Path::new(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(portable_dir),
        ));
        // Co-located exe_dir and exe_dir\MacTaskMgr are trusted outside temp/public
        assert!(is_trusted_ifeo_source_path(
            Path::new(r"D:\Apps\MacDock\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(portable_dir),
        ));
        assert!(is_trusted_ifeo_source_path(
            Path::new(r"D:\Apps\MacDock\MacTaskMgr\MacTaskMgr.exe"),
            &pf_roots,
            Some(portable_dir),
        ));
        // Arbitrary user-supplied path outside exe_dir / Program Files is rejected
        assert!(!is_trusted_ifeo_source_path(
            Path::new(r"C:\Users\attacker\Downloads\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(portable_dir),
        ));
        // Nested arbitrary subdir under exe_dir is rejected
        assert!(!is_trusted_ifeo_source_path(
            Path::new(r"D:\Apps\MacDock\untrusted\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(portable_dir),
        ));
        // Temp and Public directories are rejected even if exe_dir is there
        assert!(!is_trusted_ifeo_source_path(
            Path::new(r"C:\Users\alice\AppData\Local\Temp\MacDock\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(temp_dir),
        ));
        assert!(!is_trusted_ifeo_source_path(
            Path::new(r"C:\Users\Public\MacDock\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(Path::new(r"C:\Users\Public\MacDock")),
        ));
        // UNC / verbatim UNC rejected
        assert!(!is_trusted_ifeo_source_path(
            Path::new(r"\\?\UNC\evil\share\macdock-ifeo-shim.exe"),
            &pf_roots,
            Some(portable_dir),
        ));
    }

    #[test]
    fn takeover_op_guard_prevents_concurrent_uac_spawns() {
        let g = try_begin_takeover_op().expect("first acquire should succeed");
        assert!(try_begin_takeover_op().is_none(), "second concurrent acquire must be blocked");
        drop(g);
        let g2 = try_begin_takeover_op().expect("acquire after drop should succeed");
        drop(g2);
    }

    #[test]
    fn parse_flag_value_supports_equals_and_next_arg() {
        let args = vec![
            "MacDock.exe".to_string(),
            "--enable-ifeo".to_string(),
            "--manifest-dir=D:\\Data\\MacDock".to_string(),
            "--shim-src".to_string(),
            "D:\\Bin\\macdock-ifeo-shim.exe".to_string(),
        ];
        assert_eq!(
            parse_flag_value(&args, "--manifest-dir").as_deref(),
            Some(r"D:\Data\MacDock")
        );
        assert_eq!(
            parse_flag_value(&args, "--shim-src").as_deref(),
            Some(r"D:\Bin\macdock-ifeo-shim.exe")
        );
        assert_eq!(parse_flag_value(&args, "--taskmgr-src"), None);
    }

    #[test]
    fn quote_cli_arg_doubles_trailing_backslashes_and_rejects_quotes() {
        assert_eq!(quote_cli_arg(r"C:\Dir").unwrap(), r#""C:\Dir""#);
        assert_eq!(quote_cli_arg(r"C:\").unwrap(), r#""C:\\""#);
        assert_eq!(quote_cli_arg(r"C:\Dir\\").unwrap(), r#""C:\Dir\\\\""#);
        assert!(quote_cli_arg("C:\\Bad\"Dir").is_err());
        assert!(quote_cli_arg("C:\\Bad\nDir").is_err());
    }

    #[test]
    fn validate_local_source_exe_rejects_unc_traversal_and_wrong_name() {
        assert!(validate_local_source_exe(Path::new(r"\\evil\share\MacTaskMgr.exe"), TASKMGR_EXE_NAME).is_err());
        assert!(validate_local_source_exe(Path::new(r"C:\Foo\..\MacTaskMgr.exe"), TASKMGR_EXE_NAME).is_err());
        assert!(validate_local_source_exe(Path::new(r"C:\Windows\notepad.exe"), TASKMGR_EXE_NAME).is_err());
    }

    #[test]
    fn explorer_disable_flow_rejects_pending_snapshots_and_surfaces_cleanup_errors() {
        let mut report = macdock_ipc::ExplorerL2DisableReport {
            manifest_restored: 4,
            manifest_remaining: 2,
            cleared_directory: false,
            cleared_drive: false,
        };
        let err = check_explorer_l2_disable_result(Ok(report.clone())).unwrap_err();
        assert!(err.contains("2 项") && err.contains("--disable-explorer-l2"));
        report.manifest_remaining = 0;
        assert_eq!(check_explorer_l2_disable_result(Ok(report.clone())).unwrap(), report);
        let failed = macdock_ipc::ExplorerL2Error::RegistryWriteFailed("DelegateExecute".into());
        let err = check_explorer_l2_disable_result(Err(failed)).unwrap_err();
        assert!(err.contains("DelegateExecute"));
    }

    #[test]
    fn takeover_cli_returns_failure_on_invalid_directory_before_any_system_changes() {
        let disable = ["--disable-explorer-l2", "--manifest-dir=relative"].map(str::to_string);
        let sync = ["--sync-nilesoft", "--nilesoft-src=relative", "--nilesoft-dst=relative"]
            .map(str::to_string);
        assert_eq!(handle_cli_args(&disable), Some(1));
        assert_eq!(handle_cli_args(&sync), Some(1));
    }

    #[test]
    fn find_ifeo_shim_exe_in_checks_colocated_sibling_and_program_files() {
        let root = std::env::temp_dir().join(format!("macdock_takeover_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dock_dir = root.join("MacDock-v0.1.0-portable");
        let pf_dir = root.join("ProgramFilesMacDock");
        fs::create_dir_all(&dock_dir).unwrap();
        fs::create_dir_all(&pf_dir).unwrap();

        let pf_shim = pf_dir.join(SHIM_EXE_NAME);
        fs::write(&pf_shim, b"pf").unwrap();
        assert_eq!(find_ifeo_shim_exe_in(&dock_dir, None, &pf_dir), Some(pf_shim));

        let colocated = dock_dir.join(SHIM_EXE_NAME);
        fs::write(&colocated, b"local").unwrap();
        assert_eq!(find_ifeo_shim_exe_in(&dock_dir, None, &pf_dir), Some(colocated));

        let _ = fs::remove_dir_all(&root);
    }

    fn nilesoft_test_dirs(case: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("macdock_nilesoft_{case}_{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let src = root.join("src_nilesoft");
        let dst = root.join("dst_nilesoft");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(dst.join("imports")).unwrap();

        fs::write(src.join("shell.nss"), b"new_shell").unwrap();
        fs::write(src.join("theme.nss"), b"new_theme").unwrap();
        fs::write(src.join("modify.nss"), b"new_modify").unwrap();
        fs::write(src.join("archive.nss"), b"new_archive").unwrap();

        fs::write(dst.join("shell.nss"), b"orig_shell").unwrap();
        fs::write(dst.join("imports").join("theme.nss"), b"orig_theme").unwrap();
        (root, src, dst)
    }

    #[test]
    fn sync_nilesoft_presets_direct_rejects_untrusted_target_before_any_mutation() {
        let root = std::env::temp_dir().join(format!("macdock_nilesoft_untrusted_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src_nilesoft");
        let dst = root.join("untrusted_dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        for name in NILESOFT_PRESET_FILES {
            fs::write(src.join(name), b"preset").unwrap();
        }
        let err = sync_nilesoft_presets_direct(&src, &dst).unwrap_err();
        assert!(err.contains("Program Files"), "unexpected error: {err}");
        assert!(!dst.join("imports").exists(), "imports dir must not be created on rejected dst");
        assert!(!dst.join(".macdock-nilesoft.lock").exists(), "lock file must not be created");
        assert!(!dst.join("shell.nss").exists(), "shell.nss must not be written");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_nilesoft_presets_direct_writes_files_and_backs_up_originals_once() {
        let (root, src, dst) = nilesoft_test_dirs("success");
        sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root)).unwrap();
        assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"new_shell");
        assert_eq!(fs::read(dst.join("shell.nss.macdock.bak")).unwrap(), b"orig_shell");
        assert_eq!(fs::read(dst.join("imports").join("theme.nss")).unwrap(), b"new_theme");
        assert_eq!(
            fs::read(dst.join("imports").join("theme.nss.macdock.bak")).unwrap(),
            b"orig_theme"
        );
        assert_eq!(fs::read(dst.join("imports").join("modify.nss")).unwrap(), b"new_modify");
        assert_eq!(fs::read(dst.join("imports").join("archive.nss")).unwrap(), b"new_archive");

        // Second sync must NOT overwrite the first original backup.
        fs::write(src.join("shell.nss"), b"newer_shell").unwrap();
        sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root)).unwrap();
        assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"newer_shell");
        assert_eq!(fs::read(dst.join("shell.nss.macdock.bak")).unwrap(), b"orig_shell");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_nilesoft_stops_on_unreadable_original_or_invalid_backup() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_WRITE};

        let (root, src, dst) = nilesoft_test_dirs("backup");
        let shell = dst.join("shell.nss");
        let backup = dst.join("shell.nss.macdock.bak");
        // Permit replacement but prevent reading the original for the backup.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_DELETE | FILE_SHARE_WRITE).0)
            .open(&shell)
            .unwrap();
        let result = sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root));
        drop(lock);
        assert!(result.unwrap_err().contains("shell.nss"));
        assert!(!backup.exists());
        assert_eq!(fs::read(&shell).unwrap(), b"orig_shell");

        fs::create_dir(&backup).unwrap();
        let err = sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root)).unwrap_err();
        assert!(err.contains("shell.nss.macdock.bak"));
        assert_eq!(fs::read(&shell).unwrap(), b"orig_shell");
        assert_eq!(fs::read(dst.join("imports/theme.nss")).unwrap(), b"orig_theme");
        assert!(!dst.join("imports/modify.nss").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_nilesoft_checks_all_sources_and_imports_before_replacing_shell() {
        let (root, src, dst) = nilesoft_test_dirs("preflight");
        fs::remove_file(src.join("archive.nss")).unwrap();
        assert!(sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root)).is_err());
        assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"orig_shell");
        assert_eq!(fs::read(dst.join("imports/theme.nss")).unwrap(), b"orig_theme");

        fs::write(src.join("archive.nss"), b"new_archive").unwrap();
        fs::rename(dst.join("imports"), root.join("old_imports")).unwrap();
        fs::write(dst.join("imports"), b"file").unwrap();
        assert!(sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root)).is_err());
        assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"orig_shell");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_nilesoft_rolls_back_this_attempt_including_new_imports() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let (root, src, dst) = nilesoft_test_dirs("rollback");
        let imports = dst.join("imports");
        let first_backup = imports.join("theme.nss.macdock.bak");
        fs::write(&first_backup, b"first_theme").unwrap();
        fs::write(imports.join("archive.nss"), b"orig_archive").unwrap();

        for target in [imports.join("archive.nss"), dst.join("shell.nss")] {
            // Reading for preflight is allowed. Only the atomic replacement fails.
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&target)
                .unwrap();
            let result = sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root));
            drop(lock);
            assert!(result.unwrap_err().starts_with(&format!("写入 {} 失败", target.display())));
            assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"orig_shell");
            assert_eq!(fs::read(imports.join("theme.nss")).unwrap(), b"orig_theme");
            assert_eq!(fs::read(&first_backup).unwrap(), b"first_theme");
            assert!(!imports.join("modify.nss").exists());
            assert_eq!(fs::read(imports.join("archive.nss")).unwrap(), b"orig_archive");
        }
        sync_nilesoft_presets_direct_in(&src, &dst, std::slice::from_ref(&root)).unwrap();
        assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"new_shell");
        assert_eq!(fs::read(&first_backup).unwrap(), b"first_theme");
        let _ = fs::remove_dir_all(&root);
    }
}
