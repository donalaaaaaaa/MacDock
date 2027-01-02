//! Safe HKCU Directory/Drive/Recycle Bin L2 Explorer takeover & atomic recovery.
//!
//! Hard Safety Red Lines:
//! 1. **Safe HKCU Keys Only**: Mutates ONLY:
//!    - `HKCU\Software\Classes\Directory\shell\open\command` (default value `""` and `DelegateExecute = ""`)
//!    - `HKCU\Software\Classes\Drive\shell\open\command` (default value `""` and `DelegateExecute = ""`)
//!    - `HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command` (Recycle Bin default value `""` and `DelegateExecute = ""`)
//!
//!    Writing empty `DelegateExecute = ""` overrides Windows 11's inherited HKLM `DelegateExecute`
//!    COM handler (`{11dbb47c-a525-400b-9e80-a54615a090c0}`) so Shell invokes our `(default)` command.
//!    NEVER touches `HKCU\Software\Classes\Folder`, other CLSIDs, or `Winlogon\Shell`.
//! 2. **Portable Mode Guard**: Detects `portable.flag` adjacent to `MacExplorer.exe` or in the
//!    parent install directory and refuses all registry writes with `ExplorerL2Error::PortableModeBlocked`.
//! 3. **Strict Path Validation**: Requires an absolute, existing path ending in `MacExplorer.exe`,
//!    rejecting UNC paths (`\\...`), relative traversal (`..`), control characters, and embedded quotes.
//! 4. **Write-Ahead Snapshot & Atomic Partial-Write Rollback**: Snapshots prior HKCU `(default)` and
//!    `DelegateExecute` values into `RestoreManifest` (`tag = "explorer_l2"`) BEFORE mutating HKCU.
//!    If any write fails mid-transaction, every already-mutated `(subkey, value_name)` is immediately
//!    restored to its exact snapshotted baseline.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::restore::{
    encode_reg_utf16le_bom, format_reg_expand_sz_hex, format_reg_sz_escaped,
    has_reparse_point_in_chain, is_allowed_restore_target, read_reg_value,
    sanitize_delegate_execute_value, sanitize_explorer_command_value, write_file_atomic_no_reparse,
    write_reg_value, FileLock, RegEntrySnapshot, RegRoot, RegValue, RegView, RestoreManifest,
};

pub const EXPLORER_DIR_COMMAND_SUBKEY: &str = r"Software\Classes\Directory\shell\open\command";
pub const EXPLORER_DRIVE_COMMAND_SUBKEY: &str = r"Software\Classes\Drive\shell\open\command";
pub const EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY: &str =
    r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command";
pub const EXPLORER_DEFAULT_VALUE_NAME: &str = "";
pub const EXPLORER_DELEGATE_EXECUTE_VALUE_NAME: &str = "DelegateExecute";
pub const EXPLORER_L2_MANIFEST_TAG: &str = "explorer_l2";
pub const PORTABLE_FLAG_FILENAME: &str = "portable.flag";
pub const OFFLINE_EXPLORER_RECOVERY_REG_FILENAME: &str = "恢复原生文件资源管理器_Explorer.reg";
pub const OFFLINE_EXPLORER_RECOVERY_CMD_FILENAME: &str = "恢复原生文件资源管理器_Explorer.cmd";

const TARGET_SUBKEYS: [&str; 3] = [
    EXPLORER_DIR_COMMAND_SUBKEY,
    EXPLORER_DRIVE_COMMAND_SUBKEY,
    EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
];
const TARGET_VALUE_NAMES: [&str; 2] = [
    EXPLORER_DEFAULT_VALUE_NAME,
    EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerL2Error {
    PortableModeBlocked(PathBuf),
    InvalidExePath(String),
    ExeNotFound(PathBuf),
    ManifestIo(String),
    RegistryWriteFailed(String),
}

impl fmt::Display for ExplorerL2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExplorerL2Error::PortableModeBlocked(flag) => write!(
                f,
                "Portable mode detected ({}); HKCU Explorer L2 registry writes are blocked",
                flag.display()
            ),
            ExplorerL2Error::InvalidExePath(msg) => {
                write!(f, "MacExplorer.exe path rejected: {msg}")
            }
            ExplorerL2Error::ExeNotFound(p) => {
                write!(f, "MacExplorer.exe binary does not exist: {}", p.display())
            }
            ExplorerL2Error::ManifestIo(msg) => {
                write!(f, "Failed to persist restore manifest: {msg}")
            }
            ExplorerL2Error::RegistryWriteFailed(msg) => {
                write!(f, "HKCU Explorer L2 registry write failed: {msg}")
            }
        }
    }
}

impl std::error::Error for ExplorerL2Error {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplorerL2Status {
    pub directory_command: RegValue,
    pub drive_command: RegValue,
    pub recycle_bin_command: RegValue,
    pub directory_delegate_execute: RegValue,
    pub drive_delegate_execute: RegValue,
    pub recycle_bin_delegate_execute: RegValue,
}

impl ExplorerL2Status {
    fn value_is_macexplorer(val: &RegValue) -> bool {
        let (RegValue::Sz(command) | RegValue::ExpandSz(command)) = val else {
            return false;
        };
        // A third-party handler can mention MacExplorer.exe in its arguments.
        let command = command.trim_start();
        let exe = match command.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').map(|(path, _)| path),
            None => command.split_whitespace().next(),
        };
        exe.and_then(|path| path.rsplit(['\\', '/']).next())
            .is_some_and(|name| name.eq_ignore_ascii_case("MacExplorer.exe"))
    }

    fn value_clears_delegate_execute(val: &RegValue) -> bool {
        matches!(val, RegValue::Sz(s) if s.is_empty())
    }

    pub fn is_directory_active(&self) -> bool {
        Self::value_is_macexplorer(&self.directory_command)
    }

    pub fn is_drive_active(&self) -> bool {
        Self::value_is_macexplorer(&self.drive_command)
    }

    pub fn is_recycle_bin_active(&self) -> bool {
        Self::value_is_macexplorer(&self.recycle_bin_command)
    }

    pub fn is_directory_delegate_overridden(&self) -> bool {
        Self::value_clears_delegate_execute(&self.directory_delegate_execute)
    }

    pub fn is_drive_delegate_overridden(&self) -> bool {
        Self::value_clears_delegate_execute(&self.drive_delegate_execute)
    }

    pub fn is_recycle_bin_delegate_overridden(&self) -> bool {
        Self::value_clears_delegate_execute(&self.recycle_bin_delegate_execute)
    }

    pub fn is_macdock_active(&self) -> bool {
        self.is_directory_active() || self.is_drive_active() || self.is_recycle_bin_active()
    }

    pub fn is_fully_active(&self) -> bool {
        self.is_directory_active()
            && self.is_drive_active()
            && self.is_recycle_bin_active()
            && self.is_directory_delegate_overridden()
            && self.is_drive_delegate_overridden()
            && self.is_recycle_bin_delegate_overridden()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplorerL2DisableReport {
    pub manifest_restored: usize,
    pub manifest_remaining: usize,
    pub cleared_directory: bool,
    pub cleared_drive: bool,
}

/// Abstract registry backend so unit tests can verify HKCU Directory/Drive enable,
/// partial-write rollback, status, and disable transactions without ever touching live HKCU.
trait RegBackend {
    fn read(&self, root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue;
    fn write(
        &mut self,
        root: RegRoot,
        view: RegView,
        subkey: &str,
        value_name: &str,
        val: &RegValue,
    ) -> bool;
}

struct LiveWindowsReg;

impl RegBackend for LiveWindowsReg {
    fn read(&self, root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue {
        read_reg_value(root, view, subkey, value_name)
    }

    fn write(
        &mut self,
        root: RegRoot,
        view: RegView,
        subkey: &str,
        value_name: &str,
        val: &RegValue,
    ) -> bool {
        write_reg_value(root, view, subkey, value_name, val)
    }
}

fn find_portable_flag(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }

    let mut candidate_dirs: Vec<&Path> = Vec::with_capacity(2);
    if path.is_dir() {
        candidate_dirs.push(path);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                candidate_dirs.push(parent);
            }
        }
    } else if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            candidate_dirs.push(parent);
            if let Some(grandparent) = parent.parent() {
                if !grandparent.as_os_str().is_empty() {
                    candidate_dirs.push(grandparent);
                }
            }
        }
    }

    for dir in candidate_dirs {
        let flag = dir.join(PORTABLE_FLAG_FILENAME);
        if flag.is_file() {
            return Some(flag);
        }
    }
    None
}

/// Returns `true` if `portable.flag` exists adjacent to `path` (when `path` is a `MacExplorer.exe`
/// binary or install directory) or in its parent install directory.
pub fn is_portable_install_dir(path: &Path) -> bool {
    find_portable_flag(path).is_some()
}

fn is_windows_drive_absolute(raw: &str) -> bool {
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let bytes = stripped.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn is_absolute_exe_path(exe_path: &Path, raw: &str) -> bool {
    #[cfg(windows)]
    {
        let _ = raw;
        exe_path.is_absolute()
    }
    #[cfg(not(windows))]
    {
        exe_path.is_absolute() || is_windows_drive_absolute(raw)
    }
}

fn validate_explorer_exe_path_inner(
    exe_path: &Path,
    require_exists: bool,
) -> Result<PathBuf, ExplorerL2Error> {
    let raw = exe_path.to_string_lossy();
    if raw.is_empty() {
        return Err(ExplorerL2Error::InvalidExePath("path is empty".into()));
    }
    if raw.chars().any(|c| c.is_control() || c == '"') {
        return Err(ExplorerL2Error::InvalidExePath(
            "path contains forbidden double quotes or control characters".into(),
        ));
    }
    if raw.starts_with("//") {
        return Err(ExplorerL2Error::InvalidExePath(
            "UNC network paths are forbidden for HKCU Explorer L2 takeover".into(),
        ));
    }
    if raw.starts_with(r"\\") {
        let lower = raw.to_ascii_lowercase();
        if !lower.starts_with(r"\\?\") || lower.starts_with(r"\\?\unc\") {
            return Err(ExplorerL2Error::InvalidExePath(
                "UNC network paths are forbidden for HKCU Explorer L2 takeover".into(),
            ));
        }
    }
    if raw.ends_with('\\') || raw.ends_with('/') {
        return Err(ExplorerL2Error::InvalidExePath(
            "path must point to MacExplorer.exe, not a directory".into(),
        ));
    }
    if !is_absolute_exe_path(exe_path, &raw) {
        return Err(ExplorerL2Error::InvalidExePath(
            "MacExplorer.exe path must be absolute".into(),
        ));
    }
    for comp in exe_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(ExplorerL2Error::InvalidExePath(
                "relative path traversal ('..') is forbidden".into(),
            ));
        }
    }
    let stripped_for_segments = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if stripped_for_segments
        .split(['\\', '/'])
        .any(|seg| seg == "..")
    {
        return Err(ExplorerL2Error::InvalidExePath(
            "relative path traversal ('..') is forbidden".into(),
        ));
    }

    let file_name = stripped_for_segments
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default();
    if !file_name.eq_ignore_ascii_case("MacExplorer.exe") {
        return Err(ExplorerL2Error::InvalidExePath(format!(
            "target executable must end in MacExplorer.exe, got: {}",
            exe_path.display()
        )));
    }

    let cleaned = if is_windows_drive_absolute(&raw) {
        let normalized = stripped_for_segments.replace('/', "\\");
        PathBuf::from(normalized)
    } else {
        PathBuf::from(stripped_for_segments)
    };

    if require_exists && !cleaned.is_file() {
        return Err(ExplorerL2Error::ExeNotFound(cleaned));
    }

    if fs::symlink_metadata(&cleaned).is_ok() {
        if has_reparse_point_in_chain(&cleaned) {
            return Err(ExplorerL2Error::InvalidExePath(format!(
                "MacExplorer.exe or an ancestor directory must not be a symlink or junction: {}",
                cleaned.display()
            )));
        }
        let canon = fs::canonicalize(&cleaned).map_err(|e| {
            ExplorerL2Error::InvalidExePath(format!(
                "failed to canonicalize MacExplorer.exe path {}: {e}",
                cleaned.display()
            ))
        })?;
        let canon_raw = canon.to_string_lossy();
        if canon_raw.to_ascii_lowercase().starts_with(r"\\?\unc\") {
            return Err(ExplorerL2Error::InvalidExePath(
                "canonical MacExplorer.exe path resolves to forbidden UNC share".into(),
            ));
        }
        let canon_name = canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !canon_name.eq_ignore_ascii_case("MacExplorer.exe") {
            return Err(ExplorerL2Error::InvalidExePath(format!(
                "canonical target executable must end in MacExplorer.exe, got: {}",
                canon.display()
            )));
        }
    }

    Ok(cleaned)
}

/// Validates that `exe_path` is an absolute, existing path ending in `MacExplorer.exe`,
/// rejecting UNC paths (`\\...`), relative traversal (`..`), control characters, and embedded double quotes.
pub fn validate_explorer_exe_path(exe_path: &Path) -> Result<PathBuf, ExplorerL2Error> {
    validate_explorer_exe_path_inner(exe_path, true)
}

fn format_shell_open_command(validated_exe: &Path) -> RegValue {
    RegValue::Sz(format!("\"{}\" \"%1\"", validated_exe.display()))
}

fn format_recycle_bin_open_command(validated_exe: &Path) -> RegValue {
    RegValue::Sz(format!("\"{}\" --recycle-bin", validated_exe.display()))
}

#[cfg(windows)]
fn notify_shell_assoc_changed() {
    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const std::ffi::c_void,
            dw_item2: *const std::ffi::c_void,
        );
    }
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0x0000;
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

fn enable_with_backend<R: RegBackend>(
    backend: &mut R,
    exe_path: &Path,
    manifest_path: &Path,
    require_file_exists: bool,
) -> Result<(), ExplorerL2Error> {
    // 1. Portable guard BEFORE any manifest or registry I/O.
    if let Some(flag) = find_portable_flag(exe_path) {
        return Err(ExplorerL2Error::PortableModeBlocked(flag));
    }

    // 2. Strict executable path validation.
    let validated = validate_explorer_exe_path_inner(exe_path, require_file_exists)?;
    if let Some(flag) = find_portable_flag(&validated) {
        return Err(ExplorerL2Error::PortableModeBlocked(flag));
    }

    // 3. Write-ahead transactional snapshot of Directory, Drive & Recycle Bin (default) and
    // DelegateExecute values BEFORE mutating HKCU.
    let _lock = FileLock::acquire(manifest_path);
    let mut manifest = RestoreManifest::load(manifest_path);
    let prior_entry_count = manifest.entries.len();
    for subkey in TARGET_SUBKEYS {
        let prev_cmd = backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            subkey,
            EXPLORER_DEFAULT_VALUE_NAME,
        );
        let prev_del = backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            subkey,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
        );
        // Never snapshot MacExplorer's own command + empty DelegateExecute as the pre-MacDock
        // baseline (e.g. re-enabling after restore_manifest.json was deleted).
        let is_own = ExplorerL2Status::value_is_macexplorer(&prev_cmd);
        let safe_cmd = if is_own { RegValue::Absent } else { prev_cmd };
        let safe_del = if is_own && ExplorerL2Status::value_clears_delegate_execute(&prev_del) {
            RegValue::Absent
        } else {
            prev_del
        };
        for (value_name, previous) in [
            (EXPLORER_DEFAULT_VALUE_NAME, safe_cmd),
            (EXPLORER_DELEGATE_EXECUTE_VALUE_NAME, safe_del),
        ] {
            manifest.record_once(RegEntrySnapshot {
                tag: EXPLORER_L2_MANIFEST_TAG.to_string(),
                root: RegRoot::Hkcu,
                view: RegView::Native64,
                subkey: subkey.to_string(),
                value_name: value_name.to_string(),
                previous,
            });
        }
    }
    manifest
        .save_atomic(manifest_path)
        .map_err(|e| ExplorerL2Error::ManifestIo(e.to_string()))?;

    // 4. Mutate Directory, Drive & Recycle Bin (default) + DelegateExecute = "" sequentially.
    // On partial write failure at ANY step, atomically roll back every already-mutated
    // (subkey, value_name) back to its exact snapshotted baseline.
    let command_val = format_shell_open_command(&validated);
    let recycle_bin_command_val = format_recycle_bin_open_command(&validated);
    let empty_delegate = RegValue::Sz(String::new());
    let writes: [(&str, &str, &RegValue); 6] = [
        (
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &command_val,
        ),
        (
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &empty_delegate,
        ),
        (
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &command_val,
        ),
        (
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &empty_delegate,
        ),
        (
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &recycle_bin_command_val,
        ),
        (
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &empty_delegate,
        ),
    ];

    let mut mutated: Vec<(&str, &str)> = Vec::with_capacity(writes.len());
    for (subkey, value_name, target_val) in writes {
        if !backend.write(RegRoot::Hkcu, RegView::Native64, subkey, value_name, target_val) {
            let mut rollback_failures = 0usize;
            for (prev_subkey, prev_value_name) in mutated.iter().rev() {
                let baseline = manifest
                    .entries
                    .iter()
                    .find(|e| {
                        e.tag == EXPLORER_L2_MANIFEST_TAG
                            && e.root == RegRoot::Hkcu
                            && e.view == RegView::Native64
                            && e.subkey.eq_ignore_ascii_case(prev_subkey)
                            && e.value_name.eq_ignore_ascii_case(prev_value_name)
                    })
                    .map(|e| e.previous.clone())
                    .unwrap_or(RegValue::Absent);
                if !backend.write(
                    RegRoot::Hkcu,
                    RegView::Native64,
                    prev_subkey,
                    prev_value_name,
                    &baseline,
                ) || backend.read(
                    RegRoot::Hkcu,
                    RegView::Native64,
                    prev_subkey,
                    prev_value_name,
                ) != baseline
                {
                    rollback_failures += 1;
                }
            }
            // If all mutated writes rolled back cleanly, remove only the entries newly added by
            // this failed transaction so stale snapshots do not linger in restore_manifest.json.
            if rollback_failures == 0 && manifest.entries.len() > prior_entry_count {
                manifest.entries.truncate(prior_entry_count);
                let _ = manifest.save_atomic(manifest_path);
            }
            let val_desc = if value_name.is_empty() {
                "(default)"
            } else {
                value_name
            };
            let rollback_note = if rollback_failures == 0 {
                format!("rolled back {} prior write(s)", mutated.len())
            } else {
                format!(
                    "attempted rollback of {} prior write(s) with {rollback_failures} rollback failure(s); manifest retained for retry",
                    mutated.len()
                )
            };
            return Err(ExplorerL2Error::RegistryWriteFailed(format!(
                "failed to write HKCU {subkey} [{val_desc}]; {rollback_note}"
            )));
        }
        mutated.push((subkey, value_name));
    }

    Ok(())
}

fn sanitize_association_pair(
    saved_command: Option<&RegValue>,
    saved_delegate: Option<&RegValue>,
) -> (Option<RegValue>, Option<RegValue>) {
    // After a lost manifest, re-enabling can snapshot our own command and empty
    // delegate. Treat that pair as missing so a later disable cannot re-install it.
    let stale_own_snapshot = saved_command.is_some_and(ExplorerL2Status::value_is_macexplorer);
    let saved_command = saved_command.filter(|_| !stale_own_snapshot);
    let saved_delegate = saved_delegate.filter(|value| {
        !stale_own_snapshot || !ExplorerL2Status::value_clears_delegate_execute(value)
    });
    let sanitized_cmd = saved_command.map(sanitize_explorer_command_value);
    let has_valid_third_party_cmd = matches!(
        sanitized_cmd,
        Some(RegValue::Sz(ref s) | RegValue::ExpandSz(ref s)) if !s.is_empty()
    );
    // Preserve an explicit empty `DelegateExecute = ""` ONLY when paired with a valid sanitized
    // non-MacExplorer `(default)` command (third-party file managers rely on empty DelegateExecute
    // to suppress HKLM Windows 11 Explorer COM delegation). Standalone empty DelegateExecute is
    // still cleared to `Absent` so native Windows Explorer is never broken.
    let sanitized_del = saved_delegate.map(|val| {
        if has_valid_third_party_cmd && ExplorerL2Status::value_clears_delegate_execute(val) {
            RegValue::Sz(String::new())
        } else {
            sanitize_delegate_execute_value(val)
        }
    });
    (sanitized_cmd, sanitized_del)
}

/// Returns true when removing our command without a snapshot. Verify the delegate
/// first so a failure leaves the command identifiable for retry.
fn restore_association<R: RegBackend>(
    backend: &mut R,
    subkey: &str,
    saved_command: Option<&RegValue>,
    saved_delegate: Option<&RegValue>,
) -> Result<bool, &'static str> {
    let (root, view) = (RegRoot::Hkcu, RegView::Native64);
    let [command, delegate] = TARGET_VALUE_NAMES.map(|name| backend.read(root, view, subkey, name));
    let (sanitized_cmd, sanitized_del) = sanitize_association_pair(saved_command, saved_delegate);
    let cleanup = sanitized_cmd.is_none() && ExplorerL2Status::value_is_macexplorer(&command);
    let target_command = match sanitized_cmd.as_ref() {
        Some(value) => value,
        None if cleanup => &RegValue::Absent,
        None => &command,
    };
    let target_delegate = match sanitized_del.as_ref() {
        Some(value) => value,
        None if cleanup && ExplorerL2Status::value_clears_delegate_execute(&delegate) => {
            &RegValue::Absent
        }
        None => &delegate,
    };
    for (name, current, target) in [
        (EXPLORER_DELEGATE_EXECUTE_VALUE_NAME, &delegate, target_delegate),
        (EXPLORER_DEFAULT_VALUE_NAME, &command, target_command),
    ] {
        if current != target && !backend.write(root, view, subkey, name, target) {
            return Err(name);
        }
        let actual = backend.read(root, view, subkey, name);
        if actual != *target
            || (name.is_empty() && ExplorerL2Status::value_is_macexplorer(&actual))
        {
            return Err(name);
        }
    }
    Ok(cleanup)
}

fn disable_with_backend<R: RegBackend>(
    backend: &mut R,
    manifest_path: &Path,
) -> Result<ExplorerL2DisableReport, ExplorerL2Error> {
    let _lock = FileLock::acquire(manifest_path);
    let mut manifest = RestoreManifest::load(manifest_path);
    let original_len = manifest.entries.len();
    manifest.entries.retain(|entry| {
        entry.tag != EXPLORER_L2_MANIFEST_TAG
            || (entry.root == RegRoot::Hkcu
                && entry.view == RegView::Native64
                && is_allowed_restore_target(entry.root, &entry.subkey, &entry.value_name)
                && TARGET_SUBKEYS
                    .iter()
                    .any(|s| entry.subkey.eq_ignore_ascii_case(s))
                && TARGET_VALUE_NAMES
                    .iter()
                    .any(|v| entry.value_name.eq_ignore_ascii_case(v)))
    });
    let mut report = ExplorerL2DisableReport {
        manifest_restored: 0,
        manifest_remaining: 0,
        cleared_directory: false,
        cleared_drive: false,
    };
    let mut cleanup_errors = Vec::new();
    for subkey in TARGET_SUBKEYS {
        let matches_subkey = |entry: &RegEntrySnapshot| {
            entry.tag == EXPLORER_L2_MANIFEST_TAG && entry.subkey.eq_ignore_ascii_case(subkey)
        };
        let [command, delegate] = TARGET_VALUE_NAMES.map(|name| {
            manifest
                .entries
                .iter()
                .find(|entry| matches_subkey(entry) && entry.value_name.eq_ignore_ascii_case(name))
                .map(|entry| &entry.previous)
        });
        match restore_association(backend, subkey, command, delegate) {
            Ok(cleared) => {
                let before = manifest.entries.len();
                manifest.entries.retain(|entry| !matches_subkey(entry));
                report.manifest_restored += before - manifest.entries.len();
                report.cleared_directory |= cleared && subkey == EXPLORER_DIR_COMMAND_SUBKEY;
                report.cleared_drive |= cleared && subkey == EXPLORER_DRIVE_COMMAND_SUBKEY;
            }
            Err(name) if command.is_none() && delegate.is_none() => {
                let value = if name.is_empty() { "(default)" } else { name };
                cleanup_errors.push(format!(r"HKCU\{subkey} [{value}]"));
            }
            Err(_) => {
                // Retain both snapshots even if the delegate already matched its baseline.
                report.manifest_remaining +=
                    manifest.entries.iter().filter(|e| matches_subkey(e)).count();
            }
        }
    }
    if manifest.entries.len() != original_len {
        manifest
            .save_atomic(manifest_path)
            .map_err(|e| ExplorerL2Error::ManifestIo(e.to_string()))?;
    }
    if !cleanup_errors.is_empty() {
        return Err(ExplorerL2Error::RegistryWriteFailed(format!(
            "could not clear or verify {} association(s) ({}), {} manifest entries pending",
            cleanup_errors.len(),
            cleanup_errors.join(", "),
            report.manifest_remaining
        )));
    }
    Ok(report)
}

fn read_status_with_backend<R: RegBackend>(backend: &R) -> ExplorerL2Status {
    ExplorerL2Status {
        directory_command: backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
        ),
        drive_command: backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
        ),
        recycle_bin_command: backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
        ),
        directory_delegate_execute: backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
        ),
        drive_delegate_execute: backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
        ),
        recycle_bin_delegate_execute: backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
        ),
    }
}

/// Safely enables HKCU Directory, Drive & Recycle Bin L2 Explorer takeover after enforcing
/// portable mode guard, validating `MacExplorer.exe`, and persisting a write-ahead
/// `RestoreManifest` snapshot.
pub fn enable_explorer_l2(exe_path: &Path, manifest_path: &Path) -> Result<(), ExplorerL2Error> {
    let mut reg = LiveWindowsReg;
    enable_with_backend(&mut reg, exe_path, manifest_path, true)?;
    #[cfg(windows)]
    notify_shell_assoc_changed();
    Ok(())
}

/// Restores HKCU Directory, Drive & Recycle Bin associations. Check `manifest_remaining`
/// for the number of snapshots retained for retry. Cleanup failures without snapshots
/// return `ExplorerL2Error::RegistryWriteFailed`.
pub fn disable_explorer_l2(
    manifest_path: &Path,
) -> Result<ExplorerL2DisableReport, ExplorerL2Error> {
    let mut reg = LiveWindowsReg;
    let result = disable_with_backend(&mut reg, manifest_path);
    // Other associations may already have changed when one fails.
    #[cfg(windows)]
    notify_shell_assoc_changed();
    result
}

/// Reads the current live HKCU `Directory`, `Drive`, and Recycle Bin CLSID `shell\open\command`
/// default and `DelegateExecute` values.
pub fn read_explorer_l2_status() -> ExplorerL2Status {
    let reg = LiveWindowsReg;
    read_status_with_backend(&reg)
}

/// Returns `true` if `Directory`, `Drive`, or Recycle Bin CLSID `shell\open\command` currently
/// points to `MacExplorer.exe`.
pub fn is_explorer_l2_enabled() -> bool {
    read_explorer_l2_status().is_macdock_active()
}

/// Generates a UTF-8 Windows Registry Editor Version 5.00 (`.reg`) offline recovery script
/// that cleanly removes MacDock's HKCU `Directory`, `Drive`, and Recycle Bin CLSID overrides
/// (including `"DelegateExecute"=-`) even if MacDock is uninstalled.
/// Strictly targets ONLY `Directory`, `Drive`, and Recycle Bin CLSID (never `\Folder\` or `Winlogon`).
pub fn generate_offline_explorer_recovery_reg() -> String {
    let lines = [
        "Windows Registry Editor Version 5.00",
        "",
        "; MacDock Offline Recovery Script - Restore Native Windows File Explorer (HKCU L2)",
        "; Double-click or run `reg import` to remove MacDock's Directory, Drive, and Recycle Bin HKCU overrides.",
        "; Safe: targets ONLY Directory, Drive, and Recycle Bin CLSID shell\\open\\command keys.",
        "",
        r"[HKEY_CURRENT_USER\Software\Classes\Directory\shell\open\command]",
        "@=-",
        r#""DelegateExecute"=-"#,
        "",
        r"[-HKEY_CURRENT_USER\Software\Classes\Directory\shell\open\command]",
        "",
        r"[HKEY_CURRENT_USER\Software\Classes\Drive\shell\open\command]",
        "@=-",
        r#""DelegateExecute"=-"#,
        "",
        r"[-HKEY_CURRENT_USER\Software\Classes\Drive\shell\open\command]",
        "",
        r"[HKEY_CURRENT_USER\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command]",
        "@=-",
        r#""DelegateExecute"=-"#,
        "",
        r"[-HKEY_CURRENT_USER\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command]",
        "",
    ];
    lines.join("\r\n")
}

/// Writes the offline Explorer L2 recovery `.reg` script as UTF-16LE with BOM atomically to `path`,
/// rejecting reparse points.
pub fn write_offline_explorer_recovery_reg(path: &Path) -> std::io::Result<()> {
    let encoded = encode_reg_utf16le_bom(&generate_offline_explorer_recovery_reg());
    write_file_atomic_no_reparse(path, &encoded)
}

fn format_offline_reg_value_line(value_name: &str, val: &RegValue) -> String {
    let lhs = if value_name.is_empty() {
        "@".to_string()
    } else {
        format!("\"{value_name}\"")
    };
    match val {
        RegValue::Absent => format!("{lhs}=-"),
        RegValue::Sz(s) => format!("{lhs}={}", format_reg_sz_escaped(s)),
        RegValue::ExpandSz(s) => format!("{lhs}={}", format_reg_expand_sz_hex(s)),
        RegValue::Dword(d) => format!("{lhs}=dword:{d:08x}"),
    }
}

/// Generates a Windows Registry Editor Version 5.00 (`.reg`) offline recovery script synchronized
/// with the sanitized `explorer_l2` baselines recorded in `manifest`.
/// For any subkey whose sanitized baseline is `(Absent, Absent)`, emits key deletion matching
/// [`generate_offline_explorer_recovery_reg`]; for pre-existing third-party or `REG_EXPAND_SZ`
/// baselines, emits exact lossless restoration statements.
pub fn generate_offline_explorer_recovery_reg_from_manifest(manifest: &RestoreManifest) -> String {
    let mut lines: Vec<String> = vec![
        "Windows Registry Editor Version 5.00".to_string(),
        String::new(),
        "; MacDock Offline Recovery Script - Restore Pre-MacDock File Explorer State (HKCU L2)".to_string(),
        "; Synchronized with RestoreManifest (tag = explorer_l2).".to_string(),
        "; Safe: targets ONLY Directory, Drive, and Recycle Bin CLSID shell\\open\\command keys.".to_string(),
        String::new(),
    ];

    for subkey in TARGET_SUBKEYS {
        let find_prev = |val_name: &str| {
            manifest
                .entries
                .iter()
                .find(|e| {
                    e.tag == EXPLORER_L2_MANIFEST_TAG
                        && e.root == RegRoot::Hkcu
                        && e.view == RegView::Native64
                        && is_allowed_restore_target(e.root, &e.subkey, &e.value_name)
                        && e.subkey.eq_ignore_ascii_case(subkey)
                        && e.value_name.eq_ignore_ascii_case(val_name)
                })
                .map(|e| &e.previous)
        };
        let (cmd_opt, del_opt) = sanitize_association_pair(
            find_prev(EXPLORER_DEFAULT_VALUE_NAME),
            find_prev(EXPLORER_DELEGATE_EXECUTE_VALUE_NAME),
        );
        let cmd = cmd_opt.unwrap_or(RegValue::Absent);
        let del = del_opt.unwrap_or(RegValue::Absent);

        lines.push(format!(r"[HKEY_CURRENT_USER\{subkey}]"));
        lines.push(format_offline_reg_value_line(EXPLORER_DEFAULT_VALUE_NAME, &cmd));
        lines.push(format_offline_reg_value_line(
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &del,
        ));
        lines.push(String::new());
        if cmd == RegValue::Absent && del == RegValue::Absent {
            lines.push(format!(r"[-HKEY_CURRENT_USER\{subkey}]"));
            lines.push(String::new());
        }
    }

    lines.join("\r\n")
}

/// Writes the manifest-synchronized offline Explorer L2 recovery `.reg` script as UTF-16LE with BOM
/// atomically to `path`, rejecting reparse points.
pub fn write_offline_explorer_recovery_reg_from_manifest(
    path: &Path,
    manifest: &RestoreManifest,
) -> std::io::Result<()> {
    let body = generate_offline_explorer_recovery_reg_from_manifest(manifest);
    let encoded = encode_reg_utf16le_bom(&body);
    write_file_atomic_no_reparse(path, &encoded)
}

/// Generates a UTF-8 `.cmd` offline recovery script that cleanly deletes MacDock's HKCU
/// `Directory`, `Drive`, and Recycle Bin CLSID `shell\open\command` overrides (including
/// `DelegateExecute`) even if MacDock is uninstalled.
/// Strictly targets ONLY `Directory`, `Drive`, and Recycle Bin CLSID (never `\Folder\` or `Winlogon`).
pub fn generate_offline_explorer_recovery_cmd() -> String {
    let lines = [
        "@echo off",
        "chcp 65001 >nul",
        "rem MacDock Offline Recovery Script - Restore Native Windows File Explorer (HKCU L2)",
        "rem Safely removes MacDock's Directory, Drive, and Recycle Bin CLSID HKCU overrides (default & DelegateExecute).",
        r#"reg delete "HKCU\Software\Classes\Directory\shell\open\command" /v DelegateExecute /f >nul 2>&1"#,
        r#"reg delete "HKCU\Software\Classes\Directory\shell\open\command" /f >nul 2>&1"#,
        r#"reg delete "HKCU\Software\Classes\Drive\shell\open\command" /v DelegateExecute /f >nul 2>&1"#,
        r#"reg delete "HKCU\Software\Classes\Drive\shell\open\command" /f >nul 2>&1"#,
        r#"reg delete "HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command" /v DelegateExecute /f >nul 2>&1"#,
        r#"reg delete "HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command" /f >nul 2>&1"#,
        "echo Native Windows File Explorer HKCU overrides have been removed.",
        "",
    ];
    lines.join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "macdock_explorer_l2_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test temp dir");
        dir
    }

    #[derive(Default)]
    struct MockReg {
        values: HashMap<(u8, u8, String, String), RegValue>,
        fail_drive_writes: bool,
        fail_target: Option<(String, String)>,
        deny_all_writes: bool,
        ignore_writes: bool,
        write_calls: usize,
    }

    impl MockReg {
        fn key(
            root: RegRoot,
            view: RegView,
            subkey: &str,
            value_name: &str,
        ) -> (u8, u8, String, String) {
            let r = match root {
                RegRoot::Hkcu => 0,
                RegRoot::Hklm => 1,
            };
            let v = match view {
                RegView::Native64 => 64,
                RegView::Wow6432 => 32,
            };
            (
                r,
                v,
                subkey.to_ascii_lowercase(),
                value_name.to_ascii_lowercase(),
            )
        }
    }

    impl RegBackend for MockReg {
        fn read(&self, root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue {
            self.values
                .get(&Self::key(root, view, subkey, value_name))
                .cloned()
                .unwrap_or(RegValue::Absent)
        }

        fn write(
            &mut self,
            root: RegRoot,
            view: RegView,
            subkey: &str,
            value_name: &str,
            val: &RegValue,
        ) -> bool {
            self.write_calls += 1;
            // Safety red-line assertion in mock backend itself:
            let lower_subkey = subkey.to_ascii_lowercase();
            assert!(
                !lower_subkey.contains(r"\folder") && !lower_subkey.contains("winlogon"),
                "red line violated: attempted write to forbidden subkey {subkey}"
            );
            assert!(
                root == RegRoot::Hkcu
                    && TARGET_SUBKEYS
                        .iter()
                        .any(|s| subkey.eq_ignore_ascii_case(s))
                    && TARGET_VALUE_NAMES
                        .iter()
                        .any(|v| value_name.eq_ignore_ascii_case(v)),
                "red line violated: attempted write to non-allowlisted target ({root:?}, {subkey}, {value_name})"
            );

            if self.deny_all_writes {
                return false;
            }
            if self.ignore_writes {
                return true;
            }
            if self.fail_drive_writes
                && subkey.eq_ignore_ascii_case(EXPLORER_DRIVE_COMMAND_SUBKEY)
            {
                return false;
            }
            if let Some((ref fail_subkey, ref fail_val)) = self.fail_target {
                if subkey.eq_ignore_ascii_case(fail_subkey)
                    && value_name.eq_ignore_ascii_case(fail_val)
                {
                    return false;
                }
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
    fn portable_mode_guard_blocks_adjacent_and_parent_flag_without_touching_registry() {
        // Case 1: portable.flag adjacent to MacExplorer.exe
        let dir1 = unique_temp_dir("portable_adjacent");
        let exe1 = dir1.join("MacExplorer.exe");
        fs::write(&exe1, b"stub").unwrap();
        let flag1 = dir1.join(PORTABLE_FLAG_FILENAME);
        fs::write(&flag1, b"").unwrap();
        let manifest1 = dir1.join("restore_manifest.json");

        assert!(is_portable_install_dir(&exe1));
        assert!(is_portable_install_dir(&dir1));

        let mut reg = MockReg::default();
        let res = enable_with_backend(&mut reg, &exe1, &manifest1, true);
        assert!(matches!(res, Err(ExplorerL2Error::PortableModeBlocked(p)) if p == flag1));
        assert_eq!(reg.write_calls, 0, "portable guard must not touch registry");
        assert!(!manifest1.exists(), "portable guard must not create manifest");

        // Case 2: portable.flag in parent install directory (e.g. <root>\portable.flag, <root>\bin\MacExplorer.exe)
        let root2 = unique_temp_dir("portable_parent");
        let bin2 = root2.join("bin");
        fs::create_dir_all(&bin2).unwrap();
        let exe2 = bin2.join("MacExplorer.exe");
        fs::write(&exe2, b"stub").unwrap();
        let flag2 = root2.join(PORTABLE_FLAG_FILENAME);
        fs::write(&flag2, b"").unwrap();
        let manifest2 = root2.join("restore_manifest.json");

        assert!(is_portable_install_dir(&exe2));
        assert!(is_portable_install_dir(&bin2));

        let res2 = enable_with_backend(&mut reg, &exe2, &manifest2, true);
        assert!(matches!(res2, Err(ExplorerL2Error::PortableModeBlocked(p)) if p == flag2));
        assert_eq!(reg.write_calls, 0, "portable guard must not touch registry");
        assert!(!manifest2.exists(), "portable guard must not create manifest");

        // Case 3: non-portable directory returns false
        let clean_dir = unique_temp_dir("non_portable");
        let clean_exe = clean_dir.join("MacExplorer.exe");
        fs::write(&clean_exe, b"stub").unwrap();
        assert!(!is_portable_install_dir(&clean_exe));
        assert!(!is_portable_install_dir(&clean_dir));

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&root2);
        let _ = fs::remove_dir_all(&clean_dir);
    }

    #[test]
    fn rejects_invalid_unc_relative_quote_control_and_non_macexplorer_paths() {
        let bad_paths = [
            "",
            r"MacExplorer.exe",
            r".\MacExplorer.exe",
            r"subdir\MacExplorer.exe",
            r"C:MacExplorer.exe",
            r"\\server\share\MacExplorer.exe",
            r"\\?\UNC\server\share\MacExplorer.exe",
            r"//server/share/MacExplorer.exe",
            r"C:\Program Files\MacDock\..\MacExplorer.exe",
            r"C:\Program Files\MacDock\sub\..\MacExplorer.exe",
            "C:\\Program Files\\MacDock\\MacExplorer.exe\"",
            "C:\\Program Files\\\"MacDock\"\\MacExplorer.exe",
            "C:\\Program Files\\MacDock\\MacExplorer.exe\n",
            "C:\\Program Files\\MacDock\\MacExplorer.exe\r",
            "C:\\Program Files\\MacDock\\MacExplorer.exe\0",
            "C:\\Program Files\\MacDock\\MacExplorer.exe\t",
            r"C:\Program Files\MacDock\explorer.exe",
            r"C:\Program Files\MacDock\FakeMacExplorer.exe",
            r"C:\Program Files\MacDock\MacExplorer.exe.bat",
            r"C:\Program Files\MacDock\MacExplorer.exe\",
            r"C:\Program Files\MacDock",
        ];

        for p in bad_paths {
            let res = validate_explorer_exe_path(Path::new(p));
            assert!(
                matches!(res, Err(ExplorerL2Error::InvalidExePath(_))),
                "expected InvalidExePath for {p:?}, got {res:?}"
            );
        }

        // Valid syntax but non-existent file must return ExeNotFound
        let dir = unique_temp_dir("missing_exe");
        let missing = dir.join("MacExplorer.exe");
        let res = validate_explorer_exe_path(&missing);
        assert!(
            matches!(res, Err(ExplorerL2Error::ExeNotFound(_))),
            "expected ExeNotFound for missing file, got {res:?}"
        );

        // Existing valid MacExplorer.exe is accepted
        fs::write(&missing, b"stub").unwrap();
        let ok = validate_explorer_exe_path(&missing).expect("existing MacExplorer.exe should pass");
        assert_eq!(ok, missing);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_write_rollback_restores_directory_when_drive_write_fails() {
        let dir = unique_temp_dir("partial_rollback");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();

        // Subcase A: Directory was originally Absent
        let manifest_a = dir.join("manifest_a.json");
        let mut reg_a = MockReg {
            fail_drive_writes: true,
            ..Default::default()
        };
        let res_a = enable_with_backend(&mut reg_a, &exe, &manifest_a, true);
        assert!(matches!(res_a, Err(ExplorerL2Error::RegistryWriteFailed(_))));
        assert_eq!(
            reg_a.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            RegValue::Absent,
            "Directory (default) must be rolled back to Absent when Drive write fails"
        );
        assert_eq!(
            reg_a.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            RegValue::Absent,
            "Directory DelegateExecute must be rolled back to Absent when Drive write fails"
        );
        assert_eq!(
            reg_a.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DRIVE_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            RegValue::Absent
        );

        // Subcase B: Directory had a prior third-party handler and DelegateExecute CLSID
        let manifest_b = dir.join("manifest_b.json");
        let prior_handler = RegValue::Sz(r#""C:\Tools\Files.exe" "%1""#.into());
        let prior_delegate = RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into());
        let mut reg_b = MockReg {
            fail_drive_writes: true,
            ..Default::default()
        };
        reg_b.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_handler,
        );
        reg_b.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_delegate,
        );

        let res_b = enable_with_backend(&mut reg_b, &exe, &manifest_b, true);
        assert!(matches!(res_b, Err(ExplorerL2Error::RegistryWriteFailed(_))));
        assert_eq!(
            reg_b.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_handler,
            "Directory must be rolled back to exact prior third-party handler when Drive write fails"
        );
        assert_eq!(
            reg_b.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            prior_delegate,
            "Directory DelegateExecute must be rolled back to exact prior value when Drive write fails"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_write_rollback_restores_all_prior_values_when_delegate_execute_write_fails() {
        let dir = unique_temp_dir("partial_rollback_delegate");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();

        // Case 1: Fail on Directory DelegateExecute after Directory (default) succeeded
        let manifest_1 = dir.join("manifest_1.json");
        let prior_dir_cmd = RegValue::Sz(r#""C:\Tools\DirApp.exe" "%1""#.into());
        let mut reg_1 = MockReg::default();
        reg_1.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_dir_cmd,
        );
        reg_1.fail_target = Some((
            EXPLORER_DIR_COMMAND_SUBKEY.into(),
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
        ));

        let res_1 = enable_with_backend(&mut reg_1, &exe, &manifest_1, true);
        assert!(matches!(res_1, Err(ExplorerL2Error::RegistryWriteFailed(_))));
        assert_eq!(
            reg_1.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_dir_cmd
        );
        assert_eq!(
            reg_1.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            RegValue::Absent
        );

        // Case 2: Fail on Drive DelegateExecute (4th write) after first 3 writes succeeded
        let manifest_2 = dir.join("manifest_2.json");
        let prior_dir_delegate = RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into());
        let prior_drive_cmd = RegValue::Sz(r#""C:\Tools\DriveApp.exe" "%1""#.into());
        let prior_drive_delegate = RegValue::Sz("{22222222-2222-2222-2222-222222222222}".into());
        let mut reg_2 = MockReg::default();
        reg_2.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_dir_cmd,
        );
        reg_2.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_dir_delegate,
        );
        reg_2.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_drive_cmd,
        );
        reg_2.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_drive_delegate,
        );
        reg_2.fail_target = Some((
            EXPLORER_DRIVE_COMMAND_SUBKEY.into(),
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
        ));

        let res_2 = enable_with_backend(&mut reg_2, &exe, &manifest_2, true);
        assert!(matches!(res_2, Err(ExplorerL2Error::RegistryWriteFailed(_))));
        assert_eq!(
            reg_2.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_dir_cmd
        );
        assert_eq!(
            reg_2.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            prior_dir_delegate
        );
        assert_eq!(
            reg_2.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DRIVE_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_drive_cmd
        );
        assert_eq!(
            reg_2.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DRIVE_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            prior_drive_delegate
        );

        // Case 3: Fail on Recycle Bin CLSID (default) (5th write) and DelegateExecute (6th write)
        let manifest_3 = dir.join("manifest_3.json");
        let prior_rb_cmd = RegValue::Sz(r#""C:\Tools\RecycleApp.exe" --bin"#.into());
        let prior_rb_delegate = RegValue::Sz("{33333333-3333-3333-3333-333333333333}".into());
        let mut reg_3 = MockReg::default();
        reg_3.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_dir_cmd,
        );
        reg_3.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_dir_delegate,
        );
        reg_3.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_drive_cmd,
        );
        reg_3.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_drive_delegate,
        );
        reg_3.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_rb_cmd,
        );
        reg_3.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_rb_delegate,
        );
        reg_3.fail_target = Some((
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY.into(),
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
        ));

        let res_3 = enable_with_backend(&mut reg_3, &exe, &manifest_3, true);
        assert!(matches!(res_3, Err(ExplorerL2Error::RegistryWriteFailed(_))));
        assert_eq!(
            reg_3.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_dir_cmd
        );
        assert_eq!(
            reg_3.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            prior_dir_delegate
        );
        assert_eq!(
            reg_3.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DRIVE_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_drive_cmd
        );
        assert_eq!(
            reg_3.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DRIVE_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            prior_drive_delegate
        );
        assert_eq!(
            reg_3.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            prior_rb_cmd
        );
        assert_eq!(
            reg_3.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            prior_rb_delegate
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_enable_status_disable_roundtrip_when_keys_originally_absent() {
        let dir = unique_temp_dir("roundtrip_absent");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let manifest = dir.join("restore_manifest.json");

        let mut reg = MockReg::default();
        let before = read_status_with_backend(&reg);
        assert!(!before.is_macdock_active());
        assert!(!before.is_fully_active());

        enable_with_backend(&mut reg, &exe, &manifest, true).expect("enable should succeed");

        let expected_cmd = RegValue::Sz(format!("\"{}\" \"%1\"", exe.display()));
        let expected_rb_cmd = RegValue::Sz(format!("\"{}\" --recycle-bin", exe.display()));
        let active = read_status_with_backend(&reg);
        assert_eq!(active.directory_command, expected_cmd);
        assert_eq!(active.drive_command, expected_cmd);
        assert_eq!(active.recycle_bin_command, expected_rb_cmd);
        assert_eq!(active.directory_delegate_execute, RegValue::Sz(String::new()));
        assert_eq!(active.drive_delegate_execute, RegValue::Sz(String::new()));
        assert_eq!(active.recycle_bin_delegate_execute, RegValue::Sz(String::new()));
        assert!(active.is_directory_active());
        assert!(active.is_drive_active());
        assert!(active.is_recycle_bin_active());
        assert!(active.is_directory_delegate_overridden());
        assert!(active.is_drive_delegate_overridden());
        assert!(active.is_recycle_bin_delegate_overridden());
        assert!(active.is_macdock_active());
        assert!(active.is_fully_active());

        let loaded = RestoreManifest::load(&manifest);
        assert_eq!(loaded.entries.len(), 6);
        assert!(loaded
            .entries
            .iter()
            .all(|e| e.tag == EXPLORER_L2_MANIFEST_TAG
                && e.root == RegRoot::Hkcu
                && e.previous == RegValue::Absent));

        let report = disable_with_backend(&mut reg, &manifest).expect("disable should succeed");
        assert_eq!(report.manifest_restored, 6);
        assert_eq!(report.manifest_remaining, 0);
        assert!(!report.cleared_directory);
        assert!(!report.cleared_drive);

        let after = read_status_with_backend(&reg);
        assert_eq!(after.directory_command, RegValue::Absent);
        assert_eq!(after.drive_command, RegValue::Absent);
        assert_eq!(after.recycle_bin_command, RegValue::Absent);
        assert_eq!(after.directory_delegate_execute, RegValue::Absent);
        assert_eq!(after.drive_delegate_execute, RegValue::Absent);
        assert_eq!(after.recycle_bin_delegate_execute, RegValue::Absent);
        assert!(!after.is_macdock_active());
        assert!(!after.is_fully_active());
        assert!(RestoreManifest::load(&manifest).entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_enable_status_disable_roundtrip_preserves_prior_third_party_handlers_and_other_tags() {
        let dir = unique_temp_dir("roundtrip_third_party");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let manifest = dir.join("restore_manifest.json");

        // Pre-seed manifest with an unrelated IFEO entry to ensure disable leaves it untouched
        let mut seed = RestoreManifest::default();
        seed.record_once(RegEntrySnapshot {
            tag: "taskmgr_ifeo".into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe".into(),
            value_name: "Debugger".into(),
            previous: RegValue::Absent,
        });
        seed.save_atomic(&manifest).unwrap();

        let prior_dir = RegValue::Sz(r#""C:\Program Files\OneCommander\OneCommander.exe" "%1""#.into());
        let prior_dir_delegate = RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into());
        let prior_drive = RegValue::ExpandSz(r#"%SystemRoot%\Explorer.exe /idlist,%I,%L"#.into());
        let prior_drive_delegate = RegValue::Sz("{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}".into());
        let prior_rb = RegValue::Sz(r#""C:\Tools\CustomBin.exe" --open"#.into());
        let prior_rb_delegate = RegValue::Sz("{bbbbbbbb-cccc-dddd-eeee-ffffffffffff}".into());

        let mut reg = MockReg::default();
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_dir,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_dir_delegate,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_drive,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_drive_delegate,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_rb,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &prior_rb_delegate,
        );

        enable_with_backend(&mut reg, &exe, &manifest, true).expect("enable should succeed");
        // Repeated enable must NOT overwrite the recorded pre-MacDock baselines
        enable_with_backend(&mut reg, &exe, &manifest, true).expect("idempotent re-enable");

        let active = read_status_with_backend(&reg);
        assert!(active.is_fully_active());
        assert_eq!(active.directory_delegate_execute, RegValue::Sz(String::new()));
        assert_eq!(active.drive_delegate_execute, RegValue::Sz(String::new()));
        assert_eq!(active.recycle_bin_delegate_execute, RegValue::Sz(String::new()));

        let report = disable_with_backend(&mut reg, &manifest).expect("disable should succeed");
        assert_eq!(report.manifest_restored, 6);
        assert_eq!(report.manifest_remaining, 0);

        let after = read_status_with_backend(&reg);
        assert_eq!(after.directory_command, prior_dir);
        assert_eq!(after.directory_delegate_execute, prior_dir_delegate);
        assert_eq!(after.drive_command, prior_drive);
        assert_eq!(after.drive_delegate_execute, prior_drive_delegate);
        assert_eq!(after.recycle_bin_command, prior_rb);
        assert_eq!(after.recycle_bin_delegate_execute, prior_rb_delegate);
        assert!(!after.is_macdock_active());

        // Unrelated IFEO manifest entry must still be preserved
        let remaining_manifest = RestoreManifest::load(&manifest);
        assert_eq!(remaining_manifest.entries.len(), 1);
        assert_eq!(remaining_manifest.entries[0].tag, "taskmgr_ifeo");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_retries_both_snapshots_when_one_value_fails_to_restore() {
        let dir = unique_temp_dir("retry_pair");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let manifest = RestoreManifest::manifest_path(&dir);
        let key = EXPLORER_DIR_COMMAND_SUBKEY;
        let command = RegValue::ExpandSz(r#""%ProgramFiles%\Files.exe" "%1""#.into());
        let delegate = RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into());

        for failed_name in TARGET_VALUE_NAMES {
            let mut reg = MockReg::default();
            reg.write(RegRoot::Hkcu, RegView::Native64, key, "", &command);
            reg.write(RegRoot::Hkcu, RegView::Native64, key, "DelegateExecute", &delegate);
            let before = read_status_with_backend(&reg);
            enable_with_backend(&mut reg, &exe, &manifest, true).unwrap();
            reg.fail_target = Some((key.into(), failed_name.into()));

            let partial = disable_with_backend(&mut reg, &manifest).unwrap();
            assert_eq!((partial.manifest_restored, partial.manifest_remaining), (4, 2));
            assert!(!partial.cleared_directory);
            let pending = RestoreManifest::load(&manifest);
            assert_eq!(pending.entries.len(), 2);
            assert!(pending.entries.iter().all(|entry| entry.subkey == key));
            let status = read_status_with_backend(&reg);
            assert!(status.is_directory_active(), "the menu must still offer disable");
            if failed_name.is_empty() {
                assert_eq!(status.directory_delegate_execute, delegate);
            }

            reg.fail_target = None;
            reg.ignore_writes = true;
            let unverified = disable_with_backend(&mut reg, &manifest).unwrap();
            assert_eq!(unverified.manifest_remaining, 2);
            assert_eq!(RestoreManifest::load(&manifest), pending);

            reg.ignore_writes = false;
            let retry = disable_with_backend(&mut reg, &manifest).unwrap();
            assert_eq!((retry.manifest_restored, retry.manifest_remaining), (2, 0));
            assert_eq!(read_status_with_backend(&reg), before);
            assert!(RestoreManifest::load(&manifest).entries.is_empty());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_after_reenabling_with_a_lost_manifest_does_not_reapply_our_command() {
        let dir = unique_temp_dir("replaced_manifest");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let mut reg = MockReg::default();
        let original = read_status_with_backend(&reg);
        enable_with_backend(&mut reg, &exe, &dir.join("old.json"), true).unwrap();
        let manifest = dir.join("current.json");
        enable_with_backend(&mut reg, &exe, &manifest, true).unwrap();
        let report = disable_with_backend(&mut reg, &manifest).unwrap();
        assert_eq!(report.manifest_remaining, 0);
        assert_eq!(read_status_with_backend(&reg), original);
        assert!(RestoreManifest::load(&manifest).entries.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disable_without_manifest_reports_failed_deletes_and_can_retry() {
        let dir = unique_temp_dir("retry_cleanup");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let manifest = RestoreManifest::manifest_path(&dir);
        let mut reg = MockReg::default();
        enable_with_backend(&mut reg, &exe, &manifest, true).unwrap();
        fs::remove_file(&manifest).unwrap();

        reg.deny_all_writes = true;
        let err = disable_with_backend(&mut reg, &manifest).unwrap_err();
        assert!(matches!(err, ExplorerL2Error::RegistryWriteFailed(_)));
        for key in TARGET_SUBKEYS {
            assert!(err.to_string().contains(key));
        }
        assert!(read_status_with_backend(&reg).is_fully_active());

        reg.deny_all_writes = false;
        let rb = EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY;
        reg.fail_target = Some((rb.into(), "DelegateExecute".into()));
        let err = disable_with_backend(&mut reg, &manifest).unwrap_err();
        assert!(err.to_string().contains("DelegateExecute"));
        let status = read_status_with_backend(&reg);
        assert!(!status.is_directory_active() && !status.is_drive_active());
        assert!(status.is_recycle_bin_active() && status.is_recycle_bin_delegate_overridden());

        reg.fail_target = Some((rb.into(), String::new()));
        assert!(disable_with_backend(&mut reg, &manifest).is_err());
        assert!(read_status_with_backend(&reg).is_recycle_bin_active());
        reg.fail_target = None;
        reg.ignore_writes = true;
        assert!(disable_with_backend(&mut reg, &manifest).is_err());
        reg.ignore_writes = false;
        disable_with_backend(&mut reg, &manifest).unwrap();
        assert!(!read_status_with_backend(&reg).is_macdock_active());
        assert!(!manifest.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_without_manifest_keeps_third_party_commands_and_nonempty_delegates() {
        let dir = unique_temp_dir("keep_third_party");
        let manifest = RestoreManifest::manifest_path(&dir);
        let mut reg = MockReg::default();
        let ours = format_shell_open_command(&dir.join("MacExplorer.exe"));
        let other = RegValue::Sz(r#""C:\Tools\OtherMacExplorer.exe" "MacExplorer.exe""#.into());
        let delegate = RegValue::Sz("{11111111-2222-3333-4444-555555555555}".into());
        let (root, view) = (RegRoot::Hkcu, RegView::Native64);
        reg.write(root, view, EXPLORER_DIR_COMMAND_SUBKEY, "", &ours);
        reg.write(root, view, EXPLORER_DIR_COMMAND_SUBKEY, "DelegateExecute", &delegate);
        reg.write(root, view, EXPLORER_DRIVE_COMMAND_SUBKEY, "", &other);

        let report = disable_with_backend(&mut reg, &manifest).unwrap();
        assert!(report.cleared_directory && !report.cleared_drive);
        let status = read_status_with_backend(&reg);
        assert_eq!(status.directory_delegate_execute, delegate);
        assert_eq!(status.drive_command, other);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_defensively_clears_macexplorer_and_delegate_execute_without_manifest_while_keeping_third_party() {
        let dir = unique_temp_dir("defensive_cleanup");
        let missing_manifest = dir.join("nonexistent_manifest.json");

        let mut reg = MockReg::default();
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" "%1""#.into()),
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &RegValue::Sz(String::new()),
        );
        let third_party = RegValue::Sz(r#""C:\Tools\TotalCmd.exe" "%1""#.into());
        let third_party_delegate = RegValue::Sz(String::new());
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &third_party,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &third_party_delegate,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" --recycle-bin"#.into()),
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &RegValue::Sz(String::new()),
        );

        let report = disable_with_backend(&mut reg, &missing_manifest).expect("defensive disable");
        assert_eq!(report.manifest_restored, 0);
        assert!(report.cleared_directory);
        assert!(!report.cleared_drive);

        let status = read_status_with_backend(&reg);
        assert_eq!(status.directory_command, RegValue::Absent);
        assert_eq!(status.directory_delegate_execute, RegValue::Absent);
        assert_eq!(status.drive_command, third_party);
        assert_eq!(status.drive_delegate_execute, third_party_delegate);
        assert_eq!(status.recycle_bin_command, RegValue::Absent);
        assert_eq!(status.recycle_bin_delegate_execute, RegValue::Absent);

        // Also ensure a third-party Recycle Bin handler is never cleared defensively
        let third_party_rb = RegValue::Sz(r#""C:\Tools\CustomBin.exe" --open"#.into());
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &third_party_rb,
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &third_party_delegate,
        );
        let _ = disable_with_backend(&mut reg, &missing_manifest).expect("defensive disable 2");
        let status2 = read_status_with_backend(&reg);
        assert_eq!(status2.recycle_bin_command, third_party_rb);
        assert_eq!(status2.recycle_bin_delegate_execute, third_party_delegate);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_requires_empty_delegate_execute_for_fully_active() {
        let cmd = RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" "%1""#.into());
        let rb_cmd = RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" --recycle-bin"#.into());
        let partial = ExplorerL2Status {
            directory_command: cmd.clone(),
            drive_command: cmd.clone(),
            recycle_bin_command: rb_cmd.clone(),
            directory_delegate_execute: RegValue::Absent,
            drive_delegate_execute: RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into()),
            recycle_bin_delegate_execute: RegValue::Sz(String::new()),
        };
        assert!(partial.is_macdock_active());
        assert!(!partial.is_fully_active());

        let missing_rb = ExplorerL2Status {
            directory_command: cmd.clone(),
            drive_command: cmd.clone(),
            recycle_bin_command: RegValue::Absent,
            directory_delegate_execute: RegValue::Sz(String::new()),
            drive_delegate_execute: RegValue::Sz(String::new()),
            recycle_bin_delegate_execute: RegValue::Absent,
        };
        assert!(missing_rb.is_macdock_active());
        assert!(!missing_rb.is_fully_active());

        let rb_only = ExplorerL2Status {
            directory_command: RegValue::Absent,
            drive_command: RegValue::Absent,
            recycle_bin_command: rb_cmd.clone(),
            directory_delegate_execute: RegValue::Absent,
            drive_delegate_execute: RegValue::Absent,
            recycle_bin_delegate_execute: RegValue::Sz(String::new()),
        };
        assert!(rb_only.is_recycle_bin_active());
        assert!(rb_only.is_recycle_bin_delegate_overridden());
        assert!(rb_only.is_macdock_active());
        assert!(!rb_only.is_fully_active());

        let full = ExplorerL2Status {
            directory_command: cmd.clone(),
            drive_command: cmd,
            recycle_bin_command: rb_cmd,
            directory_delegate_execute: RegValue::Sz(String::new()),
            drive_delegate_execute: RegValue::Sz(String::new()),
            recycle_bin_delegate_execute: RegValue::Sz(String::new()),
        };
        assert!(full.is_macdock_active());
        assert!(full.is_fully_active());
    }

    #[test]
    fn offline_recovery_reg_and_cmd_target_directory_and_drive_including_delegate_execute_never_folder_or_winlogon()
    {
        let reg = generate_offline_explorer_recovery_reg();
        assert!(reg.starts_with("Windows Registry Editor Version 5.00\r\n"));
        assert!(reg.contains(
            "[HKEY_CURRENT_USER\\Software\\Classes\\Directory\\shell\\open\\command]\r\n@=-\r\n\"DelegateExecute\"=-\r\n"
        ));
        assert!(reg.contains(
            "[-HKEY_CURRENT_USER\\Software\\Classes\\Directory\\shell\\open\\command]\r\n"
        ));
        assert!(reg.contains(
            "[HKEY_CURRENT_USER\\Software\\Classes\\Drive\\shell\\open\\command]\r\n@=-\r\n\"DelegateExecute\"=-\r\n"
        ));
        assert!(reg.contains(
            "[-HKEY_CURRENT_USER\\Software\\Classes\\Drive\\shell\\open\\command]\r\n"
        ));
        assert!(reg.contains(
            "[HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{645FF040-5081-101B-9F08-00AA002F954E}\\shell\\open\\command]\r\n@=-\r\n\"DelegateExecute\"=-\r\n"
        ));
        assert!(reg.contains(
            "[-HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{645FF040-5081-101B-9F08-00AA002F954E}\\shell\\open\\command]\r\n"
        ));
        assert!(!reg.to_ascii_lowercase().contains(r"\folder\"));
        assert!(!reg.to_ascii_lowercase().contains(r"\folder]"));
        assert!(!reg.to_ascii_lowercase().contains("winlogon"));
        assert!(reg.is_ascii());

        let cmd = generate_offline_explorer_recovery_cmd();
        assert!(cmd.contains("chcp 65001"));
        assert!(cmd.contains(
            r#"reg delete "HKCU\Software\Classes\Directory\shell\open\command" /v DelegateExecute /f"#
        ));
        assert!(cmd.contains(r#"HKCU\Software\Classes\Directory\shell\open\command"#));
        assert!(cmd.contains(
            r#"reg delete "HKCU\Software\Classes\Drive\shell\open\command" /v DelegateExecute /f"#
        ));
        assert!(cmd.contains(r#"HKCU\Software\Classes\Drive\shell\open\command"#));
        assert!(cmd.contains(
            r#"reg delete "HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command" /v DelegateExecute /f"#
        ));
        assert!(cmd.contains(
            r#"reg delete "HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command" /f"#
        ));
        assert!(!cmd.to_ascii_lowercase().contains(r"\folder\"));
        assert!(!cmd.to_ascii_lowercase().contains(r#"\folder""#));
        assert!(!cmd.to_ascii_lowercase().contains("winlogon"));
        assert!(cmd.is_ascii());

        // Verify write_offline_explorer_recovery_reg writes exact UTF-16LE with BOM content
        let dir = unique_temp_dir("offline_write");
        let reg_path = dir.join("nested").join(OFFLINE_EXPLORER_RECOVERY_REG_FILENAME);
        write_offline_explorer_recovery_reg(&reg_path).expect("write offline .reg");
        let raw_bytes = fs::read(&reg_path).expect("read written .reg bytes");
        assert!(raw_bytes.starts_with(&[0xFF, 0xFE]), "must start with UTF-16LE BOM");
        assert_eq!(raw_bytes.len() % 2, 0, "UTF-16LE byte length must be even");
        let u16s: Vec<u16> = raw_bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let written = String::from_utf16(&u16s).expect("valid UTF-16LE .reg");
        assert_eq!(written, reg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_rejects_tampered_manifest_entries_targeting_hklm_or_forbidden_hkcu_keys() {
        let dir = unique_temp_dir("tampered_manifest");
        let manifest_path = dir.join("restore_manifest.json");

        let mut manifest = RestoreManifest::default();
        // 1. Tampered HKLM Winlogon\Shell entry disguised with explorer_l2 tag
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon".into(),
            value_name: "Shell".into(),
            previous: RegValue::Sz(r"C:\Temp\evil.exe".into()),
        });
        // 2. Tampered HKCU Folder key (red-line violation)
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: r"Software\Classes\Folder\shell\open\command".into(),
            value_name: String::new(),
            previous: RegValue::Sz(r"C:\Temp\evil.exe".into()),
        });
        // 3. Tampered arbitrary value name on Directory key
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: "UnexpectedValue".into(),
            previous: RegValue::Sz("{00000000-0000-0000-0000-000000000000}".into()),
        });
        // 4. Tampered Folder DelegateExecute key (red-line violation)
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: r"Software\Classes\Folder\shell\open\command".into(),
            value_name: EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
            previous: RegValue::Sz(String::new()),
        });
        // 5. Tampered other CLSID (This PC) and arbitrary value on Recycle Bin CLSID
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: r"Software\Classes\CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell\open\command"
                .into(),
            value_name: String::new(),
            previous: RegValue::Sz(r"C:\Temp\evil.exe".into()),
        });
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY.into(),
            value_name: "UnexpectedValue".into(),
            previous: RegValue::Sz(r"C:\Temp\evil.exe".into()),
        });
        // 6. Legitimate Directory & Recycle Bin entries should still be restored cleanly
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
            previous: RegValue::Absent,
        });
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
            previous: RegValue::Absent,
        });
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
            previous: RegValue::Absent,
        });
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
            previous: RegValue::Absent,
        });
        manifest
            .save_atomic(&manifest_path)
            .expect("save tampered manifest");

        let mut reg = MockReg::default();
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" "%1""#.into()),
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &RegValue::Sz(String::new()),
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" --recycle-bin"#.into()),
        );
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
            EXPLORER_DELEGATE_EXECUTE_VALUE_NAME,
            &RegValue::Sz(String::new()),
        );

        // MockReg::write panics on any non-allowlisted target (Winlogon, Folder, other CLSID, UnexpectedValue);
        // reaching here without panic proves all 6 tampered entries were blocked.
        let report = disable_with_backend(&mut reg, &manifest_path).expect("disable succeeds");
        assert_eq!(report.manifest_restored, 4);
        assert_eq!(report.manifest_remaining, 0);
        assert_eq!(
            reg.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            RegValue::Absent
        );
        assert_eq!(
            reg.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_DIR_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            RegValue::Absent
        );
        assert_eq!(
            reg.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
                EXPLORER_DEFAULT_VALUE_NAME
            ),
            RegValue::Absent
        );
        assert_eq!(
            reg.read(
                RegRoot::Hkcu,
                RegView::Native64,
                EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY,
                EXPLORER_DELEGATE_EXECUTE_VALUE_NAME
            ),
            RegValue::Absent
        );
        assert!(RestoreManifest::load(&manifest_path).entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn re_enable_after_lost_manifest_does_not_snapshot_own_macexplorer_entries() {
        let dir = unique_temp_dir("re_enable_lost_manifest");
        let manifest_path = RestoreManifest::manifest_path(&dir);
        let exe = Path::new(r"C:\Program Files\MacDock\MacExplorer.exe");

        let mut reg = MockReg::default();
        enable_with_backend(&mut reg, exe, &manifest_path, false).expect("initial enable");
        // Simulate lost manifest while Explorer L2 is already active
        fs::remove_file(&manifest_path).expect("delete manifest");

        // Re-enable must record Absent (not MacExplorer.exe / empty DelegateExecute)
        enable_with_backend(&mut reg, exe, &manifest_path, false).expect("re-enable");
        let loaded = RestoreManifest::load(&manifest_path);
        assert_eq!(loaded.entries.len(), 6);
        assert!(
            loaded.entries.iter().all(|e| e.previous == RegValue::Absent),
            "re-enabling after lost manifest must not snapshot MacExplorer's own values: {:?}",
            loaded.entries
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lossless_roundtrip_distinguishes_absent_empty_delegate_sz_and_expand_sz() {
        let dir = unique_temp_dir("lossless_empty_vs_absent");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let manifest = RestoreManifest::manifest_path(&dir);

        // Directory: third-party REG_SZ handler paired with explicit empty DelegateExecute = ""
        // Drive: third-party REG_EXPAND_SZ under %ProgramFiles% paired with GUID DelegateExecute
        // Recycle Bin: Absent command paired with orphaned empty DelegateExecute = "" (must clean to Absent)
        let dir_cmd = RegValue::Sz(r#""C:\Tools\TotalCmd.exe" "%1""#.into());
        let dir_del = RegValue::Sz(String::new());
        let drive_cmd = RegValue::ExpandSz(r#""%ProgramFiles%\Files\Files.exe" "%1""#.into());
        let drive_del = RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into());
        let orphan_rb_del = RegValue::Sz(String::new());

        let mut reg = MockReg::default();
        let (root, view) = (RegRoot::Hkcu, RegView::Native64);
        reg.write(root, view, EXPLORER_DIR_COMMAND_SUBKEY, "", &dir_cmd);
        reg.write(root, view, EXPLORER_DIR_COMMAND_SUBKEY, "DelegateExecute", &dir_del);
        reg.write(root, view, EXPLORER_DRIVE_COMMAND_SUBKEY, "", &drive_cmd);
        reg.write(root, view, EXPLORER_DRIVE_COMMAND_SUBKEY, "DelegateExecute", &drive_del);
        reg.write(root, view, EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY, "DelegateExecute", &orphan_rb_del);

        enable_with_backend(&mut reg, &exe, &manifest, true).expect("enable");
        assert!(read_status_with_backend(&reg).is_fully_active());

        // Verify manifest preserved exact pre-enable types including empty string vs Absent
        let loaded = RestoreManifest::load(&manifest);
        assert_eq!(loaded.entries.len(), 6);

        let report = disable_with_backend(&mut reg, &manifest).expect("disable");
        assert_eq!((report.manifest_restored, report.manifest_remaining), (6, 0));

        let after = read_status_with_backend(&reg);
        assert_eq!(after.directory_command, dir_cmd);
        assert_eq!(
            after.directory_delegate_execute,
            RegValue::Sz(String::new()),
            "empty DelegateExecute paired with third-party command must be restored losslessly"
        );
        assert_eq!(after.drive_command, drive_cmd);
        assert_eq!(after.drive_delegate_execute, drive_del);
        assert_eq!(after.recycle_bin_command, RegValue::Absent);
        assert_eq!(
            after.recycle_bin_delegate_execute,
            RegValue::Absent,
            "orphaned empty DelegateExecute without third-party command must be cleared to Absent"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_enable_failure_cleans_new_manifest_entries_on_clean_rollback_and_retains_on_rollback_failure() {
        let dir = unique_temp_dir("partial_manifest_cleanup");
        let exe = dir.join("MacExplorer.exe");
        fs::write(&exe, b"stub").unwrap();
        let manifest_path = RestoreManifest::manifest_path(&dir);

        // Pre-seed unrelated IFEO entry to ensure it is never dropped
        let mut seed = RestoreManifest::default();
        seed.record_once(RegEntrySnapshot {
            tag: "taskmgr_ifeo".into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: crate::ifeo::TASKMGR_IFEO_SUBKEY.into(),
            value_name: crate::ifeo::IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::Absent,
        });
        seed.save_atomic(&manifest_path).unwrap();

        // Case 1: Clean rollback -> newly added explorer_l2 entries are purged from manifest
        let mut reg = MockReg {
            fail_drive_writes: true,
            ..Default::default()
        };
        let err = enable_with_backend(&mut reg, &exe, &manifest_path, true).unwrap_err();
        assert!(matches!(err, ExplorerL2Error::RegistryWriteFailed(_)));
        let loaded = RestoreManifest::load(&manifest_path);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].tag, "taskmgr_ifeo");

        // Case 2: First write denied (0 mutated) -> clean rollback purges newly added entries
        let mut reg_denied = MockReg {
            deny_all_writes: true,
            ..Default::default()
        };
        let err2 = enable_with_backend(&mut reg_denied, &exe, &manifest_path, true).unwrap_err();
        assert!(matches!(err2, ExplorerL2Error::RegistryWriteFailed(_)));
        let loaded2 = RestoreManifest::load(&manifest_path);
        assert_eq!(loaded2.entries.len(), 1);
        assert_eq!(loaded2.entries[0].tag, "taskmgr_ifeo");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_recovery_reg_from_manifest_syncs_baselines_and_sanitizes_tampering() {
        let mut manifest = RestoreManifest::default();
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
            previous: RegValue::Sz(r#""C:\Tools\TotalCmd.exe" "%1""#.into()),
        });
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
            previous: RegValue::Sz(String::new()),
        });
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DRIVE_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
            previous: RegValue::ExpandSz(r"%SystemRoot%\Explorer.exe".into()),
        });
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DRIVE_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
            previous: RegValue::Absent,
        });
        // Tampered Recycle Bin command (cmd.exe LOLBin) must be sanitized to Absent + key delete
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_RECYCLE_BIN_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
            previous: RegValue::Sz(r"C:\Windows\System32\cmd.exe /c calc".into()),
        });

        let reg = generate_offline_explorer_recovery_reg_from_manifest(&manifest);
        assert!(reg.starts_with("Windows Registry Editor Version 5.00\r\n"));
        // Directory restores TotalCmd + empty DelegateExecute and does NOT delete the key
        assert!(reg.contains(r#"@="\"C:\\Tools\\TotalCmd.exe\" \"%1\"""#));
        assert!(reg.contains(r#""DelegateExecute"="""#));
        assert!(!reg.contains(r"[-HKEY_CURRENT_USER\Software\Classes\Directory\shell\open\command]"));
        // Drive restores ExpandSz via hex(2): and deletes DelegateExecute
        assert!(reg.contains("@=hex(2):"));
        assert!(reg.contains(r#""DelegateExecute"=-"#));
        // Tampered Recycle Bin entry is sanitized to Absent and key deleted
        assert!(!reg.to_ascii_lowercase().contains("cmd.exe"));
        assert!(reg.contains(
            r"[-HKEY_CURRENT_USER\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command]"
        ));
    }

    #[test]
    fn offline_recovery_reg_utf16le_preserves_chinese_username_paths_losslessly() {
        let mut manifest = RestoreManifest::default();
        let cn_cmd = r#""C:\Users\张三\AppData\Local\Programs\FilesApp\Files.exe" "%1""#;
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
            previous: RegValue::Sz(cn_cmd.into()),
        });
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DELEGATE_EXECUTE_VALUE_NAME.into(),
            previous: RegValue::Sz(String::new()),
        });

        let dir = unique_temp_dir("offline_cn_utf16");
        let reg_path = dir.join(OFFLINE_EXPLORER_RECOVERY_REG_FILENAME);
        write_offline_explorer_recovery_reg_from_manifest(&reg_path, &manifest)
            .expect("write Chinese manifest .reg");

        let raw = fs::read(&reg_path).expect("read .reg bytes");
        assert!(raw.starts_with(&[0xFF, 0xFE]), "UTF-16LE BOM required for Chinese paths");
        assert_eq!(raw.len() % 2, 0);
        let u16s: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let decoded = String::from_utf16(&u16s).expect("valid UTF-16LE");
        assert!(decoded.starts_with("Windows Registry Editor Version 5.00\r\n"));
        assert!(decoded.contains(
            r#"@="\"C:\\Users\\张三\\AppData\\Local\\Programs\\FilesApp\\Files.exe\" \"%1\"""#
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
