//! Dock pointer hit-testing, click/drag reordering, hover transitions, and context menus.

use super::*;

impl Dock {
    // -------------------------------------------------------------- input & drag

    pub(super) fn cursor(&self) -> (f64, f64) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x as f64 / self.dpi - self.win_x(), p.y as f64 / self.dpi - self.win_y())
    }

    fn item_at(&self, x: f64) -> Option<usize> {
        let g = self.gap() / 2.0;
        self.items.iter().position(|i| !i.leaving && x >= i.pos_x.value - g && x < i.pos_x.value + i.size + g)
    }

    fn index_of(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|i| i.key == key)
    }

    pub(super) fn on_down(&mut self) {
        crate::picker::hide();
        let p = self.cursor();
        self.press_pt = p;
        if let Some(btn) = self.wing_layout.hit(p.0, p.1) {
            self.wing_pressed = Some(btn);
            self.pressed = None;
            self.dragging = false;
            self.drag_out = false;
            unsafe {
                SetCapture(self.hwnd);
            }
            self.wake();
            return;
        }
        self.wing_pressed = None;
        self.pressed = self.item_at(self.along(p.0, p.1)).map(|i| self.items[i].key.clone());
        self.dragging = false;
        self.drag_out = false;
        self.drag_last_x = self.along(p.0, p.1);
        self.drag_tilt.snap(0.0);
        if self.pressed.is_some() {
            unsafe {
                SetCapture(self.hwnd);
            }
        }
        self.wake();
    }

    pub(super) fn track_drag(&mut self, dt: f64) {
        let Some(key) = self.pressed.clone() else { return };
        let Some(from) = self.index_of(&key) else {
            self.pressed = None;
            return;
        };
        let (mx, my) = self.cursor();
        if !self.dragging {
            let (dx, dy) = ((mx - self.press_pt.0).abs(), (my - self.press_pt.1).abs());
            if self.items[from].pinned() && (dx > 8.0 || dy > 8.0) {
                self.dragging = true;
            } else {
                return;
            }
        }
        let along = self.along(mx, my);
        let vel = (along - self.drag_last_x) / dt.max(0.004);
        self.drag_last_x = along;
        self.drag_x = along;
        let tilt_goal = (vel / 1600.0).clamp(-0.18, 0.18);
        self.drag_tilt.advance(tilt_goal, anim::DRAG_TILT, dt, self.cfg.reduce_motion);

        let (px, py, pw, _) = self.plate_box();
        self.drag_out = match self.edge() {
            DockEdge::Bottom => my < py - 60.0,
            DockEdge::Left => mx > px + pw + 60.0,
            DockEdge::Right => mx < px - 60.0,
        };
        if self.drag_out {
            return;
        }
        let mut dest = from;
        for oi in 0..self.items.len() {
            let other = &self.items[oi];
            if oi == from || !other.pinned() || other.leaving {
                continue;
            }
            let c = other.slot_x + other.size / 2.0;
            let dead = (other.size * 0.075).min(4.0);
            if ((oi > from && self.drag_x > c + dead) || (oi < from && self.drag_x < c - dead))
                && oi.abs_diff(from) > dest.abs_diff(from)
            {
                dest = oi;
            }
        }
        if from != dest {
            for item in &mut self.items[from.min(dest)..=from.max(dest)] {
                item.displaced = item.key != key;
            }
            let it = self.items.remove(from);
            self.items.insert(dest, it);
        }
    }

    pub(super) fn on_up(&mut self) -> Option<Act> {
        unsafe {
            let _ = ReleaseCapture();
        }
        if let Some(btn) = self.wing_pressed.take() {
            self.wake();
            let (mx, my) = self.cursor();
            if self.wing_layout.hit(mx, my) == Some(btn) {
                btn.run(self.wing_media.as_ref());
                if btn.is_media() {
                    unsafe {
                        SetTimer(self.hwnd, TIMER_WING_MEDIA, 420, None);
                    }
                }
            }
            return None;
        }
        let key = self.pressed.take()?;
        self.wake();
        let idx = self.index_of(&key)?;
        if self.dragging {
            self.dragging = false;
            if self.drag_out {
                self.unpin(idx);
            } else {
                let item = &mut self.items[idx];
                item.pos_x.snap(self.drag_x - item.size * 0.5);
                item.displaced = true;
                self.cfg.pinned = self
                    .items
                    .iter()
                    .filter(|i| i.pinned() && !i.leaving)
                    .filter_map(|i| i.launch.clone())
                    .collect();
                self.persist();
            }
            return None;
        }
        let (mx, my) = self.cursor();
        let outside = match self.edge() {
            DockEdge::Bottom => my < 0.0 || my > self.win_h + 2.0,
            DockEdge::Left | DockEdge::Right => mx < 0.0 || mx > self.win_w + 2.0 || my < 0.0 || my > self.win_h + 2.0,
        };
        if outside || self.item_at(self.along(mx, my)) != Some(idx) {
            return None;
        }
        if shift_down() && self.items[idx].is_app() && self.items[idx].running() {
            self.open_new_window(idx);
            return None;
        }
        if self.items[idx].folder && shift_down() {
            self.downloads_menu(idx);
            return None;
        }
        self.click(idx)
    }

    fn hit_item(&self, i: usize, mx: f64, my: f64) -> bool {
        if self.items[i].size <= 0.5 {
            return false;
        }
        let (px, py, pw, ph) = self.plate_box();
        let (ix, iy) = self.icon_xy(self.items[i].pos_x.value, self.items[i].size, 0.0);
        let on_icon = match self.edge() {
            DockEdge::Bottom => my >= iy - 4.0,
            DockEdge::Left => mx <= ix + self.items[i].size + 4.0,
            DockEdge::Right => mx >= ix - 4.0,
        };
        let on_plate = match self.edge() {
            DockEdge::Bottom => my >= py - 4.0 && my <= py + ph + 4.0,
            DockEdge::Left | DockEdge::Right => mx >= px - 4.0 && mx <= px + pw + 4.0,
        };
        on_icon || on_plate
    }

    pub(super) fn app_under_pointer(&self) -> Option<usize> {
        let (mx, my) = self.cursor();
        self.item_at(self.along(mx, my))
            .filter(|&i| self.hit_item(i, mx, my))
            .filter(|&i| self.items[i].is_app() && !self.items[i].leaving)
    }

    pub(super) fn open_new_window(&mut self, i: usize) {
        crate::picker::hide();
        if !self.items[i].running() {
            self.launch_item(i);
            return;
        }
        let it = &mut self.items[i];
        let profile = it.profile_directory.clone().or_else(|| it.wins.iter().find_map(|w| w.profile_directory.clone()));
        let relaunch = it.wins.iter().find_map(|w| w.relaunch.clone());
        if shell::new_window(it.exe.as_deref(), it.launch.as_deref(), relaunch.as_deref(), profile.as_deref()) {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = it.wins.len();
        }
        self.wake();
    }

    fn launch_item(&mut self, i: usize) -> bool {
        let it = &mut self.items[i];
        let Some(l) = it.launch.clone() else { return false };
        shell::launch(&l);
        if it.folder {
            if self.cfg.launch_bounce {
                it.bounce_t = 0.001;
            }
        } else {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = 0;
        }
        self.wake();
        true
    }

    fn click(&mut self, i: usize) -> Option<Act> {
        self.wake();
        let it = &mut self.items[i];
        if it.trash {
            shell::launch(TRASH);
            return None;
        }
        if it.stack {
            self.downloads_menu(i);
            return None;
        }
        if it.launch.as_deref() == Some(APPS_ITEM) {
            return Some(Act::OpenApps);
        }
        if let Some(spec) = it.launch.as_deref() {
            if crate::wechat::is_client(spec, it.exe.as_deref())
                && !it.wins.iter().any(|w| unsafe { IsWindowVisible(w.hwnd) }.as_bool())
            {
                if let Some(session) = crate::wechat::find(spec, it.exe.as_deref()) {
                    return Some(Act::RecallWeChat(session));
                }
            }
        }
        if !self.items[i].running() {
            self.launch_item(i);
            return None;
        }
        let it = &mut self.items[i];
        if unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x12) } < 0 {
            let wins: Vec<_> = it.wins.iter().map(|w| w.hwnd).filter(|&h| !unsafe { IsIconic(h) }.as_bool()).collect();
            let fg = unsafe { GetForegroundWindow() };
            crate::genie::remember_hidden(&wins);
            if wins.contains(&fg) {
                return Some(Act::Minimize { fg, wins });
            }
            crate::genie::minimize_all(&wins);
            return None;
        }
        let mut fg = unsafe { GetForegroundWindow() };
        if shell::window_pid(fg) == std::process::id() {
            fg = self.last_app;
        }
        if !unsafe { IsIconic(fg) }.as_bool() && it.wins.iter().any(|w| w.hwnd == fg) {
            if self.cfg.click_cycles && it.wins.len() >= 2 {
                let alive = |h: isize| unsafe { IsWindow(HWND(h as *mut _)) }.as_bool();
                if let Some(next) = next_in_ring(&it.ring, fg.0 as isize, alive).map(|h| HWND(h as *mut _)) {
                    if unsafe { IsIconic(next) }.as_bool() {
                        return Some(Act::Restore { front: next, minimized: vec![next] });
                    }
                    shell::activate(next);
                    return None;
                }
            }
            return Some(Act::DockClick { front: fg, wins: it.wins.iter().map(|w| w.hwnd).collect(), active: true });
        }
        let minimized: Vec<HWND> = it.wins.iter().map(|w| w.hwnd).filter(|&h| unsafe { IsIconic(h) }.as_bool()).collect();
        let front = minimized.first().copied().unwrap_or(it.wins[0].hwnd);
        Some(Act::DockClick { front, wins: it.wins.iter().map(|w| w.hwnd).collect(), active: false })
    }

    pub fn icon_rect_for(&mut self, hwnd: HWND) -> (f64, f64, f64, f64) {
        self.peek(1.4);
        let b = self.b();
        match self.items.iter().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == hwnd)) {
            Some(it) => self.icon_screen(it.pos_x.value, it.size),
            None => {
                let span = if self.edge().vertical() { self.win_h } else { self.win_w };
                self.icon_screen(span / 2.0 - b / 2.0, b)
            }
        }
    }

    fn unpin(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.retain(|p| !eq_ic(p, &l));
        self.persist();
        self.items[i].leaving = true;
        self.refresh(false);
    }

    pub fn pin(&mut self, spec: &str) {
        if self.cfg.pinned.iter().any(|p| eq_ic(p, spec)) {
            return;
        }
        self.cfg.pinned.push(spec.to_string());
        self.persist();
        self.refresh(true);
        self.wake();
    }

    fn keep(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.push(l);
        self.persist();
        self.items.remove(i);
        self.refresh(true);
    }

    pub(super) fn context_menu(&mut self) -> Option<Act> {
        crate::picker::hide();
        let (mx, my) = self.cursor();
        if self.wing_layout.hit_capsule(mx, my).is_some() {
            return None;
        }
        let idx = self.item_at(self.along(mx, my)).filter(|&i| self.hit_item(i, mx, my));
        let dpi = self.dpi;
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        enum Do {
            Hide,
            QuitDock,
            Settings,
            Apps,
            OpenTrash,
            EmptyTrash,
            Activate(HWND),
            Launch,
            NewWindow,
            ShowAll,
            MinimizeAll,
            Unpin,
            Keep,
            Explorer,
            QuitApp,
            CloseCurrent(HWND, u32),
            CloseTab(HWND, u32),
            HideStack,
            FolderStack,
            ForgetRecent,
            ToggleRecents,
            ToggleStack,
            ToggleTransparent,
            OpenClipboard,
            OpenSysMon,
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut acts: Vec<Option<Do>> = Vec::new();
        let mut add = |e: Entry, d: Option<Do>| {
            entries.push(e);
            acts.push(d);
        };
        let anchor;
        match idx {
            None => {
                add(Entry::item(if self.cfg.auto_hide { "Turn Hiding Off" } else { "Turn Hiding On" }), Some(Do::Hide));
                add(Entry::item("Transparent Dock").checked(self.cfg.dock_transparent), Some(Do::ToggleTransparent));
                add(Entry::Sep, None);
                add(Entry::item("Show Recent Apps").checked(self.cfg.show_recents), Some(Do::ToggleRecents));
                add(Entry::item("Show Downloads Stack").checked(self.cfg.downloads_stack), Some(Do::ToggleStack));
                add(Entry::Sep, None);
                add(Entry::item("Apps"), Some(Do::Apps));
                add(Entry::item("Clipboard History…").gesture("Win+V"), Some(Do::OpenClipboard));
                add(Entry::item("Activity & Memory Monitor…"), Some(Do::OpenSysMon));
                add(Entry::item("Dock Settings…"), Some(Do::Settings));
                if !self.cfg.menu_bar {
                    add(Entry::Sep, None);
                    add(Entry::item("Quit Dock"), Some(Do::QuitDock));
                }
                anchor = Anchor::Point(p.x, p.y);
            }
            Some(i) => {
                let it = &self.items[i];
                if it.stack {
                    add(Entry::item("Open Downloads"), Some(Do::Launch));
                    add(Entry::item("Remove from Dock"), Some(Do::HideStack));
                } else if it.trash {
                    add(Entry::item("Open"), Some(Do::OpenTrash));
                    add(Entry::item("Empty Recycle Bin"), Some(Do::EmptyTrash));
                } else if it.launch.as_deref() == Some(APPS_ITEM) {
                    add(Entry::item("Open"), Some(Do::Launch));
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    }
                } else {
                    for w in it.wins.iter().take(12) {
                        let t: String = if w.title.chars().count() > 48 {
                            w.title.chars().take(47).chain(Some('…')).collect()
                        } else {
                            w.title.clone()
                        };
                        add(Entry::named(t), Some(Do::Activate(w.hwnd)));
                    }
                    if it.running() {
                        add(Entry::Sep, None);
                        add(Entry::item("New Window").gesture("Shift+Click"), Some(Do::NewWindow));
                        let target = it
                            .wins
                            .iter()
                            .find(|w| w.hwnd == self.last_app)
                            .or_else(|| it.wins.iter().find(|w| !unsafe { IsIconic(w.hwnd) }.as_bool()))
                            .or_else(|| it.wins.first());
                        if let Some(w) = target {
                            add(Entry::item("Close Current Window…"), Some(Do::CloseCurrent(w.hwnd, w.pid)));
                        }
                        if let Some(w) = target.filter(|w| w.exe.as_deref().or(it.exe.as_deref()).is_some_and(tab_app)) {
                            add(
                                Entry::item("Close Current Tab").gesture("Ctrl+W"),
                                Some(Do::CloseTab(w.hwnd, shell::window_pid(w.hwnd))),
                            );
                        }
                    } else if it.launch.is_some() {
                        add(Entry::item("Open"), Some(Do::Launch));
                    }
                    if it.folder {
                        add(Entry::item("Recent Items").gesture("Shift+Click"), Some(Do::FolderStack));
                    }
                    if it.wins.len() >= 2 {
                        add(Entry::item("Show All Windows"), Some(Do::ShowAll));
                        add(Entry::item("Minimize All"), Some(Do::MinimizeAll));
                        add(Entry::Sep, None);
                    }
                    if !it.pinned() && !it.running() && self.cfg.recent.iter().any(|r| r["Key"] == it.key.as_str()) {
                        add(Entry::item("Remove from Recents"), Some(Do::ForgetRecent));
                    }
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    } else if it.launch.is_some() {
                        add(Entry::item("Keep in Dock"), Some(Do::Keep));
                    }
                    if it.exe.as_ref().is_some_and(|e| std::path::Path::new(e).exists()) {
                        add(Entry::item("Show in Explorer"), Some(Do::Explorer));
                    }
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.running() {
                        add(Entry::Sep, None);
                        add(Entry::item(crate::i18n::fill("Quit {}…", &it.name)), Some(Do::QuitApp));
                    }
                }
                anchor = self.menu_anchor(i);
            }
        }
        let chosen = self.popup(&entries, anchor, dpi);
        self.wake();
        let d = chosen.and_then(|c| acts.get_mut(c).and_then(|a| a.take()))?;
        let i = idx.unwrap_or(0);
        match d {
            Do::Hide => self.set_auto_hide(!self.cfg.auto_hide),
            Do::QuitDock => {
                crate::alert::confirm_quit_dock();
            }
            Do::Settings => return Some(Act::OpenSettings),
            Do::Apps => return Some(Act::OpenApps),
            Do::OpenTrash => shell::launch(TRASH),
            Do::EmptyTrash => {
                crate::alert::confirm_empty_trash();
            }
            Do::Activate(h) if unsafe { IsIconic(h) }.as_bool() => {
                return Some(Act::Restore { front: h, minimized: vec![h] });
            }
            Do::Activate(h) => shell::activate(h),
            Do::FolderStack => self.downloads_menu(i),
            Do::Launch => {
                if self.items[i].launch.as_deref() == Some(APPS_ITEM) {
                    return Some(Act::OpenApps);
                }
                if let Some(l) = self.items[i].launch.clone() {
                    if let Some(session) = crate::wechat::find(&l, self.items[i].exe.as_deref()) {
                        return Some(Act::RecallWeChat(session));
                    }
                    shell::launch(&l);
                }
            }
            Do::NewWindow => self.open_new_window(i),
            Do::ShowAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let iconic = |h: &HWND| unsafe { IsIconic(*h) }.as_bool();
                for h in wins.iter().rev().filter(|h| !iconic(h)) {
                    shell::raise(*h);
                }
                let minimized: Vec<HWND> = wins.iter().copied().filter(iconic).collect();
                let front = wins.iter().copied().find(|h| !iconic(h)).or(minimized.first().copied())?;
                if minimized.is_empty() {
                    shell::activate(front);
                    return None;
                }
                return Some(Act::Restore { front, minimized });
            }
            Do::MinimizeAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let front = self.last_app;
                if wins.contains(&front) && !unsafe { IsIconic(front) }.as_bool() {
                    unsafe {
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                    }
                    return Some(Act::Minimize { fg: front, wins });
                }
                crate::genie::minimize_all(&wins);
            }
            Do::Unpin => self.unpin(i),
            Do::Keep => self.keep(i),
            Do::Explorer => {
                if let Some(e) = self.items[i].exe.clone() {
                    shell::show_in_explorer(&e);
                }
            }
            Do::CloseTab(h, pid) => close_tab(h, pid),
            Do::CloseCurrent(h, pid) => {
                if let Some(w) = self.items[i].wins.iter().find(|w| w.hwnd == h && w.pid == pid) {
                    let title_clip: String = w.title.chars().take(70).collect();
                    let body = crate::i18n::fill("Close the window “{}”?", &title_clip);
                    let target = (w.hwnd.0 as isize, w.pid);
                    crate::alert::post(crate::alert::AlertReq {
                        icon: crate::alert::AlertIcon::Warning,
                        title: crate::i18n::t("Close Current Window…").trim_end_matches('…').to_string(),
                        body,
                        confirm_label: crate::i18n::t("Close").into(),
                        cancel_label: Some(crate::i18n::t("Cancel").into()),
                        tone: crate::alert::AlertTone::Destructive,
                        default_confirm: false,
                        on_confirm: Some(Box::new(move || request_close(&[target]))),
                    });
                }
            }
            Do::QuitApp => {
                let it = &self.items[i];
                let targets: Vec<(isize, u32)> = it.wins.iter().map(|w| (w.hwnd.0 as isize, w.pid)).collect();
                crate::alert::confirm_close_all(&it.name, targets);
            }
            Do::ToggleRecents => {
                self.cfg.show_recents = !self.cfg.show_recents;
                self.persist();
                self.refresh(false);
            }
            Do::ToggleStack => {
                self.cfg.downloads_stack = !self.cfg.downloads_stack;
                self.persist();
                self.refresh(false);
            }
            Do::ToggleTransparent => {
                let old = self.cfg.clone();
                self.cfg.dock_transparent = !self.cfg.dock_transparent;
                self.persist();
                self.settings_changed(&old, true);
            }
            Do::OpenClipboard => return Some(Act::OpenClipboard),
            Do::OpenSysMon => return Some(Act::OpenSysMon),
            Do::HideStack => {
                self.cfg.downloads_stack = false;
                self.persist();
                self.items[i].leaving = true;
                self.refresh(false);
            }
            Do::ForgetRecent => {
                let key = self.items[i].key.clone();
                self.cfg.recent.retain(|r| r["Key"] != key.as_str());
                self.persist();
                self.refresh(false);
            }
        }
        None
    }

    pub(super) fn backdrop_tick(&mut self) {
        let (frames, layout) = std::mem::take(&mut self.bd_due);
        self.bd_last = self.clock.elapsed().as_secs_f64();
        let Some(b) = self.backdrop.as_mut().filter(|_| !self.cfg.dock_transparent && self.cfg.live_glass) else { return };
        if frames {
            b.handled(false);
        }
        if layout {
            b.handled(true);
            unsafe { SetTimer(self.hwnd, TIMER_BACKDROP_RECHECK, 100, None) };
        }
        if self.hidden {
            b.clear();
        } else if b.update(b.region()) {
            self.backdrop_gen += 1;
            self.wake();
        }
    }

    fn popup(&mut self, entries: &[Entry], anchor: Anchor, dpi: f64) -> Option<usize> {
        self.menu_up = true;
        self.label_alpha.snap(0.0);
        self.frame();
        let chosen = menu::popup(self.hwnd, entries, anchor, dpi);
        self.menu_up = false;
        chosen
    }

    pub(super) fn drop_files(&mut self, files: &[String], x: i32, y: i32) {
        self.wake();
        let (mx, my) = (x as f64 / self.dpi - self.win_x(), y as f64 / self.dpi - self.win_y());
        let Some(i) = self.item_at(self.along(mx, my)) else { return };
        let it = &mut self.items[i];
        if it.trash {
            crate::dropfiles::recycle(files);
            return;
        }
        if it.stack || it.folder || it.launch.as_deref() == Some(APPS_ITEM) {
            return;
        }
        let aumid = it.aumid.clone().or_else(|| {
            it.launch
                .as_deref()
                .filter(|l| l.len() > 17 && l.is_char_boundary(17) && l[..17].eq_ignore_ascii_case("shell:AppsFolder\\"))
                .map(|l| l[17..].to_string())
        });
        let target = it.exe.clone().or_else(|| it.launch.clone());
        crate::dropfiles::open_with(target.as_deref(), aumid.as_deref(), files);
        if !it.running() {
            it.launching = true;
        }
    }

    fn downloads_menu(&mut self, i: usize) {
        let Some(mut dir) = self.items[i].launch.clone() else { return };
        let mut parents = Vec::new();
        loop {
            let (tx, rx) = std::sync::mpsc::channel();
            let d = dir.clone();
            static LISTING: Mutex<()> = Mutex::new(());
            let _ = std::thread::Builder::new().name("folder-stack".into()).spawn(move || {
                let Ok(_permit) = LISTING.try_lock() else { return };
                use std::cmp::Reverse;
                let mut newest = std::collections::BinaryHeap::with_capacity(16);
                let Ok(rd) = std::fs::read_dir(&d) else { return };
                let start = Instant::now();
                for e in rd.flatten() {
                    if start.elapsed() > Duration::from_millis(170) {
                        return;
                    }
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") {
                        continue;
                    }
                    let Ok(md) = e.metadata() else { continue };
                    let Ok(t) = md.created().or_else(|_| md.modified()) else { continue };
                    newest.push(Reverse((t, name, e.path().to_string_lossy().into_owned(), md.is_dir())));
                    if newest.len() > 15 {
                        newest.pop();
                    }
                }
                let files: Vec<_> = newest.into_sorted_vec().into_iter().map(|v| v.0).collect();
                let _ = tx.send(files);
            });
            let Ok(files) = rx.recv_timeout(Duration::from_millis(180)) else {
                shell::launch(&dir);
                return;
            };
            let mut entries: Vec<Entry> = files
                .iter()
                .map(|f| {
                    let t: String = if f.1.chars().count() > 44 {
                        f.1.chars().take(43).chain(Some('…')).collect()
                    } else {
                        f.1.clone()
                    };
                    if f.3 { Entry::named(t).gesture("›") } else { Entry::named(t) }
                })
                .collect();
            if entries.is_empty() {
                entries.push(Entry::item("No files").enabled(false));
            }
            if !parents.is_empty() {
                entries.insert(0, Entry::item("Back").gesture("‹"));
            }
            entries.push(Entry::Sep);
            entries.push(Entry::item("Open in Explorer"));
            let anchor = self.menu_anchor(i);
            let n = entries.len();
            let chosen = self.popup(&entries, anchor, self.dpi);
            self.wake();
            let Some(c) = chosen else { return };
            if c == n - 1 {
                shell::launch(&dir);
                return;
            }
            if c == 0 && !parents.is_empty() {
                dir = parents.pop().unwrap();
                continue;
            }
            let Some(file) = files.get(c - usize::from(!parents.is_empty())) else { return };
            if !file.3 || parents.len() >= 16 {
                shell::launch(&file.2);
                return;
            }
            parents.push(dir);
            dir = file.2.clone();
        }
    }

}
