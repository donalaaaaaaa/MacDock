//! Pinned-app config, portable-mode data directory resolution, and Windows autostart helpers.
//!
//! Data directory rules:
//! - Portable mode (active when `--portable` is passed OR `portable.flag` / `data\config.json` exists
//!   next to the executable): `<exe_dir>\data\`
//! - Standard / installed mode: `%APPDATA%\WinBarA\`

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use windows::core::{w, PCWSTR};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

const CONFIG_VERSION: u64 = 2;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024; // 1 MiB cap against huge-file OOM
const MAX_PINNED_APPS: usize = 64;
const RUN_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("MacDock");

static PORTABLE_CLI_FLAG: OnceLock<bool> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn enable_portable_mode() {
    let _ = PORTABLE_CLI_FLAG.set(true);
}

/// Atomically write `data` to `path` via a same-directory temp file + flush + replace-existing move.
pub fn atomic_write_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");
    let tmp_path = path.with_file_name(format!(".{fname}.tmp.{pid}.{seq}"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    let src_w: Vec<u16> = tmp_path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let dst_w: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let moved = unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved.is_err() {
        // Fallback to std::fs::rename; clean up temp file on failure.
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    }
    Ok(())
}

/// Read a UTF-8 text file up to `max_bytes` (checked both via metadata and `Read::take` to prevent
/// huge-file OOM or TOCTOU growth).
pub(crate) fn read_file_to_string_capped(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity((meta.len().min(max_bytes)) as usize);
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds maximum allowed size",
        ));
    }
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Returns true if `s` starts with a UNC, Windows device namespace, or `file:` URI prefix
/// (including backslash `file:\` variants) that could trigger outbound SMB/NTLM authentication
/// or device access.
pub fn is_unc_or_device_path(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
        || trimmed.starts_with(r"\/")
        || trimmed.starts_with(r"/\")
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with(r"\??\") || lower.starts_with("/??/") || lower.starts_with("file:")
}

/// Validate a pinned dock target (`.exe`, `.lnk`, or `shell:AppsFolder\<AUMID>`) against
/// UNC/NTLM leaks, disallowed URI schemes, control-character injection, quote breakout,
/// and shell switch injection.
pub fn is_safe_pinned_target(target: &str) -> bool {
    if target.chars().any(|c| c.is_control() || c == '"') {
        return false;
    }
    let t = target.trim();
    if t.is_empty() || t.len() > 2048 {
        return false;
    }
    if is_unc_or_device_path(t) {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("shell:") {
        let Some(rest) = t
            .get("shell:AppsFolder\\".len()..)
            .filter(|_| lower.starts_with("shell:appsfolder\\") || lower.starts_with("shell:appsfolder/"))
        else {
            return false;
        };
        if rest.is_empty() || rest.starts_with(['\\', '/']) || rest.contains("..") {
            return false;
        }
        // Reject shell/explorer command-line metacharacters and switch injection.
        if rest.contains(['&', '|', ';', '<', '>', '`', '$', '%', ','])
            || rest.contains(" /")
            || rest.contains(" -")
        {
            return false;
        }
        return true;
    }
    // Reject any URI scheme (http:, https:, ms-msdt:, search-ms:, file:\, etc.) or NTFS ADS;
    // only allow `:` as a standard Windows local drive prefix (`C:\...` or `C:/...`).
    if t.contains(':') {
        let b = t.as_bytes();
        let is_drive = b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/');
        if !is_drive || t.get(2..).is_none_or(|rest| rest.contains(':')) {
            return false;
        }
    }
    true
}

/// Build a safe HKCU\...\Run registry command string for the current executable.
/// Rejects UNC/device paths, control characters, and embedded quotes.
fn format_autostart_command(exe: &Path, add_portable: bool) -> Option<String> {
    let raw = exe.to_str()?;
    let normalized = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if normalized.is_empty()
        || is_unc_or_device_path(normalized)
        || normalized.chars().any(|c| c.is_control() || c == '"')
    {
        return None;
    }
    let mut cmd = format!("\"{normalized}\"");
    if add_portable {
        cmd.push_str(" --portable");
    }
    Some(cmd)
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn is_portable_dir(dir: &Path) -> bool {
    dir.join("portable.flag").is_file() || dir.join("data").join("config.json").is_file()
}

pub fn is_portable_mode() -> bool {
    if PORTABLE_CLI_FLAG.get().copied().unwrap_or(false) {
        return true;
    }
    exe_dir().is_some_and(|d| is_portable_dir(&d))
}

fn resolve_data_dir(portable: bool, exe_parent: Option<&Path>, appdata: Option<&Path>) -> Option<PathBuf> {
    if portable {
        if let Some(dir) = exe_parent {
            return Some(dir.join("data"));
        }
    }
    appdata.map(|base| base.join("WinBarA"))
}

pub fn data_dir() -> Option<PathBuf> {
    let exe_parent = exe_dir();
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let dir = resolve_data_dir(is_portable_mode(), exe_parent.as_deref(), appdata.as_deref())?;
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let mut len = 0u32;
        let exists = RegQueryValueExW(hkey, RUN_VALUE, None, None, None, Some(&mut len)).is_ok() && len > 2;
        let _ = RegCloseKey(hkey);
        exists
    }
}

pub fn set_autostart_enabled(enable: bool) -> bool {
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
        .is_err()
        {
            return false;
        }
        let ok = if enable {
            if let Ok(exe) = std::env::current_exe() {
                let add_portable = PORTABLE_CLI_FLAG.get().copied().unwrap_or(false)
                    && !exe.parent().is_some_and(is_portable_dir);
                if let Some(cmd) = format_autostart_command(&exe, add_portable) {
                    let wide: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
                    let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
                    RegSetValueExW(hkey, RUN_VALUE, 0, REG_SZ, Some(bytes)).is_ok()
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            let _ = RegDeleteValueW(hkey, RUN_VALUE);
            true
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub struct Config {
    pub pinned: Vec<String>,
}

fn backup_corrupt_config(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_CONFIG_BYTES) {
        return;
    }
    let bak = path.with_extension("json.corrupt");
    if bak.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let alt = path.with_extension(format!("json.corrupt.{ts}"));
        let _ = std::fs::copy(path, alt);
    } else {
        let _ = std::fs::copy(path, bak);
    }
}

/// Trim, validate, case-insensitively deduplicate (preserving first-seen order), and cap
/// pinned dock targets to `MAX_PINNED_APPS`.
fn sanitize_pinned_list<I>(items: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in items {
        let trimmed = raw.trim();
        if !is_safe_pinned_target(trimmed) {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
            if out.len() >= MAX_PINNED_APPS {
                break;
            }
        }
    }
    out
}

impl Config {
    fn path() -> Option<PathBuf> {
        Some(data_dir()?.join("config.json"))
    }

    pub fn load(default_pinned: impl FnOnce() -> Vec<String>) -> Self {
        if let Some(p) = Self::path() {
            Self::load_from_path(&p, default_pinned)
        } else {
            Self {
                pinned: sanitize_pinned_list(default_pinned()),
            }
        }
    }

    fn load_from_path(path: &Path, default_pinned: impl FnOnce() -> Vec<String>) -> Self {
        let mut corrupt_existing = false;
        if let Ok(raw) = read_file_to_string_capped(path, MAX_CONFIG_BYTES) {
            let cleaned = raw.trim_start_matches('\u{feff}');
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(cleaned) {
                let ver = val.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
                if ver >= CONFIG_VERSION {
                    if let Some(arr) = val.get("pinned").and_then(|v| v.as_array()) {
                        let list = sanitize_pinned_list(
                            arr.iter().filter_map(|v| v.as_str().map(str::to_string)),
                        );
                        // An explicit [] means the user unpinned every app.
                        if arr.is_empty() || !list.is_empty() {
                            return Self { pinned: list };
                        }
                    } else {
                        corrupt_existing = true;
                    }
                }
            } else {
                corrupt_existing = true;
            }
        } else if path.exists() {
            // File exists on disk but failed to read as UTF-8 (e.g. corrupt binary garbage).
            corrupt_existing = true;
        }

        if corrupt_existing {
            backup_corrupt_config(path);
        }

        // First run, corrupt recovery (after preserving backup), or one-time v1 -> v2 migration.
        let cfg = Self {
            pinned: sanitize_pinned_list(default_pinned()),
        };
        cfg.save_to_path(path);
        cfg
    }

    pub fn save(&self) {
        let Some(p) = Self::path() else { return };
        self.save_to_path(&p);
    }

    fn save_to_path(&self, path: &Path) {
        let safe_pinned = sanitize_pinned_list(self.pinned.iter().cloned());
        let val = serde_json::json!({
            "version": CONFIG_VERSION,
            "pinned": safe_pinned,
        });
        if let Ok(text) = serde_json::to_string_pretty(&val) {
            let _ = atomic_write_file(path, text.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_data_dir_switches_cleanly_between_portable_and_appdata() {
        let exe = Path::new(r"C:\Portable\MacDock");
        let appdata = Path::new(r"C:\Users\Demo\AppData\Roaming");
        assert_eq!(
            resolve_data_dir(true, Some(exe), Some(appdata)),
            Some(PathBuf::from(r"C:\Portable\MacDock\data"))
        );
        assert_eq!(
            resolve_data_dir(false, Some(exe), Some(appdata)),
            Some(PathBuf::from(r"C:\Users\Demo\AppData\Roaming\WinBarA"))
        );
    }

    #[test]
    fn pinned_target_validator_blocks_unc_control_and_shell_injection() {
        assert!(is_safe_pinned_target(r"C:\Windows\explorer.exe"));
        assert!(is_safe_pinned_target(r"C:\Program Files\App\app.lnk"));
        assert!(is_safe_pinned_target(r"shell:AppsFolder\Microsoft.WindowsStore_8wekyb3d8bbwe!App"));
        assert!(is_safe_pinned_target(
            r"shell:AppsFolder\{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\cmd.exe"
        ));

        assert!(!is_safe_pinned_target(""));
        assert!(!is_safe_pinned_target(r"\\attacker\share\evil.exe"));
        assert!(!is_safe_pinned_target("//attacker/share/evil.exe"));
        assert!(!is_safe_pinned_target(r"\\?\UNC\attacker\share\evil.exe"));
        assert!(!is_safe_pinned_target("file://attacker/share/evil.exe"));
        assert!(!is_safe_pinned_target(r"file:\attacker\share\evil.exe"));
        assert!(!is_safe_pinned_target(r"file:\\attacker\share\evil.exe"));
        assert!(!is_safe_pinned_target("FILE:/attacker/share/evil.exe"));
        assert!(!is_safe_pinned_target("http://example.com/evil.exe"));
        assert!(!is_safe_pinned_target("https://example.com/evil.exe"));
        assert!(!is_safe_pinned_target("ms-msdt:/id PCWDiagnostic"));
        assert!(!is_safe_pinned_target("search-ms:query=test"));
        assert!(!is_safe_pinned_target(r"C:\Windows\notepad.exe:hidden_ads"));
        assert!(!is_safe_pinned_target("C:relative.exe"));
        assert!(!is_safe_pinned_target("C:\\app.exe\" /c calc"));
        assert!(!is_safe_pinned_target("C:\\app.exe\ncalc.exe"));
        assert!(!is_safe_pinned_target("shell:RecycleBinFolder"));
        assert!(!is_safe_pinned_target(r"shell:AppsFolder\foo /select,C:\Windows\win.ini"));
        assert!(!is_safe_pinned_target(r"shell:AppsFolder\foo&calc.exe"));
        assert!(!is_safe_pinned_target(r"shell:AppsFolder\..\evil.exe"));
    }

    #[test]
    fn autostart_command_rejects_unc_and_embedded_quotes() {
        assert_eq!(
            format_autostart_command(Path::new(r"C:\Users\Demo\MacDock.exe"), false).as_deref(),
            Some("\"C:\\Users\\Demo\\MacDock.exe\"")
        );
        assert_eq!(
            format_autostart_command(Path::new(r"\\?\C:\Users\Demo\MacDock.exe"), true).as_deref(),
            Some("\"C:\\Users\\Demo\\MacDock.exe\" --portable")
        );
        assert!(format_autostart_command(Path::new(r"\\evil\share\MacDock.exe"), false).is_none());
        assert!(format_autostart_command(Path::new("C:\\Bad\"Path\\MacDock.exe"), false).is_none());
    }

    #[test]
    fn saved_empty_pins_survive_reload_but_missing_and_legacy_pins_are_initialized() {
        let dir = std::env::temp_dir().join(format!("macdock_empty_pins_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        Config { pinned: Vec::new() }.save_to_path(&path);
        let loaded = Config::load_from_path(&path, || panic!("rediscovered pins after unpinning all"));
        assert!(loaded.pinned.is_empty());

        for json in [r#"{"version":1,"pinned":[]}"#, r#"{"version":2}"#] {
            std::fs::write(&path, json).unwrap();
            let loaded = Config::load_from_path(&path, || vec![r"C:\Apps\default.exe".into()]);
            assert_eq!(loaded.pinned, [r"C:\Apps\default.exe"]);
        }
        let backup = std::fs::read_to_string(path.with_extension("json.corrupt")).unwrap();
        assert_eq!(backup, r#"{"version":2}"#);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_from_path_handles_bom_and_preserves_corrupt_backup() {
        let dir = std::env::temp_dir().join(format!("macdock_cfg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");

        // 1. UTF-8 BOM valid config is preserved intact
        let bom_json = "\u{feff}{\"version\":2,\"pinned\":[\"C:\\\\Windows\\\\notepad.exe\",\"\\\\\\\\evil\\\\share\\\\a.exe\"]}";
        std::fs::write(&cfg_path, bom_json).unwrap();
        let loaded = Config::load_from_path(&cfg_path, || vec![r"C:\Windows\explorer.exe".into()]);
        assert_eq!(loaded.pinned, vec![r"C:\Windows\notepad.exe"]);

        // 2. Corrupt JSON is backed up before falling back to defaults
        std::fs::write(&cfg_path, "{broken json").unwrap();
        let recovered = Config::load_from_path(&cfg_path, || vec![r"C:\Windows\explorer.exe".into()]);
        assert_eq!(recovered.pinned, vec![r"C:\Windows\explorer.exe"]);
        let bak_path = cfg_path.with_extension("json.corrupt");
        assert!(bak_path.is_file());
        assert_eq!(std::fs::read_to_string(&bak_path).unwrap(), "{broken json");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_target_handles_multibyte_unicode_and_emoji_without_panic() {
        assert!(is_safe_pinned_target(r"C:\程序\微信🚀\WeChat.exe"));
        assert!(is_safe_pinned_target("C:/用户/桌面/笔记✨.lnk"));
        assert!(!is_safe_pinned_target("中文:scheme"));
        assert!(!is_safe_pinned_target("🚀:payload"));
        assert!(!is_safe_pinned_target(r"C:\程序\微信🚀.exe:ads"));
    }

    #[test]
    fn config_caps_dedups_and_rejects_oversized_files() {
        let dir = std::env::temp_dir().join(format!("macdock_cfg_cap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");

        // Deduplicates case-insensitively and caps at MAX_PINNED_APPS
        let mut many: Vec<String> = vec![
            r"C:\Apps\Demo.exe".into(),
            r"c:\apps\demo.exe".into(),
            r"  C:\Apps\Demo.exe  ".into(),
        ];
        for i in 0..(MAX_PINNED_APPS + 20) {
            many.push(format!(r"C:\程序\应用_{i}.exe"));
        }
        let cfg = Config { pinned: many };
        cfg.save_to_path(&cfg_path);
        let loaded = Config::load_from_path(&cfg_path, || vec![r"C:\Windows\explorer.exe".into()]);
        assert_eq!(loaded.pinned.len(), MAX_PINNED_APPS);
        assert_eq!(loaded.pinned[0], r"C:\Apps\Demo.exe");
        assert_eq!(loaded.pinned[1], r"C:\程序\应用_0.exe");

        // Oversized file (> MAX_CONFIG_BYTES) falls back to defaults without OOM or copying huge backup
        let oversized = vec![b' '; (MAX_CONFIG_BYTES as usize) + 64];
        std::fs::write(&cfg_path, oversized).unwrap();
        let recovered = Config::load_from_path(&cfg_path, || vec![r"C:\Windows\explorer.exe".into()]);
        assert_eq!(recovered.pinned, vec![r"C:\Windows\explorer.exe"]);
        assert!(!cfg_path.with_extension("json.corrupt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
