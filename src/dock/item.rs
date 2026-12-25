//! Dock item state, icon LRU cache, stable texture slot keys, and badge/media synchronization.

use super::*;

pub(super) const SLOT_WING_LEFT: usize = 1;
pub(super) const SLOT_WING_RIGHT: usize = 2;
pub(super) const SLOT_TOOLTIP: usize = 3;

#[inline]
pub(super) fn dock_badge_slot(item_key: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    item_key.hash(&mut h);
    0xBADC_E000u64.hash(&mut h);
    ((h.finish() as usize) & !(0xC000_0000usize)) | 0x4000_0000usize
}

#[inline]
pub(super) fn dock_icon_key(item_key: &str, pm: &Pixmap) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    item_key.hash(&mut h);
    crate::gpu_ui::premul_pixmap_key(pm, 0xD0C4_1C0A).hash(&mut h);
    ((h.finish() as usize) & !(0xC000_0000usize)) | 0x8000_0000usize
}

// ------------------------------------------------------------------ dock items

pub(super) struct Item {
    pub key: String,
    pub name: String,
    pub launch: Option<String>,
    pub aumid: Option<String>,
    pub profile_directory: Option<String>,
    pub exe: Option<String>,
    pub trash: bool,
    pub stack: bool,
    pub folder: bool,
    pub sep_before: bool,
    pub icon: Option<Rc<Pixmap>>,
    pub icon_tex_key: Option<(usize, usize)>,
    pub reflection: Option<([f32; 3], usize)>,
    pub wins: Vec<AppWindow>,
    pub ring: Vec<isize>,

    // Analytical spring animation channels
    pub scale: Spring,
    pub presence: Spring,
    pub pos_x: Spring,
    pub press: Spring,
    pub dot: Spring,
    pub dots: Spring,
    pub displaced: bool,
    pub slot_x: f64,
    pub leaving: bool,
    pub size: f64,
    pub bounce_t: f64,
    pub launching: bool,
    pub launch_started: Instant,
    pub wins_at_launch: usize,
    pub attention: bool,
    pub attention_bounce: bool,
    pub attention_started: Instant,
    pub attention_last: Option<Instant>,
    pub dot_dark: bool,
    pub badge: u32,
    pub badge_text: Option<(u32, i32, crate::dwrite::GlyphMask)>,
    pub badge_uploaded: Option<(u32, i32)>,
}

impl Item {
    pub(super) fn new(key: String, name: String, icon: Option<Rc<Pixmap>>, presence: f64) -> Item {
        Item {
            key,
            name,
            launch: None,
            aumid: None,
            profile_directory: None,
            exe: None,
            trash: false,
            stack: false,
            folder: false,
            sep_before: false,
            icon,
            icon_tex_key: None,
            reflection: None,
            wins: Vec::new(),
            ring: Vec::new(),
            scale: Spring::new(1.0),
            presence: Spring::new(presence),
            pos_x: Spring::new(0.0),
            press: Spring::new(0.0),
            dot: Spring::new(0.0),
            dots: Spring::new(1.0),
            displaced: false,
            slot_x: 0.0,
            leaving: false,
            size: 0.0,
            bounce_t: 0.0,
            launching: false,
            launch_started: Instant::now(),
            wins_at_launch: 0,
            attention: false,
            attention_bounce: false,
            attention_started: Instant::now(),
            attention_last: None,
            dot_dark: false,
            badge: 0,
            badge_text: None,
            badge_uploaded: None,
        }
    }

    pub(super) fn is_app(&self) -> bool {
        !self.trash && !self.stack && self.launch.as_deref() != Some(APPS_ITEM)
    }

    pub(super) fn running(&self) -> bool {
        !self.wins.is_empty()
    }

    pub(super) fn pinned(&self) -> bool {
        self.key.starts_with("pin:")
    }

    pub(super) fn match_score(&self, w: &AppWindow) -> Option<u8> {
        let same_exe = self.exe.as_deref().zip(w.exe.as_deref()).is_some_and(|(a, b)| eq_ic(a, b) || launcher_of(a, b));
        if let Some(profile) = &self.profile_directory {
            if !same_exe {
                return None;
            }
            if let Some(actual) = &w.profile_directory {
                return eq_ic(profile, actual).then_some(4);
            }
            if let Some((_, suffix)) = w.window_aumid.as_deref().and_then(|s| s.rsplit_once('.')) {
                if eq_ic(&profile.replace(' ', ""), suffix) {
                    return Some(4);
                }
            }
        }
        if let Some(pin) = &self.aumid {
            if w.window_aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) {
                return Some(3);
            }
            if w.window_aumid.is_none() && w.aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) {
                return Some(2);
            }
        }
        if self.profile_directory.is_some() && (w.window_aumid.is_some() || w.profile_directory.is_some()) {
            return None;
        }
        if same_exe {
            return Some(1);
        }
        None
    }
}

fn apps_icon() -> Option<Pixmap> {
    let n = 256.0;
    let mut pm = Pixmap::new(256, 256)?;
    let mut bg = Paint::default();
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(0xFD, 0xFD, 0xFE, 255)),
            GradientStop::new(1.0, Color::from_rgba8(0xD6, 0xDA, 0xE2, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    const COLOURS: [(u8, u8, u8); 9] = [
        (0xFF, 0x45, 0x3A),
        (0xFF, 0x9F, 0x0A),
        (0xFF, 0xD6, 0x0A),
        (0x30, 0xD1, 0x58),
        (0x40, 0xC8, 0xE0),
        (0x0A, 0x84, 0xFF),
        (0x5E, 0x5C, 0xE6),
        (0xBF, 0x5A, 0xF2),
        (0xFF, 0x37, 0x5F),
    ];
    let (size, gap) = (50.0, 17.0);
    let start = (n - (3.0 * size + 2.0 * gap)) / 2.0;
    for (k, &(r, g, b)) in COLOURS.iter().enumerate() {
        let (x, y) = (start + (k % 3) as f32 * (size + gap), start + (k / 3) as f32 * (size + gap));
        let Some(path) = gfx::rrect(x, y, size, size, 14.0) else { continue };
        let mut p = Paint::default();
        p.anti_alias = true;
        let lift = |c: u8| c.saturating_add(((255 - c) as f32 * 0.22) as u8);
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, y),
            Point::from_xy(0.0, y + size),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(lift(b), lift(g), lift(r), 255)),
                GradientStop::new(1.0, Color::from_rgba8(b, g, r, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    Some(pm)
}

/// Frameless Launchpad / Apps icon: 3x3 colorful rounded dots floating directly with no square box.
fn apps_icon_frameless(px: u32) -> Option<Pixmap> {
    let n = 256.0f32;
    let mut pm = Pixmap::new(256, 256)?;
    const COLOURS: [(u8, u8, u8); 9] = [
        (0xFF, 0x45, 0x3A),
        (0xFF, 0x9F, 0x0A),
        (0xFF, 0xD6, 0x0A),
        (0x30, 0xD1, 0x58),
        (0x40, 0xC8, 0xE0),
        (0x0A, 0x84, 0xFF),
        (0x5E, 0x5C, 0xE6),
        (0xBF, 0x5A, 0xF2),
        (0xFF, 0x37, 0x5F),
    ];
    let (size, gap) = (60.0, 20.0);
    let start = (n - (3.0 * size + 2.0 * gap)) * 0.5;
    for (k, &(r, g, b)) in COLOURS.iter().enumerate() {
        let (x, y) = (start + (k % 3) as f32 * (size + gap), start + (k / 3) as f32 * (size + gap));
        if let Some(sh_path) = gfx::rrect(x, y + 4.0, size, size, 17.0) {
            let mut sh = Paint::default();
            sh.anti_alias = true;
            sh.set_color_rgba8(0, 0, 0, 56);
            pm.fill_path(&sh_path, &sh, FillRule::Winding, Transform::identity(), None);
        }
        let Some(path) = gfx::rrect(x, y, size, size, 17.0) else { continue };
        let mut p = Paint::default();
        p.anti_alias = true;
        let lift = |c: u8| c.saturating_add(((255 - c) as f32 * 0.24) as u8);
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, y),
            Point::from_xy(0.0, y + size),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(lift(b), lift(g), lift(r), 255)),
                GradientStop::new(1.0, Color::from_rgba8(b, g, r, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    Some(tile::native(pm, px))
}

fn fallback_icon(name: &str, px: u32, icon_tiles: bool) -> Option<Pixmap> {
    let n = 128.0f32;
    let mut pm = Pixmap::new(128, 128)?;
    let mut bg = Paint::default();
    bg.anti_alias = true;
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(0x9A, 0x8A, 0x7A, 255)),
            GradientStop::new(1.0, Color::from_rgba8(0x5E, 0x52, 0x48, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    if icon_tiles {
        pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    } else {
        let mut pb = tiny_skia::PathBuilder::new();
        pb.push_circle(n * 0.5, n * 0.5, n * 0.44);
        if let Some(circle) = pb.finish() {
            pm.fill_path(&circle, &bg, FillRule::Winding, Transform::identity(), None);
        }
    }
    let ch: String = name.trim().chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().collect();
    if let Some(glyph) = gfx::text_ex(&ch, Font { face: gfx::ui_face(), px: 62, weight: 600 }, (255, 255, 255)) {
        let tx = ((128 - glyph.width() as i32) / 2).max(0);
        let ty = ((128 - glyph.height() as i32) / 2).max(0);
        pm.draw_pixmap(tx, ty, glyph.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }
    if icon_tiles {
        tile::make(&pm, px)
    } else {
        Some(tile::native(pm, px))
    }
}

pub(super) fn best_pinned_match(items: &[Item], w: &AppWindow) -> Option<usize> {
    let (mut high, mut owner) = (0, None);
    for (i, it) in items.iter().enumerate().filter(|(_, it)| it.pinned()) {
        if let Some(score) = it.match_score(w) {
            if score > high {
                high = score;
                owner = Some(i);
            } else if score == high {
                owner = None;
            }
        }
    }
    owner
}

pub(crate) fn running_identity(w: &AppWindow) -> String {
    if let Some(profile) = &w.profile_directory {
        let app = w.aumid.as_deref().or(w.exe.as_deref()).unwrap_or("unknown");
        return format!("{app}#profile:{profile}").to_lowercase();
    }
    w.aumid.clone().or(w.exe.clone()).unwrap_or_else(|| w.pid.to_string()).to_lowercase()
}

fn launcher_of(pinned: &str, running: &str) -> bool {
    let p = std::path::Path::new(pinned);
    let (Some(dir), Some(file)) = (p.parent(), p.file_name()) else { return false };
    let prefix = format!("{}\\", dir.to_string_lossy());
    if running.len() <= prefix.len() || !running.is_char_boundary(prefix.len()) || !eq_ic(&running[..prefix.len()], &prefix)
    {
        return false;
    }
    let file = file.to_string_lossy();
    let run_file = std::path::Path::new(running)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    eq_ic(&file, "Update.exe") || eq_ic(&file, &run_file)
}

pub(super) fn next_in_ring(ring: &[isize], cur: isize, alive: impl Fn(isize) -> bool) -> Option<isize> {
    let at = ring.iter().position(|&h| h == cur)?;
    (1..ring.len()).map(|k| ring[(at + k) % ring.len()]).find(|&h| alive(h))
}

fn update_ring(ring: &mut Vec<isize>, live: &[isize]) {
    ring.retain(|h| live.contains(h));
    for &h in live {
        if !ring.contains(&h) {
            ring.push(h);
        }
    }
}

pub(super) fn focus_offset(distance: f64, size: f64, pitch: f64, scale: f64, presence: f64) -> f64 {
    let t = (distance / pitch.max(1.0)).clamp(-0.5, 0.5);
    let balance = t * (1.0 - 0.096 * (1.0 - 4.0 * t * t));
    (scale - 1.0) * presence * size * balance
}

// ------------------------------------------------------------------ icon LRU cache

pub(super) type IconKey = (String, Option<String>, Option<String>, u32, bool);

#[derive(Default)]
pub(super) struct IconCache {
    pub(super) entries: HashMap<IconKey, (Rc<Pixmap>, u64)>,
    pub(super) bytes: usize,
    tick: u64,
}

thread_local! { pub(super) static DONE: RefCell<IconCache> = Default::default(); }

pub(crate) fn release_unused_icons() {
    DONE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.retain(|_, (icon, _)| Rc::strong_count(icon) > 1);
        cache.bytes = cache.entries.values().map(|(image, _)| image.data().len()).sum();
    });
}

impl IconCache {
    pub(super) const LIMIT: usize = 12 * 1024 * 1024;
    pub(super) fn fetch(&mut self, key: &IconKey) -> Option<Rc<Pixmap>> {
        let (image, at) = self.entries.get_mut(key)?;
        self.tick += 1;
        *at = self.tick;
        Some(image.clone())
    }
    pub(super) fn put(&mut self, key: IconKey, image: Rc<Pixmap>) {
        let size = image.data().len();
        if size > Self::LIMIT {
            return;
        }
        if let Some((old, _)) = self.entries.remove(&key) {
            self.bytes -= old.data().len();
        }
        while self.bytes + size > Self::LIMIT || self.entries.len() >= 256 {
            let Some(k) = self.entries.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone()) else { break };
            if let Some((old, _)) = self.entries.remove(&k) {
                self.bytes -= old.data().len();
            }
        }
        self.tick += 1;
        self.entries.insert(key, (image, self.tick));
        self.bytes += size;
    }
}

pub fn primary_screen() -> (f64, f64, f64) {
    Display::primary().dimensions()
}

pub(super) fn now_secs(t: Instant, base: Instant) -> f64 {
    t.saturating_duration_since(base).as_secs_f64()
}


impl Dock {
    // -------------------------------------------------------------- items

    pub(super) fn app_icon(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        let over = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()).map(String::from);
        let ck = (spec.to_lowercase(), exe.map(str::to_lowercase), over, self.icon_px(), self.cfg.icon_tiles);
        if let Some(pm) = DONE.with(|d| d.borrow_mut().fetch(&ck)) {
            return Some(pm);
        }
        let pm = self.app_icon_uncached(key, spec, exe)?;
        DONE.with(|d| d.borrow_mut().put(ck, pm.clone()));
        Some(pm)
    }

    fn app_icon_uncached(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        let px = self.icon_px();
        if spec != APPS_ITEM {
            if let Some(icon) = crate::icon_adjustments::render(spec, exe, px) {
                return Some(Rc::new(icon));
            }
        }
        if spec == APPS_ITEM && !self.cfg.icon_overrides.contains_key(key) {
            return if self.cfg.icon_tiles {
                apps_icon().and_then(|raw| tile::make(&raw, px)).map(Rc::new)
            } else {
                apps_icon_frameless(px).map(Rc::new)
            };
        }
        if let Some(path) = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()) {
            if let Some(cached) = crate::icon_cache::load(spec, exe, Some(path), px, self.cfg.icon_tiles) {
                return Some(Rc::new(cached));
            }
            let lower = path.to_lowercase();
            let raw = if lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".lnk") {
                shell::icon(path, 256)
            } else {
                gfx::image_file(path, 256)
            };
            if let Some(t) = raw.and_then(|r| tile::fit(&r, px)) {
                crate::icon_cache::save(spec, exe, Some(path), px, self.cfg.icon_tiles, &t);
                return Some(Rc::new(t));
            }
        }
        if exe.is_none() && !spec.to_lowercase().starts_with("shell:") && std::path::Path::new(spec).is_dir() {
            return shell::icon(spec, px).map(Rc::new);
        }
        if let Some(cached) = crate::icon_cache::load(spec, exe, None, px, self.cfg.icon_tiles) {
            return Some(Rc::new(cached));
        }
        let ask = px.max(256);
        let raw = shell::icon(spec, ask).or_else(|| exe.and_then(|e| shell::icon(e, ask)))?;
        let final_pm = if self.cfg.icon_tiles {
            tile::make(&raw, px).unwrap_or_else(|| tile::native(raw, px))
        } else {
            tile::native(raw, px)
        };
        crate::icon_cache::save(spec, exe, None, px, self.cfg.icon_tiles, &final_pm);
        Some(Rc::new(final_pm))
    }

    fn pinned_item(&mut self, spec: &str) -> Item {
        let key = format!("pin:{}", spec.to_lowercase());
        let mut it = Item::new(key.clone(), String::new(), None, 1.0);
        it.launch = Some(spec.to_string());
        if spec == APPS_ITEM {
            it.name = "Apps".to_string();
            it.icon = self.app_icon(&key, spec, None);
            return it;
        }
        const APPS: &str = "shell:AppsFolder\\";
        if spec.len() > APPS.len() && spec.is_char_boundary(APPS.len()) && eq_ic(&spec[..APPS.len()], APPS) {
            let aumid = spec[APPS.len()..].to_string();
            if let Some(t) = shell::link_target(spec).filter(|t| t.to_lowercase().ends_with(".exe")) {
                it.exe = Some(t);
            }
            if eq_ic(&aumid, "Microsoft.Windows.Explorer") {
                it.exe = Some(format!("{}\\explorer.exe", std::env::var("WINDIR").unwrap_or("C:\\Windows".into())));
            }
            it.aumid = Some(aumid);
        } else if spec.to_lowercase().ends_with(".lnk") {
            it.aumid = shell::item_aumid(spec);
            it.exe = shell::link_target(spec);
            let (shortcut_aumid, profile) = shell::shortcut_identity(spec);
            it.aumid = shortcut_aumid.or(it.aumid);
            it.profile_directory = profile;
        } else if std::path::Path::new(spec).is_dir() {
            it.folder = true;
        } else {
            it.exe = Some(spec.to_string());
        }
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let mut name = shell::display_name(spec)
                .unwrap_or_else(|| shell::friendly_name(it.exe.as_deref(), it.aumid.as_deref(), spec));
            if it.exe.is_some() && name.to_lowercase().ends_with(".exe") {
                name = shell::friendly_name(it.exe.as_deref(), None, &name);
            }
            let icon = self.app_icon(&key, spec, it.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key, (name.clone(), icon.clone()));
        it.name = name;
        it.icon = icon;
        it
    }

    fn running_item(&mut self, key: String, w: &AppWindow) -> Item {
        let src = match (&w.aumid, &w.exe) {
            (Some(a), _) => format!("shell:AppsFolder\\{a}"),
            (None, Some(e)) => e.clone(),
            _ => String::new(),
        };
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let name = shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title);
            let icon = self.app_icon(&key, &src, w.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = w.aumid.clone();
        it.exe = w.exe.clone();
        it.launch = if w.aumid.is_some() { Some(src) } else { w.exe.clone() };
        it
    }

    fn recent_item(&mut self, r: &serde_json::Value) -> Item {
        let s = |k: &str| r[k].as_str().map(String::from);
        let key = s("Key").unwrap_or_default();
        let launch = s("Launch").unwrap_or_default();
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            (s("Name").unwrap_or_default(), self.app_icon(&key, &launch, s("Exe").as_deref()))
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = s("Aumid");
        it.exe = s("Exe");
        it.launch = Some(launch);
        it
    }

    pub(super) fn refresh(&mut self, initial: bool) {
        if initial {
            self.drawn_hash = 0;
        }
        let wins = self.shell.app_windows();
        let old_order: Vec<String> = self.items.iter().map(|i| i.key.clone()).collect();
        let mut old: HashMap<String, Item> = self.items.drain(..).map(|i| (i.key.clone(), i)).collect();

        if initial || self.refreshes % 90 == 0 {
            self.missing_pins.clear();
        }
        let mut next: Vec<Item> = Vec::new();
        for spec in self.cfg.pinned.clone() {
            let key = format!("pin:{}", spec.to_lowercase());
            if next.iter().any(|i| i.key == key) {
                continue;
            }
            if spec != APPS_ITEM && self.missing_pins.contains(&key) {
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.pinned_item(&spec));
            if it.icon.is_none() && spec != APPS_ITEM {
                if !shell::item_exists(&spec) {
                    self.missing_pins.insert(key.clone());
                    self.icons.remove(&key);
                    continue;
                }
                if let Some(fb) = fallback_icon(&it.name, self.icon_px(), self.cfg.icon_tiles).map(Rc::new) {
                    it.icon = Some(fb.clone());
                    if let Some(e) = self.icons.get_mut(&key) {
                        e.1 = Some(fb);
                    }
                }
            }
            it.wins.clear();
            next.push(it);
        }
        let pinned_n = next.len();

        // Recent apps
        let mut cur: HashMap<String, serde_json::Value> = HashMap::new();
        let roots = self.groups.resolve(&wins, &next);
        let owners: Vec<_> = wins
            .iter()
            .zip(&roots)
            .map(|(w, root)| best_pinned_match(&next, w).or_else(|| root.as_ref().and_then(|r| groups::owner(&next, r))))
            .collect();
        for ((actual, root), owner) in wins.iter().zip(&roots).zip(&owners) {
            let w = root.as_ref().unwrap_or(actual);
            if owner.is_some() {
                continue;
            }
            let key = format!("run:{}", running_identity(w));
            if cur.contains_key(&key) {
                continue;
            }
            let rec = self.running_now.remove(&key).unwrap_or_else(|| {
                let launch = match (&w.aumid, &w.exe) {
                    (Some(a), _) => Some(format!("shell:AppsFolder\\{a}")),
                    (None, Some(e)) => Some(e.clone()),
                    _ => None,
                };
                serde_json::json!({
                    "Key": key, "Launch": launch, "Exe": w.exe, "Aumid": w.aumid,
                    "Name": shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title),
                })
            });
            cur.insert(key, rec);
        }
        let quit: Vec<serde_json::Value> = self.running_now.drain().map(|(_, r)| r).filter(|r| r["Launch"].is_string()).collect();
        self.running_now = cur;
        if self.main_dock() {
            let pinned_l: Vec<String> = self.cfg.pinned.iter().map(|p| p.to_lowercase()).collect();
            let before = self.cfg.recent.clone();
            for r in quit {
                self.cfg.recent.retain(|x| x["Key"] != r["Key"]);
                self.cfg.recent.insert(0, r);
            }
            self.cfg.recent.retain(|x| {
                let Some(launch) = x["Launch"].as_str() else { return false };
                !pinned_l.contains(&launch.to_lowercase())
                    && crate::apps::recent_window(x)
                    && !groups::covered(&next, x)
            });
            self.cfg.recent.truncate(3);
            if self.cfg.recent != before {
                self.persist();
            }
        }
        if self.cfg.show_recents {
            for r in self.cfg.recent.clone() {
                let Some(key) = r["Key"].as_str().map(String::from) else { continue };
                if groups::covered(&next[..pinned_n], &r) || next.iter().any(|i| i.key == key) {
                    continue;
                }
                let mut it = old.remove(&key).unwrap_or_else(|| self.recent_item(&r));
                it.wins.clear();
                next.push(it);
            }
        }

        for ((w, owner), root) in wins.into_iter().zip(owners).zip(roots) {
            if let Some(owner) = owner {
                next[owner].wins.push(w);
                continue;
            }
            let app = root.as_ref().unwrap_or(&w);
            let key = format!("run:{}", running_identity(app));
            if let Some(existing) = next.iter_mut().find(|i| i.key == key) {
                existing.wins.push(w);
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.running_item(key, app));
            it.wins.clear();
            it.wins.push(w);
            next.push(it);
        }
        let pos = |k: &str| old_order.iter().position(|o| o == k).unwrap_or(usize::MAX);
        next[pinned_n..].sort_by_key(|i| pos(&i.key));

        // Trash & Downloads stack from persistent background STA shell worker (non-blocking at cold start)
        let configured = if self.cfg.downloads_stack { self.cfg.extra_str("DownloadsFolder") } else { None };
        let fresh = shell_tiles(configured, self.icon_px(), Duration::from_secs(28), self.tiles_seen, self.hwnd.0 as isize);
        let tiles_new = fresh.is_some();
        if let Some(t) = fresh {
            self.tiles_seen = t.gen;
            self.dl_dir = t.downloads;
            self.dl_icon = t.downloads_icon.map(Rc::new);
            self.trash_icon = t.trash_icon.map(Rc::new);
            self.wake();
        }
        let mut trash = old.remove("trash").unwrap_or_else(|| {
            let mut t = Item::new("trash".into(), "Recycle Bin".into(), self.trash_icon.clone(), 1.0);
            t.trash = true;
            t.launch = Some(TRASH.into());
            t
        });
        if tiles_new && self.trash_icon.is_some() {
            trash.icon = self.trash_icon.clone();
            trash.reflection = None;
        }
        self.refreshes += 1;
        if self.cfg.downloads_stack {
            if let Some(dir) = self.dl_dir.clone() {
                let mut d = old.remove("downloads").unwrap_or_else(|| {
                    let mut d = Item::new("downloads".into(), "Downloads".into(), self.dl_icon.clone(), 1.0);
                    d.stack = true;
                    d
                });
                if tiles_new && self.dl_icon.is_some() {
                    d.icon = self.dl_icon.clone();
                    d.reflection = None;
                }
                d.launch = Some(dir);
                next.push(d);
            }
        }
        let tail = next.len();
        next.push(trash);
        for it in &mut next {
            it.sep_before = false;
        }
        let first_tail = next[..tail].iter().position(|i| i.stack).unwrap_or(tail);
        next[first_tail].sep_before = first_tail > 0;

        for it in &mut next {
            it.leaving = false;
            if initial {
                it.presence.snap(1.0);
            }
            let patience = if it.wins_at_launch > 0 { 2.5 } else { 10.0 };
            if it.launching && (it.wins.len() > it.wins_at_launch || it.launch_started.elapsed().as_secs_f64() > patience) {
                it.launching = false;
            }
            let now: Vec<isize> = it.wins.iter().map(|w| w.hwnd.0 as isize).collect();
            update_ring(&mut it.ring, &now);
        }
        for (i, key) in old_order.iter().enumerate() {
            if let Some(mut gone) = old.remove(key) {
                gone.leaving = true;
                gone.wins.clear();
                let at = i.min(next.len() - 1);
                next.insert(at, gone);
            }
        }
        self.items = next;
        if self.icons.len() > self.items.len() + 16 {
            self.icons.retain(|key, _| self.items.iter().any(|it| &it.key == key));
        }

        // Allocation-free FNV-1a signature check
        let mut sig_hash: u64 = 0xcbf29ce484222325;
        for i in &self.items {
            for &b in i.key.as_bytes() {
                sig_hash ^= b as u64;
                sig_hash = sig_hash.wrapping_mul(0x100000001b3);
            }
            let flags = (i.running() as u64) | ((i.leaving as u64) << 1) | ((i.launching as u64) << 2) | (0x7c << 4);
            sig_hash ^= flags;
            sig_hash = sig_hash.wrapping_mul(0x100000001b3);
        }
        if sig_hash != self.sig_hash {
            self.sig_hash = sig_hash;
            self.fit_icons();
            self.fit_window();
            self.wake();
        }
        self.update_badges();
        if self.items.iter().any(|i| i.launching) {
            self.wake();
        }
    }

    pub(super) fn fit_icons(&mut self) {
        let slots = self.items.iter().filter(|i| !i.leaving).count() as f64;
        if slots == 0.0 {
            return;
        }
        let b = ((self.along_limit() - 32.0 - self.along_pad() * 2.0 - 1.0) / (slots * (1.0 + slot_gap(self.edge())))).max(1.0);
        let next = if b >= self.cfg.icon_size { f64::MAX } else { b.floor() };
        if next != self.fit_b {
            self.fit_b = next;
            if !self.cfg.auto_hide {
                self.reserve();
            }
            for it in &mut self.items {
                it.badge_text = None;
                it.badge_uploaded = None;
            }
        }
    }

    pub(super) fn fit_window(&mut self) {
        let (b, gap) = (self.b(), self.gap());
        let side = self.edge().vertical();
        let n = self.items.len() as f64;
        let extra_along = if side {
            0.0
        } else if self.main_dock() {
            820.0
        } else {
            180.0
        };
        let along = self
            .along_limit()
            .min(n * (b * self.cfg.magnify + gap) + self.along_pad() * 2.0 + 2.0 * gap + extra_along);
        let across = self.bottom_gap() + self.plate_h() + b * (self.cfg.magnify - 1.0) + if side { 180.0 } else { 72.0 };
        let along = (along * self.dpi).round() / self.dpi;
        let across = (across * self.dpi).round() / self.dpi;
        if side {
            self.win_h = along;
            self.win_w = across;
        } else {
            self.win_w = along;
            self.win_h = across;
        }
    }

    // -------------------------------------------------------------- wing media background worker

    pub(super) fn poll_wing_media(&mut self) {
        if !self.main_dock() || self.edge().vertical() || self.hidden {
            return;
        }
        crate::music::watch_media(self.hwnd.0 as isize, WM_WING_MEDIA);
    }

    pub(super) fn take_wing_media(&mut self) {
        let Some(next) = crate::music::take_watched_media() else { return };
        let old_k = self.wing_media.as_ref().map_or(0, crate::music::Media::key_hash);
        let new_k = next.as_ref().map_or(0, crate::music::Media::key_hash);
        self.wing_media = next;
        if old_k != new_k {
            self.drawn_hash = 0;
            self.wake();
        }
    }

    // -------------------------------------------------------------- badges & attention

    pub fn reload_badges(&mut self) {
        self.seen = self.cfg.badges.then(badges::Seen::load);
        let filtered: Vec<(u32, String, i64)> = self
            .toasts
            .iter()
            .filter(|(id, _, at)| !badges::is_dismissed_toast(*id, *at))
            .cloned()
            .collect();
        self.toasts = Arc::new(filtered);
        self.update_badges();
    }

    pub(super) fn poll_toasts(&mut self) {
        // Persistent single background worker for toast DB polls (zero per-3s OS thread churn).
        static TOAST_WORKER: std::sync::OnceLock<(
            std::sync::mpsc::SyncSender<()>,
            Mutex<Option<Vec<(u32, String, i64)>>>,
        )> = std::sync::OnceLock::new();
        static LAST_ASK: std::sync::LazyLock<Mutex<Option<Instant>>> = std::sync::LazyLock::new(Default::default);
        static SHARED_ROWS: std::sync::LazyLock<Mutex<Arc<Vec<(u32, String, i64)>>>> =
            std::sync::LazyLock::new(|| Mutex::new(Arc::new(Vec::new())));

        let (tx, inbox) = TOAST_WORKER.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
            let _ = std::thread::Builder::new().name("toasts".into()).spawn(move || {
                while rx.recv().is_ok() {
                    let rows = badges::toasts_with_id();
                    if let Some((_, inbox)) = TOAST_WORKER.get() {
                        if let Ok(mut slot) = inbox.lock() {
                            *slot = Some(rows);
                        }
                    }
                }
            });
            (tx, Mutex::new(None))
        });

        if let Ok(mut slot) = inbox.lock() {
            if let Some(rows) = slot.take() {
                if let Ok(mut cur) = SHARED_ROWS.lock() {
                    if **cur != rows {
                        *cur = Arc::new(rows);
                    }
                }
            }
        }
        if !self.hidden {
            let due = LAST_ASK
                .lock()
                .ok()
                .is_some_and(|g| g.is_none_or(|t| t.elapsed() >= Duration::from_millis(2700)));
            if due && tx.try_send(()).is_ok() {
                if let Ok(mut g) = LAST_ASK.lock() {
                    *g = Some(Instant::now());
                }
            }
        }
        let rows = SHARED_ROWS.lock().map(|g| g.clone()).unwrap_or_else(|_| self.toasts.clone());
        if !Arc::ptr_eq(&self.toasts, &rows) {
            self.toasts = rows;
            self.update_badges();
        }
    }

    pub(super) fn update_badges(&mut self) {
        let Some(seen) = self.seen.as_mut() else { return };
        let fg = unsafe { GetForegroundWindow() };
        let mut changed = false;
        for it in &mut self.items {
            if it.trash || it.stack {
                continue;
            }
            let mut n = it.wins.iter().map(|w| badges::from_title(&w.title)).max().unwrap_or(0);
            if let Some(a) = &it.aumid {
                let front = it.wins.iter().any(|w| w.hwnd == fg);
                let at = seen.at(a);
                let mut fresh = self
                    .toasts
                    .iter()
                    .filter(|(id, aumid, ts)| *ts > at && !badges::is_dismissed_toast(*id, *ts) && eq_ic(aumid, a))
                    .count() as u32;
                if front && fresh > 0 {
                    seen.mark(a);
                    fresh = 0;
                }
                n = n.max(fresh);
            }
            if n != it.badge {
                it.badge = n;
                changed = true;
            }
        }
        if changed {
            self.wake();
        }
    }

    pub(super) fn wants_attention(&mut self, h: HWND) {
        if h.0.is_null() || h == unsafe { GetForegroundWindow() } {
            return;
        }
        let Some(it) = self.items.iter_mut().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == h)) else { return };
        let same = it.attention_last.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        it.attention_last = Some(Instant::now());
        if it.attention || same {
            return;
        }
        it.attention = true;
        it.attention_started = Instant::now();
        self.peek(ATTENTION_CYCLE * 5.0);
        self.wake();
    }

}
