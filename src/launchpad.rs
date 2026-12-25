//! Installed app catalog: enumerates `shell:AppsFolder` (Start menu shortcuts and packaged apps) on a
//! background worker, loads icons lazily for visible rows, and provides fast fuzzy + localized search ranking.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use tiny_skia::Pixmap;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY,
    SIGDN_PARENTRELATIVEPARSING,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::flyout::WM_FLY_DATA;
use crate::i18n::t;

#[derive(Clone)]
pub(crate) struct App {
    pub(crate) name: String,
    /// `shell:AppsFolder\<id>`
    pub(crate) spec: String,
    pub(crate) icon: Option<Arc<Pixmap>>,
}

fn alias_match(name: &str, query: &str) -> bool {
    if query.len() < 2 {
        return false;
    }
    const GROUPS: &[&[&str]] = &[
        &["微信", "wechat", "weixin", "wx"],
        &["企业微信", "wecom", "qywx"],
        &["飞书", "feishu", "lark", "fs"],
        &["钉钉", "dingding", "dingtalk"],
        &["浏览器", "browser"],
        &["谷歌浏览器", "chrome", "guge"],
        &["火狐", "firefox"],
        &["微软浏览器", "edge"],
        &["记事本", "notepad", "jishiben", "jsb"],
        &["计算器", "calculator", "jisuanqi", "jsq"],
        &["截图工具", "snipping tool", "jietu", "jtgj"],
        &["文件资源管理器", "file explorer", "zyglq"],
        &["任务管理器", "task manager", "rwglq"],
        &["终端", "terminal", "zhongduan"],
        &["设置", "settings", "shezhi"],
        &["网易云音乐", "netease cloud music", "wyy"],
        &["哔哩哔哩", "bilibili", "b站"],
        &["visual studio code", "vscode"],
        &["chatgpt", "openai", "gpt"],
        &["百度网盘", "baidunetdisk", "bdwp"],
        &["剪映", "jianying", "capcut"],
        &["画图", "paint", "huatu"],
        &["照片", "photos", "zhaopian"],
    ];
    GROUPS.iter().any(|g| {
        g.iter().any(|a| a.starts_with(query))
            && g.iter().any(|a| {
                name == *a
                    || name.strip_prefix("microsoft ") == Some(*a)
                    || name.strip_prefix("google ") == Some(*a)
            })
    })
}

fn swapped_prefix(name: &str, q: &str) -> bool {
    if !q.is_ascii() || q.len() < 4 {
        return false;
    }
    let Some(n) = name.as_bytes().get(..q.len()) else {
        return false;
    };
    let q = q.as_bytes();
    let Some(i) = n.iter().zip(q).position(|(a, b)| a != b) else {
        return false;
    };
    i + 1 < q.len() && n[i] == q[i + 1] && n[i + 1] == q[i] && n[i + 2..] == q[i + 2..]
}

impl App {
    pub(crate) fn search_rank(&self, query: &str) -> Option<u8> {
        let original = rank(&self.name, query).or_else(|| {
            let name = self.name.to_lowercase();
            if alias_match(&name, query) {
                Some(2)
            } else if swapped_prefix(&name, query) {
                Some(4)
            } else {
                None
            }
        });
        if self.spec == "macdock:settings" {
            original
                .into_iter()
                .chain(rank(&self.display_name().to_lowercase(), query))
                .min()
        } else {
            original
        }
    }

    pub(crate) fn display_name(&self) -> &str {
        if self.spec == "macdock:settings" {
            t("Dock Settings")
        } else {
            &self.name
        }
    }
}

pub(crate) static CATALOG: Mutex<Vec<App>> = Mutex::new(Vec::new());

struct Requests {
    active: bool,
    running: bool,
    todo: std::collections::VecDeque<String>,
    seen: std::collections::HashSet<String>,
}

static REQUESTS: std::sync::LazyLock<Mutex<Requests>> = std::sync::LazyLock::new(|| {
    Mutex::new(Requests {
        active: false,
        running: false,
        todo: Default::default(),
        seen: Default::default(),
    })
});
static WAKE: std::sync::Condvar = std::sync::Condvar::new();

pub(crate) fn want_icon(spec: &str) {
    let mut q = REQUESTS.lock().unwrap();
    if !q.active || q.seen.contains(spec) {
        return;
    }
    if q.todo.len() >= 128 {
        if let Some(old) = q.todo.pop_front() {
            q.seen.remove(&old);
        }
    }
    q.seen.insert(spec.to_owned());
    q.todo.push_back(spec.to_owned());
    WAKE.notify_one();
}

pub(crate) fn close_catalog() {
    NOTIFY.store(0, Ordering::Relaxed);
    let mut q = REQUESTS.lock().unwrap();
    q.active = false;
    q.todo.clear();
    q.seen.clear();
    WAKE.notify_one();
}

pub(crate) fn trim_icons() {
    if NOTIFY.load(Ordering::Relaxed) != 0 {
        return;
    }
    if let Ok(mut cat) = CATALOG.try_lock() {
        for a in cat.iter_mut().skip(12) {
            a.icon = None;
        }
    }
}

pub(crate) static NOTIFY: AtomicIsize = AtomicIsize::new(0);
pub(crate) const ICON_PX: u32 = 128;
pub(crate) const BLINK_MS: u128 = 530;
pub(crate) const RESULTS_IN_MS: f32 = 200.0;

pub(crate) fn ease_out(t: f32) -> f32 {
    crate::anim::reveal(t)
}

pub(crate) fn rank(name: &str, q: &str) -> Option<u8> {
    let n = name.to_lowercase();
    if q.is_empty() {
        return None;
    }
    if n.starts_with(q) {
        return Some(0);
    }
    if n.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(q)) {
        return Some(1);
    }
    if q.chars().count() >= 2 && initials(name).starts_with(q) {
        return Some(2);
    }
    if n.contains(q) {
        return Some(3);
    }
    if q.chars().count() >= 3 && subsequence_span(&n, q).is_some_and(|span| span <= q.chars().count() * 2) {
        return Some(4);
    }
    None
}

pub(crate) fn initials(name: &str) -> String {
    let mut out = String::new();
    let mut prev: Option<char> = None;
    for c in name.chars() {
        let start = match prev {
            None => c.is_alphanumeric(),
            Some(p) => {
                c.is_alphanumeric()
                    && (!p.is_alphanumeric()
                        || (c.is_uppercase() && p.is_lowercase())
                        || (c.is_ascii_digit() && !p.is_ascii_digit()))
            }
        };
        if start {
            out.extend(c.to_lowercase());
        }
        prev = Some(c);
    }
    out
}

fn subsequence_span(n: &str, q: &str) -> Option<usize> {
    let n: Vec<char> = n.chars().collect();
    let q: Vec<char> = q.chars().collect();
    let mut best: Option<usize> = None;
    for start in 0..n.len() {
        if n[start] != q[0] {
            continue;
        }
        let (mut i, mut j) = (start, 0);
        while i < n.len() && j < q.len() {
            if n[i] == q[j] {
                j += 1;
            }
            i += 1;
        }
        if j == q.len() {
            let span = i - start;
            best = Some(best.map_or(span, |b: usize| b.min(span)));
        }
    }
    best
}

pub(crate) fn notify() {
    let h = NOTIFY.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_FLY_DATA, WPARAM(0), LPARAM(0));
        }
    }
}

fn junk(name: &str, id: &str) -> bool {
    let n = name.to_lowercase();
    let id = id.to_lowercase();
    const WORDS: [&str; 9] = [
        "uninstall", "readme", "read me", "release notes", "documentation", "help file", "website", "license", "changelog",
    ];
    n.starts_with("卸载")
        || n.starts_with("反安装")
        || n.starts_with("install additional tools")
        || ["用户手册", "使用说明书", "发行说明", "user manual", "module docs", " manuals ", "support center", "faqs ("]
            .iter()
            .any(|k| n.contains(k))
        || WORDS.iter().any(|w| n.contains(w))
        || id.starts_with("http:")
        || id.starts_with("https:")
        || id.ends_with(".url")
        || id.ends_with(".txt")
        || id.ends_with(".pdf")
        || id.ends_with(".chm")
        || id.ends_with(".html")
}

unsafe fn shell_name(it: &IShellItem, kind: windows::Win32::UI::Shell::SIGDN) -> Option<String> {
    let p = it.GetDisplayName(kind).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const _));
    s.filter(|s| !s.trim().is_empty())
}

pub(crate) fn enumerate() -> Vec<(String, String)> {
    let mut out = Vec::new();
    out.push(("Dock Settings".to_string(), "macdock:settings".to_string()));
    unsafe {
        let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(w!("shell:AppsFolder"), None) else {
            return out;
        };
        let Ok(en) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return out;
        };
        loop {
            let mut one = [None];
            let mut n = 0u32;
            if en.Next(&mut one, Some(&mut n)).is_err() || n == 0 {
                break;
            }
            let Some(it) = one[0].take() else { break };
            let (Some(name), Some(id)) = (
                shell_name(&it, SIGDN_NORMALDISPLAY),
                shell_name(&it, SIGDN_PARENTRELATIVEPARSING),
            ) else {
                continue;
            };
            if !junk(&name, &id) {
                out.push((name, format!("shell:AppsFolder\\{id}")));
            }
        }
    }
    out.sort_by_key(|a| a.0.to_lowercase());
    let titles: std::collections::HashSet<_> = out.iter().map(|a| a.0.to_lowercase()).collect();
    out.retain(|(name, _)| !name.strip_suffix("(1)").is_some_and(|s| titles.contains(&s.trim().to_lowercase())));
    out.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    out
}

fn catalog_dir_signature() -> u64 {
    use std::hash::{Hash, Hasher};
    use std::path::PathBuf;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let dirs = [
        std::env::var_os("ProgramData").map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs")),
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs")),
        std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop")),
    ];
    for d in dirs.into_iter().flatten() {
        if let Ok(m) = std::fs::metadata(&d) {
            if let Ok(t) = m.modified() {
                if let Ok(dur) = t.duration_since(std::time::UNIX_EPOCH) {
                    dur.as_secs().hash(&mut h);
                    dur.subsec_nanos().hash(&mut h);
                }
            }
        }
    }
    h.finish()
}

static LAST_CATALOG_SIG: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);

pub(crate) fn refresh() {
    {
        let mut q = REQUESTS.lock().unwrap();
        q.active = true;
        if q.running {
            return;
        }
        q.running = true;
    }
    let ok = std::thread::Builder::new().name("catalog".into()).spawn(|| {
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        let sig = catalog_dir_signature();
        let skip_enum = {
            let has_items = CATALOG.lock().map(|c| c.len() > 1).unwrap_or(false);
            let same = LAST_CATALOG_SIG
                .lock()
                .ok()
                .is_some_and(|g| g.is_some_and(|(s, at)| s == sig && at.elapsed().as_secs() < 120));
            has_items && same
        };
        if !skip_enum {
            let list = enumerate();
            {
                let mut cat = CATALOG.lock().unwrap();
                let old: std::collections::HashMap<String, Option<Arc<Pixmap>>> = cat.drain(..).map(|a| (a.spec, a.icon)).collect();
                *cat = list
                    .into_iter()
                    .map(|(name, spec)| App { icon: old.get(&spec).cloned().flatten(), name, spec })
                    .collect();
            }
            if let Ok(mut g) = LAST_CATALOG_SIG.lock() {
                *g = Some((sig, std::time::Instant::now()));
            }
        }
        notify();
        let mut batch = 0;
        loop {
            let spec = {
                let mut q = REQUESTS.lock().unwrap();
                while q.active && q.todo.is_empty() {
                    q = WAKE.wait(q).unwrap();
                }
                if !q.active {
                    q.running = false;
                    break;
                }
                q.todo.pop_front().unwrap()
            };
            let pm = if spec == "macdock:settings" {
                std::env::current_exe().ok().and_then(|e| crate::shell::icon(&e.to_string_lossy(), ICON_PX))
            } else {
                crate::shell::icon(&spec, ICON_PX)
            };
            if let Some(pm) = pm {
                let pm = Arc::new(crate::tile::native(pm, ICON_PX));
                if let Some(a) = CATALOG.lock().unwrap().iter_mut().find(|a| a.spec == spec) {
                    a.icon = Some(pm);
                }
            }
            batch += 1;
            if batch >= 10 || REQUESTS.lock().unwrap().todo.is_empty() {
                notify();
                batch = 0;
            }
        }
        if initialized {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    });
    if ok.is_err() {
        REQUESTS.lock().unwrap().running = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localized_queries_and_typos() {
        assert!(alias_match("微信", "wx") && alias_match("google chrome", "谷歌"));
        assert!(!alias_match("企业微信", "wx"));
        assert!(swapped_prefix("chatgpt", "chagtpt"));
        assert!(!swapped_prefix("微信", "abcd"));
    }

    #[test]
    fn ranking_orders_prefix_word_initials_and_subsequence() {
        assert_eq!(rank("Visual Studio Code", "visual"), Some(0));
        assert_eq!(rank("Visual Studio Code", "studio"), Some(1));
        assert_eq!(rank("Visual Studio Code", "vsc"), Some(2));
        assert_eq!(rank("Visual Studio Code", "dio"), Some(3));
        assert_eq!(rank("Chrome", "chrme"), Some(4));
    }
}
