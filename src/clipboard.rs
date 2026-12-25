//! Native Rust Clipboard History replacing Windows's XAML `TextInputHost.exe` (`Win+V`).
//!
//! Architecture:
//! - A tiny message-only window (`HWND_MESSAGE`) registered with `AddClipboardFormatListener`
//!   captures text copies passively (0% CPU, < 100 KB idle RAM, zero polling).
//! - The UI flyout (`ClipboardFlyout`) is created strictly on demand when `Win+V` (or the menu
//!   item) is invoked, and releases its graphics surface immediately upon closing (0 MB idle UI RAM).

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, GetClipboardData, OpenClipboard, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetMessageW, IsIconic,
    IsWindow, IsWindowVisible, PostThreadMessageW, RegisterClassW, SetForegroundWindow, TranslateMessage, HMENU,
    HWND_MESSAGE, MSG, WM_CLIPBOARDUPDATE, WM_QUIT, WNDCLASSW,
};

use crate::flyout::{white, Cmd, Content, Ui, ACCENT4};
use crate::i18n::t;

const CF_UNICODETEXT: u32 = 13;
const MAX_ITEMS: usize = 60;
const MAX_CHARS: usize = 65_536;

const ID_CLEAR: u32 = 1;
const ID_ROW_BASE: u32 = 100;
const ID_PIN_BASE: u32 = 500;
const ID_DEL_BASE: u32 = 900;

static LISTENER_TID: AtomicU32 = AtomicU32::new(0);
static ENABLED: AtomicBool = AtomicBool::new(true);
static SUPPRESS_NEXT: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct ClipEntry {
    pub id: u64,
    pub text: String,
    pub preview: String,
    pub pinned: bool,
    pub captured: Instant,
}

static STORE: LazyLock<Mutex<Vec<ClipEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));

// ------------------------------------------------------------------ background passive listener

pub fn start(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    if enabled && LISTENER_TID.load(Ordering::Acquire) == 0 {
        std::thread::spawn(listener_thread);
    }
}

pub fn set_enabled(enabled: bool) {
    let was = ENABLED.swap(enabled, Ordering::Relaxed);
    if enabled && !was && LISTENER_TID.load(Ordering::Acquire) == 0 {
        std::thread::spawn(listener_thread);
    }
}

pub fn shutdown() {
    ENABLED.store(false, Ordering::Relaxed);
    let tid = LISTENER_TID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn listener_thread() {
    unsafe {
        let tid = GetCurrentThreadId();
        LISTENER_TID.store(tid, Ordering::Release);
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("MacDockClipSink");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(sink_wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            class,
            w!(""),
            Default::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            HMENU::default(),
            hinst,
            None,
        ) else {
            LISTENER_TID.store(0, Ordering::Release);
            return;
        };
        let _ = AddClipboardFormatListener(hwnd);
        // Capture current clipboard text once on startup if present
        if ENABLED.load(Ordering::Relaxed) {
            if let Some(txt) = read_clipboard_text() {
                push_entry(txt);
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
        LISTENER_TID.store(0, Ordering::Release);
    }
}

unsafe extern "system" fn sink_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        if ENABLED.load(Ordering::Relaxed) {
            if SUPPRESS_NEXT.swap(false, Ordering::AcqRel) {
                return LRESULT(0);
            }
            if let Some(txt) = read_clipboard_text() {
                push_entry(txt);
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(h, msg, wp, lp)
}

fn read_clipboard_text() -> Option<String> {
    unsafe {
        // Retry briefly if another app briefly holds the clipboard lock
        let mut opened = false;
        for _ in 0..3 {
            if OpenClipboard(HWND::default()).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        if !opened {
            return None;
        }
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < MAX_CHARS && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(HGLOBAL(handle.0));
            Some(s)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn make_preview(text: &str) -> String {
    let collapsed: String = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ↵ ");
    let mut out: String = collapsed.chars().take(120).collect();
    if collapsed.chars().count() > 120 {
        out.push('…');
    }
    out
}

pub fn push_entry(text: String) {
    if text.trim().is_empty() {
        return;
    }
    let text = if text.chars().count() > MAX_CHARS {
        text.chars().take(MAX_CHARS).collect()
    } else {
        text
    };
    let preview = make_preview(&text);
    let mut store = STORE.lock().unwrap();
    let was_pinned = if let Some(pos) = store.iter().position(|e| e.text == text) {
        let existing = store.remove(pos);
        existing.pinned
    } else {
        false
    };
    let entry = ClipEntry {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        text,
        preview,
        pinned: was_pinned,
        captured: Instant::now(),
    };
    store.insert(0, entry);
    // Keep pinned entries first? We sort on display so recency stays natural; trim oldest unpinned.
    while store.len() > MAX_ITEMS {
        if let Some(pos) = store.iter().rposition(|e| !e.pinned) {
            store.remove(pos);
        } else {
            store.pop();
        }
    }
}

/// Write `text` to Windows clipboard and paste (`Ctrl+V`) into `target_hwnd` cleanly.
pub fn paste_into(text: String, target_hwnd: isize) {
    SUPPRESS_NEXT.store(true, Ordering::Release);
    if !crate::shell::copy_text(&text) {
        SUPPRESS_NEXT.store(false, Ordering::Release);
        return;
    }
    push_entry(text);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(45));
        unsafe {
            let h = HWND(target_hwnd as *mut _);
            if !h.0.is_null() && IsWindow(h).as_bool() && IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() {
                let _ = SetForegroundWindow(h);
                std::thread::sleep(Duration::from_millis(25));
            }
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT { wVk: VK_CONTROL, ..Default::default() },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT { wVk: VIRTUAL_KEY(b'V' as u16), ..Default::default() },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(b'V' as u16),
                            dwFlags: KEYEVENTF_KEYUP,
                            ..Default::default()
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VK_CONTROL,
                            dwFlags: KEYEVENTF_KEYUP,
                            ..Default::default()
                        },
                    },
                },
            ];
            let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
        }
    });
}

fn format_age(ts: Instant) -> String {
    let s = ts.elapsed().as_secs();
    if s < 60 {
        t("Just now").to_string()
    } else if s < 3600 {
        crate::i18n::fmt!("{}m", "{} 分钟前", s / 60)
    } else {
        crate::i18n::fmt!("{}h", "{} 小时前", s / 3600)
    }
}

// ------------------------------------------------------------------ On-demand Clipboard History Flyout

pub struct ClipboardFlyout {
    origin: isize,
    query: String,
    selected: usize,
    visible_ids: Vec<u64>,
}

impl ClipboardFlyout {
    pub fn new() -> Self {
        let prior = unsafe { GetForegroundWindow() }.0 as isize;
        Self {
            origin: prior,
            query: String::new(),
            selected: 0,
            visible_ids: Vec::new(),
        }
    }

    fn filtered(&self) -> Vec<ClipEntry> {
        let q = self.query.trim().to_lowercase();
        let store = STORE.lock().unwrap();
        let mut items: Vec<ClipEntry> = store
            .iter()
            .filter(|e| q.is_empty() || e.text.to_lowercase().contains(&q))
            .cloned()
            .collect();
        // Pinned items float cleanly to the top, preserving recency order within each group
        items.sort_by_key(|e| !e.pinned);
        items.truncate(12);
        items
    }

    fn paste_selected(&self) -> Cmd {
        let items = self.filtered();
        if let Some(item) = items.get(self.selected) {
            Cmd::PasteClipboard(item.text.clone(), self.origin)
        } else {
            Cmd::None
        }
    }
}

impl Content for ClipboardFlyout {
    fn width(&self) -> f32 {
        460.0
    }

    fn redraw_on_move(&self) -> bool {
        false
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let w = ui.w;
        let mut y = 2.0;

        // Title bar + Clear unpinned button
        ui.text(2.0, y, t("Clipboard History"), 14.5, 600, white(245), w - 80.0);
        let clear_hot = ui.hit(ID_CLEAR, w - 66.0, y - 2.0, 66.0, 24.0);
        ui.fill(w - 66.0, y - 2.0, 66.0, 24.0, 6.0, white(if clear_hot { 34 } else { 18 }));
        let cl = t("Clear");
        let cw = ui.text_w(cl, 11.5, 500);
        ui.text(w - 66.0 + (66.0 - cw) * 0.5, y + 3.0, cl, 11.5, 500, white(220), 60.0);
        y += 30.0;

        // Compact live search box (type directly to filter)
        ui.fill(0.0, y, w, 30.0, 8.0, white(16));
        if self.query.is_empty() {
            ui.text(10.0, y + 7.0, t("Type to filter clips… (Enter to paste)"), 12.0, 400, white(115), w - 20.0);
        } else {
            ui.text(10.0, y + 7.0, &self.query, 12.5, 500, white(245), w - 20.0);
        }
        y += 38.0;

        let items = self.filtered();
        self.visible_ids = items.iter().map(|e| e.id).collect();
        if !items.is_empty() && self.selected >= items.len() {
            self.selected = items.len() - 1;
        }

        if items.is_empty() {
            ui.text(
                2.0,
                y + 12.0,
                if self.query.is_empty() {
                    t("Clipboard is empty. Copy text anywhere to record it.")
                } else {
                    t("No matching clipboard items")
                },
                12.5,
                400,
                white(135),
                w - 4.0,
            );
            return y + 48.0;
        }

        for (i, item) in items.iter().enumerate() {
            let row_h = 44.0;
            let row_id = ID_ROW_BASE + i as u32;
            let hot = ui.hit(row_id, 0.0, y, w, row_h);
            let sel = i == self.selected;
            let bg = if sel {
                (ACCENT4.0, ACCENT4.1, ACCENT4.2, 68)
            } else if hot {
                white(22)
            } else {
                white(10)
            };
            ui.fill(0.0, y, w, row_h, 9.0, bg);

            // Pinned accent bar
            if item.pinned {
                ui.fill(3.0, y + 9.0, 3.0, row_h - 18.0, 1.5, ACCENT4);
            }

            let text_x = if item.pinned { 12.0 } else { 8.0 };
            let text_w = w - text_x - 68.0;
            ui.text(text_x, y + 7.0, &item.preview, 12.5, 500, white(242), text_w);
            let meta = crate::i18n::fmt!(
                "{} · {} chars",
                "{} · {} 字",
                format_age(item.captured),
                item.text.chars().count()
            );
            ui.text(text_x, y + 25.0, &meta, 10.5, 400, white(135), text_w);

            // Inline Pin & Delete buttons
            let pin_id = ID_PIN_BASE + i as u32;
            let del_id = ID_DEL_BASE + i as u32;
            let pin_x = w - 56.0;
            let del_x = w - 28.0;
            let pin_hot = ui.hit(pin_id, pin_x, y + 10.0, 24.0, 24.0);
            let del_hot = ui.hit(del_id, del_x, y + 10.0, 24.0, 24.0);
            if pin_hot || item.pinned {
                ui.fill(
                    pin_x,
                    y + 10.0,
                    24.0,
                    24.0,
                    6.0,
                    if item.pinned { (ACCENT4.0, ACCENT4.1, ACCENT4.2, 95) } else { white(26) },
                );
            }
            ui.text(
                pin_x + 6.0,
                y + 14.0,
                if item.pinned { "★" } else { "☆" },
                12.0,
                500,
                if item.pinned { white(255) } else { white(150) },
                16.0,
            );
            if del_hot {
                ui.fill(del_x, y + 10.0, 24.0, 24.0, 6.0, (255, 69, 58, 120));
            }
            ui.text(del_x + 7.0, y + 13.0, "×", 13.5, 500, white(if del_hot { 255 } else { 150 }), 16.0);

            y += row_h + 5.0;
        }

        y + 8.0
    }

    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        if id == ID_CLEAR {
            let mut store = STORE.lock().unwrap();
            store.retain(|e| e.pinned);
            self.selected = 0;
            return Cmd::None;
        }
        if id >= ID_DEL_BASE {
            let idx = (id - ID_DEL_BASE) as usize;
            if let Some(&eid) = self.visible_ids.get(idx) {
                STORE.lock().unwrap().retain(|e| e.id != eid);
            }
            return Cmd::None;
        }
        if id >= ID_PIN_BASE {
            let idx = (id - ID_PIN_BASE) as usize;
            if let Some(&eid) = self.visible_ids.get(idx) {
                if let Some(e) = STORE.lock().unwrap().iter_mut().find(|e| e.id == eid) {
                    e.pinned = !e.pinned;
                }
            }
            return Cmd::None;
        }
        if id >= ID_ROW_BASE {
            let idx = (id - ID_ROW_BASE) as usize;
            self.selected = idx;
            return self.paste_selected();
        }
        Cmd::None
    }

    fn char(&mut self, c: char) -> Cmd {
        if c == '\x08' {
            self.query.pop();
            self.selected = 0;
        } else if !c.is_control() {
            self.query.push(c);
            self.selected = 0;
        }
        Cmd::None
    }

    fn key(&mut self, vk: u32) -> Cmd {
        const VK_RETURN: u32 = 0x0D;
        const VK_UP: u32 = 0x26;
        const VK_DOWN: u32 = 0x28;
        match vk {
            VK_UP => {
                self.selected = self.selected.saturating_sub(1);
                Cmd::None
            }
            VK_DOWN => {
                if !self.visible_ids.is_empty() {
                    self.selected = (self.selected + 1).min(self.visible_ids.len() - 1);
                }
                Cmd::None
            }
            VK_RETURN => self.paste_selected(),
            _ => Cmd::None,
        }
    }

    fn escape(&mut self) -> Cmd {
        if !self.query.is_empty() {
            self.query.clear();
            self.selected = 0;
            Cmd::None
        } else {
            Cmd::Close
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_collapses_multiline_and_deduplicates_store() {
        assert_eq!(make_preview("  hello \n\n  world  "), "hello ↵ world");
        push_entry("rust-dock-test-alpha".into());
        push_entry("rust-dock-test-beta".into());
        push_entry("rust-dock-test-alpha".into());
        let store = STORE.lock().unwrap();
        let count = store.iter().filter(|e| e.text == "rust-dock-test-alpha").count();
        assert_eq!(count, 1);
        assert_eq!(store[0].text, "rust-dock-test-alpha");
    }
}
