//! Safe HKCU Directory/Drive L2 Explorer takeover & atomic recovery.
//!
//! Hard Safety Red Lines:
//! 1. **Safe HKCU Keys Only**: Mutates ONLY:
//!    - `HKCU\Software\Classes\Directory\shell\open\command` (default value `""`)
//!    - `HKCU\Software\Classes\Drive\shell\open\command` (default value `""`)
//!
//!    NEVER touches `HKCU\Software\Classes\Folder`, NEVER writes `DelegateExecute`,
//!    and NEVER touches `Winlogon\Shell`.
//! 2. **Portable Mode Guard**: Detects `portable.flag` adjacent to `MacExplorer.exe` or in the
//!    parent install directory and refuses all registry writes with `ExplorerL2Error::PortableModeBlocked`.
//! 3. **Strict Path Validation**: Requires an absolute, existing path ending in `MacExplorer.exe`,
//!    rejecting UNC paths (`\\...`), relative traversal (`..`), control characters, and embedded quotes.
//! 4. **Write-Ahead Snapshot & Atomic Partial-Write Rollback**: Snapshots prior HKCU values into
//!    `RestoreManifest` (`tag = "explorer_l2"`) BEFORE mutating HKCU. If writing `Drive` fails
//!    after `Directory` succeeds, `Directory` is immediately restored to its exact prior value.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::restore::{
    is_allowed_restore_target, is_reparse_point, read_reg_value, write_reg_value, RegEntrySnapshot,
    RegRoot, RegValue, RegView, RestoreManifest,
};

pub const EXPLORER_DIR_COMMAND_SUBKEY: &str = r"Software\Classes\Directory\shell\open\command";
pub const EXPLORER_DRIVE_COMMAND_SUBKEY: &str = r"Software\Classes\Drive\shell\open\command";
pub const EXPLORER_DEFAULT_VALUE_NAME: &str = "";
pub const EXPLORER_L2_MANIFEST_TAG: &str = "explorer_l2";
pub const PORTABLE_FLAG_FILENAME: &str = "portable.flag";
pub const OFFLINE_EXPLORER_RECOVERY_REG_FILENAME: &str = "恢复原生文件资源管理器_Explorer.reg";
pub const OFFLINE_EXPLORER_RECOVERY_CMD_FILENAME: &str = "恢复原生文件资源管理器_Explorer.cmd";

const TARGET_SUBKEYS: [&str; 2] = [EXPLORER_DIR_COMMAND_SUBKEY, EXPLORER_DRIVE_COMMAND_SUBKEY];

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
}

impl ExplorerL2Status {
    fn value_is_macexplorer(val: &RegValue) -> bool {
        match val {
            RegValue::Sz(s) | RegValue::ExpandSz(s) => {
                s.to_ascii_lowercase().contains("macexplorer.exe")
            }
            _ => false,
        }
    }

    pub fn is_directory_active(&self) -> bool {
        Self::value_is_macexplorer(&self.directory_command)
    }

    pub fn is_drive_active(&self) -> bool {
        Self::value_is_macexplorer(&self.drive_command)
    }

    pub fn is_macdock_active(&self) -> bool {
        self.is_directory_active() || self.is_drive_active()
    }

    pub fn is_fully_active(&self) -> bool {
        self.is_directory_active() && self.is_drive_active()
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
        if is_reparse_point(&cleaned) {
            return Err(ExplorerL2Error::InvalidExePath(format!(
                "MacExplorer.exe must not be a symlink or reparse point: {}",
                cleaned.display()
            )));
        }
        if let Some(parent) = cleaned.parent() {
            if is_reparse_point(parent) {
                return Err(ExplorerL2Error::InvalidExePath(format!(
                    "MacExplorer.exe parent directory must not be a symlink or junction: {}",
                    parent.display()
                )));
            }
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

    // 3. Write-ahead transactional snapshot of Directory & Drive default values BEFORE mutating HKCU.
    let mut manifest = RestoreManifest::load(manifest_path);
    for subkey in TARGET_SUBKEYS {
        let prev = backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            subkey,
            EXPLORER_DEFAULT_VALUE_NAME,
        );
        manifest.record_once(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.to_string(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: subkey.to_string(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.to_string(),
            previous: prev,
        });
    }
    manifest
        .save_atomic(manifest_path)
        .map_err(|e| ExplorerL2Error::ManifestIo(e.to_string()))?;

    // 4. Mutate Directory, then Drive. If Drive fails, atomically roll back Directory.
    let command_val = format_shell_open_command(&validated);
    if !backend.write(
        RegRoot::Hkcu,
        RegView::Native64,
        EXPLORER_DIR_COMMAND_SUBKEY,
        EXPLORER_DEFAULT_VALUE_NAME,
        &command_val,
    ) {
        return Err(ExplorerL2Error::RegistryWriteFailed(
            "failed to write HKCU Directory\\shell\\open\\command default value".into(),
        ));
    }

    if !backend.write(
        RegRoot::Hkcu,
        RegView::Native64,
        EXPLORER_DRIVE_COMMAND_SUBKEY,
        EXPLORER_DEFAULT_VALUE_NAME,
        &command_val,
    ) {
        // Atomic partial-write rollback: restore Directory to its exact prior baseline.
        let dir_prev = manifest
            .entries
            .iter()
            .find(|e| {
                e.tag == EXPLORER_L2_MANIFEST_TAG
                    && e.root == RegRoot::Hkcu
                    && e.subkey.eq_ignore_ascii_case(EXPLORER_DIR_COMMAND_SUBKEY)
                    && e.value_name == EXPLORER_DEFAULT_VALUE_NAME
            })
            .map(|e| e.previous.clone())
            .unwrap_or(RegValue::Absent);
        let _ = backend.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DIR_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &dir_prev,
        );
        return Err(ExplorerL2Error::RegistryWriteFailed(
            "failed to write HKCU Drive\\shell\\open\\command; rolled back Directory key".into(),
        ));
    }

    Ok(())
}

fn disable_with_backend<R: RegBackend>(
    backend: &mut R,
    manifest_path: &Path,
) -> Result<ExplorerL2DisableReport, ExplorerL2Error> {
    let mut manifest_restored = 0usize;
    let mut manifest_remaining = 0usize;

    if manifest_path.is_file() {
        let mut manifest = RestoreManifest::load(manifest_path);
        let mut remaining = Vec::new();
        for entry in manifest.entries.drain(..).rev() {
            if entry.tag != EXPLORER_L2_MANIFEST_TAG {
                remaining.push(entry);
                continue;
            }
            if !is_allowed_restore_target(entry.root, &entry.subkey, &entry.value_name)
                || entry.root != RegRoot::Hkcu
                || !TARGET_SUBKEYS
                    .iter()
                    .any(|s| entry.subkey.eq_ignore_ascii_case(s))
                || entry.value_name != EXPLORER_DEFAULT_VALUE_NAME
            {
                // Drop disallowed/tampered manifest entries instead of writing arbitrary registry keys.
                continue;
            }
            if backend.write(
                entry.root,
                entry.view,
                &entry.subkey,
                &entry.value_name,
                &entry.previous,
            ) {
                manifest_restored += 1;
            } else {
                manifest_remaining += 1;
                remaining.push(entry);
            }
        }
        remaining.reverse();
        manifest.entries = remaining;
        manifest
            .save_atomic(manifest_path)
            .map_err(|e| ExplorerL2Error::ManifestIo(e.to_string()))?;
    }

    // Defensive cleanup of Directory and Drive in case manifest was deleted or out of sync.
    // Never touches third-party handlers restored from manifest.
    let mut cleared_directory = false;
    let mut cleared_drive = false;
    for subkey in TARGET_SUBKEYS {
        let cur = backend.read(
            RegRoot::Hkcu,
            RegView::Native64,
            subkey,
            EXPLORER_DEFAULT_VALUE_NAME,
        );
        if ExplorerL2Status::value_is_macexplorer(&cur)
            && backend.write(
                RegRoot::Hkcu,
                RegView::Native64,
                subkey,
                EXPLORER_DEFAULT_VALUE_NAME,
                &RegValue::Absent,
            )
        {
            if subkey == EXPLORER_DIR_COMMAND_SUBKEY {
                cleared_directory = true;
            } else if subkey == EXPLORER_DRIVE_COMMAND_SUBKEY {
                cleared_drive = true;
            }
        }
    }

    Ok(ExplorerL2DisableReport {
        manifest_restored,
        manifest_remaining,
        cleared_directory,
        cleared_drive,
    })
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
    }
}

/// Safely enables HKCU Directory & Drive L2 Explorer takeover after enforcing portable mode guard,
/// validating `MacExplorer.exe`, and persisting a write-ahead `RestoreManifest` snapshot.
pub fn enable_explorer_l2(exe_path: &Path, manifest_path: &Path) -> Result<(), ExplorerL2Error> {
    let mut reg = LiveWindowsReg;
    enable_with_backend(&mut reg, exe_path, manifest_path, true)
}

/// Disables HKCU Directory & Drive L2 Explorer takeover by replaying `RestoreManifest`
/// (`tag = "explorer_l2"`) and defensively clearing any lingering MacExplorer command values.
pub fn disable_explorer_l2(
    manifest_path: &Path,
) -> Result<ExplorerL2DisableReport, ExplorerL2Error> {
    let mut reg = LiveWindowsReg;
    disable_with_backend(&mut reg, manifest_path)
}

/// Reads the current live HKCU `Directory` and `Drive` `shell\open\command` default values.
pub fn read_explorer_l2_status() -> ExplorerL2Status {
    let reg = LiveWindowsReg;
    read_status_with_backend(&reg)
}

/// Returns `true` if either `HKCU\Software\Classes\Directory\shell\open\command` or
/// `HKCU\Software\Classes\Drive\shell\open\command` currently points to `MacExplorer.exe`.
pub fn is_explorer_l2_enabled() -> bool {
    read_explorer_l2_status().is_macdock_active()
}

/// Generates a UTF-8 Windows Registry Editor Version 5.00 (`.reg`) offline recovery script
/// that cleanly removes MacDock's HKCU `Directory` and `Drive` overrides even if MacDock is uninstalled.
/// Strictly targets ONLY `Directory` and `Drive` (never `\Folder\` or `DelegateExecute`).
pub fn generate_offline_explorer_recovery_reg() -> String {
    let lines = [
        "Windows Registry Editor Version 5.00",
        "",
        "; MacDock Offline Recovery Script - Restore Native Windows File Explorer (HKCU L2)",
        "; Double-click or run `reg import` to remove MacDock's Directory and Drive HKCU overrides.",
        "; Safe: targets ONLY Directory and Drive shell\\open\\command keys.",
        "",
        r"[-HKEY_CURRENT_USER\Software\Classes\Directory\shell\open\command]",
        "",
        r"[-HKEY_CURRENT_USER\Software\Classes\Drive\shell\open\command]",
        "",
    ];
    lines.join("\r\n")
}

/// Writes the UTF-8 offline Explorer L2 recovery `.reg` script to `path`.
pub fn write_offline_explorer_recovery_reg(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, generate_offline_explorer_recovery_reg().as_bytes())
}

/// Generates a UTF-8 `.cmd` offline recovery script that cleanly deletes MacDock's HKCU
/// `Directory` and `Drive` `shell\open\command` overrides even if MacDock is uninstalled.
/// Strictly targets ONLY `Directory` and `Drive` (never `\Folder\` or `DelegateExecute`).
pub fn generate_offline_explorer_recovery_cmd() -> String {
    let lines = [
        "@echo off",
        "chcp 65001 >nul",
        "rem MacDock Offline Recovery Script - Restore Native Windows File Explorer (HKCU L2)",
        "rem Safely removes MacDock's Directory and Drive HKCU overrides.",
        r#"reg delete "HKCU\Software\Classes\Directory\shell\open\command" /f >nul 2>&1"#,
        r#"reg delete "HKCU\Software\Classes\Drive\shell\open\command" /f >nul 2>&1"#,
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
        deny_all_writes: bool,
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
                !value_name.eq_ignore_ascii_case("DelegateExecute"),
                "red line violated: attempted write to forbidden value DelegateExecute"
            );

            if self.deny_all_writes {
                return false;
            }
            if self.fail_drive_writes
                && subkey.eq_ignore_ascii_case(EXPLORER_DRIVE_COMMAND_SUBKEY)
            {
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
            "Directory must be rolled back to Absent when Drive write fails"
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

        // Subcase B: Directory had a prior third-party handler
        let manifest_b = dir.join("manifest_b.json");
        let prior_handler = RegValue::Sz(r#""C:\Tools\Files.exe" "%1""#.into());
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
        let active = read_status_with_backend(&reg);
        assert_eq!(active.directory_command, expected_cmd);
        assert_eq!(active.drive_command, expected_cmd);
        assert!(active.is_directory_active());
        assert!(active.is_drive_active());
        assert!(active.is_macdock_active());
        assert!(active.is_fully_active());

        let loaded = RestoreManifest::load(&manifest);
        assert_eq!(loaded.entries.len(), 2);
        assert!(loaded
            .entries
            .iter()
            .all(|e| e.tag == EXPLORER_L2_MANIFEST_TAG
                && e.root == RegRoot::Hkcu
                && e.previous == RegValue::Absent));

        let report = disable_with_backend(&mut reg, &manifest).expect("disable should succeed");
        assert_eq!(report.manifest_restored, 2);
        assert_eq!(report.manifest_remaining, 0);
        assert!(!report.cleared_directory);
        assert!(!report.cleared_drive);

        let after = read_status_with_backend(&reg);
        assert_eq!(after.directory_command, RegValue::Absent);
        assert_eq!(after.drive_command, RegValue::Absent);
        assert!(!after.is_macdock_active());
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
        let prior_drive = RegValue::ExpandSz(r#"%SystemRoot%\Explorer.exe /idlist,%I,%L"#.into());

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
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &prior_drive,
        );

        enable_with_backend(&mut reg, &exe, &manifest, true).expect("enable should succeed");
        // Repeated enable must NOT overwrite the recorded pre-MacDock baselines
        enable_with_backend(&mut reg, &exe, &manifest, true).expect("idempotent re-enable");

        let active = read_status_with_backend(&reg);
        assert!(active.is_fully_active());

        let report = disable_with_backend(&mut reg, &manifest).expect("disable should succeed");
        assert_eq!(report.manifest_restored, 2);
        assert_eq!(report.manifest_remaining, 0);

        let after = read_status_with_backend(&reg);
        assert_eq!(after.directory_command, prior_dir);
        assert_eq!(after.drive_command, prior_drive);
        assert!(!after.is_macdock_active());

        // Unrelated IFEO manifest entry must still be preserved
        let remaining_manifest = RestoreManifest::load(&manifest);
        assert_eq!(remaining_manifest.entries.len(), 1);
        assert_eq!(remaining_manifest.entries[0].tag, "taskmgr_ifeo");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_defensively_clears_macexplorer_without_manifest_while_keeping_third_party() {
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
        let third_party = RegValue::Sz(r#""C:\Tools\TotalCmd.exe" "%1""#.into());
        reg.write(
            RegRoot::Hkcu,
            RegView::Native64,
            EXPLORER_DRIVE_COMMAND_SUBKEY,
            EXPLORER_DEFAULT_VALUE_NAME,
            &third_party,
        );

        let report = disable_with_backend(&mut reg, &missing_manifest).expect("defensive disable");
        assert_eq!(report.manifest_restored, 0);
        assert!(report.cleared_directory);
        assert!(!report.cleared_drive);

        let status = read_status_with_backend(&reg);
        assert_eq!(status.directory_command, RegValue::Absent);
        assert_eq!(status.drive_command, third_party);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_recovery_reg_and_cmd_strictly_target_directory_and_drive_never_folder_or_delegate_execute()
    {
        let reg = generate_offline_explorer_recovery_reg();
        assert!(reg.starts_with("Windows Registry Editor Version 5.00\r\n"));
        assert!(reg.contains(
            "[-HKEY_CURRENT_USER\\Software\\Classes\\Directory\\shell\\open\\command]\r\n"
        ));
        assert!(reg.contains(
            "[-HKEY_CURRENT_USER\\Software\\Classes\\Drive\\shell\\open\\command]\r\n"
        ));
        assert!(!reg.to_ascii_lowercase().contains(r"\folder\"));
        assert!(!reg.to_ascii_lowercase().contains(r"\folder]"));
        assert!(!reg.to_ascii_lowercase().contains("delegateexecute"));
        assert!(!reg.to_ascii_lowercase().contains("winlogon"));
        assert!(reg.is_ascii());

        let cmd = generate_offline_explorer_recovery_cmd();
        assert!(cmd.contains("chcp 65001"));
        assert!(cmd.contains(r#"HKCU\Software\Classes\Directory\shell\open\command"#));
        assert!(cmd.contains(r#"HKCU\Software\Classes\Drive\shell\open\command"#));
        assert!(!cmd.to_ascii_lowercase().contains(r"\folder\"));
        assert!(!cmd.to_ascii_lowercase().contains(r#"\folder""#));
        assert!(!cmd.to_ascii_lowercase().contains("delegateexecute"));
        assert!(!cmd.to_ascii_lowercase().contains("winlogon"));
        assert!(cmd.is_ascii());

        // Verify write_offline_explorer_recovery_reg writes exact UTF-8 content
        let dir = unique_temp_dir("offline_write");
        let reg_path = dir.join("nested").join(OFFLINE_EXPLORER_RECOVERY_REG_FILENAME);
        write_offline_explorer_recovery_reg(&reg_path).expect("write offline .reg");
        let written = fs::read_to_string(&reg_path).expect("read written .reg");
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
        // 3. Tampered DelegateExecute value on Directory key
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: "DelegateExecute".into(),
            previous: RegValue::Sz("{00000000-0000-0000-0000-000000000000}".into()),
        });
        // 4. Legitimate Directory entry should still be restored cleanly
        manifest.entries.push(RegEntrySnapshot {
            tag: EXPLORER_L2_MANIFEST_TAG.into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: EXPLORER_DEFAULT_VALUE_NAME.into(),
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

        // MockReg::write panics on any Winlogon, Folder, or DelegateExecute write;
        // reaching here without panic proves all 3 tampered entries were blocked.
        let report = disable_with_backend(&mut reg, &manifest_path).expect("disable succeeds");
        assert_eq!(report.manifest_restored, 1);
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
        assert!(RestoreManifest::load(&manifest_path).entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
