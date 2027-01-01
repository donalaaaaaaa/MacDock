//! L2 System Takeover orchestration for MacDock:
//! - Task Manager L2 (HKLM IFEO): enforces ACL-protected `C:\Program Files\MacDock\` deployment
//!   via UAC self-elevation, atomic binary sync (`macdock-ifeo-shim.exe` + `MacTaskMgr.exe`),
//!   and dual-view rollback via `macdock_ipc::ifeo`.
//! - Explorer L2 (HKCU Directory/Drive): zero-elevation toggle targeting standalone non-portable
//!   `MacExplorer.exe` via `macdock_ipc::explorer_l2`.
//! - Right-click submenu (`系统接管`), CLI commands, and emergency full restore.

use std::fs;
use std::mem::size_of;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, HWND, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, MessageBoxW, HMENU, MB_ICONERROR, MB_ICONINFORMATION,
    MB_OK, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SW_HIDE,
};

use crate::{config, find_companion_exe_in, find_macexplorer_exe, find_mactaskmgr_exe};

pub const CMD_TOGGLE_IFEO_L2: u32 = 210;
pub const CMD_TOGGLE_EXPLORER_L2: u32 = 211;
pub const CMD_SYNC_IFEO_FILES: u32 = 212;
pub const CMD_SYNC_NILESOFT: u32 = 213;

const ERROR_CANCELLED: u32 = 1223;
const IFEO_SUBDIR_NAME: &str = "MacDock";
const SHIM_EXE_NAME: &str = "macdock-ifeo-shim.exe";
const TASKMGR_EXE_NAME: &str = "MacTaskMgr.exe";
const EXPLORER_EXE_NAME: &str = "MacExplorer.exe";

static DEPLOY_SEQ: AtomicU64 = AtomicU64::new(0);

#[link(name = "shell32")]
extern "system" {
    fn IsUserAnAdmin() -> i32;
}

pub fn is_elevated() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn is_reparse_point(path: &Path) -> bool {
    let w = wide_z(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

pub fn program_files_install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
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

pub fn find_ifeo_shim_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let env_ov = std::env::var("MACDOCK_IFEO_SHIM_EXE").ok();
    find_ifeo_shim_exe_in(&dir, env_ov.as_deref(), &program_files_install_dir())
}

pub fn validate_local_source_exe(path: &Path, expected_file_name: &str) -> Result<PathBuf, String> {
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
    if is_reparse_point(path) {
        return Err(format!("拒绝从符号链接/重解析点部署：{}", path.display()));
    }
    if let Some(parent) = path.parent() {
        if is_reparse_point(parent) {
            return Err(format!("拒绝从重解析点目录部署：{}", parent.display()));
        }
    }
    Ok(path.to_path_buf())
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
    if path.exists() && is_reparse_point(path) {
        return Err(format!("目录不能是符号链接或联接点：{}", path.display()));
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

pub fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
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

    let w_verb = wide_z("runas");
    let w_file = wide_z(exe_clean);
    let w_params = wide_z(params);

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: HWND::default(),
        lpVerb: PCWSTR(w_verb.as_ptr()),
        lpFile: PCWSTR(w_file.as_ptr()),
        lpParameters: PCWSTR(w_params.as_ptr()),
        lpDirectory: PCWSTR::null(),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    unsafe {
        if ShellExecuteExW(&mut sei).is_err() {
            let err = GetLastError().0;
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
    if is_reparse_point(parent) {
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

fn enable_ifeo_elevated(
    manifest_dir: &Path,
    shim_src: &Path,
    taskmgr_src: &Path,
) -> Result<PathBuf, String> {
    if !is_elevated() {
        return Err("修改 HKLM IFEO 需要管理员权限".into());
    }

    let manifest_dir = validate_safe_dir_arg(manifest_dir)?;
    let shim_src = validate_local_source_exe(shim_src, SHIM_EXE_NAME)?;
    let taskmgr_src = validate_local_source_exe(taskmgr_src, TASKMGR_EXE_NAME)?;

    let install_dir = program_files_install_dir();
    if let Some(pf_root) = install_dir.parent() {
        if is_reparse_point(pf_root) {
            return Err(format!("Program Files 根目录异常（重解析点）：{}", pf_root.display()));
        }
    }
    if install_dir.exists() && is_reparse_point(&install_dir) {
        return Err(format!("目标安装目录不能是符号链接：{}", install_dir.display()));
    }
    fs::create_dir_all(&install_dir)
        .map_err(|e| format!("创建 {} 失败：{e}", install_dir.display()))?;
    if is_reparse_point(&install_dir) {
        return Err(format!("目标安装目录不能是符号链接：{}", install_dir.display()));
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

pub fn enable_ifeo_flow(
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

    let manifest_dir = validate_safe_dir_arg(&manifest_dir)?;
    let shim_src = validate_local_source_exe(&shim_src, SHIM_EXE_NAME)?;
    let taskmgr_src = validate_local_source_exe(&taskmgr_src, TASKMGR_EXE_NAME)?;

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

pub fn disable_ifeo_flow(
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
        if rep.needs_elevation || macdock_ipc::ifeo::is_taskmgr_ifeo_enabled() {
            return Err(format!(
                "任务管理器 IFEO 仍处于开启状态，请双击导入 {}",
                macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME
            ));
        }
        return Ok(rep);
    }

    if !macdock_ipc::ifeo::is_taskmgr_ifeo_enabled() {
        // Nothing active in HKLM; clean up any stale manifest entry locally without UAC.
        return macdock_ipc::ifeo::disable_taskmgr_ifeo(&mpath)
            .map_err(|e| format!("清理任务管理器 IFEO 记录失败：{e}"));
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

pub fn enable_explorer_l2_flow(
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

pub fn disable_explorer_l2_flow(
    manifest_dir_override: Option<PathBuf>,
) -> Result<macdock_ipc::explorer_l2::ExplorerL2DisableReport, String> {
    let manifest_dir = manifest_dir_override
        .or_else(config::data_dir)
        .ok_or_else(|| "无法定位 MacDock 数据目录".to_string())?;
    let manifest_dir = validate_safe_dir_arg(&manifest_dir)?;
    let mpath = macdock_ipc::restore::RestoreManifest::manifest_path(&manifest_dir);
    macdock_ipc::explorer_l2::disable_explorer_l2(&mpath)
        .map_err(|e| format!("关闭双击文件夹/盘符接管失败：{e}"))
}

/// Emergency full L2 cleanup triggered by `Ctrl+Alt+Shift+Q` or `--restore`.
/// Immediately clears zero-elevation Explorer L2 and elevates if needed to clear HKLM IFEO.
pub fn emergency_disable_all_l2(allow_elevate: bool, show_ui_errors: bool) {
    let mut errs: Vec<String> = Vec::new();
    if let Err(e) = disable_explorer_l2_flow(None) {
        errs.push(e);
    }
    if macdock_ipc::ifeo::is_taskmgr_ifeo_enabled() {
        if let Err(e) = disable_ifeo_flow(None, allow_elevate) {
            errs.push(format!(
                "{e}\n离线恢复文件：{}",
                macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME
            ));
        }
    }
    if !errs.is_empty() {
        let joined = errs.join("\n");
        eprintln!("WinBarA emergency L2 rollback notice:\n{joined}");
        if show_ui_errors {
            show_error_dialog("MacDock 紧急恢复提示", &joined);
        }
    }
}

const NILESOFT_IMPORT_FILES: &[&str] = &["theme.nss", "modify.nss", "archive.nss"];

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

pub fn find_nilesoft_install_dir() -> Option<PathBuf> {
    let mut roots = Vec::new();
    for key in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(v) = std::env::var_os(key).filter(|s| !s.is_empty()) {
            roots.push(PathBuf::from(v));
        }
    }
    if roots.is_empty() {
        roots.push(PathBuf::from(r"C:\Program Files"));
    }
    find_nilesoft_install_dir_in(&roots)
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
        .find(|d| d.is_dir() && !is_reparse_point(d) && d.join("shell.nss").is_file())
}

pub fn find_nilesoft_preset_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    find_nilesoft_preset_dir_in(&dir)
}

fn copy_nilesoft_file_with_backup(src: &Path, dst: &Path) -> Result<(), String> {
    if is_reparse_point(src) {
        return Err(format!("拒绝读取符号链接：{}", src.display()));
    }
    if dst.exists() && is_reparse_point(dst) {
        return Err(format!("拒绝覆盖符号链接：{}", dst.display()));
    }
    if let Some(parent) = dst.parent() {
        if is_reparse_point(parent) {
            return Err(format!("拒绝写入重解析点目录：{}", parent.display()));
        }
        fs::create_dir_all(parent).map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
    }
    if dst.is_file() {
        let bak = dst.with_extension("nss.macdock.bak");
        if !bak.exists() {
            let _ = fs::copy(dst, &bak);
        }
    }
    let data = fs::read(src).map_err(|e| format!("读取 {} 失败：{e}", src.display()))?;
    config::atomic_write_file(dst, &data)
        .map_err(|e| format!("写入 {} 失败：{e}", dst.display()))
}

fn sync_nilesoft_presets_direct(src_dir: &Path, dst_dir: &Path) -> Result<(), String> {
    let src_dir = validate_safe_dir_arg(src_dir)?;
    let dst_dir = validate_safe_dir_arg(dst_dir)?;
    if !src_dir.join("shell.nss").is_file() {
        return Err(format!("源预设目录缺少 shell.nss：{}", src_dir.display()));
    }
    copy_nilesoft_file_with_backup(&src_dir.join("shell.nss"), &dst_dir.join("shell.nss"))?;
    let imports_dst = dst_dir.join("imports");
    if imports_dst.exists() && is_reparse_point(&imports_dst) {
        return Err(format!("Nilesoft imports 目录是重解析点：{}", imports_dst.display()));
    }
    for name in NILESOFT_IMPORT_FILES {
        let s = src_dir.join(name);
        if s.is_file() {
            copy_nilesoft_file_with_backup(&s, &imports_dst.join(name))?;
        }
    }
    // Reload Nilesoft Shell silently if shell.exe is present in dst_dir.
    let shell_exe = dst_dir.join("shell.exe");
    if shell_exe.is_file() && !is_reparse_point(&shell_exe) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new(&shell_exe)
            .arg("-r")
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    Ok(())
}

pub fn sync_nilesoft_presets_flow(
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

    if is_elevated() {
        sync_nilesoft_presets_direct(&src_dir, &dst_dir)?;
        return Ok(dst_dir);
    }
    if !allow_elevate {
        return Err(format!("写入 {} 需要管理员权限", dst_dir.display()));
    }

    let mut parts = vec!["--sync-nilesoft".to_string(), "--no-elevate".to_string()];
    if config::is_portable_mode() {
        parts.push("--portable".to_string());
    }
    parts.push(format!("--nilesoft-src={}", quote_cli_arg(&src_dir.to_string_lossy())?));
    parts.push(format!("--nilesoft-dst={}", quote_cli_arg(&dst_dir.to_string_lossy())?));

    run_elevated_self(&parts.join(" "))?;
    Ok(dst_dir)
}

pub fn print_takeover_status() {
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

fn show_error_dialog(title: &str, body: &str) {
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
            let currently_on = macdock_ipc::ifeo::is_taskmgr_ifeo_enabled();
            // Run on a worker thread so the Dock message loop never freezes while UAC is displayed.
            std::thread::spawn(move || {
                let res = if currently_on {
                    disable_ifeo_flow(None, true).map(|_| ())
                } else {
                    enable_ifeo_flow(None, None, None, true)
                };
                if let Err(e) = res {
                    show_error_dialog("任务管理器 L2 接管", &e);
                }
            });
            true
        }
        CMD_SYNC_IFEO_FILES => {
            std::thread::spawn(move || {
                if let Err(e) = enable_ifeo_flow(None, None, None, true) {
                    show_error_dialog("同步任务管理器 IFEO 副本", &e);
                }
            });
            true
        }
        CMD_SYNC_NILESOFT => {
            std::thread::spawn(move || match sync_nilesoft_presets_flow(None, None, true) {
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
            });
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
    fn find_ifeo_shim_exe_in_checks_colocated_sibling_and_program_files() {
        let root = std::env::temp_dir().join(format!("macdock_takeover_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dock_dir = root.join("MacDock-v0.1.0-portable");
        let pf_dir = root.join("ProgramFilesMacDock");
        fs::create_dir_all(&dock_dir).unwrap();
        fs::create_dir_all(&pf_dir).unwrap();

        let pf_shim = pf_dir.join(SHIM_EXE_NAME);
        fs::write(&pf_shim, b"pf").unwrap();
        assert_eq!(find_ifeo_shim_exe_in(&dock_dir, None, &pf_dir), Some(pf_shim.clone()));

        let colocated = dock_dir.join(SHIM_EXE_NAME);
        fs::write(&colocated, b"local").unwrap();
        assert_eq!(find_ifeo_shim_exe_in(&dock_dir, None, &pf_dir), Some(colocated));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_nilesoft_presets_direct_writes_files_and_backs_up_originals_once() {
        let root = std::env::temp_dir().join(format!("macdock_nilesoft_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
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

        sync_nilesoft_presets_direct(&src, &dst).unwrap();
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
        sync_nilesoft_presets_direct(&src, &dst).unwrap();
        assert_eq!(fs::read(dst.join("shell.nss")).unwrap(), b"newer_shell");
        assert_eq!(fs::read(dst.join("shell.nss.macdock.bak")).unwrap(), b"orig_shell");

        let _ = fs::remove_dir_all(&root);
    }
}
