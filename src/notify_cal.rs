//! Native Windows 11 Notifications reader (`winsqlite3.dll` -> `wpndatabase.db`),
//! persistent dismissal store, Do-Not-Disturb toggle, exact 1900-2100 Chinese Lunar calendar,
//! Gregorian month grid generator, and built-in Focus Timer.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, FILETIME, HANDLE, SYSTEMTIME};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE,
};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

// ============================================================================
// 1. Notification Model & Persistent Dismissal Store
// ============================================================================

#[derive(Clone, Debug)]
pub struct NoticeItem {
    pub id: u32,
    pub aumid: String,
    pub app_name: String,
    pub arrival_ft: i64,
    pub time_label: String,
    pub title: String,
    pub body: String,
}

const SEVEN_DAYS_FT: i64 = 7 * 86_400 * 10_000_000;
const MAX_DISMISS_STORE_BYTES: u64 = 1024 * 1024; // 1 MiB cap against huge-file OOM

#[derive(Default)]
struct DismissStore {
    cleared_before: i64,
    dismissed_ids: HashMap<u32, i64>,
}

fn store_path() -> Option<PathBuf> {
    Some(crate::config::data_dir()?.join("notifications_dismissed.json"))
}

impl DismissStore {
    fn load() -> Self {
        let Some(p) = store_path() else { return Self::default() };
        let Ok(raw) = crate::config::read_file_to_string_capped(&p, MAX_DISMISS_STORE_BYTES) else {
            return Self::default();
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) else {
            return Self::default();
        };
        let mut s = Self::default();
        if let Some(cb) = v.get("cleared_before").and_then(|x| x.as_i64()) {
            s.cleared_before = cb;
        }
        if let Some(obj) = v.get("dismissed_ids").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                if let (Ok(id), Some(at)) = (k.parse::<u32>(), val.as_i64()) {
                    s.dismissed_ids.insert(id, at);
                }
            }
        }
        s
    }

    fn save(&self) {
        let Some(p) = store_path() else { return };
        let map: serde_json::Map<String, serde_json::Value> = self
            .dismissed_ids
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::from(*v)))
            .collect();
        let val = serde_json::json!({
            "cleared_before": self.cleared_before,
            "dismissed_ids": map,
        });
        let _ = crate::config::atomic_write_file(&p, val.to_string().as_bytes());
    }

    fn is_dismissed(&self, id: u32, at: i64) -> bool {
        at <= self.cleared_before || (id != 0 && self.dismissed_ids.contains_key(&id))
    }

    fn dismiss_one(&mut self, id: u32, at: i64) {
        if id != 0 {
            self.dismissed_ids.insert(id, at);
        }
        let now = now_filetime();
        let floor = self.cleared_before.max(now.saturating_sub(SEVEN_DAYS_FT));
        self.dismissed_ids.retain(|_, &mut t| t > floor);
    }

    fn clear_all(&mut self, cutoff: i64) {
        self.cleared_before = self.cleared_before.max(cutoff);
        self.dismissed_ids.clear();
    }
}

static DISMISSED: LazyLock<Mutex<DismissStore>> = LazyLock::new(|| Mutex::new(DismissStore::load()));

fn now_filetime() -> i64 {
    let ft = unsafe { GetSystemTimeAsFileTime() };
    ((ft.dwHighDateTime as i64) << 32) | (ft.dwLowDateTime as u32 as i64)
}

pub fn dismiss_notice(id: u32, arrival_ft: i64) {
    if let Ok(mut s) = DISMISSED.lock() {
        s.dismiss_one(id, arrival_ft);
        s.save();
    }
}

pub fn clear_all_notices(latest_ft: i64) {
    let cutoff = latest_ft.max(now_filetime());
    if let Ok(mut s) = DISMISSED.lock() {
        s.clear_all(cutoff);
        s.save();
    }
}

// ============================================================================
// 2. Zero-Dependency `winsqlite3.dll` Reader for Windows `wpndatabase.db`
// ============================================================================

// `winsqlite3.dll` exports `SQLITE_API` (`__stdcall` on x86, standard ABI on x64/ARM64);
// `extern "system"` matches both architectures cleanly and aligns with `GetProcAddress`.
type SqlOpen = unsafe extern "system" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type SqlClose = unsafe extern "system" fn(*mut c_void) -> c_int;
type SqlBusy = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type SqlPrepare =
    unsafe extern "system" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int;
type SqlStep = unsafe extern "system" fn(*mut c_void) -> c_int;
type SqlFinalize = unsafe extern "system" fn(*mut c_void) -> c_int;
type SqlColText = unsafe extern "system" fn(*mut c_void, c_int) -> *const c_char;
type SqlColI64 = unsafe extern "system" fn(*mut c_void, c_int) -> i64;

struct SqliteApi {
    open: SqlOpen,
    close: SqlClose,
    busy: SqlBusy,
    prepare: SqlPrepare,
    step: SqlStep,
    finalize: SqlFinalize,
    col_text: SqlColText,
    col_i64: SqlColI64,
}

impl SqliteApi {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<SqliteApi>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            // Pin to System32 to prevent DLL planting via CWD or app directory.
            let lib = LoadLibraryExW(w!("winsqlite3.dll"), HANDLE::default(), LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            macro_rules! sym {
                ($name:expr, $t:ty) => {
                    match GetProcAddress(lib, $name) {
                        Some(p) => std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(p),
                        None => {
                            let _ = FreeLibrary(lib);
                            return None;
                        }
                    }
                };
            }
            // Prefer sqlite3_close_v2 so lingering statements never leak DB file locks.
            let close = match GetProcAddress(lib, s!("sqlite3_close_v2"))
                .or_else(|| GetProcAddress(lib, s!("sqlite3_close")))
            {
                Some(p) => std::mem::transmute::<unsafe extern "system" fn() -> isize, SqlClose>(p),
                None => {
                    let _ = FreeLibrary(lib);
                    return None;
                }
            };
            Some(Self {
                open: sym!(s!("sqlite3_open_v2"), SqlOpen),
                close,
                busy: sym!(s!("sqlite3_busy_timeout"), SqlBusy),
                prepare: sym!(s!("sqlite3_prepare_v2"), SqlPrepare),
                step: sym!(s!("sqlite3_step"), SqlStep),
                finalize: sym!(s!("sqlite3_finalize"), SqlFinalize),
                col_text: sym!(s!("sqlite3_column_text"), SqlColText),
                col_i64: sym!(s!("sqlite3_column_int64"), SqlColI64),
            })
        })
        .as_ref()
    }
}

struct SqliteDbGuard {
    api: &'static SqliteApi,
    db: *mut c_void,
}

impl Drop for SqliteDbGuard {
    fn drop(&mut self) {
        if !self.db.is_null() {
            unsafe { (self.api.close)(self.db) };
            self.db = std::ptr::null_mut();
        }
    }
}

struct SqliteStmtGuard {
    api: &'static SqliteApi,
    stmt: *mut c_void,
}

impl Drop for SqliteStmtGuard {
    fn drop(&mut self) {
        if !self.stmt.is_null() {
            unsafe { (self.api.finalize)(self.stmt) };
            self.stmt = std::ptr::null_mut();
        }
    }
}

const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_URI: c_int = 0x0000_0040;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const MAX_TOAST_XML_BYTES: usize = 64 * 1024;
const MAX_TEXT_TAG_SCANS: usize = 128;
const MAX_XML_ENTITY_BYTES: usize = 12;

fn is_symlink_or_reparse(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Build a properly percent-encoded SQLite `file:///` read-only URI for a Windows path.
/// Encodes `%`, `?`, `#` so profile paths containing special characters never truncate the URI.
fn sqlite_ro_uri(path: &str, immutable: bool) -> String {
    let mut uri = String::with_capacity(path.len() + 32);
    uri.push_str("file:///");
    for ch in path.chars() {
        match ch {
            '\\' => uri.push('/'),
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            _ => uri.push(ch),
        }
    }
    if immutable {
        uri.push_str("?mode=ro&immutable=1");
    } else {
        uri.push_str("?mode=ro");
    }
    uri
}

fn open_wpndb_readonly(api: &'static SqliteApi, db_path: &str) -> Option<SqliteDbGuard> {
    // 1. Read-only URI mode (can read live WAL notifications without ever writing).
    // 2. Fallback to immutable=1 URI if WpnUserService locks -shm/-wal or denies shared-memory mapping.
    // 3. Final fallback to plain SQLITE_OPEN_READONLY if the system winsqlite3 build lacks URI support.
    let attempts = [
        (sqlite_ro_uri(db_path, false), SQLITE_OPEN_READONLY | SQLITE_OPEN_URI),
        (sqlite_ro_uri(db_path, true), SQLITE_OPEN_READONLY | SQLITE_OPEN_URI),
        (db_path.to_string(), SQLITE_OPEN_READONLY),
    ];
    for (target, flags) in attempts {
        let Ok(cpath) = CString::new(target) else { continue };
        let mut raw_db = std::ptr::null_mut();
        let rc = unsafe { (api.open)(cpath.as_ptr(), &mut raw_db, flags, std::ptr::null()) };
        let guard = SqliteDbGuard { api, db: raw_db };
        if rc == 0 && !guard.db.is_null() {
            return Some(guard);
        }
        // `guard` drops here and calls sqlite3_close_v2 even if sqlite3_open_v2 allocated a handle on error.
    }
    None
}

pub fn load_notifications() -> Vec<NoticeItem> {
    let mut out = Vec::new();
    let Ok(local) = std::env::var("LOCALAPPDATA") else { return out };
    let db_path = format!(r"{local}\Microsoft\Windows\Notifications\wpndatabase.db");
    let path_ref = std::path::Path::new(&db_path);
    if !path_ref.exists() || is_symlink_or_reparse(path_ref) {
        return out;
    }
    let Some(api) = SqliteApi::get() else { return out };
    let Some(db_guard) = open_wpndb_readonly(api, &db_path) else {
        return out;
    };
    unsafe { (api.busy)(db_guard.db, 180) };

    let Ok(sql) = CString::new(
        "SELECT n.Id, h.PrimaryId, n.ArrivalTime, substr(cast(n.Payload as text), 1, 16384) \
         FROM Notification n JOIN NotificationHandler h ON h.RecordId = n.HandlerId \
         WHERE n.Type = 'toast' ORDER BY n.ArrivalTime DESC LIMIT 40",
    ) else {
        return out;
    };

    let mut raw_stmt = std::ptr::null_mut();
    let prep_rc = unsafe { (api.prepare)(db_guard.db, sql.as_ptr(), -1, &mut raw_stmt, std::ptr::null_mut()) };
    // Declared after db_guard so Drop always finalizes stmt BEFORE closing db even on error/panic.
    let stmt_guard = SqliteStmtGuard { api, stmt: raw_stmt };
    if prep_rc == 0 && !stmt_guard.stmt.is_null() {
        let mut name_cache: HashMap<String, String> = HashMap::new();
        while unsafe { (api.step)(stmt_guard.stmt) } == 100 {
            let id = u32::try_from(unsafe { (api.col_i64)(stmt_guard.stmt, 0) }.max(0)).unwrap_or(0);
            let aumid_ptr = unsafe { (api.col_text)(stmt_guard.stmt, 1) };
            if aumid_ptr.is_null() {
                continue;
            }
            let aumid = unsafe { CStr::from_ptr(aumid_ptr) }.to_string_lossy().into_owned();
            let at = unsafe { (api.col_i64)(stmt_guard.stmt, 2) };
            if DISMISSED.lock().is_ok_and(|s| s.is_dismissed(id, at)) {
                continue;
            }
            let payload_ptr = unsafe { (api.col_text)(stmt_guard.stmt, 3) };
            let lines = if payload_ptr.is_null() {
                Vec::new()
            } else {
                parse_toast_text_nodes(&unsafe { CStr::from_ptr(payload_ptr) }.to_string_lossy())
            };
            if lines.is_empty() {
                continue;
            }
            let app_name = name_cache
                .entry(aumid.clone())
                .or_insert_with(|| resolve_app_label(&aumid))
                .clone();
            let title = lines[0].clone();
            let body = if lines.len() > 1 {
                lines[1..].join(" ")
            } else {
                String::new()
            };
            out.push(NoticeItem {
                id,
                aumid,
                app_name,
                arrival_ft: at,
                time_label: format_filetime_hm(at),
                title,
                body,
            });
        }
    }
    out
}

fn resolve_app_label(aumid: &str) -> String {
    if !crate::config::is_unc_or_device_path(aumid) {
        if crate::config::is_safe_pinned_target(&format!(r"shell:AppsFolder\{aumid}")) {
            if let Some(name) = crate::shell::display_name(&format!(r"shell:AppsFolder\{aumid}")) {
                return name;
            }
        }
        if std::path::Path::new(aumid).exists() {
            if let Some(name) = crate::shell::display_name(aumid) {
                return name.trim_end_matches(".exe").to_string();
            }
            if let Some(stem) = std::path::Path::new(aumid).file_stem() {
                return stem.to_string_lossy().into_owned();
            }
        }
    }
    let clean = aumid.split('!').next().unwrap_or(aumid);
    let clean = clean.split('_').next().unwrap_or(clean);
    clean
        .rsplit(['.', '\\', '/'])
        .next()
        .unwrap_or(clean)
        .to_string()
}

fn is_safe_xml_char(ch: char) -> bool {
    let u = ch as u32;
    u >= 0x20 || matches!(ch, '\t' | '\n' | '\r')
}

fn decode_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_TOAST_XML_BYTES));
    let mut rest = input;
    while let Some((before, after)) = rest.split_once('&') {
        out.push_str(before);
        // Bound `;` search to MAX_XML_ENTITY_BYTES to prevent O(N^2) DoS on `&`-flooded payloads.
        // Searching raw bytes for ASCII `;` always yields a valid UTF-8 char boundary.
        let bounded_semi = after
            .as_bytes()
            .iter()
            .take(MAX_XML_ENTITY_BYTES)
            .position(|&b| b == b';');
        if let Some((ent, tail)) = bounded_semi.and_then(|semi| {
            let ent = after.get(..semi)?;
            let tail = after.get(semi + 1..)?;
            Some((ent, tail))
        }) {
            let decoded_char = match ent {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                _ => {
                    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16)
                            .ok()
                            .and_then(char::from_u32)
                            .filter(|&c| is_safe_xml_char(c))
                    } else if let Some(dec) = ent.strip_prefix('#') {
                        dec.parse::<u32>()
                            .ok()
                            .and_then(char::from_u32)
                            .filter(|&c| is_safe_xml_char(c))
                    } else {
                        None
                    }
                }
            };
            if let Some(ch) = decoded_char {
                out.push(ch);
                rest = tail;
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Find the closing `>` of an opening XML tag while respecting single- and double-quoted attributes.
/// Returns `(byte_index_of_gt, is_self_closing)`.
fn find_tag_close(s: &str) -> Option<(usize, bool)> {
    let mut quote: Option<u8> = None;
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => {
                    let prev_non_ws = bytes[..i]
                        .iter()
                        .rposition(|c| !c.is_ascii_whitespace())
                        .map(|p| bytes[p]);
                    return Some((i, prev_non_ws == Some(b'/')));
                }
                _ => {}
            },
        }
    }
    None
}

fn cap_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

fn parse_toast_text_nodes(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = cap_utf8_prefix(xml, MAX_TOAST_XML_BYTES);
    let mut scans = 0usize;
    while let Some((_, part)) = rest.split_once("<text") {
        scans += 1;
        if scans > MAX_TEXT_TAG_SCANS {
            break;
        }
        rest = part;
        if !part.starts_with([' ', '>', '/', '\t', '\n', '\r']) {
            continue;
        }
        let Some((gt_idx, self_closing)) = find_tag_close(part) else {
            break;
        };
        let Some(after_open) = part.get(gt_idx + 1..) else {
            break;
        };
        if self_closing {
            rest = after_open;
            continue;
        }
        let Some((content, tail)) = after_open.split_once("</text>") else {
            break;
        };
        rest = tail;
        let trimmed = content.trim();
        let decoded = if let Some(cdata) = trimmed.strip_prefix("<![CDATA[").and_then(|s| s.strip_suffix("]]>")) {
            cdata.chars().filter(|&c| is_safe_xml_char(c)).collect()
        } else {
            decode_xml_entities(trimmed)
        };
        let compact = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
        if !compact.is_empty() {
            out.push(compact.chars().take(180).collect());
        }
        if out.len() >= 3 {
            break;
        }
    }
    out
}

fn format_filetime_hm(ft_i64: i64) -> String {
    if ft_i64 <= 0 {
        return String::new();
    }
    let ft = FILETIME {
        dwLowDateTime: (ft_i64 as u64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: ((ft_i64 as u64) >> 32) as u32,
    };
    let mut utc_st = SYSTEMTIME::default();
    let mut st = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc_st).is_ok()
            && SystemTimeToTzSpecificLocalTime(None, &utc_st, &mut st).is_ok()
        {
            return format!("{:02}:{:02}", st.wHour, st.wMinute);
        }
    }
    String::new()
}

// ============================================================================
// 3. Do-Not-Disturb (ToastEnabled registry flag)
// ============================================================================

const NOTIF_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings");

pub fn read_dnd() -> bool {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, NOTIF_KEY, 0, KEY_READ, &mut hk).is_err() {
            return false;
        }
        let mut val = 1u32;
        let mut reg_ty = REG_VALUE_TYPE(0);
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hk,
            w!("NOC_GLOBAL_SETTING_TOASTS_ENABLED"),
            None,
            Some(&mut reg_ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hk);
        ok && reg_ty == REG_DWORD && size == std::mem::size_of::<u32>() as u32 && val == 0
    }
}

pub fn set_dnd(dnd_on: bool) {
    unsafe {
        let mut hk = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            NOTIF_KEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hk,
            None,
        )
        .is_err()
        {
            return;
        }
        let toasts_enabled: u32 = if dnd_on { 0 } else { 1 };
        let bytes = toasts_enabled.to_le_bytes();
        let _ = RegSetValueExW(hk, w!("NOC_GLOBAL_SETTING_TOASTS_ENABLED"), 0, REG_DWORD, Some(&bytes));
        let _ = RegCloseKey(hk);
    }
}

// ============================================================================
// 4. Focus Session Timer (matching Win11 "30 分钟 · 开始专注")
// ============================================================================

/// Process-wide backup of pre-focus DND state (-1 = none, 0 = off, 1 = on) so panic hooks,
/// shutdown, and re-entrant WM_ENDSESSION can always restore the user's original DND setting.
static FOCUS_DND_BACKUP: AtomicI8 = AtomicI8::new(-1);

/// Restore Windows Do-Not-Disturb if a Focus Session modified it and has not yet restored it.
pub fn restore_dnd_on_exit() {
    let prev = FOCUS_DND_BACKUP.swap(-1, Ordering::AcqRel);
    if prev == 0 {
        set_dnd(false);
    } else if prev == 1 {
        set_dnd(true);
    }
}

#[derive(Clone, Debug)]
pub struct FocusTimer {
    pub minutes: u32,
    pub running: bool,
    pub paused: bool,
    pub remaining: Duration,
    pub total: Duration,
    last_tick: Option<Instant>,
    dnd_before_focus: Option<bool>,
}

impl Drop for FocusTimer {
    fn drop(&mut self) {
        if let Some(prev) = self.dnd_before_focus.take() {
            FOCUS_DND_BACKUP.store(-1, Ordering::Release);
            set_dnd(prev);
        }
    }
}

impl Default for FocusTimer {
    fn default() -> Self {
        Self {
            minutes: 30,
            running: false,
            paused: false,
            remaining: Duration::from_secs(30 * 60),
            total: Duration::from_secs(30 * 60),
            last_tick: None,
            dnd_before_focus: None,
        }
    }
}

impl FocusTimer {
    pub fn adjust_minutes(&mut self, delta: i32) {
        if self.running {
            return;
        }
        let next = (self.minutes as i32).saturating_add(delta).clamp(5, 120) as u32;
        self.minutes = next;
        self.total = Duration::from_secs(next as u64 * 60);
        self.remaining = self.total;
    }

    pub fn start(&mut self) {
        self.total = Duration::from_secs(self.minutes as u64 * 60);
        self.remaining = self.total;
        self.running = true;
        self.paused = false;
        self.last_tick = Some(Instant::now());
        if self.dnd_before_focus.is_none() {
            let prev = read_dnd();
            self.dnd_before_focus = Some(prev);
            FOCUS_DND_BACKUP.store(if prev { 1 } else { 0 }, Ordering::Release);
            if !prev {
                set_dnd(true);
            }
        }
    }

    pub fn toggle_pause(&mut self) {
        if !self.running {
            return;
        }
        self.tick();
        self.paused = !self.paused;
        self.last_tick = if self.paused { None } else { Some(Instant::now()) };
    }

    pub fn stop(&mut self) {
        self.running = false;
        self.paused = false;
        self.last_tick = None;
        self.remaining = Duration::from_secs(self.minutes as u64 * 60);
        if let Some(prev) = self.dnd_before_focus.take() {
            FOCUS_DND_BACKUP.store(-1, Ordering::Release);
            set_dnd(prev);
        }
    }

    /// Advance countdown. Returns true if visible timer text or state changed.
    pub fn tick(&mut self) -> bool {
        if !self.running || self.paused {
            return false;
        }
        let now = Instant::now();
        let Some(last) = self.last_tick else {
            self.last_tick = Some(now);
            return false;
        };
        let elapsed = now.duration_since(last);
        if elapsed < Duration::from_millis(250) {
            return false;
        }
        let prev_secs = self.remaining.as_secs();
        self.last_tick = Some(now);
        self.remaining = self.remaining.saturating_sub(elapsed);
        if self.remaining.is_zero() {
            self.stop();
            return true;
        }
        self.remaining.as_secs() != prev_secs
    }

    pub fn remaining_label(&self) -> String {
        let secs = self.remaining.as_secs();
        let m = secs / 60;
        let s = secs % 60;
        format!("{:02}:{:02}", m, s)
    }

    pub fn progress(&self) -> f32 {
        let tot = self.total.as_secs_f32().max(1.0);
        (1.0 - self.remaining.as_secs_f32() / tot).clamp(0.0, 1.0)
    }
}

// ============================================================================
// 5. Gregorian Month Grid & Exact 1900-2100 Chinese Lunar Calendar
// ============================================================================

#[derive(Clone, Copy, Debug)]
pub struct CalCell {
    pub day: u32,
    pub in_month: bool,
    pub is_today: bool,
}

pub fn weekday_zh(dow: u16) -> &'static str {
    match dow {
        0 => "星期日",
        1 => "星期一",
        2 => "星期二",
        3 => "星期三",
        4 => "星期四",
        5 => "星期五",
        6 => "星期六",
        _ => "",
    }
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap_year(y) { 29 } else { 28 },
        _ => 30,
    }
}

/// Sakamoto's algorithm: returns 0 = Monday .. 6 = Sunday.
fn weekday_mon0(y: i32, m: u32, d: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if m < 3 { y - 1 } else { y };
    let sun0 = (y + y / 4 - y / 100 + y / 400 + T[(m.clamp(1, 12) - 1) as usize] + d as i32).rem_euclid(7);
    ((sun0 + 6) % 7) as u32
}

pub fn build_month_grid(view_y: i32, view_m: u32, today_y: i32, today_m: u32, today_d: u32) -> [CalCell; 42] {
    let view_m = view_m.clamp(1, 12);
    let first_col = weekday_mon0(view_y, view_m, 1);
    let cur_days = days_in_month(view_y, view_m);
    let (prev_y, prev_m) = if view_m == 1 { (view_y.saturating_sub(1), 12) } else { (view_y, view_m - 1) };
    let prev_days = days_in_month(prev_y, prev_m);

    let mut cells = [CalCell { day: 1, in_month: false, is_today: false }; 42];
    for i in 0..42u32 {
        if i < first_col {
            cells[i as usize] = CalCell {
                day: prev_days - (first_col - 1 - i),
                in_month: false,
                is_today: false,
            };
        } else if i < first_col + cur_days {
            let d = i - first_col + 1;
            cells[i as usize] = CalCell {
                day: d,
                in_month: true,
                is_today: view_y == today_y && view_m == today_m && d == today_d,
            };
        } else {
            cells[i as usize] = CalCell {
                day: i - (first_col + cur_days) + 1,
                in_month: false,
                is_today: false,
            };
        }
    }
    cells
}

// Standard 1900-2100 Chinese Lunar Calendar table (base date: 1900-01-31 = Lunar 1900-01-01).
// Bits 0..3: leap month (0 if none), bits 4..15: 12 months (1=30d, 0=29d), bit 16: leap month days (1=30d, 0=29d).
const LUNAR_INFO: [u32; 201] = [
    0x04bd8, 0x04ae0, 0x0a570, 0x054d5, 0x0d260, 0x0d950, 0x16554, 0x056a0, 0x09ad0, 0x055d2,
    0x04ae0, 0x0a5b6, 0x0a4d0, 0x0d250, 0x1d255, 0x0b540, 0x0d6a0, 0x0ada2, 0x095b0, 0x14977,
    0x04970, 0x0a4b0, 0x0b4b5, 0x06a50, 0x06d40, 0x1ab54, 0x02b60, 0x09570, 0x052f2, 0x04970,
    0x06566, 0x0d4a0, 0x0ea50, 0x06e95, 0x05ad0, 0x02b60, 0x186e3, 0x092e0, 0x1c8d7, 0x0c950,
    0x0d4a0, 0x1d8a6, 0x0b550, 0x056a0, 0x1a5b4, 0x025d0, 0x092d0, 0x0d2b2, 0x0a950, 0x0b557,
    0x06ca0, 0x0b550, 0x15355, 0x04da0, 0x0a5b0, 0x14573, 0x052b0, 0x0a9a8, 0x0e950, 0x06aa0,
    0x0aea6, 0x0ab50, 0x04b60, 0x0aae4, 0x0a570, 0x05260, 0x0f263, 0x0d950, 0x05b57, 0x056a0,
    0x096d0, 0x04dd5, 0x04ad0, 0x0a4d0, 0x0d4d4, 0x0d250, 0x0d558, 0x0b540, 0x0b6a0, 0x195a6,
    0x095b0, 0x049b0, 0x0a974, 0x0a4b0, 0x0b27a, 0x06a50, 0x06d40, 0x0af46, 0x0ab60, 0x09570,
    0x04af5, 0x04970, 0x064b0, 0x074a3, 0x0ea50, 0x06b58, 0x05ac0, 0x0ab60, 0x096d5, 0x092e0,
    0x0c960, 0x0d954, 0x0d4a0, 0x0da50, 0x07552, 0x056a0, 0x0abb7, 0x025d0, 0x092d0, 0x0cab5,
    0x0a950, 0x0b4a0, 0x0baa4, 0x0ad50, 0x055d9, 0x04ba0, 0x0a5b0, 0x15176, 0x052b0, 0x0a930,
    0x07954, 0x06aa0, 0x0ad50, 0x05b52, 0x04b60, 0x0a6e6, 0x0a4e0, 0x0d260, 0x0ea65, 0x0d530,
    0x05aa0, 0x076a3, 0x096d0, 0x04afb, 0x04ad0, 0x0a4d0, 0x1d0b6, 0x0d250, 0x0d520, 0x0dd45,
    0x0b5a0, 0x056d0, 0x055b2, 0x049b0, 0x0a577, 0x0a4b0, 0x0aa50, 0x1b255, 0x06d20, 0x0ada0,
    0x14b63, 0x09370, 0x049f8, 0x04970, 0x064b0, 0x168a6, 0x0ea50, 0x06b20, 0x1a6c4, 0x0aae0,
    0x092e0, 0x0d2e3, 0x0c960, 0x0d557, 0x0d4a0, 0x0da50, 0x05d55, 0x056a0, 0x0a6d0, 0x055d4,
    0x052d0, 0x0a9b8, 0x0a950, 0x0b4a0, 0x0b6a6, 0x0ad50, 0x055a0, 0x0aba4, 0x0a5b0, 0x052b0,
    0x0b273, 0x06930, 0x07337, 0x06aa0, 0x0ad50, 0x14b55, 0x04b60, 0x0a570, 0x054e4, 0x0d160,
    0x0e968, 0x0d520, 0x0daa0, 0x16aa6, 0x056d0, 0x04ae0, 0x0a9d4, 0x0a2d0, 0x0d150, 0x0f252,
    0x0d520,
];

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn lunar_leap_month(idx: usize) -> u32 {
    LUNAR_INFO[idx] & 0x0F
}

fn lunar_leap_days(idx: usize) -> i64 {
    if lunar_leap_month(idx) != 0 {
        if (LUNAR_INFO[idx] & 0x10000) != 0 { 30 } else { 29 }
    } else {
        0
    }
}

fn lunar_month_days(idx: usize, month: u32) -> i64 {
    if (LUNAR_INFO[idx] & (0x10000 >> month)) != 0 { 30 } else { 29 }
}

fn lunar_year_days(idx: usize) -> i64 {
    let mut sum = 348i64;
    let info = LUNAR_INFO[idx];
    let mut mask = 0x8000u32;
    while mask > 0x08 {
        if (info & mask) != 0 {
            sum += 1;
        }
        mask >>= 1;
    }
    sum + lunar_leap_days(idx)
}

/// Convert a Gregorian date (1900-01-31 .. 2100-12-31) into Chinese lunar label, e.g. `"冬月廿三"`.
pub fn lunar_label(year: i32, month: u32, day: u32) -> String {
    if !(1900..=2101).contains(&year) || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return String::new();
    }
    let base = days_from_civil(1900, 1, 31);
    let mut offset = days_from_civil(year, month, day) - base;
    if offset < 0 {
        return String::new();
    }
    let mut y_idx = 0usize;
    while y_idx < LUNAR_INFO.len() {
        let yd = lunar_year_days(y_idx);
        if offset < yd {
            break;
        }
        offset -= yd;
        y_idx += 1;
    }
    if y_idx >= LUNAR_INFO.len() {
        return String::new();
    }
    let leap = lunar_leap_month(y_idx);
    let mut is_leap = false;
    let mut lm = 1u32;
    while lm <= 12 {
        let md = if is_leap {
            lunar_leap_days(y_idx)
        } else {
            lunar_month_days(y_idx, lm)
        };
        if offset < md {
            break;
        }
        offset -= md;
        if leap > 0 && lm == leap && !is_leap {
            is_leap = true;
        } else {
            if is_leap {
                is_leap = false;
            }
            lm += 1;
        }
    }
    let ld = (offset + 1) as u32;

    const MONTHS: [&str; 12] = [
        "正月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "冬月", "腊月",
    ];
    const TENS: [&str; 4] = ["初", "十", "廿", "三"];
    const DIGITS: [&str; 10] = ["十", "一", "二", "三", "四", "五", "六", "七", "八", "九"];

    let m_str = MONTHS[(lm.clamp(1, 12) - 1) as usize];
    let d_str = match ld {
        10 => "初十".to_string(),
        20 => "二十".to_string(),
        30 => "三十".to_string(),
        _ => format!("{}{}", TENS[(ld / 10).min(3) as usize], DIGITS[(ld % 10) as usize]),
    };
    if is_leap {
        format!("闰{m_str}{d_str}")
    } else {
        format!("{m_str}{d_str}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lunar_calendar_matches_known_dates_including_screenshot() {
        assert_eq!(lunar_label(2026, 12, 31), "冬月廿三");
        assert_eq!(lunar_label(2025, 1, 29), "正月初一");
        assert_eq!(lunar_label(2026, 2, 17), "正月初一");
        assert_eq!(weekday_mon0(2026, 12, 31), 3); // Thursday
    }

    #[test]
    fn toast_xml_parser_extracts_title_and_body() {
        let xml = r#"<toast><visual><binding><text>屏幕截图已复制到剪贴板</text><text>已自动保存到屏幕截图文件夹。</text></binding></visual></toast>"#;
        let lines = parse_toast_text_nodes(xml);
        assert_eq!(lines, vec!["屏幕截图已复制到剪贴板", "已自动保存到屏幕截图文件夹。"]);
    }

    #[test]
    fn toast_xml_parser_handles_self_closing_quoted_attrs_cdata_and_entities() {
        let xml = concat!(
            r#"<toast><visual><binding>"#,
            r#"<text id="1" />"#,
            r#"<text hint-style="a>b">Tom &amp; Jerry&#39;s &#x27;Show&#x27; &amp;lt;1&amp;gt;</text>"#,
            r#"<text><![CDATA[Literal &lt;tag&gt; stays literal]]></text>"#,
            r#"<text>Unclosed tail"#,
        );
        let lines = parse_toast_text_nodes(xml);
        assert_eq!(
            lines,
            vec![
                "Tom & Jerry's 'Show' &lt;1&gt;",
                "Literal &lt;tag&gt; stays literal",
            ]
        );
    }

    #[test]
    fn focus_timer_adjusts_and_formats_cleanly() {
        let mut t = FocusTimer::default();
        assert_eq!(t.minutes, 30);
        t.adjust_minutes(5);
        assert_eq!(t.minutes, 35);
        assert_eq!(t.remaining_label(), "35:00");
        t.adjust_minutes(-100);
        assert_eq!(t.minutes, 5);
        t.adjust_minutes(i32::MAX);
        assert_eq!(t.minutes, 120);
    }

    #[test]
    fn sqlite_ro_uri_encodes_special_path_chars_and_modes() {
        let p = r"C:\Users\A#B%20?C\AppData\Local\Microsoft\Windows\Notifications\wpndatabase.db";
        assert_eq!(
            sqlite_ro_uri(p, false),
            "file:///C:/Users/A%23B%2520%3FC/AppData/Local/Microsoft/Windows/Notifications/wpndatabase.db?mode=ro"
        );
        assert_eq!(
            sqlite_ro_uri(p, true),
            "file:///C:/Users/A%23B%2520%3FC/AppData/Local/Microsoft/Windows/Notifications/wpndatabase.db?mode=ro&immutable=1"
        );
    }

    #[test]
    fn toast_xml_parser_handles_huge_adversarial_and_utf8_edge_cases() {
        // Adversarial `&`-flood without `;` must stay linear and not panic or hang
        let amp_flood = format!("<text>{}</text>", "&".repeat(8192));
        let lines = parse_toast_text_nodes(&amp_flood);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), 180);

        // NUL and C0 control character numeric entities are rejected (left literal, never injected as NUL)
        let ctrl = "<text>A&#0;B&#x07;C&#10;D</text>";
        let lines = parse_toast_text_nodes(ctrl);
        assert_eq!(lines, vec!["A&#0;B&#x07;C D"]);

        // Multi-byte UTF-8 boundary right at MAX_TOAST_XML_BYTES never panics
        let mut huge = String::from("<text>");
        while huge.len() < MAX_TOAST_XML_BYTES + 32 {
            huge.push('中');
        }
        huge.push_str("</text>");
        assert!(parse_toast_text_nodes(&huge).is_empty()); // truncated before closing </text>, no panic

        // Excessive self-closing <text /> tags are bounded by MAX_TEXT_TAG_SCANS
        let many_empty = format!("{}<text>AfterCap</text>", "<text/>".repeat(MAX_TEXT_TAG_SCANS + 10));
        assert!(parse_toast_text_nodes(&many_empty).is_empty());
    }

    #[test]
    fn lunar_calendar_bounds_and_invalid_dates_are_handled_safely() {
        // Lower bound: 1900-01-30 is before table base; 1900-01-31 is Lunar 1900-01-01
        assert_eq!(lunar_label(1900, 1, 30), "");
        assert_eq!(lunar_label(1900, 1, 31), "正月初一");
        assert_eq!(lunar_label(1899, 12, 31), "");

        // Upper bound: 2100-12-31 is valid; 2101-02-01 is beyond lunar year 2100
        assert!(!lunar_label(2100, 12, 31).is_empty());
        assert_eq!(lunar_label(2101, 2, 1), "");
        assert_eq!(lunar_label(2200, 1, 1), "");

        // Invalid calendar dates return empty instead of bogus lunar strings
        assert_eq!(lunar_label(2026, 0, 1), "");
        assert_eq!(lunar_label(2026, 13, 1), "");
        assert_eq!(lunar_label(2026, 2, 29), ""); // 2026 is not a leap year
        assert_eq!(lunar_label(2024, 2, 29), "正月二十"); // 2024 is a leap year
        assert_eq!(lunar_label(2026, 4, 31), "");
        assert_eq!(lunar_label(2026, 1, 0), "");

        // build_month_grid clamps invalid month without underflow panic
        let grid = build_month_grid(2026, 0, 2026, 1, 1);
        assert_eq!(grid.len(), 42);
    }

    #[test]
    fn xml_entities_and_prefix_cap_handle_multibyte_chinese_and_emoji() {
        // Multi-byte Chinese + emoji with named, hex, and decimal entities
        assert_eq!(
            decode_xml_entities("你好&amp;世界 &#x1F680; &#20013;&lt;测试&gt;&quot;🎉&quot;"),
            "你好&世界 🚀 中<测试>\"🎉\""
        );
        // Unterminated / unknown entities adjacent to multi-byte UTF-8
        assert_eq!(decode_xml_entities("前&中文;后&未闭合🚀"), "前&中文;后&未闭合🚀");
        // cap_utf8_prefix cuts cleanly before mid-character boundaries
        assert_eq!(cap_utf8_prefix("中文🚀测试", 0), "");
        assert_eq!(cap_utf8_prefix("中文🚀测试", 2), "");
        assert_eq!(cap_utf8_prefix("中文🚀测试", 3), "中");
        assert_eq!(cap_utf8_prefix("中文🚀测试", 7), "中文");
        assert_eq!(cap_utf8_prefix("中文🚀测试", 10), "中文🚀");
        // Toast XML with multi-byte attribute values and emoji text
        let xml = r#"<toast><visual><binding><text hint="中文>测试">新消息 🎉 &amp; 提醒</text><text><![CDATA[原生<中文>🚀]]></text></binding></visual></toast>"#;
        assert_eq!(
            parse_toast_text_nodes(xml),
            vec!["新消息 🎉 & 提醒", "原生<中文>🚀"]
        );
    }
}
