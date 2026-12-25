//! Red unread badges & Notification Center (with persistent one-click Clear All, per-item dismiss,
//! best-effort Windows UserNotificationListener sync, and macOS 26 Tahoe Clear Liquid Glass cards).

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{LazyLock, Mutex};

use windows::core::{s, w};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

/// "(12) Inbox" → 12; "(99+) Chats" → 99.
pub fn from_title(title: &str) -> u32 {
    let Some(rest) = title.strip_prefix('(') else { return 0 };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 4 {
        return 0;
    }
    let after = &rest[digits.len()..];
    let after = after.strip_prefix('+').unwrap_or(after);
    if !after.starts_with(") ") && !after.starts_with(")\t") {
        return 0;
    }
    digits.parse().unwrap_or(0)
}

// ---------- Persistent dismissal store (%APPDATA%\MacDock-Preview-V2\notifications_dismissed.json)

const SEVEN_DAYS_FT: i64 = 7 * 86_400 * 10_000_000;

#[derive(Default)]
struct DismissStore {
    cleared_before: i64,
    dismissed_ids: HashMap<u32, i64>,
}

fn dismissed_path() -> String {
    format!("{}\\notifications_dismissed.json", crate::config::dir())
}

impl DismissStore {
    fn from_json(raw: &str) -> Self {
        let mut s = Self::default();
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) else {
            return s;
        };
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

    fn to_json(&self) -> String {
        let map: serde_json::Map<String, serde_json::Value> = self
            .dismissed_ids
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::from(*v)))
            .collect();
        serde_json::json!({
            "cleared_before": self.cleared_before,
            "dismissed_ids": map,
        })
        .to_string()
    }

    fn load() -> Self {
        std::fs::read_to_string(dismissed_path())
            .map(|raw| Self::from_json(&raw))
            .unwrap_or_default()
    }

    fn save(&self) {
        let _ = std::fs::create_dir_all(crate::config::dir());
        let _ = std::fs::write(dismissed_path(), self.to_json());
    }

    fn prune(&mut self, now: i64) {
        let floor = self.cleared_before.max(now.saturating_sub(SEVEN_DAYS_FT));
        self.dismissed_ids.retain(|_, &mut at| at > floor);
    }

    fn is_dismissed(&self, id: u32, at: i64) -> bool {
        at <= self.cleared_before || (id != 0 && self.dismissed_ids.contains_key(&id))
    }

    fn clear_all(&mut self, cutoff: i64) {
        self.cleared_before = self.cleared_before.max(cutoff);
        self.dismissed_ids.clear();
    }

    fn dismiss_many(&mut self, items: &[(u32, i64)], now: i64) {
        for &(id, at) in items {
            if id != 0 {
                self.dismissed_ids.insert(id, at);
            }
        }
        self.prune(now);
    }
}

static DISMISSED: LazyLock<Mutex<DismissStore>> = LazyLock::new(|| Mutex::new(DismissStore::load()));

pub fn is_dismissed_toast(id: u32, at: i64) -> bool {
    DISMISSED.lock().is_ok_and(|s| s.is_dismissed(id, at))
}

fn persist_clear_all(cutoff: i64) {
    if let Ok(mut s) = DISMISSED.lock() {
        s.clear_all(cutoff);
        s.save();
    }
}

fn persist_dismiss_ids(items: &[(u32, i64)]) {
    if items.is_empty() {
        return;
    }
    if let Ok(mut s) = DISMISSED.lock() {
        s.dismiss_many(items, now_filetime());
        s.save();
    }
}

// ---------- Best-effort Windows Action Center clearing via WinRT UserNotificationListener

fn clear_system_notifications() {
    let _ = std::thread::Builder::new().name("clear-notifs".into()).spawn(|| {
        let _com = crate::sysctl::mta();
        use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
        if let Ok(listener) = UserNotificationListener::Current() {
            if listener.GetAccessStatus().ok() == Some(UserNotificationListenerAccessStatus::Allowed) {
                let _ = listener.ClearNotifications();
            }
        }
    });
}

fn remove_system_notifications(ids: Vec<u32>) {
    let ids: Vec<u32> = ids.into_iter().filter(|&id| id != 0).collect();
    if ids.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("remove-notifs".into()).spawn(move || {
        let _com = crate::sysctl::mta();
        use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
        if let Ok(listener) = UserNotificationListener::Current() {
            if listener.GetAccessStatus().ok() == Some(UserNotificationListenerAccessStatus::Allowed) {
                for id in ids {
                    let _ = listener.RemoveNotification(id);
                }
            }
        }
    });
}

// ---------- Action Center toasts (%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db)

type Open = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type Close = unsafe extern "C" fn(*mut c_void) -> c_int;
type Busy = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type Prepare = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int;
type Step = unsafe extern "C" fn(*mut c_void) -> c_int;
type Finalize = unsafe extern "C" fn(*mut c_void) -> c_int;
type ColText = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type ColI64 = unsafe extern "C" fn(*mut c_void, c_int) -> i64;

type FileSig = Option<(u64, std::time::SystemTime)>;
type DbSig = (FileSig, FileSig);

fn file_sig(path: &str) -> FileSig {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

fn wpndb_path() -> String {
    format!(
        "{}\\Microsoft\\Windows\\Notifications\\wpndatabase.db",
        std::env::var("LOCALAPPDATA").unwrap_or_default()
    )
}

/// Toast id, app id (AUMID), and arrival time (FILETIME UTC) for instant in-memory badge sync.
/// Checks `wpndatabase.db` and `-wal` `(len, mtime)` first so unchanged DBs return in ~0.02 ms with zero SQLite I/O.
pub fn toasts_with_id() -> Vec<(u32, String, i64)> {
    static CACHE: LazyLock<Mutex<Option<(DbSig, Vec<(u32, String, i64)>)>>> = LazyLock::new(Default::default);
    let db_path = wpndb_path();
    let wal_path = format!("{db_path}-wal");
    let sig: DbSig = (file_sig(&db_path), file_sig(&wal_path));
    if sig.0.is_none() {
        return Vec::new();
    }
    if let Ok(g) = CACHE.lock() {
        if let Some((old_sig, rows)) = g.as_ref() {
            if *old_sig == sig {
                return rows.clone();
            }
        }
    }
    let rows: Vec<(u32, String, i64)> = query(false).into_iter().map(|n| (n.id, n.aumid, n.at)).collect();
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((sig, rows.clone()));
    }
    rows
}

fn query(details: bool) -> Vec<Notice> {
    let mut list = Vec::new();
    let db_path = format!(
        "{}\\Microsoft\\Windows\\Notifications\\wpndatabase.db",
        std::env::var("LOCALAPPDATA").unwrap_or_default()
    );
    if !std::path::Path::new(&db_path).exists() {
        return list;
    }
    struct SqliteApi {
        open: Open,
        close: Close,
        busy: Busy,
        prepare: Prepare,
        step: Step,
        finalize: Finalize,
        col_text: ColText,
        col_i64: ColI64,
    }
    impl SqliteApi {
        fn get() -> Option<&'static Self> {
            static API: std::sync::OnceLock<Option<SqliteApi>> = std::sync::OnceLock::new();
            API.get_or_init(|| unsafe {
                let lib = LoadLibraryW(w!("winsqlite3.dll")).ok()?;
                macro_rules! f {
                    ($name:expr, $t:ty) => {
                        match GetProcAddress(lib, $name) {
                            Some(p) => std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(p),
                            None => return None,
                        }
                    };
                }
                Some(Self {
                    open: f!(s!("sqlite3_open_v2"), Open),
                    close: f!(s!("sqlite3_close"), Close),
                    busy: f!(s!("sqlite3_busy_timeout"), Busy),
                    prepare: f!(s!("sqlite3_prepare_v2"), Prepare),
                    step: f!(s!("sqlite3_step"), Step),
                    finalize: f!(s!("sqlite3_finalize"), Finalize),
                    col_text: f!(s!("sqlite3_column_text"), ColText),
                    col_i64: f!(s!("sqlite3_column_int64"), ColI64),
                })
            })
            .as_ref()
        }
    }
    struct SqliteDb {
        api: &'static SqliteApi,
        raw: *mut c_void,
    }
    impl SqliteDb {
        fn open_readonly(api: &'static SqliteApi, path: &str) -> Option<Self> {
            let path = CString::new(path).ok()?;
            let mut db = std::ptr::null_mut();
            let rc = unsafe { (api.open)(path.as_ptr(), &mut db, 1 /* READONLY */, std::ptr::null()) };
            if rc != 0 || db.is_null() {
                if !db.is_null() {
                    unsafe { (api.close)(db) };
                }
                return None;
            }
            unsafe { (api.busy)(db, 200) };
            Some(Self { api, raw: db })
        }
        fn prepare(&self, sql: &str) -> Option<SqliteStmt<'_>> {
            let sql = CString::new(sql).ok()?;
            let mut st = std::ptr::null_mut();
            let rc = unsafe { (self.api.prepare)(self.raw, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()) };
            if rc != 0 || st.is_null() {
                return None;
            }
            Some(SqliteStmt { _db: self, api: self.api, raw: st })
        }
    }
    impl Drop for SqliteDb {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe { (self.api.close)(self.raw) };
                self.raw = std::ptr::null_mut();
            }
        }
    }
    struct SqliteStmt<'a> {
        _db: &'a SqliteDb,
        api: &'static SqliteApi,
        raw: *mut c_void,
    }
    impl SqliteStmt<'_> {
        fn step_row(&mut self) -> bool {
            unsafe { (self.api.step)(self.raw) == 100 }
        }
        fn col_i64(&self, col: i32) -> i64 {
            unsafe { (self.api.col_i64)(self.raw, col) }
        }
        fn col_str(&self, col: i32) -> Option<String> {
            let ptr = unsafe { (self.api.col_text)(self.raw, col) };
            if ptr.is_null() {
                None
            } else {
                Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
            }
        }
    }
    impl Drop for SqliteStmt<'_> {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe { (self.api.finalize)(self.raw) };
                self.raw = std::ptr::null_mut();
            }
        }
    }

    let Some(api) = SqliteApi::get() else { return list };
    let Some(db) = SqliteDb::open_readonly(api, &db_path) else { return list };
    let fields = if details { ", substr(cast(n.Payload as text),1,16384)" } else { "" };
    let tail = if details { " order by n.ArrivalTime desc limit 60" } else { "" };
    let sql = format!(
        "select n.Id, h.PrimaryId, n.ArrivalTime{fields} from Notification n join NotificationHandler h on h.RecordId=n.HandlerId where n.Type='toast'{tail}"
    );
    if let Some(mut st) = db.prepare(&sql) {
        while st.step_row() {
            let id = st.col_i64(0).max(0) as u32;
            let Some(aumid) = st.col_str(1) else { continue };
            let at = st.col_i64(2);
            if is_dismissed_toast(id, at) {
                continue;
            }
            let lines = if details {
                st.col_str(3).map_or_else(Vec::new, |p| text_nodes(&p))
            } else {
                vec![]
            };
            list.push(Notice {
                id,
                group: 0,
                aumid: aumid.clone(),
                app: aumid,
                at,
                lines,
                icon: None,
            });
        }
    }
    list
}

// Read the toast text only while the notification panel is open. No links,
// images, markup, or commands from a notification are executed or persisted.
#[derive(Default)]
struct Notice {
    id: u32,
    group: usize,
    aumid: String,
    app: String,
    at: i64,
    lines: Vec<String>,
    icon: Option<std::sync::Arc<tiny_skia::Pixmap>>,
}

fn text_nodes(xml: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = xml;
    while let Some((_, part)) = rest.split_once("<text") {
        rest = part;
        if !part.starts_with([' ', '>', '\t', '\n', '\r']) {
            continue;
        }
        let Some((_, body)) = part.split_once('>') else { break };
        let Some((content, tail)) = body.split_once("</text>") else { break };
        rest = tail;
        let text = content
            .trim()
            .trim_start_matches("<![CDATA[")
            .trim_end_matches("]]>")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            out.push(text.chars().take(220).collect());
        }
        if out.len() == 3 {
            break;
        }
    }
    out
}

#[derive(Default)]
struct StackMotion {
    open: Option<usize>,
    transition: Option<(std::time::Instant, usize, bool)>,
}

const ID_DISMISS_SINGLE: u32 = 2000;
const ID_DISMISS_GROUP: u32 = 3000;

pub struct Center {
    stacks: StackMotion,
    swipe: Option<(u32, f32, f32)>,
    hovered: Option<u32>,
    skip_click: bool,
    rows: Vec<Notice>,
    rx: Option<std::sync::mpsc::Receiver<Vec<Notice>>>,
    refreshed: std::time::Instant,
    hwnd: isize,
    first: usize,
    expanded: Option<usize>,
    failed: bool,
}

impl Center {
    pub fn new() -> Self {
        Self {
            swipe: None,
            hovered: None,
            skip_click: false,
            stacks: StackMotion::default(),
            rows: vec![],
            rx: None,
            refreshed: std::time::Instant::now(),
            hwnd: 0,
            first: 0,
            expanded: None,
            failed: false,
        }
    }

    // Group by the original application ID, even if friendly names collide.
    fn visible_rows(&self) -> Vec<(usize, usize, bool)> {
        let mut result = Vec::with_capacity(self.rows.len());
        for (i, n) in self.rows.iter().enumerate() {
            if self.rows[..i].iter().any(|other| other.group == n.group) {
                continue;
            }
            let rest = self.rows[i + 1..].iter().enumerate().filter(|(_, r)| r.group == n.group);
            result.push((i, 1 + rest.clone().count(), false));
            if self.stacks.open == Some(n.group) || self.stacks.transition.is_some_and(|(_, g, _)| g == n.group) {
                result.extend(rest.map(|(k, _)| (i + 1 + k, 1, true)));
            }
        }
        result
    }

    fn toggle(&mut self, i: usize) {
        let Some(n) = self.rows.get(i) else { return };
        let group = n.group;
        let opening = self.stacks.open != Some(group);
        self.stacks.open = opening.then_some(group);
        self.stacks.transition = crate::flyout::motion().then(|| (std::time::Instant::now(), group, opening));
        self.expanded = None;
        let head = self.visible_rows().iter().position(|r| r.0 == i).unwrap_or(0);
        self.first = if opening {
            head.min(self.visible_rows().len().saturating_sub(5))
        } else {
            self.first.min(head)
        };
    }

    fn dismiss_single(&mut self, i: usize) {
        if i >= self.rows.len() {
            return;
        }
        let n = self.rows.remove(i);
        if n.id != 0 {
            persist_dismiss_ids(&[(n.id, n.at)]);
            remove_system_notifications(vec![n.id]);
        }
        self.stacks = StackMotion::default();
        self.expanded = None;
        self.first = self.first.min(self.visible_rows().len().saturating_sub(5));
        crate::push(crate::Ev::BadgesChanged);
    }

    fn dismiss_group(&mut self, i: usize) {
        let Some(group) = self.rows.get(i).map(|n| n.group) else { return };
        let mut removed = Vec::new();
        let mut sys_ids = Vec::new();
        self.rows.retain(|n| {
            if n.group == group {
                if n.id != 0 {
                    removed.push((n.id, n.at));
                    sys_ids.push(n.id);
                }
                false
            } else {
                true
            }
        });
        persist_dismiss_ids(&removed);
        remove_system_notifications(sys_ids);
        self.stacks = StackMotion::default();
        self.expanded = None;
        self.first = self.first.min(self.visible_rows().len().saturating_sub(5));
        crate::push(crate::Ev::BadgesChanged);
    }

    fn dismiss(&mut self, id: u32) {
        let i = match id {
            1000..=1999 => (id - 1000) as usize,
            10..=999 => (id - 10) as usize,
            _ => return,
        };
        self.dismiss_single(i);
    }

    fn clear_all(&mut self) {
        let max_at = self.rows.iter().map(|n| n.at).max().unwrap_or(0);
        let cutoff = now_filetime().max(max_at);
        persist_clear_all(cutoff);
        Seen::advance_all(cutoff);
        clear_system_notifications();
        self.stacks = StackMotion::default();
        self.swipe = None;
        self.rows.clear();
        self.first = 0;
        self.expanded = None;
        self.rx = None;
        crate::push(crate::Ev::BadgesChanged);
    }

    fn refresh(&mut self) {
        if self.rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let h = self.hwnd;
        self.failed = false;
        self.refreshed = std::time::Instant::now();
        if std::thread::Builder::new()
            .name("notification-panel".into())
            .spawn(move || {
                let mut rows = query(true);
                let mut groups = HashMap::new();
                let mut names = HashMap::new();
                let mut icons = HashMap::new();
                unsafe {
                    let _ = windows::Win32::System::Com::CoInitializeEx(
                        None,
                        windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                    );
                }
                for n in &mut rows {
                    let next = groups.len();
                    n.group = *groups.entry(n.aumid.clone()).or_insert(next);
                    let name = names.entry(n.aumid.clone()).or_insert_with(|| {
                        let fallback = n
                            .aumid
                            .split('!')
                            .next()
                            .unwrap_or("")
                            .rsplit(['\\', '.'])
                            .next()
                            .unwrap_or("");
                        if n.aumid.contains(['/', '\\', ':']) {
                            fallback.to_owned()
                        } else {
                            crate::shell::friendly_name(None, Some(&n.aumid), fallback)
                        }
                    });
                    if !n.aumid.contains(['/', '\\', ':']) && (icons.len() < 16 || icons.contains_key(&n.aumid)) {
                        n.icon = icons
                            .entry(n.aumid.clone())
                            .or_insert_with(|| {
                                crate::shell::icon(&format!(r"shell:AppsFolder\{}", n.aumid), 72)
                                    .map(std::sync::Arc::new)
                            })
                            .clone();
                    }
                    n.app.clone_from(name);
                }
                if tx.send(rows).is_ok() {
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                            windows::Win32::Foundation::HWND(h as _),
                            crate::flyout::WM_FLY_DATA,
                            windows::Win32::Foundation::WPARAM(0),
                            windows::Win32::Foundation::LPARAM(0),
                        );
                    }
                }
            })
            .is_ok()
        {
            self.rx = Some(rx);
        } else {
            self.failed = true;
        }
    }
}

impl crate::flyout::Content for Center {
    fn width(&self) -> f32 {
        398.0
    }
    fn padding(&self) -> (f32, f32) {
        (10.0, 10.0)
    }
    fn clear_glass(&self) -> bool {
        true
    }
    fn floating_cards(&self) -> bool {
        true
    }
    fn blur_dip(&self) -> f32 {
        15.0
    }
    fn opened(&mut self, h: isize) {
        self.hwnd = h;
        self.refresh();
    }
    fn period_ms(&self) -> u32 {
        15000
    }
    fn animating(&self) -> bool {
        self.stacks.transition.is_some()
    }
    fn hover(&mut self, id: Option<u32>) {
        self.hovered = id;
    }
    fn tick(&mut self) {
        if let Some((start, _, _)) = self.stacks.transition {
            if start.elapsed().as_millis() >= 210 {
                self.stacks.transition = None;
                self.first = self.first.min(self.visible_rows().len().saturating_sub(5));
            }
            return;
        }
        if self.swipe.is_none()
            && self.stacks.open.is_none()
            && self.refreshed.elapsed().as_secs() >= 14
            && self.first == 0
            && self.expanded.is_none()
        {
            self.refresh();
        }
    }
    fn data(&mut self) {
        match self.rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(mut rows)) => {
                rows.retain(|n| !is_dismissed_toast(n.id, n.at));
                self.swipe = None;
                self.rows = rows;
                self.stacks = StackMotion::default();
                self.first = 0;
                self.expanded = None;
                self.rx = None;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.rx = None;
                self.failed = true;
            }
            _ => {}
        }
    }
    fn wheel(&mut self, d: i32) {
        self.stacks.transition = None;
        self.first = self
            .first
            .saturating_add_signed(-(d.signum() as isize))
            .min(self.visible_rows().len().saturating_sub(5));
        self.expanded = None;
    }
    fn press(&mut self, id: u32, x: f32) {
        self.skip_click = false;
        self.swipe = matches!(id, 10..2000).then_some((id, x, 0.0));
    }
    fn drag(&mut self, id: u32, x: f32) -> crate::flyout::Cmd {
        if let Some((key, from, dx)) = &mut self.swipe {
            if id == *key {
                *dx = (*from - x).clamp(0.0, 0.38);
            }
        }
        crate::flyout::Cmd::None
    }
    fn release(&mut self, id: u32, x: f32) {
        let _ = self.drag(id, x);
        if let Some((key, _, dx)) = self.swipe.take() {
            self.skip_click = dx > 0.025;
            if key == id && dx >= 0.22 {
                self.dismiss(id);
            }
        }
    }
    fn click(&mut self, id: u32, _: f32) -> crate::flyout::Cmd {
        if std::mem::take(&mut self.skip_click) {
            return crate::flyout::Cmd::None;
        }
        match id {
            1 => self.refresh(),
            2 => return crate::flyout::Cmd::Close,
            3 => self.clear_all(),
            4 => self.wheel(120),
            5 => self.wheel(-120),
            id if id >= ID_DISMISS_GROUP => self.dismiss_group((id - ID_DISMISS_GROUP) as usize),
            id if id >= ID_DISMISS_SINGLE => self.dismiss_single((id - ID_DISMISS_SINGLE) as usize),
            1000.. => self.toggle((id - 1000) as usize),
            10.. => {
                let i = (id - 10) as usize;
                self.expanded = if self.expanded == Some(i) { None } else { Some(i) };
            }
            _ => {}
        }
        crate::flyout::Cmd::None
    }
    fn closing(&mut self) {
        self.rows.clear();
        self.rx = None;
        crate::gfx::clear_panel_text();
    }

    fn draw(&mut self, ui: &mut crate::flyout::Ui) -> f32 {
        let w = ui.w;
        let zh = crate::i18n::lang() == crate::i18n::Lang::ZhCn;

        // Floating Clear Liquid Glass Header Capsule
        let hdr_h = 46.0;
        ui.glass_card(0.0, 0.0, w, hdr_h, 23.0, false);
        ui.heading(16.0, hdr_h * 0.5, if zh { "通知中心" } else { "Notifications" }, 18.0, Some(w - 172.0));
        ui.symbol_button(1, w - 138.0, hdr_h * 0.5, '\u{E72C}');
        let clear_label = crate::i18n::t("Clear All");
        let clear_w = (ui.smooth_label_width(clear_label, 12.5) + 22.0).max(70.0);
        let clear_x = w - 42.0 - clear_w;
        let hover_clear = ui.hit(3, clear_x, (hdr_h - 30.0) * 0.5, clear_w, 30.0);
        ui.inset(clear_x, (hdr_h - 30.0) * 0.5, clear_w, 30.0, false, hover_clear);
        let c_ink = ui.ink(245);
        ui.smooth_label_mid(
            clear_x + (clear_w - ui.smooth_label_width(clear_label, 12.5)) * 0.5,
            hdr_h * 0.5,
            clear_label,
            12.5,
            c_ink,
            None,
        );
        ui.symbol_button(2, w - 22.0, hdr_h * 0.5, '\u{E711}');

        if self.rows.is_empty() {
            let empty_y = hdr_h + 10.0;
            let empty_h = 84.0;
            ui.glass_card(0.0, empty_y, w, empty_h, 22.0, false);
            let label = if self.failed {
                if zh { "读取失败，请重试" } else { "Failed to load notifications" }
            } else if self.rx.is_some() {
                if zh { "正在读取…" } else { "Loading…" }
            } else {
                crate::i18n::t("No notifications")
            };
            let lw = ui.text_w(label, 13.5, 400);
            let muted = ui.muted(232);
            ui.text_mid(((w - lw) * 0.5).max(14.0), empty_y + empty_h * 0.5, label, 13.5, 400, muted, w - 28.0);
            return empty_y + empty_h;
        }

        let now = now_filetime();
        let mut y = hdr_h + 10.0;
        let visible = self.visible_rows();
        let first = self.first.min(visible.len().saturating_sub(5));
        for &(i, count, child) in visible.iter().skip(first).take(5) {
            let n = &self.rows[i];
            let unfolded = self.stacks.open == Some(n.group);
            if child {
                if let Some((start, g, on)) = self.stacks.transition {
                    if g == n.group {
                        let t = crate::gfx::reveal(start.elapsed().as_secs_f32() / 0.21);
                        let amount = if on { t } else { 1.0 - t };
                        let step = 94.0 * amount;
                        if step < 86.0 {
                            if step > 2.0 {
                                ui.fill(8.0, y, w - 16.0, step, step.min(28.0) * 0.5, ui.subtle_fill(22));
                            }
                            y += step;
                            continue;
                        }
                        y -= 94.0 - step;
                    }
                }
            }
            let open = self.expanded == Some(i);
            let h = if open { 148.0 } else { 84.0 };
            let grouped = count > 1;
            if grouped && !unfolded {
                ui.fill(14.0, y + 7.0, w - 28.0, h, 20.0, ui.subtle_fill(16));
                ui.fill(7.0, y + 3.5, w - 14.0, h, 21.0, ui.subtle_fill(22));
            }
            let dismiss_id = if grouped && !unfolded {
                ID_DISMISS_GROUP + i as u32
            } else {
                ID_DISMISS_SINGLE + i as u32
            };
            let over = if grouped && !unfolded {
                ui.hit(1000 + i as u32, 0.0, y, w, h)
            } else {
                let h_top = if grouped { ui.hit(1000 + i as u32, 0.0, y, w, 30.0) } else { false };
                let h_body = ui.hit(10 + i as u32, 0.0, y + if grouped { 30.0 } else { 0.0 }, w, h - if grouped { 30.0 } else { 0.0 });
                h_top || h_body
            };
            let card_hot = over || self.hovered == Some(dismiss_id);
            let dx = self
                .swipe
                .filter(|(key, _, _)| *key == 10 + i as u32 || *key == 1000 + i as u32)
                .map_or(0.0, |s| s.2 * w);
            if dx > 4.0 {
                ui.fill(w - dx, y + 2.0, dx, h - 4.0, 20.0, (242, 66, 69, 226));
                if dx > 48.0 {
                    let sw_label = if zh { "清除" } else { "Clear" };
                    ui.text_mid(w - dx * 0.5 - 14.0, y + h / 2.0, sw_label, 13.0, 600, (255, 255, 255, 255), 42.0);
                }
            }
            let hovered_x = ui.swipe_card_ret(y, h, dx, |ui| {
                ui.glass_card(0.0, y, w, h, 22.0, card_hot);
                let app = n.app.as_str();
                let age = now.saturating_sub(n.at).max(0) / 10_000_000;
                let when = match age {
                    0..=59 => if zh { "刚刚".into() } else { "Now".into() },
                    60..=3599 => if zh { format!("{} 分钟前", age / 60) } else { format!("{}m", age / 60) },
                    3600..=86399 => if zh { format!("{} 小时前", age / 3600) } else { format!("{}h", age / 3600) },
                    _ => if zh { format!("{} 天前", age / 86400) } else { format!("{}d", age / 86400) },
                };
                if let Some(icon) = &n.icon {
                    ui.image(icon, 14.0, y + 22.0, 40.0, 40.0);
                } else {
                    let palette = [
                        (40, 125, 230, 245),
                        (45, 162, 126, 245),
                        (139, 91, 216, 245),
                        (212, 95, 91, 245),
                        (62, 141, 175, 245),
                    ];
                    let initial = app.chars().next().unwrap_or('·');
                    let color = palette[initial as usize % palette.len()];
                    ui.fill(14.0, y + 22.0, 40.0, 40.0, 12.0, color);
                    ui.outline(14.0, y + 22.0, 40.0, 40.0, 11.5, 1.0, (255, 255, 255, 74));
                    let symbol = match app {
                        "日历" => Some('\u{E787}'),
                        "天气" => Some('\u{E753}'),
                        "邮件" => Some('\u{E715}'),
                        "提醒事项" => Some('\u{EA8F}'),
                        "音乐" => Some('\u{E8D6}'),
                        "文档" => Some('\u{E8A5}'),
                        _ => None,
                    };
                    if let Some(g) = symbol {
                        ui.glyph(34.0, y + 42.0, g, 21.0, (255, 255, 255, 255));
                    } else {
                        let letter = initial.to_string();
                        let lw = ui.smooth_label_width(&letter, 18.0);
                        ui.smooth_label_mid(34.0 - lw * 0.5, y + 42.0, &letter, 18.0, (255, 255, 255, 252), Some(34.0));
                    }
                }
                let app_col = ui.muted(212);
                let time_col = ui.muted(186);
                let body_col = ui.ink(218);
                ui.smooth_label_mid(65.0, y + 18.0, app, 12.0, app_col, Some(w - if grouped { 226.0 } else { 160.0 }));
                if grouped {
                    let label = if unfolded {
                        if zh { "收起 ↑".into() } else { "Less ↑".into() }
                    } else if zh {
                        format!("{} 条 ↓", count)
                    } else {
                        format!("{} ↓", count)
                    };
                    let pill_x = w - if card_hot { 116.0 } else { 150.0 };
                    ui.fill(pill_x, y + 8.0, 56.0, 20.0, 10.0, ui.subtle_fill(26));
                    ui.text_mid(pill_x + 8.0, y + 18.0, &label, 11.5, 500, ui.ink(235), 44.0);
                }
                if !card_hot {
                    let ww = ui.smooth_label_width(&when, 12.0);
                    ui.smooth_label_mid(w - 14.0 - ww, y + 18.0, &when, 12.0, time_col, Some(82.0));
                }
                ui.heading(65.0, y + 40.0, n.lines.first().map_or(if zh { "新通知" } else { "Notification" }, String::as_str), 14.5, Some(w - 82.0));
                let detail = if n.lines.len() > 1 { n.lines[1..].join(" ") } else { String::new() };
                if open {
                    let full = if detail.is_empty() { n.lines.join(" ") } else { detail.clone() };
                    let mut line = String::new();
                    let mut row = 0;
                    for c in full.chars().take(170) {
                        if ui.text_w(&line, 13.0, 400) > w - 98.0 {
                            ui.text_mid(65.0, y + 63.0 + row as f32 * 19.0, &line, 13.0, 400, body_col, w - 80.0);
                            row += 1;
                            line.clear();
                            if row >= 4 {
                                break;
                            }
                        }
                        line.push(c);
                    }
                    if !line.is_empty() {
                        ui.text_mid(65.0, y + 63.0 + row as f32 * 19.0, &line, 13.0, 400, body_col, w - 80.0);
                    }
                } else {
                    ui.smooth_label_mid(65.0, y + 62.0, &detail, 12.5, body_col, Some(w - 82.0));
                }

                // Register per-card / per-group hover × dismiss button AFTER card hit spots so spot_at wins
                if card_hot && dx <= 2.0 {
                    let bx = w - 30.0;
                    let by = y + 7.0;
                    let x_hot = ui.hit(dismiss_id, bx - 3.0, by - 3.0, 28.0, 28.0);
                    ui.circle(bx + 11.0, by + 11.0, 11.0, ui.subtle_fill(if x_hot { 52 } else { 30 }));
                    ui.outline(bx, by, 22.0, 22.0, 11.0, 0.9, ui.subtle_fill(if x_hot { 76 } else { 42 }));
                    ui.glyph(bx + 11.0, by + 11.0, '\u{E711}', 9.5, ui.ink(245));
                    x_hot
                } else {
                    false
                }
            });
            let _ = hovered_x;
            y += h + 10.0;
        }

        // Floating Clear Liquid Glass Footer Pager Pill
        let foot_h = 38.0;
        ui.glass_card(0.0, y, w, foot_h, 19.0, false);
        let can_up = first > 0;
        let can_down = first + 5 < visible.len();
        for (id, x, label, enabled) in [(4, w - 82.0, "↑", can_up), (5, w - 42.0, "↓", can_down)] {
            let over = if enabled { ui.hit(id, x, y + 5.0, 34.0, 28.0) } else { false };
            ui.inset(x, y + 5.0, 34.0, 28.0, false, over);
            let ink = if enabled { ui.ink(242) } else { ui.muted(96) };
            ui.smooth_label_mid(
                x + 17.0 - ui.smooth_label_width(label, 14.0) / 2.0,
                y + foot_h * 0.5,
                label,
                14.0,
                ink,
                None,
            );
        }
        let pager = format!("{} – {}  /  {}", first + 1, (first + 5).min(visible.len()), visible.len());
        let muted = ui.muted(198);
        ui.text_mid(14.0, y + foot_h * 0.5, &pager, 12.0, 400, muted, w - 104.0);
        y + foot_h
    }
}

pub struct Seen {
    map: HashMap<String, i64>, // lower-case AUMID → FILETIME
    baseline: i64,             // first run / last Clear All: toasts up to here don't count
}

fn seen_path() -> String {
    format!("{}\\seen.json", crate::config::dir())
}

pub fn now_filetime() -> i64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (unix / 100) as i64 + 116_444_736_000_000_000
}

impl Seen {
    pub fn load() -> Seen {
        let mut map: HashMap<String, i64> = std::fs::read_to_string(seen_path())
            .ok()
            .and_then(|s| serde_json::from_str::<HashMap<String, i64>>(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k.to_lowercase(), v))
            .collect();
        let baseline = match map.get("*") {
            Some(&b) => b,
            None => {
                let b = now_filetime();
                map.insert("*".into(), b);
                b
            }
        };
        let s = Seen { map, baseline };
        s.save();
        s
    }

    /// Advance the global seen baseline after a one-click Clear All so all unread badges clear immediately.
    pub fn advance_all(cutoff: i64) {
        let mut s = Self::load();
        if cutoff > s.baseline {
            s.baseline = cutoff;
            s.map.insert("*".into(), cutoff);
            s.save();
        }
    }

    fn save(&self) {
        let _ = std::fs::create_dir_all(crate::config::dir());
        if let Ok(j) = serde_json::to_string(&self.map) {
            let _ = std::fs::write(seen_path(), j);
        }
    }

    pub fn at(&self, app: &str) -> i64 {
        self.map.get(&app.to_lowercase()).copied().unwrap_or(0).max(self.baseline)
    }

    pub fn mark(&mut self, app: &str) {
        self.map.insert(app.to_lowercase(), now_filetime());
        self.save();
    }
}

#[cfg(test)]
mod center_tests {
    use super::*;

    #[test]
    fn notification_stacks_preserve_identity_and_order() {
        use crate::flyout::Content;
        let mut c = Center::new();
        for group in [0, 1, 0, 2, 1, 0] {
            c.rows.push(Notice { group, app: "same".into(), aumid: "same".into(), ..Default::default() });
        }
        assert_eq!(c.visible_rows(), vec![(0, 3, false), (1, 2, false), (3, 1, false)]);
        c.click(1000, 0.0);
        assert_eq!(c.visible_rows().iter().map(|r| r.0).collect::<Vec<_>>(), [0, 2, 5, 1, 3]);
        c.click(1000, 0.0);
        c.wheel(120);
        assert_eq!(c.visible_rows().len(), 3);
        assert!(!c.animating());
    }

    #[test]
    fn swipe_only_hides_one_local_card() {
        use crate::flyout::Content;
        let mut c = Center::new();
        for at in [1, 2] {
            c.rows.push(Notice { group: 0, app: "日历".into(), aumid: "cal".into(), at, ..Default::default() });
        }
        c.press(1000, 0.8);
        c.release(1000, 0.71);
        c.click(1000, 0.71);
        assert_eq!(c.rows.len(), 2);
        c.press(1000, 0.8);
        c.release(1000, 0.3);
        c.click(1000, 0.3);
        assert_eq!(c.rows.len(), 1);
        assert_eq!(c.rows[0].at, 2);
        assert!(c.expanded.is_none());
    }

    #[test]
    fn dismiss_store_filters_cleared_and_single_ids() {
        let mut st = DismissStore::default();
        st.dismiss_many(&[(42, 1_000_000)], 2_000_000);
        assert!(st.is_dismissed(42, 1_000_000));
        assert!(!st.is_dismissed(43, 1_000_000));
        let json = st.to_json();
        let rt = DismissStore::from_json(&json);
        assert!(rt.is_dismissed(42, 1_000_000));
        assert!(!rt.is_dismissed(43, 1_000_000));

        st.clear_all(5_000_000);
        assert!(st.is_dismissed(43, 1_000_000));
        assert!(st.is_dismissed(99, 5_000_000));
        assert!(!st.is_dismissed(100, 5_000_001));
    }

    #[test]
    fn seen_baseline_overrides_older_per_app_timestamps() {
        let mut map = HashMap::new();
        map.insert("*".to_string(), 200);
        map.insert("app.a".to_string(), 100);
        map.insert("app.b".to_string(), 300);
        let seen = Seen { map, baseline: 200 };
        assert_eq!(seen.at("app.a"), 200);
        assert_eq!(seen.at("app.b"), 300);
        assert_eq!(seen.at("app.new"), 200);
    }

    #[test]
    fn safe_text_only() {
        assert_eq!(
            text_nodes("<toast><text id='1'>A &amp; B</text><text>你好</text><action content='x'/></toast>"),
            vec!["A & B", "你好"]
        );
        assert!(text_nodes("<image src='https://example.invalid'/>").is_empty());
    }

    #[test]
    #[ignore]
    fn notification_probe() {
        let rows = query(true);
        println!("{} entries, {} with text", rows.len(), rows.iter().filter(|n| !n.lines.is_empty()).count());
        assert!(rows.len() <= 60 && rows.windows(2).all(|v| v[0].at >= v[1].at));
    }
}
