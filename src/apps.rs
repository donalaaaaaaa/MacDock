//! The Apps window, as macOS 26 replaced Launchpad with it: a floating Liquid Glass window with every installed
//! app, the ones opened lately in the first row, category chips to narrow it down and a search in the title.
//! Scrolls vertically (wheel or two fingers); type to search, arrows and Enter to launch, right-click to keep
//! one in the dock. The app list and icons are the Launchpad's (read once on a worker, kept between opens).

use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::flyout::{white, Cmd, Content, Ui, ACCENT, MARGIN};
use crate::i18n::t;
use crate::launchpad::{ease_out, refresh, App, BLINK_MS, CATALOG, NOTIFY, RESULTS_IN_MS};

/// Stable keys for saved choices. Display order and matching priority are independent.
const CATS: [(&str, &[&str]); 15] = [
    ("Utilities", &[
        "设置", "任务管理器", "任务计划", "资源管理器", "计算器", "记事本", "终端服务", "时钟", "工具", "清理", "截图", "控制面板",
        "系统", "查看器", "监视器", "注册表", "管理", "放大镜", "键盘", "讲述人", "运行", "备份", "安全中心", "远程", "快速助手",
        "字符映射", "驱动器", "诊断", "服务", "网盘", "空间盘", "共享", "配置", "实时字幕", "语音访问", "壁纸", "单击以执行", "步骤记录",
        "arke", "argus", "czkawka", "squirreldisk", "ropy", "translucenttb", "clash verge", "zoogvpn", "wallpaper engine", "anlink",
        "wegooswitch", "microsoft store", "personalstorage", "family", "iscsi", "dock settings",
        "settings", "control panel", "task manager", "calculator", "notepad", "explorer", "7-zip", "winrar",
        "everything", "powertoys", "security", "defender", "recovery", "disk", "registry", "device manager",
        "remote desktop", "magnifier", "narrator", "keyboard", "character map", "system", "windows tools",
        "nvidia", "amd", "intel", "msi", "asus", "armoury", "predator", "acer", "logitech", "razer", "corsair",
        "driver", "update", "backup", "vpn", "tailscale", "wireguard", "cpu-z", "hwinfo", "afterburner", "rufus",
        "snipping", "clock", "alarm", "print", "scan", "cleanup", "defrag", "odbc", "services", "event viewer",
        "performance", "resource monitor", "sense", "macdock", "bluetooth", "quick assist", "winget", "installer",
    ]),
    ("Productivity & Finance", &[
        "便笺", "笔记", "邮件", "文档", "办公", "福昕", "日历", "power automate", "sticky notes",
        "word", "excel", "powerpoint", "outlook", "onenote", "office", "notion", "obsidian", "calendar", "mail",
        "to do", "todo", "acrobat", "pdf", "chrome", "edge", "firefox", "brave", "opera", "vivaldi", "arc", "zen",
        "browser", "claude", "chatgpt", "copilot", "gemini", "onedrive", "dropbox", "drive", "bank", "finance",
        "money", "wallet", "sticky", "teamviewer", "anydesk", "access", "publisher", "project", "visio",
        "libreoffice", "wps", "evernote", "trello", "todoist", "1password", "bitwarden", "keepass",
    ]),
    ("Entertainment", &[
        "音乐", "抖音", "视频", "播放器", "哔哩", "bilibili", "酷狗", "喜马拉雅", "mineradio",
        "spotify", "netflix", "vlc", "media player", "music", "movies", "tv", "youtube", "prime video", "disney",
        "twitch", "potplayer", "mpv", "itunes", "apple music", "deezer", "tidal", "plex", "kodi", "jellyfin",
        "stremio", "podcast", "radio",
    ]),
    ("Information & Reading", &[
        "天气", "资讯", "反馈中心", "获取帮助", "阅读", "翻译", "词典", "入门", "地图",
        "news", "weather", "maps", "books", "kindle", "reader", "wikipedia", "stocks", "tips", "get help",
        "feedback", "dictionary", "translate", "learn", "duolingo", "manual",
    ]),
    ("Social", &[
        "微信", "腾讯会议", "钉钉", "飞书", "企业微信", "qq", "weixin", "会议", "聊天",
        "discord", "whatsapp", "telegram", "teams", "zoom", "slack", "skype", "messenger", "line", "signal",
        "instagram", "facebook", "threads", "phone link", "wechat", "viber", "people", "meet", "webex",
    ]),
    ("Creativity", &[
        "剪映", "直播伴侣", "录音机", "相机", "画图", "照片", "绘图", "open design", "tapnow", "muse",
        "photoshop", "illustrator", "premiere", "after effects", "lightroom", "blender", "figma", "canva",
        "davinci", "resolve", "gimp", "krita", "inkscape", "paint", "photos", "clipchamp", "obs", "audacity",
        "capcut", "affinity", "camera", "fl studio", "ableton", "audition", "media encoder", "handbrake",
        "sound recorder", "voice recorder", "studio", "3d", "draw", "sketch", "cinema", "reaper",
    ]),
    ("Developer Tools", &[
        "编程", "终端", "uvision", "命令提示符", "stm32", "st-link", "keil", "dev-c++", "mqttx", "antigravity", "trae", "qoder",
        "codearts", "zcode", "minimax code", "github copilot", "codex", "spyder", "node.js", "cc switch", "deepseek harness",
        "code", "visual studio", "git", "terminal", "powershell", "python", "node", "docker", "intellij",
        "pycharm", "webstorm", "rider", "clion", "cursor", "postman", "wsl", "ubuntu", "command prompt", "sublime",
        "notepad++", "jetbrains", "unity", "unreal", "godot", "rust", "ollama", "lm studio", "android studio",
        "xampp", "mysql", "postgres", "sql", "dbeaver", "putty", "winscp", "filezilla", "wireshark", "ghidra",
        "ida", "x64dbg", "debug", "sdk", "developer", "java", "neovim", "vim", "emacs", "insomnia", "anaconda",
        "jupyter", "kiro", "windsurf", "zed",
    ]),
    ("Games", &[
        "游戏", "战网", "无畏契约", "守望先锋", "加速器", "竞技平台", "三角洲行动", "饥荒", "米塔", "鹰角", "渔力全开",
        "模拟器", "counter-strike", "left 4 dead", "原神", "崩坏", "绝区零", "明日方舟", "瓦罗兰特",
        "steam", "epic games", "game", "xbox", "minecraft", "riot", "valorant", "league of legends", "battle.net",
        "ubisoft", "ea app", "origin", "gog", "playnite", "roblox", "solitaire", "minecraft launcher", "genshin", "honkai",
        "rockstar", "nexus mods", "retroarch", "emulator", "yuzu", "ryujinx", "dolphin", "pcsx",
    ]),
    ("AI Assistants", &["chatgpt", "claude", "gemini", "cherry studio", "workbuddy", "豆包", "超级小爱", "ai管家", "deepseek", "copilot", "元宝", "kimi", "lm studio", "ollama"]),
    ("Browsers", &["chrome", "edge", "firefox", "brave", "opera", "vivaldi", "arc", "zen", "browser", "浏览器", "夸克"]),
    ("Devices", &["华硕", "天选姬", "armoury", "myasus", "asus", "nvidia", "intel", "realtek", "logitech", "lghub", "dolby", "aula", "m hub", "无线显示", "小米互联", "蓝牙", "打印机"]),
    ("System Tools", &["任务计划", "注册表", "控制面板", "计算机管理", "系统配置", "系统信息", "驱动器", "监视器", "服务", "查看器",
        "防火墙", "安全中心", "内存诊断", "windows 工具", "windows 备份", "放大镜", "屏幕键盘", "讲述人", "语音访问", "实时字幕",
        "运行", "步骤记录", "odbc", "iscsi", "defender", "event viewer", "registry", "services", "recovery", "device manager"]),
    ("Files & Storage", &["网盘", "空间盘", "磁盘", "资源管理器", "压缩", "arke", "czkawka", "squirreldisk", "personalstorage", "hi backup",
        "onedrive", "dropbox", "google drive", "7-zip", "winrar", "everything", "file explorer"]),
    ("Network Tools", &["atrust", "远程", "快速助手", "clash", "vpn", "zoogvpn", "tailscale", "wireguard", "anydesk", "teamviewer",
        "remote desktop", "quick assist", "wegooswitch", "anlink"]),
    ("Other", &[]),
];
const OTHER: usize = CATS.len() - 1;

// Chinese labels have no word separators. Latin tokens use boundaries so
// "Edge" won't match "Ledger" and "code" won't catch a video encoder.
fn category(name: &str) -> usize {
    let n = name.to_lowercase();
    if n.contains("android studio") || n.starts_with("jetbrains ") || n=="windows sdk" || n.starts_with("rustup") { return 6; }
    if n.contains("powertoys") || n=="flow launcher" || n=="listary" { return 0; }
    if n.contains("网盘") { return 12; }
    if n.contains("libreoffice") { return 1; }
    if n.contains("visual studio installer") { return 0; }
    if n == "ollama" || n == "openai" { return 8; }
    if n == "windows terminal" || n == "windows 终端" { return 6; }
    if n.contains("lm studio") || n.contains("cherry studio") { return 8; }
    if n.contains("github copilot") { return 6; }
    if n.starts_with("keil ") || n.starts_with("stm32") { return 6; }
    let boundary = |c: char| !c.is_ascii_alphanumeric();
    let has = |key: &str| {
        if !key.is_ascii() { return n.contains(key); }
        n.match_indices(key).any(|(i, _)| {
            n[..i].chars().next_back().is_none_or(boundary)
                && n[i + key.len()..].chars().next().is_none_or(boundary)
        })
    };
    for c in [6usize, 8, 9, 10, 7, 4, 2, 5, 3, 12, 13, 11, 1, 0] {
        if CATS[c].1.iter().any(|k| has(k)) { return c; }
    }
    OTHER
}

// Rust test harnesses can create ordinary top-level windows. Match the
// executable, never a user-facing document title or a parent folder alone.
pub(crate) fn dock_test_binary(spec:&str)->bool {
    let leaf=spec.rsplit(['\\','/']).next().unwrap_or("");
    leaf.len()==28 && leaf.get(..8).is_some_and(|s|s.eq_ignore_ascii_case("macdock-"))
        && leaf.get(24..).is_some_and(|s|s.eq_ignore_ascii_case(".exe"))
        && leaf.as_bytes()[8..24].iter().all(u8::is_ascii_hexdigit)
}

// Recents come from AppsFolder or from a window's executable. Never follow
// arbitrary shortcuts or touch the filesystem on the Dock refresh path.
pub(crate) fn recent_candidate(name: &str, spec: &str) -> bool {
    let path = spec.trim().replace('/', "\\").to_lowercase();
    let id = path.strip_prefix("shell:appsfolder\\");
    let target = id.unwrap_or(&path);
    if dock_test_binary(target) || target.is_empty() || target.contains(['"', '\n', '\r', '\0']) { return false; }
    if target.ends_with(".exe") {
        if target.rsplit('\\').next() == Some(".exe") || target.starts_with("http:")
            || target.contains(":\\\\") || target.contains(".exe ") { return false; }
        if let Some((drive, rest)) = target.split_once(':') {
            if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic()
                || !rest.starts_with('\\') || rest.contains(':') { return false; }
        }
    } else if id.is_none() || target.contains(['\\', ':']) || target.trim().is_empty()
        || matches!(target.rsplit('.').next().unwrap_or(""), "lnk"|"url"|"html"|"htm"|"chm"|"pdf"|
            "doc"|"docx"|"xls"|"xlsx"|"ppt"|"pptx"|"txt"|"md"|"csv"|"json"|"zip"|"rar"|"7z"|
            "png"|"jpeg"|"jpg"|"gif"|"mp3"|"mp4"|"bat"|"cmd"|"ps1"|"vbs"|"js"|"dll"|"scr") {
        return false;
    }
    let leaf = target.rsplit('\\').next().unwrap_or("");
    if matches!(leaf, "applicationframehost.exe"|"shellexperiencehost.exe"|"startmenuexperiencehost.exe"|
        "searchhost.exe"|"textinputhost.exe"|"runtimebroker.exe"|"taskhostw.exe"|"backgroundtaskhost.exe"|
        "wscript.exe"|"cscript.exe"|"mshta.exe"|"regsvr32.exe"|"install.exe"|"uninst.exe") {
        return false;
    }
    non_transient_path(name, target)
}

pub(crate) fn recent_window(row: &serde_json::Value) -> bool {
    let Some(launch) = row["Launch"].as_str() else { return false };
    let name = row["Name"].as_str().unwrap_or("");
    recent_candidate(name, launch)
        && row["Exe"].as_str().is_none_or(|exe| exe.eq_ignore_ascii_case(launch) || recent_candidate("", exe))
}

pub(crate) fn non_transient(name: &str, spec: &str) -> bool {
    let path = spec.replace('/', "\\").to_lowercase();
    non_transient_path(name, &path)
}

fn non_transient_path(name: &str, path: &str) -> bool {
    if path.is_empty() || [r"\appdata\local\temp\", r"\windows\temp\", r"\$recycle.bin\",
        r"\package cache\", r"\dependencies\native\powershell\", r"\squirreltemp\"]
        .iter().any(|s| path.contains(s)) { return false; }
    let leaf = path.rsplit('\\').next().unwrap_or("");
    let transient = |s: &str| {
        let s = s.trim().trim_end_matches(".lnk").trim_end_matches(".exe");
        if s.starts_with("~$") || s.starts_with(".~") || s.ends_with(".bak") || s.ends_with(".dmp") ||
            ["vc_redist.", "vcredist_", "dotnet-runtime-", "windowsdesktop-runtime-", "ndp48-", "dxwebsetup", "unins00"]
                .iter().any(|p|s.starts_with(p)) {return true;}
        let word = |k| s.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == k);
        if s.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
            ["setup", "installer", "updater"].iter().any(|k| w.trim_end_matches(|c: char| c.is_ascii_digit()).ends_with(k))
        }) { return true; }
        ["setup", "installer", "uninstaller", "uninstall", "updater", "bootstrapper", "crashpad", "crashreporter"]
            .iter().any(|&k| word(k))
            || ["安装程序", "安装包", "安装向导", "卸载", "更新程序", "崩溃报告"].iter().any(|k| s.contains(k))
            || s.ends_with("webhelper")
            || s.starts_with("unins0") || s.starts_with("setup64") || s.starts_with("setup32")
            || matches!(s, "msiexec" | "update" | "squirrel" | "conhost" | "crashpad_handler" | "squirrelsetup" | "setuphost" | "updatenotificationmgr" | "werfault" | "rundll32" | "dllhost" | "msedgewebview2")
    };
    !transient(leaf) && !transient(&name.to_lowercase())
        && ![".msi", ".msix", ".msixbundle", ".appx", ".appxbundle", ".msp", ".tmp", ".crdownload", ".part", ".partial", ".download", ".opdownload"].iter().any(|ext| leaf.ends_with(ext))
}

type Categories = std::collections::BTreeMap<String, String>;

fn categories_path() -> std::path::PathBuf {
    std::path::PathBuf::from(crate::config::dir()).join("app-categories.json")
}

fn load_categories() -> Option<Categories> {
    match std::fs::read(categories_path()) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Categories::default()),
        Err(_) => None,
    }
}

// Return true only when the user chose Keep in Dock.
pub fn manage(owner: windows::Win32::Foundation::HWND, spec: &str, current: usize) -> bool {
    use crate::menu::{Entry, Anchor};
    let categories = load_categories();
    let writable = categories.is_some();
    let mut overrides = categories.unwrap_or_default();
    let mut point = windows::Win32::Foundation::POINT::default();
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point) }.is_err() { return false; }
    let (_, scale) = crate::display::cursor_work_area();
    let mut recent = load_recents();
    let mut rows = vec![Entry::item("Keep in Dock"),
        Entry::item("Remove from Recently Opened").enabled(recent.iter().any(|s| s == spec)),
        Entry::Sep, Entry::item("Automatic Category").checked(!overrides.contains_key(spec))];
    rows.extend(CATS.iter().enumerate().map(|(i, c)| Entry::item(c.0).checked(i == current)));
    match crate::menu::popup(owner, &rows, Anchor::Point(point.x, point.y), scale) {
        Some(0) => return true,
        Some(1) => {
            recent.retain(|s| s != spec);
            let _ = std::fs::write(recents_path(), recent.join("\n"));
            return false;
        }
        Some(3) => { overrides.remove(spec); }
        Some(i) if (4..rows.len()).contains(&i) => { overrides.insert(spec.to_string(), CATS[i - 4].0.into()); }
        _ => return false,
    }
    if !writable { return false; }
    let path = categories_path();
    let tmp = path.with_extension("tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(&overrides) {
        if std::fs::write(&tmp, bytes).is_ok() { let _ = std::fs::rename(tmp, path); }
    }
    false
}

/// Where the apps opened from here are remembered, newest first.
fn recents_path() -> String {
    format!("{}\\apps_recent.txt", crate::config::dir())
}

pub(crate) fn load_recents() -> Vec<String> {
    std::fs::read_to_string(recents_path()).map(|s| s.lines().filter(|l| recent_candidate("", l)).map(String::from).collect()).unwrap_or_default()
}

pub(crate) static RECENT_EPOCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn remember(name: &str, spec: &str) {
    if !recent_candidate(name, spec) { return; }
    let mut r = load_recents();
    r.retain(|s| !s.eq_ignore_ascii_case(spec));
    r.insert(0, spec.to_string());
    r.truncate(14);
    let _ = std::fs::create_dir_all(crate::config::dir());
    if std::fs::write(recents_path(), r.join("\n")).is_ok() {
        RECENT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

const DEFAULT_W: f32 = 560.0;
const PAD: (f32, f32) = (16.0, 12.0);
const DEFAULT_H: f32 = 372.0;
const COLS: usize = 5;
const LABEL_SIZE: f32 = 14.0;
const CHIP_SIZE: f32 = 13.0;

const CHIP_Y: f32 = 40.0;
const CHIP_H: f32 = 28.0;
const GRID_Y: f32 = 82.0;
const CELL_H: f32 = 88.0;
const ICON: f32 = 46.0;
/// the line between the recent row and the rest
const DIVIDER_H: f32 = 13.0;
/// a mouse wheel notch scrolls this far; touchpad units move the list this many DIPs each
const NOTCH: f32 = CELL_H;
const TOUCH: f32 = 0.55;
const TOUCH_END_MS: u128 = 90;

const ID_SEARCH: u32 = 1;
const ID_MORE: u32 = 2;
const ID_CHIP: u32 = 10; // 10.. the category chips
const ID_APP: u32 = 100; // 100.. the cells drawn, an index into `cells`

pub struct Apps {
    work_area: Option<(windows::Win32::Foundation::RECT, f64)>,
    width: f32,
    height: f32, // content height, excluding padding
    cols: usize,
    dark: bool,
    theme_checked: Instant,
    apps: Vec<App>,
    cat_of: Vec<usize>,
    overrides: Categories,
    folders:Vec<String>, naming:Option<String>, order:std::collections::BTreeMap<String,usize>,
    /// the categories that have apps, in order
    cats: Vec<usize>,
    recent_specs: Vec<String>,
    query: String,
    /// the category chip picked (an index into CATS)
    cat: Option<usize>,
    /// what the grid shows: the recent row (empty while searching or in a category), then the rest
    recent: Vec<usize>,
    shown: Vec<usize>,
    /// keyboard selection, an index into recent ++ shown; shown once the arrows are used or a search typed
    sel: usize,
    kb: bool,
    /// the list's scroll in DIPs, where it eases to, and the furthest it goes
    scroll: f32,
    target: f32,
    max_scroll: f32,
    /// the chip row scrolls sideways when it is wider than the window
    chip_scroll: f32,
    chip_max: f32,
    over_chips: bool,
    /// the last touchpad scroll: the list follows the fingers until they stop
    touch: Option<Instant>,
    focus: bool,
    focus_t: f32,
    blink: Instant,
    caret_on: bool,
    tick_dirty: bool,
    changed: Option<Instant>,
    clock: crate::anim::FrameClock,
    scroll_spring: crate::anim::Spring,
    motion: bool,
}

impl Apps {
    pub fn new(motion: bool) -> Apps {
        let mut a = Apps::empty(Vec::new(), load_recents(), motion);
        a.overrides = load_categories().unwrap_or_default();
        a.order=std::fs::read(categories_path().with_file_name("app-order.json")).ok()
            .and_then(|bytes|serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        let (area, dpi) = crate::display::cursor_work_area();
        a.fit_work_area(area, dpi);
        a.pick_up();
        refresh();
        a
    }

    fn empty(apps: Vec<App>, recent_specs: Vec<String>, motion: bool) -> Apps {
        Apps {
            work_area: None, width: DEFAULT_W, height: DEFAULT_H, cols: COLS, dark: crate::sysctl::dark(), theme_checked: Instant::now(),
            apps, cat_of: Vec::new(), overrides: Categories::default(), folders:vec![],naming:None,order:Default::default(), cats: Vec::new(), recent_specs, query: String::new(), cat: None, recent: Vec::new(),
            shown: Vec::new(), sel: 0, kb: false, scroll: 0.0, target: 0.0, max_scroll: 0.0, chip_scroll: 0.0,
            chip_max: 0.0, over_chips: false, touch: None, focus: true, focus_t: 1.0, blink: Instant::now(),
            caret_on: true, tick_dirty: false, changed: None, clock: crate::anim::FrameClock::new(),
            scroll_spring: crate::anim::Spring::new(0.0), motion,
        }
    }

    fn fit_work_area(&mut self, area: windows::Win32::Foundation::RECT, dpi: f64) {
        self.work_area = Some((area, dpi));
        self.width = ((area.right - area.left) as f64 / (2.0 * dpi)) as f32;
        self.height = (((area.bottom - area.top) as f64 / (2.0 * dpi)) as f32 - 2.0 * PAD.1).max(1.0);
        let cell_width = (DEFAULT_W - 2.0 * PAD.0) / COLS as f32;
        self.cols = ((self.width - 2.0 * PAD.0) / cell_width).round().max(1.0) as usize;
        self.filter();
    }

    fn ink(&self, alpha: u8) -> (u8, u8, u8, u8) {
        if self.dark { white(alpha) } else { (24, 28, 36, alpha) }
    }

    fn pick_up(&mut self) {
        // Icon batches arrive throughout the first open. Classify only
        // when the list itself changes, never for an icon-only refresh.
        let Ok(catalog) = CATALOG.lock() else { return };
        if self.apps.len() == catalog.len() && self.apps.iter().zip(catalog.iter()).all(|(a,b)| a.spec == b.spec && a.name == b.name) {
            for (a, b) in self.apps.iter_mut().zip(catalog.iter()) { a.icon.clone_from(&b.icon); }
            return;
        }
        self.apps = catalog.clone();
        drop(catalog);
        self.sort_out();
    }

    fn group_label(&self,c:usize)->&str {
        if c<CATS.len(){t(CATS[c].0)}else{self.folders.get(c-CATS.len()).map(String::as_str).unwrap_or("")}
    }
    fn assign_group(&mut self,spec:String,key:String){
        let Some(mut data)=load_categories() else{return};
        data.insert(spec,key);
        let path=categories_path();
        let tmp=path.with_extension("group.tmp");
        if let Ok(bytes)=serde_json::to_vec_pretty(&data) {
            if std::fs::write(&tmp,bytes).is_ok() && std::fs::rename(tmp,path).is_ok(){
                self.overrides=data;
                self.cat=None;
                self.query.clear();
                self.chip_scroll=0.;
                self.sort_out();
            }
        }
    }
    fn arrange(&mut self,from:usize,to:usize){
        let mut order:Vec<_>=(0..self.apps.len()).collect();
        order.sort_by_cached_key(|&i|self.order.get(&self.apps[i].spec).copied().unwrap_or(usize::MAX));
        let (Some(a),Some(b))=(order.iter().position(|i|*i==from),order.iter().position(|i|*i==to)) else{return};
        order.remove(a);order.insert(b,from);
        self.order=order.into_iter().enumerate().map(|(pos,i)|(self.apps[i].spec.clone(),pos)).collect();
        self.filter();
    }
    fn sort_out(&mut self) {
        self.folders=self.overrides.values().filter_map(|v|v.strip_prefix("folder:").map(String::from)).collect();
        self.folders.sort();self.folders.dedup();self.folders.truncate(70);
        self.cat_of = self.apps.iter().map(|a| self.overrides.get(&a.spec)
            .and_then(|key| CATS.iter().position(|c| c.0 == key).or_else(||{
                let name=key.strip_prefix("folder:")?;
                self.folders.iter().position(|s|s==name).map(|i|i+CATS.len())
            })).unwrap_or_else(|| category(&a.name))).collect();
        self.cats = [8, 6, 9, 1, 4, 7, 2, 5, 12, 13, 10, 0, 11, 3, OTHER]
            .into_iter().filter(|c| self.cat_of.contains(c)).collect();
        self.cats.splice(0..0,(CATS.len()..CATS.len()+self.folders.len()).filter(|c|self.cat_of.contains(c)));
        if self.cat.is_some_and(|c| !self.cats.contains(&c)) {
            self.cat = None;
        }
        self.filter();
    }

    fn filter(&mut self) {
        let q = self.query.trim().to_lowercase();
        self.recent.clear();
        if !q.is_empty() {
            let group = self.folders.iter().position(|s|s.to_lowercase()==q).map(|i|i+CATS.len()).or_else(||CATS.iter().position(|&(key, _)| key.eq_ignore_ascii_case(&q) || t(key).eq_ignore_ascii_case(&q)))
                .or_else(|| match q.as_str() {
                    "ai" | "人工智能" => Some(8), "编程" | "开发工具" => Some(6),
                    "聊天" | "通讯" => Some(4), "浏览" | "上网" => Some(9),
                    "存储" | "网盘" => Some(12), "网络" => Some(13), "设计" | "剪辑" => Some(5),
                    "办公" => Some(1), "硬件" => Some(10), "系统" => Some(11), "影音" => Some(2), "实用工具" => Some(0), _ => None,
                });
            let mut hits: Vec<(u8, usize, usize)> = self.apps.iter().enumerate().filter_map(|(i, a)| {
                a.search_rank(&q).or_else(|| (group == Some(self.cat_of[i]) || (self.cat_of[i]>=CATS.len() && self.group_label(self.cat_of[i]).to_lowercase().contains(&q))).then_some(5)).map(|r| {
                    let recent = self.recent_specs.iter().position(|s| s.eq_ignore_ascii_case(&a.spec)).unwrap_or(usize::MAX);
                    (r, recent, i)
                })
            }).collect();
            hits.sort();
            self.shown = hits.into_iter().map(|h| h.2).collect();
        } else if let Some(c) = self.cat {
            self.shown = (0..self.apps.len()).filter(|&i| self.cat_of[i] == c).collect();
        } else {
            self.recent = self.recent_specs.iter().filter_map(|s| self.apps.iter().position(|a| a.spec.eq_ignore_ascii_case(s) && recent_candidate(&a.name, s))).take(self.cols).collect();
            self.shown = (0..self.apps.len()).collect();
        }
        if q.is_empty() && !self.order.is_empty(){
            self.shown.sort_by_cached_key(|&i|self.order.get(&self.apps[i].spec).copied().unwrap_or(usize::MAX));
        }
        let n = self.recent.len() + self.shown.len();
        self.sel = self.sel.min(n.saturating_sub(1));
        self.max_scroll = (self.list_h() - (self.height - GRID_Y)).max(0.0);
        self.target = self.target.clamp(0.0, self.max_scroll);
        self.scroll = self.scroll.clamp(0.0, self.max_scroll);
        self.scroll_spring.snap(self.scroll as f64);
    }

    fn top_of_rest(&self) -> f32 {
        if self.recent.is_empty() { 4.0 } else { 4.0 + CELL_H + DIVIDER_H }
    }

    fn list_h(&self) -> f32 {
        self.top_of_rest() + self.shown.len().div_ceil(self.cols) as f32 * CELL_H + 8.0
    }

    /// Where cell `i` of recent ++ shown sits in the list (DIPs from the list's top).
    fn cell_xy(&self, i: usize, cw: f32) -> (f32, f32) {
        let cell_w = cw / self.cols as f32;
        if i < self.recent.len() {
            (i as f32 * cell_w, 4.0)
        } else {
            let j = i - self.recent.len();
            ((j % self.cols) as f32 * cell_w, self.top_of_rest() + (j / self.cols) as f32 * CELL_H)
        }
    }

    fn app_of(&self, i: usize) -> Option<usize> {
        if i < self.recent.len() { self.recent.get(i).copied() } else { self.shown.get(i - self.recent.len()).copied() }
    }

    fn changed_now(&mut self) {
        self.target = 0.0;
        self.scroll = 0.0;
        self.scroll_spring.snap(0.0);
        self.sel = 0;
        self.clock.reset();
        if self.motion {
            self.changed = Some(Instant::now());
        }
    }

    fn set_query(&mut self, q: String) {
        self.query = q;
        self.focus = true;
        self.kb = !self.query.is_empty();
        self.blink = Instant::now();
        self.caret_on = true;
        self.filter();
        self.changed_now();
    }

    fn set_cat(&mut self, c: Option<usize>) {
        self.cat = c;
        self.query.clear();
        self.kb = false;
        self.filter();
        self.changed_now();
    }

    fn launch(&self, ai: usize) -> Cmd {
        let spec = self.apps[ai].spec.clone();
        if spec == "macdock:settings" {
            return Cmd::Settings;
        }
        remember(&self.apps[ai].name, &spec);
        Cmd::Launch(spec)
    }

    fn move_sel(&mut self, d: i32) {
        let n = self.recent.len() + self.shown.len();
        if n == 0 {
            return;
        }
        if !self.kb {
            self.kb = true;
            return;
        }
        // up and down from the recent row go to the same column in the next row, and back
        let s = self.sel as i32;
        let r = self.recent.len() as i32;
        let next = if d.abs() == self.cols as i32 && r > 0 && (s < r) != (s + d < r) {
            if d > 0 { r + s % self.cols as i32 } else { (s - r) % self.cols as i32 }
        } else {
            s + d
        };
        self.sel = next.clamp(0, n as i32 - 1) as usize;
        // keep it in view
        let (_, y) = self.cell_xy(self.sel, self.width - 2.0 * PAD.0);
        let view = self.height - GRID_Y;
        if y < self.target {
            self.target = (y - 4.0).max(0.0);
        } else if y + CELL_H > self.target + view {
            self.target = (y + CELL_H - view + 8.0).min(self.max_scroll);
        }
        if !self.motion {
            self.scroll = self.target;
            self.scroll_spring.snap(self.scroll as f64);
        }
    }

    fn title(&self) -> &str {
        if self.naming.is_some(){return "输入文件夹名称，按 Enter 保存";}
        match self.cat {
            Some(c) => self.group_label(c),
            None => if crate::i18n::lang()==crate::i18n::Lang::ZhCn {"搜索应用或文件夹"} else {t("Applications")},
        }
    }

    fn draw_header(&mut self, ui: &mut Ui) {
        let cw = ui.w;
        let my = 14.0;
        let c=self.ink(196);
        let field=(cw-84.).min(458.).max(64.);
        let start=(cw-field)*0.5;
        let (fx,fw)=(start+30.,field-32.);
        let hov=ui.hit(ID_SEARCH,0.,-3.,cw-38.,34.);
        ui.inset(start,-3.,field,34.,!self.dark,hov||self.focus);
        if self.focus {ui.outline(start,-3.,field,34.,16.5,1.,(65,153,255,135));}
        ui.outline(start+12.,my-7.,12.,12.,5.25,1.6,c);
        ui.line(start+22.,my+3.,start+26.,my+7.,1.8,c);
        let caret_on = self.focus && self.caret_on;
        let caret = (ACCENT.0, ACCENT.1, ACCENT.2, 255);
        let tx = fx + 6.0;
        let max = fw - 14.0;
        if self.query.is_empty() {
            // a category picked shows its name; the placeholder dims a little once it has the typing
            let a = if self.cat.is_some() { 0xF2 } else { (0xF2 as f32 - 0x40 as f32 * ease_out(self.focus_t)) as u8 };
            ui.smooth_label_mid(tx, my, self.title(), 17.0, self.ink(a), Some(max));
            if caret_on {
                ui.fill(tx - 1.5, my - 9.0, 1.5, 18.0, 0.0, caret);
            }
        } else {
            let end = ui.smooth_label_mid(tx, my, &self.query, 17.0, self.ink(0xF5), Some(max));
            if caret_on {
                ui.fill(tx + end.min(max) + 1.0, my - 9.0, 1.5, 18.0, 0.0, caret);
            }
        }
        // "…": MacDock's settings (where the classic full-screen Launchpad can be picked)
        let mx=cw-32.;
        let hot=ui.hit(ID_MORE,mx,-2.,32.,32.);
        ui.inset(mx,-2.,32.,32.,!self.dark,hot);
        for k in 0..3 {
            ui.circle(mx+10.5+5.5*k as f32,my,1.45,self.ink(220));
        }
    }

    fn draw_chips(&mut self, ui: &mut Ui) {
        let cw = ui.w;
        let widths: Vec<f32> = self.cats.iter().map(|&c| ui.smooth_label_width(self.group_label(c), CHIP_SIZE) + if c>=CATS.len(){36.}else{16.}).collect();
        let gap = 6.0;
        let total: f32 = widths.iter().sum::<f32>() + gap * (widths.len().saturating_sub(1)) as f32;
        self.chip_max = (total - cw).max(0.0);
        self.chip_scroll = self.chip_scroll.clamp(0.0, self.chip_max);
        let fade = [0.0, 0.0, if self.chip_scroll > 1.0 { 16.0 } else { 0.0 }, if self.chip_scroll < self.chip_max - 1.0 { 16.0 } else { 0.0 }];
        let (cats, sel, scroll) = (self.cats.clone(), self.cat, self.chip_scroll);
        // when they fit, spread them across the width like macOS does
        let extra = if self.chip_max <= 0.0 && widths.len() > 1 { (cw - total) / (widths.len() - 1) as f32 } else { 0.0 };
        let mut over = false;
        ui.layer(0.0, CHIP_Y - 2.0, cw, CHIP_H + 4.0, 1.0, 1.0, fade, |ui| {
            let mut x = -scroll;
            for (k, &c) in cats.iter().enumerate() {
                let w = widths[k];
                let id = ID_CHIP + c as u32;
                let hov = ui.hit(id, x, CHIP_Y, w, CHIP_H);
                over |= hov;
                let on = sel == Some(c);
                let pressed = ui.pressed == Some(id);
                if on {ui.fill(x,CHIP_Y,w,CHIP_H,CHIP_H*0.5,crate::flyout::ACCENT4);}
                else if pressed || hov {ui.inset(x,CHIP_Y,w,CHIP_H,!self.dark,pressed);}
                if c>=CATS.len() {
                    ui.fill(x+8.,CHIP_Y+8.,8.,4.,1.5,(64,175,255,255));
                    ui.fill(x+8.,CHIP_Y+10.,15.,10.,2.,(64,175,255,255));
                }
                ui.smooth_label_mid(x+if c>=CATS.len(){28.}else{8.},CHIP_Y+CHIP_H/2.,self.group_label(c),CHIP_SIZE,if on{(255,255,255,255)}else{self.ink(225)},None);
                x += w + gap + extra;
            }
        });
        self.over_chips = over;
    }

    fn draw_cell(&self, ui: &mut Ui, i: usize, x: f32, y: f32, cell_w: f32) {
        let Some(ai) = self.app_of(i) else { return };
        let a = &self.apps[ai];
        if a.icon.is_none(){crate::launchpad::want_icon(&a.spec);}
        let id = ID_APP + i as u32;
        let ix = x + (cell_w - ICON) / 2.0;
        let iy = y + 4.0;
        let target_hover=ui.hit(id, x + 4.0, y, cell_w - 8.0, CELL_H - 4.0);
        if self.kb && i == self.sel || ui.pressed.is_some_and(|v|v>=ID_APP && v!=id) && target_hover {
            ui.inset(x+4.,y-1.,cell_w-8.,CELL_H-2.,!self.dark,true);
            ui.outline(x+4.,y-1.,cell_w-8.,CELL_H-2.,18.,1.4,(65,153,255,205));
        }
        match &a.icon {
            Some(img) => {
                let grow=if ui.pressed==Some(id){0.}else if target_hover || self.kb && i==self.sel {5.}else{3.};
                ui.image(img,ix-grow,iy-grow,ICON+2.*grow,ICON+2.*grow);
            }
            None => ui.fill(ix + ICON * 0.08, iy + ICON * 0.08, ICON * 0.84, ICON * 0.84, ICON * 0.22, self.ink(0x1F)),
        }
        if ui.pressed == Some(id) {
            ui.fill(ix + ICON * 0.06, iy + ICON * 0.06, ICON * 0.88, ICON * 0.88, ICON * 0.22, (0, 0, 0, 0x55));
        }
        ui.app_label(x + cell_w / 2.0, iy + ICON + 7.0, a.display_name(), LABEL_SIZE, self.ink(0xF0), cell_w - 8.0);
    }

    fn draw_grid(&mut self, ui: &mut Ui) {
        let cw = ui.w;
        let cell_w = cw / self.cols as f32;
        let view = self.height - GRID_Y;
        if self.recent.is_empty() && self.shown.is_empty() {
            let msg = t(if self.apps.is_empty() { "Loading apps…" } else { "No Results" });
            let mw = ui.text_w(msg, 15.0, 500);
            ui.text_mid((cw - mw) / 2.0, GRID_Y + view / 2.0 - 10.0, msg, 15.0, 500, self.ink(0x99), 0.0);
            return;
        }
        let e = self.changed.map_or(1.0, |c| ease_out(c.elapsed().as_secs_f32() * 1000.0 / RESULTS_IN_MS));
        let scroll = self.scroll;
        let fade = [if scroll > 1.0 { 14.0 } else { 0.0 }, 18.0, 0.0, 0.0];
        let n = self.recent.len() + self.shown.len();
        let this = &*self;
        // a few DIPs of room either side so the selection's corners aren't cut
        ui.layer(-6.0, GRID_Y, cw + 12.0, view + 6.0, 0.12 + 0.88 * e, 0.91 + 0.09 * e, fade, |ui| {
            let base = GRID_Y - scroll;
            if !this.recent.is_empty() {
                let dy = base + 4.0 + CELL_H + DIVIDER_H / 2.0 - 2.0;
                if dy > GRID_Y - 2.0 && dy < GRID_Y + view {
                    ui.line(0.0, dy, cw, dy, 1.0, self.ink(0x1F));
                }
            }
            // only the rows in view
            for i in 0..n {
                let (x, y) = this.cell_xy(i, cw);
                let y = base + y + (1.-e)*(6.+(i/this.cols).min(5) as f32*3.);
                if y + CELL_H < GRID_Y - 2.0 {
                    continue;
                }
                if y > GRID_Y + view {
                    if i >= this.recent.len() {
                        break;
                    }
                    continue;
                }
                this.draw_cell(ui, i, x, y, cell_w);
            }
        });
        // a slim scroll bar while there is more than fits
        if self.max_scroll > 0.0 && (self.touch.is_some() || (self.scroll - self.target).abs() > 0.5) {
            let frac = view / (view + self.max_scroll);
            let bh = (view * frac).max(28.0);
            let by = GRID_Y + (view - bh) * (self.scroll / self.max_scroll).clamp(0.0, 1.0);
            ui.fill(cw + 6.0, by, 4.0, bh, 2.0, self.ink(0x55));
        }
    }

    fn scroll_by(&mut self, d: f32, touch: bool) {
        if touch {
            self.touch = Some(Instant::now());
            // past the ends it gives, like a rubber band, and springs back when the fingers lift
            let over = self.scroll - self.scroll.clamp(0.0, self.max_scroll);
            let k = if over * d > 0.0 { 0.42 / (1.0 + over.abs() / 36.0) } else { 1.0 };
            self.scroll = (self.scroll + d * k).clamp(-80.0, self.max_scroll + 80.0);
            self.scroll_spring.snap(self.scroll as f64);
            self.target = self.scroll;
        } else {
            self.target = (self.target + d).clamp(0.0, self.max_scroll);
            if !self.motion {
                self.scroll = self.target;
                self.scroll_spring.snap(self.scroll as f64);
            }
        }
        self.clock.reset();
    }
}

impl Content for Apps {
    fn width(&self) -> f32 {
        self.width + 2.0 * MARGIN
    }

    fn centered_work_area(&self) -> Option<(windows::Win32::Foundation::RECT, f64)> {
        self.work_area
    }

    fn padding(&self) -> (f32, f32) {
        PAD
    }

    fn glass(&self) -> Option<f32> {
        Some(self.height)
    }

    fn motion(&self) -> bool {
        self.motion
    }

    fn animating(&self) -> bool {
        self.touch.is_some()
            || (self.scroll - self.target).abs() > 0.15
            || self.scroll_spring.velocity.abs() > 1.5
            || (self.focus_t - if self.focus { 1.0 } else { 0.0 }).abs() > 0.001
            || self.changed.is_some()
    }

    fn period_ms(&self) -> u32 {
        BLINK_MS as u32 / 2
    }

    fn needs_redraw_on_tick(&self) -> bool {
        self.tick_dirty
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let prev_dark = self.dark;
        if now.duration_since(self.theme_checked).as_millis() >= 250 {
            self.dark = crate::sysctl::dark();
            self.theme_checked = now;
        }
        let next_caret = (self.blink.elapsed().as_millis() / BLINK_MS) % 2 == 0;
        let caret_changed = next_caret != self.caret_on;
        self.caret_on = next_caret;

        let was_animating = self.animating();
        let dt = self.clock.tick();
        let goal = if self.focus { 1.0 } else { 0.0 };
        self.focus_t = if !self.motion || (self.focus_t - goal).abs() < 0.001 {
            goal
        } else {
            crate::anim::exp_smooth_f32(self.focus_t, goal, 16.0, dt as f32)
        };
        if self.changed.is_some_and(|c| c.elapsed().as_secs_f32() * 1000.0 > RESULTS_IN_MS) {
            self.changed = None;
        }
        if self.touch.is_some_and(|t| t.elapsed().as_millis() > TOUCH_END_MS) {
            self.touch = None;
            self.target = self.scroll.clamp(0.0, self.max_scroll);
            self.scroll_spring.snap(self.scroll as f64);
        }
        if self.touch.is_none() {
            self.scroll_spring.advance(self.target as f64, crate::anim::SCROLL, dt, !self.motion);
            self.scroll = self.scroll_spring.value as f32;
        }
        self.tick_dirty = was_animating || self.animating() || caret_changed || prev_dark != self.dark;
    }

    fn opened(&mut self, hwnd: isize) {
        NOTIFY.store(hwnd, Ordering::Relaxed);
    }

    fn closing(&mut self) {
        crate::launchpad::close_catalog();
    }

    fn data(&mut self) {
        self.pick_up();
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let tint = if self.dark { (16, 22, 32, 136) } else { (248, 250, 255, 209) };
        ui.fill(-PAD.0, -PAD.1, self.width, self.height + 2.0 * PAD.1, crate::flyout::GLASS_R, tint);
        self.draw_header(ui);
        self.draw_chips(ui);
        ui.line(6.,72.,ui.w-6.,72.,0.75,self.ink(36));
        self.draw_grid(ui);
        self.height
    }

    fn hover(&mut self, id: Option<u32>) {
        self.over_chips = id.is_some_and(|i| (ID_CHIP..ID_APP).contains(&i));
    }

    fn drop_on(&mut self,from:u32,to:u32){
        if self.naming.is_some(){return;}
        let Some(ai)=from.checked_sub(ID_APP).and_then(|i|self.app_of(i as usize)) else{return};
        let spec=self.apps[ai].spec.clone();
        if to==ID_SEARCH {
            self.naming=Some(spec);
            self.query.clear();self.focus=true;self.caret_on=true;self.blink=Instant::now();
        }else if (ID_CHIP..ID_APP).contains(&to){
            let c=(to-ID_CHIP) as usize;
            if !self.cats.contains(&c){return;}
            let key=if c<CATS.len(){CATS[c].0.to_owned()}else{format!("folder:{}",self.group_label(c))};
            self.assign_group(spec,key);
        }else if self.query.is_empty() && to>=ID_APP+self.recent.len() as u32{
            if let Some(bi)=self.app_of((to-ID_APP) as usize){
                if ai==bi{return;}
                self.arrange(ai,bi);
                let path=categories_path().with_file_name("app-order.json");
                let tmp=path.with_extension("tmp");
                if let Ok(data)=serde_json::to_vec(&self.order){
                    if std::fs::write(&tmp,data).is_ok(){let _=std::fs::rename(tmp,path);}
                }
            }
        }
    }
    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        if self.naming.is_some(){return Cmd::None;}
        match id {
            ID_SEARCH => {
                self.focus = true;
                self.blink = Instant::now();
                self.caret_on = true;
                Cmd::None
            }
            ID_MORE => Cmd::Settings,
            _ if (ID_CHIP..ID_APP).contains(&id) => {
                let c = (id - ID_CHIP) as usize;
                self.set_cat(if self.cat == Some(c) { None } else { Some(c) });
                Cmd::None
            }
            _ => match id.checked_sub(ID_APP).and_then(|i| self.app_of(i as usize)) {
                Some(ai) => self.launch(ai),
                None => Cmd::None,
            },
        }
    }

    fn right_click(&mut self, id: u32) -> Cmd {
        match id.checked_sub(ID_APP).filter(|_| id >= ID_APP).and_then(|i| self.app_of(i as usize)) {
            Some(ai) => {
                if self.apps[ai].spec == "macdock:settings" {
                    Cmd::Settings
                } else {
                    Cmd::Manage(self.apps[ai].spec.clone(), self.cat_of[ai])
                }
            }
            None => Cmd::None,
        }
    }

    fn wheel(&mut self, delta: i32) {
        let touch = delta % 120 != 0 || self.touch.is_some();
        if self.over_chips && self.chip_max > 0.0 {
            self.chip_scroll = (self.chip_scroll - delta as f32 * if touch { TOUCH } else { NOTCH / 120.0 }).clamp(0.0, self.chip_max);
            return;
        }
        let d = -delta as f32 * if touch { TOUCH } else { NOTCH / 120.0 };
        self.scroll_by(d, touch && self.motion);
    }

    fn hwheel(&mut self, delta: i32) {
        if self.chip_max > 0.0 {
            self.chip_scroll = (self.chip_scroll + delta as f32 * TOUCH).clamp(0.0, self.chip_max);
        }
    }

    fn char(&mut self, c: char) -> Cmd {
        if self.naming.is_some(){
            match c{
                '\r' if !self.query.trim().is_empty()=>{
                    let key=format!("folder:{}",self.query.trim());
                    if self.folders.len()<70 || self.overrides.values().any(|s|s==&key){
                        if let Some(spec)=self.naming.take(){self.assign_group(spec,key);}
                    }
                }
                '\u{8}'=>{self.query.pop();}
                c if !c.is_control() && self.query.chars().count()<16=>self.query.push(c),
                _=>{}
            }
            return Cmd::None;
        }
        match c {
            '\u{8}' => {
                let mut q = self.query.clone();
                q.pop();
                self.set_query(q);
            }
            '\r' => {
                if let Some(ai) = self.app_of(self.sel).filter(|_| self.kb || !self.query.is_empty()) {
                    return self.launch(ai);
                }
            }
            '\t' => {}
            c if !c.is_control() && self.query.chars().count() < 40 => {
                let q = format!("{}{c}", self.query);
                self.set_query(q);
            }
            _ => {}
        }
        Cmd::None
    }

    fn key(&mut self, vk: u32) -> Cmd {
        match vk {
            0x25 => self.move_sel(-1),
            0x27 => self.move_sel(1),
            0x26 => self.move_sel(-(self.cols as i32)),
            0x28 => self.move_sel(self.cols as i32),
            0x21 => self.scroll_by(-(self.height - GRID_Y) * 0.8, false),
            0x22 => self.scroll_by((self.height - GRID_Y) * 0.8, false),
            0x24 => self.scroll_by(-self.max_scroll - 100.0, false),
            0x23 => self.scroll_by(self.max_scroll + 100.0, false),
            _ => {}
        }
        Cmd::None
    }

    fn escape(&mut self) -> Cmd {
        if self.naming.take().is_some(){self.set_query(String::new());return Cmd::None;}
        if !self.query.is_empty() {
            self.set_query(String::new());
            self.focus = true;
            Cmd::None
        } else if self.cat.is_some() {
            self.set_cat(None);
            Cmd::None
        } else {
            Cmd::Close
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps(names: &[&str], recent: &[&str]) -> Apps {
        let list = names.iter().map(|n| App { name: n.to_string(), spec: format!("shell:AppsFolder\\{n}"), icon: None }).collect();
        let rec = recent.iter().map(|n| format!("shell:AppsFolder\\{n}")).collect();
        let mut a = Apps::empty(list, rec, false);
        a.sort_out();
        a
    }

    #[test]
    fn escape_clears_search_then_exits(){
        let mut a=apps(&["Terminal"],&[]);
        a.set_query("ter".into());
        assert!(matches!(a.escape(),Cmd::None));
        assert!(matches!(a.escape(),Cmd::Close));
    }
    #[test]
    fn folder_search_and_manual_order(){
        let mut a=apps(&["Word","Paint","Edge"],&[]);
        a.overrides.insert(a.apps[2].spec.clone(),"folder:工作".into());
        a.sort_out();
        assert_eq!(a.group_label(a.cat_of[2]),"工作");
        a.set_query("工作".into());
        assert_eq!(a.shown,vec![2]);
        a.set_query(String::new());
        a.arrange(2,0);
        assert_eq!(a.shown,vec![2,0,1]);
    }
    #[test]
    fn recent_targets_are_apps_only() {
        for s in [r"D:\Docs", r"D:\Docs\a.pdf", "report.docx", "todo.lnk", "shell:Downloads",
            "https://a/b.exe", "macdock:settings", "ms-settings:display", "test.cmd", "test.zip",
            r"shell:AppsFolder\C:\Docs\readme.txt", r"shell:AppsFolder\foo.url",
            r"shell:AppsFolder\setup.exe", r"shell:AppsFolder\https://x", "SearchHost.exe",
            r"C:\Windows\System32\wscript.exe", "abc.exe --foo", "file.exe.bak"] {
            assert!(!recent_candidate("",s),"{s}");
        }
        for s in [r"shell:AppsFolder\Microsoft.ScreenSketch_8wekyb3d8bbwe!App",
            r"shell:AppsFolder\io.github.clash-verge-rev.clash-verge-rev",r"shell:AppsFolder\D:\Delta Force\launcher\delta_force_launcher.exe",
            r"D:\便携应用\我的工具.EXE", "cmd.exe"] {
            assert!(recent_candidate("",s),"{s}");
        }
        assert!(!recent_candidate("安装向导",r"shell:AppsFolder\Vendor.Client"));
    }

    #[test]
    fn own_harness_never_becomes_a_recent_app() {
        for spec in [r"D:\build\macdock\58c8f1ab3656c58f\out\macdock-58c8f1ab3656c58f.exe",
                     "C:/release/MACDOCK-6C5551216FD81E3D.EXE",
                     r"shell:AppsFolder\macdock-6c5551216fd81e3d.exe"] {
            assert!(!recent_candidate("",spec));
            assert!(!recent_window(&serde_json::json!({"Launch":r"shell:AppsFolder\Vendor.Client","Exe":spec})));
        }
        for spec in ["MacDock-Studio.exe","Tools-58c8f1ab3656c58f.exe","macdock.exe"] {
            assert!(recent_candidate("macdock-58c8f1ab3656c58f",spec));
        }
    }

    #[test]
    fn recent_window_checks_the_process_behind_the_app_id() {
        let mut row = serde_json::json!({"Launch":r"shell:AppsFolder\Vendor.Client","Exe":"setup.exe"});
        assert!(!recent_window(&row));
        row["Exe"]="Client.exe".into();
        assert!(recent_window(&row));
        row["Launch"]="notes.txt".into();
        assert!(!recent_window(&row));
    }

    #[test]
    fn filters_transient_processes_without_losing_installed_apps() {
        for spec in [r"C:\Downloads\ChromeSetup_123.exe", "VSCodeUserSetup-x64-1.exe", "steamwebhelper.exe",
            "abc.partial", "download.opdownload", "AppInstaller64.exe", "unins000.exe", "安装程序.exe", "foo.MSI", r"C:\Users\me\AppData\Local\Temp\abc.exe",
            r"C:\App\dependencies\native\powershell\pwsh.exe"] {
            assert!(!recent_candidate("", spec), "{spec}");
        }
        for spec in ["pwsh.exe", "Steam.exe", "微信.exe", "Code.exe", "WindowsTerminal.exe", "SetupDesigner.exe"] {
            assert!(recent_candidate("", spec), "{spec}");
        }
        assert!(!recent_candidate("某软件安装向导", "foo.exe"));
    }

    #[test]
    fn chinese_categories_and_overrides() {
        for (name, c) in [("Flow Launcher",0),("JetBrains Toolbox",6),("微信",4),("腾讯会议",4),("剪映专业版",5),("无畏契约",7),("网易云音乐",2),
            ("STM32CubeMX",6),("夸克网盘",12),("夸克",9),("Cherry Studio",8),("Trae CN",6),("华硕管家",10)] {
            assert_eq!(category(name), c, "{name}");
        }
        let mut a = apps(&["豆包","微信","Visual Studio Installer"], &["Visual Studio Installer"]);
        assert!(a.recent.is_empty());
        a.overrides.insert(a.apps[1].spec.clone(), "AI Assistants".into());
        a.sort_out();
        a.set_query("ai".into());
        assert_eq!(a.shown, [0,1]);
    }

    #[test]
    fn recent_breaks_search_ties_but_never_beats_prefix() {
        let mut a = apps(&["Code A", "Code B", "Visual Studio Code", "微信"], &["Visual Studio Code", "Code B"]);
        a.set_query("code".into());
        assert_eq!(a.shown, [1, 0, 2]);
        a.set_query("wx".into());
        assert_eq!(a.shown, [3]);
        assert_eq!(category("Ollama"), 8);
    }

    #[test]
    fn categories_from_names() {
        assert_eq!(CATS[category("Visual Studio Code")].0, "Developer Tools");
        assert_eq!(CATS[category("Discord")].0, "Social");
        assert_eq!(CATS[category("Spotify")].0, "Entertainment");
        assert_eq!(CATS[category("Steam")].0, "Games");
        assert_eq!(CATS[category("Google Chrome")].0, "Browsers");
        assert_eq!(CATS[category("Adobe Photoshop 2025")].0, "Creativity");
        assert_eq!(CATS[category("Task Manager")].0, "Utilities");
        assert_eq!(CATS[category("Weather")].0, "Information & Reading");
        // short keys match whole words only
        assert_eq!(CATS[category("Activity Tracker")].0, "Other");
    }

    #[test]
    fn recents_first_then_all_and_categories_filter() {
        let mut a = apps(&["Discord", "Notepad", "Spotify", "Steam", "Zed"], &["Spotify", "Gone App"]);
        assert_eq!(a.recent.len(), 1, "unknown recents are skipped");
        assert_eq!(a.apps[a.recent[0]].name, "Spotify");
        assert_eq!(a.shown.len(), 5);
        // only categories with apps get a chip
        assert!(!a.cats.contains(&3), "no Information & Reading apps");
        a.set_cat(Some(4));
        assert!(a.recent.is_empty());
        assert_eq!(a.shown.iter().map(|&i| a.apps[i].name.as_str()).collect::<Vec<_>>(), ["Discord"]);
        assert!(matches!(a.escape(), Cmd::None));
        assert_eq!(a.cat, None);
        a.set_query("st".into());
        assert_eq!(a.apps[a.shown[0]].name, "Steam");
        assert!(matches!(a.char('\r'), Cmd::Launch(s) if s.ends_with("Steam")));
    }

    #[test]
    fn quarter_screen_layout_and_theme() {
        use windows::Win32::Foundation::RECT;
        let mut a = apps(&["Calculator"], &[]);
        let area = RECT { left: -2560, top: 0, right: 0, bottom: 1440 };
        a.fit_work_area(area, 1.5);
        assert_eq!(a.centered_work_area(), Some((area, 1.5)));
        assert_eq!(((a.width() - 2.0 * MARGIN) * 1.5).round(), 1280.0);
        assert_eq!(((a.glass().unwrap() + 2.0 * PAD.1) * 1.5).round(), 720.0);
        assert!(a.cols > COLS);
        // Sample the composited background away from text and icons.
        let sample = |a: &mut Apps, dark| {
            a.dark = dark;
            let (w, _, px) = crate::flyout::snapshot_glass(a, 1.0);
            (px[((350 * w + 100) * 4) as usize], a.ink(255).0)
        };
        let (paper, ink) = sample(&mut a, false);
        assert!(paper > ink + 100);
        let (paper, ink) = sample(&mut a, true);
        assert!(ink > paper + 100);
    }

    #[test]
    fn scrolling_stays_in_range() {
        let names: Vec<String> = (0..80).map(|i| format!("App {i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        let mut a = apps(&refs, &[]);
        assert!(a.max_scroll > 0.0);
        a.wheel(-120 * 50);
        assert_eq!(a.target, a.max_scroll);
        a.wheel(120 * 100);
        assert_eq!(a.target, 0.0);
        // keyboard selection scrolls the selected row into view
        for _ in 0..40 {
            a.key(0x28);
        }
        let (_, y) = a.cell_xy(a.sel, a.width - 2.0 * PAD.0);
        assert!(y + CELL_H <= a.target + (a.height - GRID_Y) + 8.5 && y >= a.target - 0.5, "y {y} target {}", a.target);
    }

    #[test]
    fn caret_blink_idempotency_and_no_refilter() {
        let mut a = apps(&["Terminal", "Code", "Notes"], &["Code"]);
        a.set_query("c".into());
        let shown_before = a.shown.clone();
        let recent_before = a.recent.clone();
        // Within the same blink phase, tick() does not request unnecessary redraws or alter filter results
        a.blink = Instant::now();
        a.caret_on = true;
        a.tick();
        assert!(!a.needs_redraw_on_tick());
        assert_eq!(a.shown, shown_before);
        assert_eq!(a.recent, recent_before);

        // Crossing BLINK_MS flips only caret_on and requests a single GPU redraw without re-filtering
        a.blink = Instant::now() - std::time::Duration::from_millis(BLINK_MS as u64 + 10);
        a.tick();
        assert!(!a.caret_on);
        assert!(a.needs_redraw_on_tick());
        assert_eq!(a.shown, shown_before);
        assert_eq!(a.recent, recent_before);

        // Next tick in the same off-phase is a no-op
        a.tick();
        assert!(!a.needs_redraw_on_tick());
    }
}
