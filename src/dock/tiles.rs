//! Persistent STA background worker for Downloads/Trash shell tile icons.

use super::*;

// ------------------------------------------------------------------ background shell tiles worker

#[derive(Default)]
pub(super) struct ShellTiles {
    pub(super) gen: u64,
    pub(super) downloads: Option<String>,
    pub(super) downloads_icon: Option<Pixmap>,
    pub(super) trash_icon: Option<Pixmap>,
}

pub(super) type TileKey = (Option<String>, u32);

#[derive(Default)]
pub(super) struct TileState {
    entries: Vec<(TileKey, Option<Instant>, ShellTiles)>,
    busy: Option<TileKey>,
    pub(super) serial: u64,
    invalidated: bool,
}

impl TileState {
    pub(super) fn begin(&mut self, key: &TileKey, age: Duration) -> bool {
        if self.busy.is_some() {
            return false;
        }
        if let Some(i) = self.entries.iter().position(|v| &v.0 == key) {
            let entry = self.entries.remove(i);
            let fresh = entry.1.is_some_and(|at| at.elapsed() < age);
            self.entries.push(entry);
            if fresh {
                return false;
            }
        } else {
            if self.entries.len() >= 8 {
                self.entries.remove(0);
            }
            self.entries.push((key.clone(), None, ShellTiles::default()));
        }
        self.busy = Some(key.clone());
        self.invalidated = false;
        true
    }

    pub(super) fn publish(&mut self, key: &TileKey, update: impl FnOnce(&mut ShellTiles) -> bool, finished: bool) {
        if let Some((_, stamp, tiles)) = self.entries.iter_mut().find(|v| &v.0 == key) {
            if update(tiles) || tiles.gen == 0 {
                self.serial = self.serial.wrapping_add(1).max(1);
                tiles.gen = self.serial;
            }
            if finished && !self.invalidated {
                *stamp = Some(Instant::now());
            }
        }
        if finished {
            self.busy = None;
        }
    }

    pub(super) fn stale(&mut self) {
        self.invalidated = true;
        for entry in &mut self.entries {
            entry.1 = None;
        }
    }
}

fn tiles() -> std::sync::MutexGuard<'static, TileState> {
    static CACHE: std::sync::LazyLock<Mutex<TileState>> = std::sync::LazyLock::new(Default::default);
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn replace_tile(slot: &mut Option<Pixmap>, next: Option<Pixmap>) -> bool {
    if let (Some(a), Some(b)) = (&*slot, &next) {
        if a.width() == b.width() && a.data() == b.data() {
            return false;
        }
    } else if slot.is_none() && next.is_none() {
        return false;
    }
    *slot = next;
    true
}

pub(super) fn shell_tiles(configured: Option<String>, px: u32, max_age: Duration, seen: u64, notify_hwnd: isize) -> Option<ShellTiles> {
    static WORKER: std::sync::OnceLock<std::sync::mpsc::Sender<((Option<String>, u32), isize)>> = std::sync::OnceLock::new();
    let key = (configured, px);
    if tiles().begin(&key, max_age) {
        let tx = WORKER.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<((Option<String>, u32), isize)>();
            let _ = std::thread::Builder::new().name("shell-tiles".into()).spawn(move || {
                use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
                let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
                while let Ok((mut job, mut hwnd)) = rx.recv() {
                    while let Ok((newer, nh)) = rx.try_recv() {
                        job = newer;
                        hwnd = nh;
                    }
                    let px = job.1;
                    let trash = shell::icon(TRASH, px.max(256)).map(|p| tile::native(p, px));
                    tiles().publish(&job, |l| replace_tile(&mut l.trash_icon, trash), false);
                    let dir = job.0.clone().filter(|d| std::path::Path::new(d).is_dir()).or_else(downloads_dir);
                    let icon = dir.as_deref().and_then(|d| shell::icon(d, px.max(256))).map(|p| tile::native(p, px));
                    tiles().publish(
                        &job,
                        |l| {
                            let changed = replace_tile(&mut l.downloads_icon, icon) || l.downloads != dir;
                            l.downloads = dir;
                            changed
                        },
                        true,
                    );
                    if hwnd != 0 {
                        unsafe {
                            let _ = PostMessageW(HWND(hwnd as *mut _), crate::picker::WM_DOCK_REFRESH, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                if initialized {
                    unsafe { CoUninitialize() };
                }
            });
            tx
        });
        if tx.send((key.clone(), notify_hwnd)).is_err() {
            tiles().busy = None;
        }
    }
    let t = tiles();
    let l = &t.entries.iter().find(|v| v.0 == key)?.2;
    if l.gen == 0 || l.gen == seen {
        return None;
    }
    Some(ShellTiles {
        gen: l.gen,
        downloads: l.downloads.clone(),
        downloads_icon: l.downloads_icon.clone(),
        trash_icon: l.trash_icon.clone(),
    })
}

pub(crate) fn shell_tiles_stale() {
    tiles().stale();
}

fn downloads_dir() -> Option<String> {
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None) {
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
            if let Some(s) = s.filter(|s| std::path::Path::new(s).is_dir()) {
                return Some(s);
            }
        }
    }
    std::env::var("USERPROFILE")
        .ok()
        .map(|h| format!("{h}\\Downloads"))
        .filter(|s| std::path::Path::new(s).is_dir())
}

