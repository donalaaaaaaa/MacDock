//! Safe L2 IFEO (Image File Execution Options) Task Manager takeover & atomic recovery.
//!
//! Security invariants:
//! 1. **Privilege-Escalation Guard**: Refuses to register HKLM IFEO pointing to any user-writable
//!    profile directory (`%LOCALAPPDATA%`, `%APPDATA%`, `%TEMP%`, `%USERPROFILE%`, `C:\Users\...`).
//!    Requires an ACL-protected system install directory (e.g. `C:\Program Files\MacDock\macdock-ifeo-shim.exe`).
//! 2. **Write-Ahead Dual-View Snapshot**: Records both 64-bit (`RegView::Native64`) and 32-bit
//!    (`RegView::Wow6432`) `Debugger` baselines into `RestoreManifest` (`tag = "taskmgr_ifeo"`)
//!    atomically on disk BEFORE mutating HKLM.
//! 3. **Atomic Dual-View Cleanup & Offline Recovery**: `disable_taskmgr_ifeo` cleans both 64-bit and
//!    `WOW6432Node` views, and `generate_offline_recovery_reg()` produces a standalone `.reg` file
//!    capable of removing `Debugger` from both views in Safe Mode or WinRE.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use windows::core::GUID;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Profile, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86,
    FOLDERID_Public, FOLDERID_RoamingAppData, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG,
};

use crate::restore::{
    encode_reg_utf16le_bom, format_reg_sz_escaped, has_reparse_point_in_chain,
    is_allowed_restore_target, read_reg_value, write_file_atomic_no_reparse, write_reg_value,
    FileLock, RegEntrySnapshot, RegRoot, RegValue, RegView, RestoreManifest,
};

pub(crate) const TASKMGR_IFEO_SUBKEY: &str =
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe";
pub(crate) const IFEO_DEBUGGER_VALUE: &str = "Debugger";
pub(crate) const IFEO_MANIFEST_TAG: &str = "taskmgr_ifeo";
pub const OFFLINE_RECOVERY_REG_FILENAME: &str = "恢复原生任务管理器_IFEO.reg";

const BOTH_VIEWS: [RegView; 2] = [RegView::Native64, RegView::Wow6432];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IfeoError {
    UnsafeShimPath(String),
    ShimNotFound(PathBuf),
    ManifestIo(String),
    RegistryAccessDenied(String),
    RegistryWriteFailed(String),
}

impl fmt::Display for IfeoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IfeoError::UnsafeShimPath(msg) => write!(f, "IFEO shim path rejected: {msg}"),
            IfeoError::ShimNotFound(p) => write!(f, "IFEO shim binary does not exist: {}", p.display()),
            IfeoError::ManifestIo(msg) => write!(f, "Failed to persist restore manifest: {msg}"),
            IfeoError::RegistryAccessDenied(msg) => {
                write!(f, "Administrator elevation required to modify HKLM IFEO: {msg}")
            }
            IfeoError::RegistryWriteFailed(msg) => write!(f, "HKLM IFEO registry write failed: {msg}"),
        }
    }
}

impl std::error::Error for IfeoError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IfeoStatus {
    pub native64: RegValue,
    pub wow6432: RegValue,
}

impl IfeoStatus {
    fn value_is_macdock(val: &RegValue) -> bool {
        match val {
            RegValue::Sz(s) | RegValue::ExpandSz(s) => {
                let lower = s.to_ascii_lowercase();
                lower.contains("macdock-ifeo-shim") || lower.contains("mactaskmgr")
            }
            _ => false,
        }
    }

    pub fn is_macdock_active(&self) -> bool {
        Self::value_is_macdock(&self.native64) || Self::value_is_macdock(&self.wow6432)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IfeoDisableReport {
    pub manifest_restored: usize,
    pub manifest_remaining: usize,
    pub cleared_native64: bool,
    pub cleared_wow6432: bool,
    pub needs_elevation: bool,
}

/// Abstract registry backend so unit tests can thoroughly verify dual-view enable/rollback/disable
/// transactions without ever touching live HKLM on the host machine.
trait RegBackend {
    fn read(&self, root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue;
    fn write(&mut self, root: RegRoot, view: RegView, subkey: &str, value_name: &str, val: &RegValue) -> bool;
}

struct LiveWindowsReg;

impl RegBackend for LiveWindowsReg {
    fn read(&self, root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue {
        read_reg_value(root, view, subkey, value_name)
    }

    fn write(&mut self, root: RegRoot, view: RegView, subkey: &str, value_name: &str, val: &RegValue) -> bool {
        write_reg_value(root, view, subkey, value_name, val)
    }
}

fn normalize_windows_path_lower(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

fn is_under_root(norm_path: &str, norm_root: &str) -> bool {
    if norm_root.is_empty() {
        return false;
    }
    if norm_path == norm_root {
        return true;
    }
    norm_path
        .strip_prefix(norm_root)
        .is_some_and(|rest| rest.starts_with('\\'))
}

fn known_folder_path(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const _));
        s.filter(|p| !p.trim().is_empty()).map(PathBuf::from)
    }
}

/// Resolve ACL-protected Program Files trust roots exclusively from OS Known Folders
/// (`FOLDERID_ProgramFiles`, `FOLDERID_ProgramFilesX86`) rather than caller-mutable
/// environment variables (`ProgramFiles`, `ProgramW6432`).
fn default_allowed_program_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for id in [&FOLDERID_ProgramFiles, &FOLDERID_ProgramFilesX86] {
        if let Some(p) = known_folder_path(id) {
            if !roots.iter().any(|existing: &PathBuf| {
                normalize_windows_path_lower(existing) == normalize_windows_path_lower(&p)
            }) {
                roots.push(p);
            }
        }
    }
    if roots.is_empty() {
        roots.push(PathBuf::from(r"C:\Program Files"));
        roots.push(PathBuf::from(r"C:\Program Files (x86)"));
    }
    roots
}

fn default_denied_user_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for id in [
        &FOLDERID_LocalAppData,
        &FOLDERID_RoamingAppData,
        &FOLDERID_Profile,
        &FOLDERID_Public,
    ] {
        if let Some(p) = known_folder_path(id) {
            roots.push(p);
        }
    }
    for key in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "TEMP", "TMP", "PUBLIC"] {
        if let Some(v) = std::env::var_os(key) {
            let p = PathBuf::from(v);
            if !p.as_os_str().is_empty() {
                roots.push(p);
            }
        }
    }
    roots
}

/// Validates that `shim_path` points to an `.exe` located inside an ACL-protected directory
/// (e.g. `C:\Program Files\MacDock\macdock-ifeo-shim.exe`) and NEVER inside user-writable
/// directories (`%LOCALAPPDATA%`, `%APPDATA%`, `%TEMP%`, `%USERPROFILE%`, `\Users\...`).
pub fn validate_ifeo_shim_path(shim_path: &Path) -> Result<PathBuf, IfeoError> {
    let allowed = default_allowed_program_roots();
    let denied = default_denied_user_roots();
    validate_shim_path_with_roots(shim_path, &allowed, &denied)
}

fn path_is_under_any_root(norm_path: &str, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| {
        let r_norm = normalize_windows_path_lower(root);
        if !r_norm.is_empty() && norm_path != r_norm && is_under_root(norm_path, &r_norm) {
            return true;
        }
        if let Ok(canon_root) = fs::canonicalize(root) {
            let c_norm = normalize_windows_path_lower(&canon_root);
            if !c_norm.is_empty() && norm_path != c_norm && is_under_root(norm_path, &c_norm) {
                return true;
            }
        }
        false
    })
}

fn path_is_in_any_denied_root(norm_path: &str, denied_roots: &[PathBuf]) -> Option<PathBuf> {
    for denied in denied_roots {
        let d_norm = normalize_windows_path_lower(denied);
        if is_under_root(norm_path, &d_norm) {
            return Some(denied.clone());
        }
        if let Ok(canon_denied) = fs::canonicalize(denied) {
            let cd_norm = normalize_windows_path_lower(&canon_denied);
            if is_under_root(norm_path, &cd_norm) {
                return Some(denied.clone());
            }
        }
    }
    None
}

fn validate_shim_path_with_roots(
    shim_path: &Path,
    allowed_roots: &[PathBuf],
    denied_roots: &[PathBuf],
) -> Result<PathBuf, IfeoError> {
    let raw = shim_path.to_string_lossy();
    if raw.is_empty() {
        return Err(IfeoError::UnsafeShimPath("path is empty".into()));
    }
    if raw.chars().any(|c| c.is_control() || c == '"') {
        return Err(IfeoError::UnsafeShimPath(
            "path contains forbidden quotes or control characters".into(),
        ));
    }
    let stripped_raw = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if stripped_raw
        .chars()
        .enumerate()
        .any(|(idx, c)| matches!(c, '?' | '*' | '<' | '>' | '|') || (c == ':' && idx != 1))
    {
        return Err(IfeoError::UnsafeShimPath(
            "path contains forbidden NTFS wildcard, stream, or redirection characters".into(),
        ));
    }
    let lower_stripped = stripped_raw.to_ascii_lowercase();
    if lower_stripped.contains(".exe ") || lower_stripped.contains(".exe\t") {
        return Err(IfeoError::UnsafeShimPath(
            "path must not contain command-line arguments after .exe".into(),
        ));
    }
    if raw.starts_with("//") {
        return Err(IfeoError::UnsafeShimPath(
            "UNC network paths are forbidden for HKLM IFEO".into(),
        ));
    }
    if raw.starts_with(r"\\") {
        let lower = raw.to_ascii_lowercase();
        if !lower.starts_with(r"\\?\") || lower.starts_with(r"\\?\unc\") {
            return Err(IfeoError::UnsafeShimPath(
                "UNC network paths are forbidden for HKLM IFEO".into(),
            ));
        }
    }
    if !shim_path.is_absolute() {
        return Err(IfeoError::UnsafeShimPath(
            "shim path must be an absolute Windows path".into(),
        ));
    }
    for comp in shim_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(IfeoError::UnsafeShimPath(
                "path traversal ('..') is forbidden for HKLM IFEO".into(),
            ));
        }
    }

    let is_exe = shim_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(IfeoError::UnsafeShimPath("IFEO shim target must be a .exe binary".into()));
    }

    let norm = normalize_windows_path_lower(shim_path);

    // Block generic \users\ or \temp\ segments regardless of environment variable overrides.
    if norm.contains(r"\users\") || norm.contains(r"\appdata\") || norm.contains(r"\temp\") {
        return Err(IfeoError::UnsafeShimPath(format!(
            "user-writable profile or temp directory is forbidden to prevent local privilege escalation: {}",
            shim_path.display()
        )));
    }

    if let Some(denied) = path_is_in_any_denied_root(&norm, denied_roots) {
        return Err(IfeoError::UnsafeShimPath(format!(
            "path is inside user-writable directory ({}) and forbidden for HKLM IFEO: {}",
            denied.display(),
            shim_path.display()
        )));
    }

    if !path_is_under_any_root(&norm, allowed_roots) {
        return Err(IfeoError::UnsafeShimPath(format!(
            "HKLM IFEO shim must reside inside an ACL-protected Program Files directory (e.g. C:\\Program Files\\MacDock\\macdock-ifeo-shim.exe), got: {}",
            shim_path.display()
        )));
    }

    // Where the path exists on disk, reject NTFS symlinks/junctions anywhere in the ancestor chain
    // and re-validate the canonical target.
    if fs::symlink_metadata(shim_path).is_ok() {
        if has_reparse_point_in_chain(shim_path) {
            return Err(IfeoError::UnsafeShimPath(format!(
                "IFEO shim binary or ancestor directory must not be a symlink or junction: {}",
                shim_path.display()
            )));
        }
        let canon = fs::canonicalize(shim_path).map_err(|e| {
            IfeoError::UnsafeShimPath(format!(
                "failed to canonicalize IFEO shim path {}: {e}",
                shim_path.display()
            ))
        })?;
        let canon_raw = canon.to_string_lossy();
        if canon_raw.to_ascii_lowercase().starts_with(r"\\?\unc\") {
            return Err(IfeoError::UnsafeShimPath(
                "canonical IFEO shim path resolves to forbidden UNC share".into(),
            ));
        }
        let canon_is_exe = canon
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !canon_is_exe {
            return Err(IfeoError::UnsafeShimPath(
                "canonical IFEO shim target must be a .exe binary".into(),
            ));
        }
        let canon_norm = normalize_windows_path_lower(&canon);
        if canon_norm.contains(r"\users\")
            || canon_norm.contains(r"\appdata\")
            || canon_norm.contains(r"\temp\")
        {
            return Err(IfeoError::UnsafeShimPath(format!(
                "canonical IFEO shim resolves inside user-writable directory: {}",
                canon.display()
            )));
        }
        if let Some(denied) = path_is_in_any_denied_root(&canon_norm, denied_roots) {
            return Err(IfeoError::UnsafeShimPath(format!(
                "canonical IFEO shim resolves inside user-writable directory ({}): {}",
                denied.display(),
                canon.display()
            )));
        }
        if !path_is_under_any_root(&canon_norm, allowed_roots) {
            return Err(IfeoError::UnsafeShimPath(format!(
                "canonical IFEO shim resolves outside ACL-protected Program Files directory: {}",
                canon.display()
            )));
        }
    }

    let clean_str = raw.replace('/', "\\");
    let clean_str = clean_str.strip_prefix(r"\\?\").unwrap_or(&clean_str);
    Ok(PathBuf::from(clean_str))
}

/// Validates a `previous` IFEO `Debugger` registry value read from `restore_manifest.json`.
/// Because `restore_manifest.json` lives in a user-writable directory, an attacker could tamper
/// with `previous` to inject an arbitrary binary path into HKLM when rollback runs elevated.
/// Any non-`Absent` value that does not resolve to an ACL-protected `.exe` path is cleared to
/// `RegValue::Absent`.
pub(crate) fn sanitize_ifeo_previous_value(val: &RegValue) -> RegValue {
    let allowed = default_allowed_program_roots();
    let denied = default_denied_user_roots();
    sanitize_ifeo_previous_value_with_roots(val, &allowed, &denied)
}

fn sanitize_ifeo_previous_value_with_roots(
    val: &RegValue,
    allowed_roots: &[PathBuf],
    denied_roots: &[PathBuf],
) -> RegValue {
    match val {
        RegValue::Absent => RegValue::Absent,
        RegValue::Sz(raw) => {
            if IfeoStatus::value_is_macdock(val) {
                return RegValue::Absent;
            }
            let candidate = if raw.starts_with('"') || raw.ends_with('"') {
                match raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                    Some(unquoted) => unquoted,
                    None => return RegValue::Absent,
                }
            } else {
                raw.as_str()
            };
            if validate_shim_path_with_roots(Path::new(candidate), allowed_roots, denied_roots)
                .is_ok()
            {
                RegValue::Sz(raw.clone())
            } else {
                RegValue::Absent
            }
        }
        // Reject REG_EXPAND_SZ (e.g. %TEMP%\evil.exe) and REG_DWORD for HKLM IFEO Debugger.
        RegValue::ExpandSz(_) | RegValue::Dword(_) => RegValue::Absent,
    }
}

fn enable_with_backend<R: RegBackend>(
    backend: &mut R,
    shim_path: &Path,
    manifest_path: &Path,
    allowed_roots: &[PathBuf],
    denied_roots: &[PathBuf],
    require_file_exists: bool,
) -> Result<(), IfeoError> {
    let validated = validate_shim_path_with_roots(shim_path, allowed_roots, denied_roots)?;
    if require_file_exists && !validated.is_file() {
        return Err(IfeoError::ShimNotFound(validated));
    }

    // 1. Write-ahead transactional snapshot of BOTH 64-bit and WOW6432Node views BEFORE mutating HKLM.
    let _lock = FileLock::acquire(manifest_path);
    let mut manifest = RestoreManifest::load(manifest_path);
    let prior_entry_count = manifest.entries.len();
    for view in BOTH_VIEWS {
        let prev_raw = backend.read(RegRoot::Hklm, view, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE);
        // Never snapshot MacDock's own IFEO shim as the pre-MacDock baseline (e.g. after a lost manifest).
        let prev = if IfeoStatus::value_is_macdock(&prev_raw) {
            RegValue::Absent
        } else {
            prev_raw
        };
        manifest.record_once(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.to_string(),
            root: RegRoot::Hklm,
            view,
            subkey: TASKMGR_IFEO_SUBKEY.to_string(),
            value_name: IFEO_DEBUGGER_VALUE.to_string(),
            previous: prev,
        });
    }
    manifest
        .save_atomic(manifest_path)
        .map_err(|e| IfeoError::ManifestIo(e.to_string()))?;

    // 2. Write quoted shim path to 64-bit view, then 32-bit WOW6432Node view.
    let debugger_val = RegValue::Sz(format!("\"{}\"", validated.display()));
    if !backend.write(
        RegRoot::Hklm,
        RegView::Native64,
        TASKMGR_IFEO_SUBKEY,
        IFEO_DEBUGGER_VALUE,
        &debugger_val,
    ) {
        if manifest.entries.len() > prior_entry_count {
            manifest.entries.truncate(prior_entry_count);
            let _ = manifest.save_atomic(manifest_path);
        }
        return Err(IfeoError::RegistryAccessDenied(
            "failed to write 64-bit HKLM IFEO Debugger value".into(),
        ));
    }

    if !backend.write(
        RegRoot::Hklm,
        RegView::Wow6432,
        TASKMGR_IFEO_SUBKEY,
        IFEO_DEBUGGER_VALUE,
        &debugger_val,
    ) {
        // Atomic rollback of 64-bit view if 32-bit view write failed
        let mut rolled_back_cleanly = false;
        if let Some(snap64) = manifest.entries.iter().find(|e| {
            e.tag == IFEO_MANIFEST_TAG
                && e.root == RegRoot::Hklm
                && e.view == RegView::Native64
                && e.subkey.eq_ignore_ascii_case(TASKMGR_IFEO_SUBKEY)
                && e.value_name.eq_ignore_ascii_case(IFEO_DEBUGGER_VALUE)
        }) {
            let safe_prev =
                sanitize_ifeo_previous_value_with_roots(&snap64.previous, allowed_roots, denied_roots);
            rolled_back_cleanly = backend.write(
                snap64.root,
                snap64.view,
                &snap64.subkey,
                &snap64.value_name,
                &safe_prev,
            ) && backend.read(
                snap64.root,
                snap64.view,
                &snap64.subkey,
                &snap64.value_name,
            ) == safe_prev;
        }
        if rolled_back_cleanly && manifest.entries.len() > prior_entry_count {
            manifest.entries.truncate(prior_entry_count);
            let _ = manifest.save_atomic(manifest_path);
        }
        let note = if rolled_back_cleanly {
            "rolled back 64-bit view"
        } else {
            "64-bit rollback could not be verified; manifest retained for retry"
        };
        return Err(IfeoError::RegistryWriteFailed(format!(
            "failed to write WOW6432Node HKLM IFEO Debugger value; {note}"
        )));
    }

    Ok(())
}

fn disable_with_backend<R: RegBackend>(
    backend: &mut R,
    manifest_path: &Path,
) -> Result<IfeoDisableReport, IfeoError> {
    let mut manifest_restored = 0usize;
    let mut manifest_remaining = 0usize;
    let mut needs_elevation = false;

    let _lock = FileLock::acquire(manifest_path);
    if manifest_path.is_file() {
        let mut manifest = RestoreManifest::load(manifest_path);
        let mut remaining = Vec::new();
        for entry in manifest.entries.drain(..).rev() {
            if entry.tag != IFEO_MANIFEST_TAG {
                remaining.push(entry);
                continue;
            }
            if !is_allowed_restore_target(entry.root, &entry.subkey, &entry.value_name)
                || entry.root != RegRoot::Hklm
                || !entry.subkey.eq_ignore_ascii_case(TASKMGR_IFEO_SUBKEY)
                || !entry.value_name.eq_ignore_ascii_case(IFEO_DEBUGGER_VALUE)
            {
                // Drop disallowed/tampered manifest entries instead of writing arbitrary registry keys.
                continue;
            }
            let safe_prev = sanitize_ifeo_previous_value(&entry.previous);
            let wrote = backend.write(
                entry.root,
                entry.view,
                &entry.subkey,
                &entry.value_name,
                &safe_prev,
            );
            let verified = wrote
                && backend.read(entry.root, entry.view, &entry.subkey, &entry.value_name)
                    == safe_prev;
            if verified {
                manifest_restored += 1;
            } else {
                manifest_remaining += 1;
                needs_elevation = true;
                remaining.push(entry);
            }
        }
        remaining.reverse();
        manifest.entries = remaining;
        manifest
            .save_atomic(manifest_path)
            .map_err(|e| IfeoError::ManifestIo(e.to_string()))?;
    }

    // Defensive cleanup of BOTH 64-bit and WOW6432Node views in case manifest was deleted or out of sync.
    let mut cleared_native64 = false;
    let mut cleared_wow6432 = false;
    for view in BOTH_VIEWS {
        let cur = backend.read(RegRoot::Hklm, view, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE);
        if IfeoStatus::value_is_macdock(&cur) {
            if backend.write(
                RegRoot::Hklm,
                view,
                TASKMGR_IFEO_SUBKEY,
                IFEO_DEBUGGER_VALUE,
                &RegValue::Absent,
            ) {
                match view {
                    RegView::Native64 => cleared_native64 = true,
                    RegView::Wow6432 => cleared_wow6432 = true,
                }
            } else {
                needs_elevation = true;
            }
        }
    }

    Ok(IfeoDisableReport {
        manifest_restored,
        manifest_remaining,
        cleared_native64,
        cleared_wow6432,
        needs_elevation,
    })
}

/// Safely enables Task Manager IFEO takeover in HKLM (both 64-bit and WOW6432Node views)
/// after validating the shim path is ACL-protected and persisting a write-ahead `RestoreManifest` snapshot.
pub fn enable_taskmgr_ifeo(shim_path: &Path, manifest_path: &Path) -> Result<(), IfeoError> {
    let allowed = default_allowed_program_roots();
    let denied = default_denied_user_roots();
    let mut reg = LiveWindowsReg;
    enable_with_backend(&mut reg, shim_path, manifest_path, &allowed, &denied, true)
}

/// Disables Task Manager IFEO takeover by replaying `RestoreManifest` (`tag = "taskmgr_ifeo"`)
/// and cleaning BOTH 64-bit and `WOW6432Node` HKLM IFEO `Debugger` values.
pub fn disable_taskmgr_ifeo(manifest_path: &Path) -> Result<IfeoDisableReport, IfeoError> {
    let mut reg = LiveWindowsReg;
    disable_with_backend(&mut reg, manifest_path)
}

/// Reads the current live 64-bit and WOW6432Node IFEO `Debugger` values for `taskmgr.exe`.
pub fn read_taskmgr_ifeo_status() -> IfeoStatus {
    IfeoStatus {
        native64: read_reg_value(RegRoot::Hklm, RegView::Native64, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
        wow6432: read_reg_value(RegRoot::Hklm, RegView::Wow6432, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
    }
}

/// Returns `true` if either the 64-bit or `WOW6432Node` HKLM IFEO `Debugger` for `taskmgr.exe`
/// currently points to MacDock (`macdock-ifeo-shim` or `mactaskmgr`).
pub fn is_taskmgr_ifeo_enabled() -> bool {
    read_taskmgr_ifeo_status().is_macdock_active()
}

/// Generates a standard Windows Registry Editor Version 5.00 (`.reg`) offline recovery file
/// that removes `"Debugger"` from BOTH 64-bit and `WOW6432Node` `taskmgr.exe` IFEO keys.
pub fn generate_offline_recovery_reg() -> String {
    let lines = [
        "Windows Registry Editor Version 5.00",
        "",
        "; MacDock Offline Recovery Script - Restore Native Windows Task Manager (IFEO)",
        "; Double-click (Administrator) or run `reg import` in Safe Mode / WinRE to remove IFEO takeover.",
        "",
        r"[HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe]",
        r#""Debugger"=-"#,
        "",
        r"[HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe]",
        r#""Debugger"=-"#,
        "",
    ];
    lines.join("\r\n")
}

/// Writes the offline IFEO recovery `.reg` script as UTF-16LE with BOM atomically to `path`,
/// rejecting reparse points.
pub fn write_offline_recovery_reg(path: &Path) -> std::io::Result<()> {
    let encoded = encode_reg_utf16le_bom(&generate_offline_recovery_reg());
    write_file_atomic_no_reparse(path, &encoded)
}

fn generate_offline_recovery_reg_from_manifest_with_roots(
    manifest: &RestoreManifest,
    allowed_roots: &[PathBuf],
    denied_roots: &[PathBuf],
) -> String {
    let mut lines: Vec<String> = vec![
        "Windows Registry Editor Version 5.00".to_string(),
        String::new(),
        "; MacDock Offline Recovery Script - Restore Pre-MacDock Task Manager (IFEO)".to_string(),
        "; Synchronized with RestoreManifest (tag = taskmgr_ifeo, Native64 + WOW6432Node).".to_string(),
        String::new(),
    ];
    let sections = [
        (
            RegView::Native64,
            r"[HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe]",
        ),
        (
            RegView::Wow6432,
            r"[HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe]",
        ),
    ];
    for (view, header) in sections {
        let prev = manifest
            .entries
            .iter()
            .find(|e| {
                e.tag == IFEO_MANIFEST_TAG
                    && e.root == RegRoot::Hklm
                    && e.view == view
                    && is_allowed_restore_target(e.root, &e.subkey, &e.value_name)
                    && e.subkey.eq_ignore_ascii_case(TASKMGR_IFEO_SUBKEY)
                    && e.value_name.eq_ignore_ascii_case(IFEO_DEBUGGER_VALUE)
            })
            .map(|e| sanitize_ifeo_previous_value_with_roots(&e.previous, allowed_roots, denied_roots))
            .unwrap_or(RegValue::Absent);
        lines.push(header.to_string());
        match prev {
            RegValue::Sz(s) => lines.push(format!("\"Debugger\"={}", format_reg_sz_escaped(&s))),
            _ => lines.push(r#""Debugger"=-"#.to_string()),
        }
        lines.push(String::new());
    }
    lines.join("\r\n")
}

/// Generates a Windows Registry Editor Version 5.00 (`.reg`) offline IFEO recovery script
/// synchronized with the sanitized `taskmgr_ifeo` baselines in `manifest`.
pub fn generate_offline_recovery_reg_from_manifest(manifest: &RestoreManifest) -> String {
    let allowed = default_allowed_program_roots();
    let denied = default_denied_user_roots();
    generate_offline_recovery_reg_from_manifest_with_roots(manifest, &allowed, &denied)
}

/// Writes the manifest-synchronized offline IFEO recovery `.reg` script as UTF-16LE with BOM
/// atomically to `path`, rejecting reparse points.
pub fn write_offline_recovery_reg_from_manifest(
    path: &Path,
    manifest: &RestoreManifest,
) -> std::io::Result<()> {
    let encoded = encode_reg_utf16le_bom(&generate_offline_recovery_reg_from_manifest(manifest));
    write_file_atomic_no_reparse(path, &encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MockReg {
        values: HashMap<(u8, u8, String, String), RegValue>,
        fail_wow6432_writes: bool,
        deny_all_writes: bool,
        ignore_writes: bool,
    }

    impl MockReg {
        fn key(root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> (u8, u8, String, String) {
            let r = match root {
                RegRoot::Hkcu => 0,
                RegRoot::Hklm => 1,
            };
            let v = match view {
                RegView::Native64 => 64,
                RegView::Wow6432 => 32,
            };
            (r, v, subkey.to_ascii_lowercase(), value_name.to_ascii_lowercase())
        }
    }

    impl RegBackend for MockReg {
        fn read(&self, root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue {
            self.values
                .get(&Self::key(root, view, subkey, value_name))
                .cloned()
                .unwrap_or(RegValue::Absent)
        }

        fn write(&mut self, root: RegRoot, view: RegView, subkey: &str, value_name: &str, val: &RegValue) -> bool {
            if self.deny_all_writes {
                return false;
            }
            if self.ignore_writes {
                return true;
            }
            if self.fail_wow6432_writes && view == RegView::Wow6432 {
                return false;
            }
            let k = Self::key(root, view, subkey, value_name);
            if matches!(val, RegValue::Absent) {
                self.values.remove(&k);
            } else {
                self.values.insert(k, val.clone());
            }
            true
        }
    }

    #[test]
    fn rejects_user_writable_and_unsafe_paths() {
        let allowed = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        let denied = vec![
            PathBuf::from(r"C:\Users\Alice\AppData\Local"),
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming"),
            PathBuf::from(r"C:\Users\Alice\AppData\Local\Temp"),
        ];

        let bad_paths = [
            r"C:\Users\Alice\AppData\Local\Programs\MacDock\macdock-ifeo-shim.exe",
            r"C:\Users\Alice\AppData\Roaming\MacDock\macdock-ifeo-shim.exe",
            r"C:\Users\Alice\AppData\Local\Temp\macdock-ifeo-shim.exe",
            r"C:\Users\Public\MacDock\macdock-ifeo-shim.exe",
            r"D:\Temp\macdock-ifeo-shim.exe",
            r"macdock-ifeo-shim.exe",
            r"C:\Program Files\MacDock\..\..\Users\Alice\macdock-ifeo-shim.exe",
            r"\\attacker\share\macdock-ifeo-shim.exe",
            r"C:\Program Files\MacDock\macdock-ifeo-shim.bat",
            r"C:\Program Files",
            r"C:\CustomWritableDir\macdock-ifeo-shim.exe",
        ];

        for p in bad_paths {
            let res = validate_shim_path_with_roots(Path::new(p), &allowed, &denied);
            assert!(
                matches!(res, Err(IfeoError::UnsafeShimPath(_))),
                "expected UnsafeShimPath for {p}, got {res:?}"
            );
        }

        // Also test live environment variables (%LOCALAPPDATA%, %APPDATA%, %TEMP%) via public validator
        for env_var in ["LOCALAPPDATA", "APPDATA", "TEMP"] {
            if let Some(dir) = std::env::var_os(env_var) {
                let candidate = PathBuf::from(dir).join("MacDock").join("macdock-ifeo-shim.exe");
                assert!(
                    matches!(validate_ifeo_shim_path(&candidate), Err(IfeoError::UnsafeShimPath(_))),
                    "expected live validator to reject %{env_var}% path: {}",
                    candidate.display()
                );
            }
        }
    }

    #[test]
    fn accepts_acl_protected_program_files_paths() {
        let allowed = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        let denied = vec![PathBuf::from(r"C:\Users\Alice\AppData\Local")];

        let p64 = Path::new(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe");
        assert_eq!(
            validate_shim_path_with_roots(p64, &allowed, &denied).unwrap(),
            PathBuf::from(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe")
        );

        let p86 = Path::new(r"C:\Program Files (x86)\MacDock\macdock-ifeo-shim.exe");
        assert_eq!(
            validate_shim_path_with_roots(p86, &allowed, &denied).unwrap(),
            PathBuf::from(r"C:\Program Files (x86)\MacDock\macdock-ifeo-shim.exe")
        );
    }

    #[test]
    fn offline_recovery_reg_clears_both_64bit_and_wow6432_views() {
        let reg = generate_offline_recovery_reg();
        assert!(reg.starts_with("Windows Registry Editor Version 5.00\r\n"));
        assert!(reg.contains(
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Image File Execution Options\\taskmgr.exe]\r\n\"Debugger\"=-\r\n"
        ));
        assert!(reg.contains(
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows NT\\CurrentVersion\\Image File Execution Options\\taskmgr.exe]\r\n\"Debugger\"=-\r\n"
        ));
        assert!(reg.is_ascii(), "offline .reg must stay pure ASCII for universal regedit compatibility");
    }

    #[test]
    fn mock_enable_manifest_roundtrip_and_dual_view_disable() {
        let tmp = std::env::temp_dir().join(format!(
            "macdock_ifeo_manifest_test_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let denied = vec![PathBuf::from(r"C:\Users\Alice\AppData\Local")];
        let shim = Path::new(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe");

        let mut reg = MockReg::default();
        // Pre-seed 64-bit as Absent, 32-bit as a prior third-party debugger to verify baseline preservation
        reg.write(
            RegRoot::Hklm,
            RegView::Wow6432,
            TASKMGR_IFEO_SUBKEY,
            IFEO_DEBUGGER_VALUE,
            &RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe".into()),
        );

        enable_with_backend(&mut reg, shim, &tmp, &allowed, &denied, false).expect("mock enable");

        // Both views now point to quoted shim
        let expected_val = RegValue::Sz(r#""C:\Program Files\MacDock\macdock-ifeo-shim.exe""#.into());
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Native64, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            expected_val
        );
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Wow6432, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            expected_val
        );

        // Verify manifest persisted BOTH views atomically with original baselines
        let loaded = RestoreManifest::load(&tmp);
        assert_eq!(loaded.entries.len(), 2);
        assert!(loaded.entries.iter().all(|e| e.tag == IFEO_MANIFEST_TAG && e.root == RegRoot::Hklm));
        let e64 = loaded.entries.iter().find(|e| e.view == RegView::Native64).unwrap();
        let e32 = loaded.entries.iter().find(|e| e.view == RegView::Wow6432).unwrap();
        assert_eq!(e64.previous, RegValue::Absent);
        assert_eq!(
            e32.previous,
            RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe".into())
        );

        // Disable restores both views to their exact pre-MacDock baselines
        let report = disable_with_backend(&mut reg, &tmp).expect("mock disable");
        assert_eq!(report.manifest_restored, 2);
        assert_eq!(report.manifest_remaining, 0);
        assert!(!report.needs_elevation);
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Native64, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            RegValue::Absent
        );
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Wow6432, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe".into())
        );

        // Manifest is now empty after clean rollback
        let after = RestoreManifest::load(&tmp);
        assert!(after.entries.is_empty());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn mock_enable_rolls_back_64bit_when_wow6432_write_fails() {
        let tmp = std::env::temp_dir().join(format!(
            "macdock_ifeo_partial_fail_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let shim = Path::new(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe");

        let mut reg = MockReg {
            fail_wow6432_writes: true,
            ..Default::default()
        };

        let res = enable_with_backend(&mut reg, shim, &tmp, &allowed, &[], false);
        assert!(matches!(res, Err(IfeoError::RegistryWriteFailed(_))));
        // 64-bit view must have been rolled back to Absent and newly-added manifest entries cleaned up
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Native64, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            RegValue::Absent
        );
        assert!(RestoreManifest::load(&tmp).entries.is_empty());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn disable_retains_manifest_entry_when_registry_write_is_silently_ignored() {
        let tmp = std::env::temp_dir().join(format!(
            "macdock_ifeo_unverified_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let shim = Path::new(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe");
        let mut reg = MockReg::default();
        enable_with_backend(&mut reg, shim, &tmp, &allowed, &[], false).expect("enable");

        reg.ignore_writes = true;
        let report = disable_with_backend(&mut reg, &tmp).expect("disable with ignored writes");
        assert_eq!(report.manifest_restored, 0);
        assert_eq!(report.manifest_remaining, 2);
        assert!(report.needs_elevation);
        assert_eq!(RestoreManifest::load(&tmp).entries.len(), 2);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn offline_ifeo_recovery_reg_from_manifest_syncs_and_sanitizes() {
        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let denied = vec![PathBuf::from(r"C:\Users\Alice\AppData\Local")];
        let mut manifest = RestoreManifest::default();
        manifest.record_once(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: TASKMGR_IFEO_SUBKEY.into(),
            value_name: IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe".into()),
        });
        manifest.record_once(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Wow6432,
            subkey: TASKMGR_IFEO_SUBKEY.into(),
            value_name: IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::Sz(r"C:\Users\Alice\AppData\Local\evil.exe".into()),
        });

        let reg = generate_offline_recovery_reg_from_manifest_with_roots(&manifest, &allowed, &denied);
        assert!(reg.contains(r#""Debugger"="C:\\Program Files\\Sysinternals\\procexp.exe""#));
        assert!(reg.contains(r#""Debugger"=-"#));
        assert!(!reg.contains("evil.exe"));
    }

    #[test]
    fn disable_rejects_tampered_manifest_arbitrary_hklm_keys_and_untrusted_debugger_payloads() {
        let tmp = std::env::temp_dir().join(format!(
            "macdock_ifeo_tampered_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let mut manifest = RestoreManifest::default();
        // 1. Tampered entry targeting arbitrary HKLM Winlogon\Shell with IFEO tag
        manifest.entries.push(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon".into(),
            value_name: "Shell".into(),
            previous: RegValue::Sz(r"C:\Users\Attacker\evil.exe".into()),
        });
        // 2. Tampered entry targeting arbitrary HKLM Run key
        manifest.entries.push(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run".into(),
            value_name: "Backdoor".into(),
            previous: RegValue::Sz(r"C:\Temp\backdoor.exe".into()),
        });
        // 3. Tampered IFEO Debugger with user-writable LPE payload (Native64)
        manifest.entries.push(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: TASKMGR_IFEO_SUBKEY.into(),
            value_name: IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::Sz(r"C:\Users\Attacker\AppData\Local\evil.exe".into()),
        });
        // 4. Tampered IFEO Debugger with ExpandSz %TEMP% payload (Wow6432)
        manifest.entries.push(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Wow6432,
            subkey: TASKMGR_IFEO_SUBKEY.into(),
            value_name: IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::ExpandSz(r"%TEMP%\evil.exe".into()),
        });
        manifest.save_atomic(&tmp).expect("save tampered manifest");

        let mut reg = MockReg::default();
        // Seed active MacDock shim so we verify it gets cleared to Absent (never replaced with evil.exe)
        reg.write(
            RegRoot::Hklm,
            RegView::Native64,
            TASKMGR_IFEO_SUBKEY,
            IFEO_DEBUGGER_VALUE,
            &RegValue::Sz(r#""C:\Program Files\MacDock\macdock-ifeo-shim.exe""#.into()),
        );
        reg.write(
            RegRoot::Hklm,
            RegView::Wow6432,
            TASKMGR_IFEO_SUBKEY,
            IFEO_DEBUGGER_VALUE,
            &RegValue::Sz(r#""C:\Program Files\MacDock\macdock-ifeo-shim.exe""#.into()),
        );

        let report = disable_with_backend(&mut reg, &tmp).expect("disable with tampered manifest");
        // Only the 2 valid IFEO entries were processed; the 2 arbitrary HKLM entries were dropped.
        assert_eq!(report.manifest_restored, 2);
        assert_eq!(report.manifest_remaining, 0);
        assert!(!report.needs_elevation);

        // Arbitrary HKLM keys must NEVER be written
        assert_eq!(
            reg.read(
                RegRoot::Hklm,
                RegView::Native64,
                r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon",
                "Shell"
            ),
            RegValue::Absent
        );
        assert_eq!(
            reg.read(
                RegRoot::Hklm,
                RegView::Native64,
                r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
                "Backdoor"
            ),
            RegValue::Absent
        );

        // Both IFEO Debugger views must be cleared to Absent, NOT set to attacker payloads
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Native64, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            RegValue::Absent
        );
        assert_eq!(
            reg.read(RegRoot::Hklm, RegView::Wow6432, TASKMGR_IFEO_SUBKEY, IFEO_DEBUGGER_VALUE),
            RegValue::Absent
        );

        // Tampered entries must be purged from manifest
        assert!(RestoreManifest::load(&tmp).entries.is_empty());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn sanitize_ifeo_previous_value_allows_acl_protected_and_blocks_lpe_payloads() {
        let allowed = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        let denied = vec![
            PathBuf::from(r"C:\Users\Alice\AppData\Local"),
            PathBuf::from(r"C:\Users\Alice\AppData\Local\Temp"),
        ];

        assert_eq!(
            sanitize_ifeo_previous_value_with_roots(&RegValue::Absent, &allowed, &denied),
            RegValue::Absent
        );
        let safe_unquoted = RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe".into());
        assert_eq!(
            sanitize_ifeo_previous_value_with_roots(&safe_unquoted, &allowed, &denied),
            safe_unquoted
        );
        let safe_quoted = RegValue::Sz(r#""C:\Program Files\Sysinternals\procexp.exe""#.into());
        assert_eq!(
            sanitize_ifeo_previous_value_with_roots(&safe_quoted, &allowed, &denied),
            safe_quoted
        );

        let unsafe_payloads = [
            RegValue::Sz(r"C:\Users\Alice\evil.exe".into()),
            RegValue::Sz(r#""C:\Users\Alice\evil.exe""#.into()),
            RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe /c evil".into()),
            RegValue::Sz(r"C:\Program Files\Sysinternals\procexp.exe /c evil.exe".into()),
            RegValue::Sz(r"C:\Program Files\MacDock\readme.txt:evil.exe".into()),
            RegValue::Sz(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe".into()),
            RegValue::Sz(r"\\attacker\share\evil.exe".into()),
            RegValue::Sz(r#""C:\Program Files\Sysinternals\procexp.exe"#.into()),
            RegValue::ExpandSz(r"%ProgramFiles%\Sysinternals\procexp.exe".into()),
            RegValue::Dword(1),
        ];
        for payload in unsafe_payloads {
            assert_eq!(
                sanitize_ifeo_previous_value_with_roots(&payload, &allowed, &denied),
                RegValue::Absent,
                "expected untrusted payload {payload:?} to be sanitized to Absent"
            );
        }
    }

    #[test]
    fn re_enable_after_lost_manifest_does_not_snapshot_own_ifeo_shim() {
        let tmp = std::env::temp_dir().join(format!(
            "macdock_ifeo_reenable_lost_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let shim = Path::new(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe");
        let mut reg = MockReg::default();

        enable_with_backend(&mut reg, shim, &tmp, &allowed, &[], false).expect("initial enable");
        fs::remove_file(&tmp).expect("delete manifest");

        enable_with_backend(&mut reg, shim, &tmp, &allowed, &[], false).expect("re-enable");
        let loaded = RestoreManifest::load(&tmp);
        assert_eq!(loaded.entries.len(), 2);
        assert!(
            loaded.entries.iter().all(|e| e.previous == RegValue::Absent),
            "re-enabling after lost manifest must not snapshot MacDock's own shim: {:?}",
            loaded.entries
        );

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn allowed_program_roots_uses_known_folders_and_ignores_spoofed_env() {
        let roots = default_allowed_program_roots();
        assert!(!roots.is_empty());
        for root in &roots {
            let norm = normalize_windows_path_lower(root);
            assert!(
                !norm.contains(r"\users\") && !norm.contains(r"\temp\"),
                "Program Files trust root must not point into user/temp directory: {norm}"
            );
        }
    }

    #[test]
    fn sanitize_ifeo_previous_value_handles_unicode_quotes_without_slicing_panic() {
        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let denied = vec![PathBuf::from(r"C:\Users\张三\AppData\Local")];

        // Valid quoted Chinese Program Files path accepted
        let quoted_cn = RegValue::Sz(r#""C:\Program Files\系统工具\procexp.exe""#.into());
        assert_eq!(
            sanitize_ifeo_previous_value_with_roots(&quoted_cn, &allowed, &denied),
            quoted_cn
        );

        // Single quote, half-quoted Unicode, and user-writable Chinese path rejected without panic
        for bad in [
            RegValue::Sz("\"".into()),
            RegValue::Sz("\"中文".into()),
            RegValue::Sz("中文\"".into()),
            RegValue::Sz(r#""C:\Users\张三\AppData\Local\Programs\MacDock\shim.exe""#.into()),
        ] {
            assert_eq!(
                sanitize_ifeo_previous_value_with_roots(&bad, &allowed, &denied),
                RegValue::Absent,
                "expected {bad:?} to sanitize to Absent"
            );
        }
    }

    #[test]
    fn write_offline_recovery_reg_writes_utf16le_bom_and_preserves_chinese_paths() {
        let dir = std::env::temp_dir().join(format!(
            "macdock_ifeo_reg_utf16_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");

        let reg_path = dir.join(OFFLINE_RECOVERY_REG_FILENAME);
        write_offline_recovery_reg(&reg_path).expect("write offline IFEO .reg");
        let raw = fs::read(&reg_path).expect("read IFEO .reg bytes");
        assert!(raw.starts_with(&[0xFF, 0xFE]), "must start with UTF-16LE BOM");
        assert_eq!(raw.len() % 2, 0);
        let u16s: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let decoded = String::from_utf16(&u16s).expect("valid UTF-16LE");
        assert_eq!(decoded, generate_offline_recovery_reg());

        // Also verify manifest-synchronized export with Chinese Program Files path encodes cleanly
        let allowed = vec![PathBuf::from(r"C:\Program Files")];
        let denied = vec![PathBuf::from(r"C:\Users\张三\AppData\Local")];
        let mut manifest = RestoreManifest::default();
        manifest.record_once(RegEntrySnapshot {
            tag: IFEO_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: TASKMGR_IFEO_SUBKEY.into(),
            value_name: IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::Sz(r#""C:\Program Files\系统工具\procexp.exe""#.into()),
        });
        let reg_text = generate_offline_recovery_reg_from_manifest_with_roots(
            &manifest, &allowed, &denied,
        );
        let encoded = encode_reg_utf16le_bom(&reg_text);
        assert!(encoded.starts_with(&[0xFF, 0xFE]));
        let u16s2: Vec<u16> = encoded[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let decoded2 = String::from_utf16(&u16s2).expect("valid UTF-16LE");
        assert!(decoded2.contains(r#""Debugger"="\"C:\\Program Files\\系统工具\\procexp.exe\"""#));

        let _ = fs::remove_dir_all(&dir);
    }
}
